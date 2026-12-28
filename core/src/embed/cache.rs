use super::batch::EmbeddedChunk;
use crate::chunker::Chunk;
use crate::constants::{max_lmdb_map_size_mb, DEFAULT_EMBEDDING_CACHE_LMDB_MAP_SIZE_MB};
use crate::lmdb_registry::{create_named_db, TrackedEnv};
use crate::vectordb::merge_metadata_atomic;
use anyhow::Result;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use heed::types::*;
use heed::{Database, EnvOpenOptions};
use moka::sync::Cache;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// Cache for embeddings keyed by chunk hash
///
/// Uses Moka for high-performance caching with automatic memory management.
/// Automatically evicts entries when memory limit is reached using LRU policy.
/// Chunks are identified by their SHA-256 content hash.
pub struct EmbeddingCache {
    cache: Cache<String, Arc<Vec<f32>>>,
    hits: AtomicU64,
    misses: AtomicU64,
    #[allow(dead_code)] // Used in stats()
    max_memory_mb: usize,
}

impl EmbeddingCache {
    /// Create a new empty cache with default memory limit
    pub fn new() -> Self {
        Self::with_memory_limit_mb(crate::constants::DEFAULT_CACHE_MAX_MEMORY_MB)
    }

    /// Create a new cache with specified memory limit in MB
    pub fn with_memory_limit_mb(max_memory_mb: usize) -> Self {
        // max_capacity is used as MAX WEIGHT when weigher is provided
        let max_weight = (max_memory_mb * 1024 * 1024) as u64;

        let cache = Cache::builder()
            .max_capacity(max_weight)
            .weigher(|_key: &String, value: &Arc<Vec<f32>>| {
                (value.len() * std::mem::size_of::<f32>()) as u32
            })
            .build();

        Self {
            cache,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            max_memory_mb,
        }
    }

    /// Get embedding from cache if available
    pub fn get(&self, chunk: &Chunk) -> Option<Vec<f32>> {
        if let Some(embedding) = self.cache.get(&chunk.hash) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some(embedding.as_ref().clone())
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    /// Store embedding in cache (with automatic eviction if needed)
    #[allow(dead_code)] // Reserved for direct cache access
    pub fn put(&self, chunk: &Chunk, embedding: Vec<f32>) {
        self.cache.insert(chunk.hash.clone(), Arc::new(embedding));
    }

    /// Store an embedded chunk (with automatic eviction if needed)
    pub fn put_embedded(&self, embedded: &EmbeddedChunk) {
        self.cache.insert(
            embedded.chunk.hash.clone(),
            Arc::new(embedded.embedding.clone()),
        );
    }

    /// Check if cache contains embedding for chunk
    #[allow(dead_code)] // Reserved for cache probing
    pub fn contains(&self, chunk: &Chunk) -> bool {
        self.cache.contains_key(&chunk.hash)
    }

    /// Get cache statistics
    #[allow(dead_code)] // Part of public API for debugging/monitoring
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            size: self.cache.entry_count() as usize,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            max_memory_mb: self.max_memory_mb,
            max_entries: if self.cache.weighted_size() == 0 {
                0
            } else {
                (self.max_memory_mb as u64 * 1024 * 1024 * self.cache.entry_count()
                    / self.cache.weighted_size()) as usize
            },
        }
    }

    /// Clear cache
    #[allow(dead_code)] // Reserved for cache management
    pub fn clear(&self) {
        self.cache.invalidate_all();
        self.cache.run_pending_tasks();
        self.hits.store(0, Ordering::Relaxed);
        self.misses.store(0, Ordering::Relaxed);
    }

    /// Get cache size (note: Moka cache is eventually consistent)
    #[allow(dead_code)] // Reserved for cache stats
    pub fn len(&self) -> usize {
        self.cache.run_pending_tasks();
        self.cache.entry_count() as usize
    }

    /// Check if cache is empty
    #[allow(dead_code)] // Reserved for cache stats
    pub fn is_empty(&self) -> bool {
        self.cache.run_pending_tasks();
        self.cache.entry_count() == 0
    }

    /// Get current memory usage estimate (in bytes)
    #[allow(dead_code)] // Part of public API for debugging/monitoring
    pub fn memory_usage_bytes(&self) -> usize {
        self.cache.run_pending_tasks();
        self.cache.weighted_size() as usize
    }

    /// Get current memory usage estimate (in MB)
    #[allow(dead_code)] // Part of public API for debugging/monitoring
    pub fn memory_usage_mb(&self) -> f64 {
        self.memory_usage_bytes() as f64 / (1024.0 * 1024.0)
    }
}

impl Default for EmbeddingCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Query embedding cache for fast repeated searches
///
/// Caches query embeddings to avoid re-embedding the same queries.
/// Query reuse is very high in interactive sessions (e.g., "authentication",
/// "handle_file_modified"). Uses Moka LRU cache with automatic eviction.
pub struct QueryCache {
    cache: Cache<String, Arc<Vec<f32>>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl QueryCache {
    /// Create a new query cache with default limit (50MB)
    pub fn new() -> Self {
        Self::with_memory_limit_mb(50)
    }

    /// Create a query cache with specified memory limit in MB
    pub fn with_memory_limit_mb(max_memory_mb: usize) -> Self {
        let max_weight = (max_memory_mb * 1024 * 1024) as u64;

        let cache = Cache::builder()
            .max_capacity(max_weight)
            .weigher(|_key: &String, value: &Arc<Vec<f32>>| {
                (value.len() * std::mem::size_of::<f32>()) as u32
            })
            .build();

        Self {
            cache,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// Get query embedding from cache
    pub fn get(&self, query: &str) -> Option<Vec<f32>> {
        if let Some(embedding) = self.cache.get(query) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some(embedding.as_ref().clone())
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    /// Store query embedding in cache
    pub fn put(&self, query: &str, embedding: Vec<f32>) {
        self.cache.insert(query.to_string(), Arc::new(embedding));
    }

    /// Check if cache contains query embedding
    #[allow(dead_code)]
    pub fn contains(&self, query: &str) -> bool {
        self.cache.contains_key(query)
    }

    /// Get cache statistics
    pub fn stats(&self) -> QueryCacheStats {
        QueryCacheStats {
            size: self.cache.entry_count() as usize,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
        }
    }

    /// Clear cache
    #[allow(dead_code)]
    pub fn clear(&self) {
        self.cache.invalidate_all();
        self.cache.run_pending_tasks();
        self.hits.store(0, Ordering::Relaxed);
        self.misses.store(0, Ordering::Relaxed);
    }

    /// Get cache size
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.cache.run_pending_tasks();
        self.cache.entry_count() as usize
    }

    /// Check if cache is empty
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.cache.run_pending_tasks();
        self.cache.entry_count() == 0
    }

    /// Get memory usage in bytes
    #[allow(dead_code)]
    pub fn memory_usage_bytes(&self) -> usize {
        self.cache.run_pending_tasks();
        self.cache.weighted_size() as usize
    }

    /// Get memory usage in MB
    #[allow(dead_code)]
    pub fn memory_usage_mb(&self) -> f64 {
        self.memory_usage_bytes() as f64 / (1024.0 * 1024.0)
    }
}

impl Default for QueryCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Query cache statistics
#[derive(Debug, Clone)]
#[allow(dead_code)] // Reserved for debugging/monitoring API
pub struct QueryCacheStats {
    pub size: usize,
    pub hits: u64,
    pub misses: u64,
}

impl QueryCacheStats {
    #[allow(dead_code)] // Part of debugging/monitoring API
    pub fn query_hit_rate(&self) -> f32 {
        let total = self.hits + self.misses;
        if total == 0 {
            return 0.0;
        }
        self.hits as f32 / total as f32
    }

    #[allow(dead_code)] // Reserved for stats display
    pub fn query_total_requests(&self) -> u64 {
        self.hits + self.misses
    }
}

/// Persistent embedding cache for fast branch switches
///
/// Stores embeddings on disk keyed by content hash, allowing embeddings to survive
/// across MCP restarts and be reused when switching between branches. When a file
/// changes, we check if we've already computed embeddings for that content before
/// re-running ONNX inference.
///
/// Cache location: ~/.codesearch/embedding_cache/<model_short_name>/
/// Key: content_hash (SHA256) → Vec<f32> (embedding vector)
///
/// This is separate from the in-memory EmbeddingCache which uses Moka for
/// automatic memory management. The persistent cache provides long-term storage.
pub struct PersistentEmbeddingCache {
    env: TrackedEnv,
    db: Database<'static, Str, SerdeBincode<Vec<f32>>>,
    /// Insertion-order index: zero-padded insertion sequence → content hash.
    /// Fixed-width keys make lexicographic order equal numeric order, so a
    /// forward cursor walk yields oldest-first eviction candidates. The
    /// sequence is allocated inside each write transaction from the index's
    /// own last key, so two processes writing the same model's cache (serve
    /// plus a CLI index) serialize on the LMDB write lock instead of
    /// colliding on a process-local counter. Rows written before this index
    /// existed have no row here; eviction falls back to lexicographic hash
    /// order for those.
    order_db: Database<'static, Str, Str>,
    cache_dir: PathBuf,
    /// Model name — used as the key into [`LIVE_CACHE_STATS`] and needed in
    /// [`Drop`] to unregister the entry.
    model_name: String,
}

// ── Live cache stats registry ──────────────────────────────────
//
// Process-global mirror of every currently-open persistent cache's stats, keyed
// by model name. The `EmbeddingService` opens the cache once and holds it for
// the lifetime of the service; while that handle is alive, any in-process
// caller (notably the `doctor` TUI handler, which runs inside `serve`) can read
// accurate stats WITHOUT opening a second LMDB environment — which would trip
// `TrackedEnv`'s double-open guard.
//
// Entries are written by `refresh_live_stats` (called from `open`, `put`,
// `put_batch`, `clear`, `evict_if_needed`) and removed in `Drop`.
static LIVE_CACHE_STATS: OnceLock<DashMap<String, PersistentCacheStats>> = OnceLock::new();

fn live_cache_stats() -> &'static DashMap<String, PersistentCacheStats> {
    LIVE_CACHE_STATS.get_or_init(DashMap::new)
}

/// Read the persisted LMDB map size (MB) for an embedding cache dir, from
/// `metadata.json`'s `lmdb_map_size_mb` field written by
/// [`PersistentEmbeddingCache::resize_environment`] (and any prior process that
/// grew the cache). Returns `None` when the file or the field is absent — the
/// caller then falls back to `DEFAULT_EMBEDDING_CACHE_LMDB_MAP_SIZE_MB`.
///
/// Mirrors `vectordb::store::read_persisted_map_size`, but for the cache's
/// separate `metadata.json`. Kept local rather than shared because the cache
/// and the vector store never share a path and the read is trivial.
fn read_persisted_cache_map_size(cache_dir: &Path) -> Option<usize> {
    let metadata_path = cache_dir.join("metadata.json");
    let content = std::fs::read_to_string(&metadata_path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&content).ok()?;
    json.get("lmdb_map_size_mb")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
}

impl PersistentEmbeddingCache {
    /// Resolve the on-disk cache directory for a model — without opening LMDB
    /// and without creating the directory.
    ///
    /// `~/.codesearch/embedding_cache/<model_name>`. Callers that only need to
    /// inspect the cache (existence, file size) or check whether the LMDB env is
    /// already held open should use this instead of [`Self::open`], which would
    /// trip the double-open guard when the serve process already holds the env.
    pub fn cache_dir_for(model_name: &str) -> Result<PathBuf> {
        let models_dir = crate::constants::get_global_models_cache_dir()?;
        let cache_dir = models_dir
            .parent() // ~/.codesearch/
            .ok_or_else(|| anyhow::anyhow!("Could not get parent directory of models cache"))?
            .join("embedding_cache")
            .join(model_name);
        Ok(cache_dir)
    }

    /// Read cache file statistics (`data.mdb` size + last modified) without
    /// opening the LMDB environment.
    ///
    /// Returns `None` when `data.mdb` does not exist (cache never initialised
    /// or wiped). `entries` is always `0` because counting requires an open
    /// LMDB read transaction; callers that need the count must hold an open
    /// handle (e.g. via [`Self::open`] when [`crate::lmdb_registry::is_open`]
    /// reports the env is not already held).
    pub fn file_stats(cache_dir: &Path) -> Option<PersistentCacheStats> {
        let data_mdb = cache_dir.join("data.mdb");
        let meta = std::fs::metadata(&data_mdb).ok()?;
        let last_access = meta.modified().ok().map(DateTime::from);
        Some(PersistentCacheStats {
            entries: 0,
            file_size_bytes: meta.len(),
            last_access,
        })
    }

    /// Open persistent cache for a specific model
    ///
    /// Creates the cache directory if it doesn't exist and opens an LMDB
    /// environment for storing embeddings. Each model has its own cache to avoid
    /// mixing incompatible embeddings.
    pub fn open(model_name: &str) -> Result<Self> {
        let cache_dir = Self::cache_dir_for(model_name)?;
        Self::open_with_cache_dir(model_name, cache_dir)
    }

    /// Open a persistent cache rooted at an explicit `cache_dir` (test seam).
    ///
    /// Production callers resolve the directory under
    /// `~/.codesearch/embedding_cache/<model>` via [`Self::open`] / the
    /// [`Self::cache_dir_for`] helper and must never call this directly. Tests
    /// pass a `tempfile::TempDir` path so they never touch the real user cache,
    /// and the directory is removed automatically on drop — even on panic.
    pub(crate) fn open_with_cache_dir(model_name: &str, cache_dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&cache_dir).map_err(|e| {
            anyhow::anyhow!(
                "Failed to create embedding cache directory {}: {}",
                cache_dir.display(),
                e
            )
        })?;

        // Resolve the initial LMDB map size:
        //   max(persisted-from-metadata.json, DEFAULT_EMBEDDING_CACHE_LMDB_MAP_SIZE_MB)
        //   capped at max_lmdb_map_size_mb().
        //
        // Reading the persisted size is required because LMDB's on-disk file
        // (`data.mdb`) grows to match the last process's mapsize after an
        // auto-resize: reopening that file with a *smaller* `map_size` than its
        // current length is rejected by LMDB. So a process restart must reopen
        // at least as large as the last size the cache grew to.
        let initial_mb = read_persisted_cache_map_size(&cache_dir)
            .unwrap_or(DEFAULT_EMBEDDING_CACHE_LMDB_MAP_SIZE_MB)
            .max(DEFAULT_EMBEDDING_CACHE_LMDB_MAP_SIZE_MB)
            .min(max_lmdb_map_size_mb());

        // SAFETY: heed's `EnvOpenOptions::open` is unsafe because the caller must
        // ensure no other process maps this LMDB environment with incompatible options
        // (different map_size or flags) at the same time. The cache directory is
        // process-private under the user's codesearch state directory, and we open it
        // exactly once per process via this constructor.
        // TrackedEnv additionally prevents double-open within the same process.
        let mut opts = EnvOpenOptions::new();
        opts.map_size(initial_mb * 1024 * 1024).max_dbs(2);
        // SAFETY: `NO_TLS` only changes reader-slot tracking. See `BASE_ENV_FLAGS`.
        unsafe { opts.flags(crate::lmdb_registry::BASE_ENV_FLAGS) };
        let env = unsafe {
            TrackedEnv::open(
                &opts,
                &cache_dir,
                &format!("PersistentEmbeddingCache({})", model_name),
            )?
        };

        let db = create_named_db::<Str, SerdeBincode<Vec<f32>>>(&env, "embeddings")?;
        let order_db = create_named_db::<Str, Str>(&env, "insertion_order")?;

        // Self-heal legacy or foreign-writer state: the order index must carry
        // exactly one row per embeddings row. Rebuilding walks the embeddings
        // keys lexicographically, so pre-existing entries evict before
        // anything written after this open.
        let emb_count = {
            let rtxn = env.read_txn()?;
            db.len(&rtxn)?
        };
        let ord_count = {
            let rtxn = env.read_txn()?;
            order_db.len(&rtxn)?
        };
        if emb_count != ord_count {
            let keys: Vec<String> = {
                let rtxn = env.read_txn()?;
                let collected = db
                    .iter(&rtxn)?
                    .map(|row| row.map(|(k, _)| k.to_string()))
                    .collect::<heed::Result<Vec<_>>>()?;
                collected
            };
            let mut wtxn = env.write_txn()?;
            order_db.clear(&mut wtxn)?;
            for (i, key) in keys.iter().enumerate() {
                order_db.put(&mut wtxn, &format!("{:020}", i), key)?;
            }
            wtxn.commit()?;
        }
        let cache = Self {
            env,
            db,
            order_db,
            cache_dir,
            model_name: model_name.to_string(),
        };
        // Publish initial stats so any in-process reader (e.g. `doctor` running
        // inside `serve`) sees them without having to open its own LMDB env.
        cache.refresh_live_stats();
        Ok(cache)
    }

    /// Refresh this cache's entry in [`LIVE_CACHE_STATS`] by reading live stats
    /// via a fresh read transaction.
    ///
    /// Called after every write (`put`, `put_batch`, `clear`, `evict_if_needed`)
    /// and after `open`. Cheap: one read txn + one `metadata` syscall. Failures
    /// (e.g. concurrent resize) are silently ignored — the previous stats remain.
    fn refresh_live_stats(&self) {
        match self.stats() {
            Ok(s) => {
                live_cache_stats().insert(self.model_name.clone(), s);
            }
            Err(_) => {
                // Keep stale entry; better a slightly-old count than none.
            }
        }
    }

    /// Check if an error is an `MDB_MAP_FULL` error. Same classifier as the
    /// vector store (`VectorStore::is_map_full_error`): the LMDB error string
    /// contains `MDB_MAP_FULL` or `map full`.
    fn is_map_full_error(&self, error: &dyn std::error::Error) -> bool {
        let msg = error.to_string();
        msg.contains("MDB_MAP_FULL") || msg.contains("map full")
    }

    /// Current LMDB env map size in MB, read live from the env (so it reflects
    /// any prior in-process resize). `heed::Env::info().map_size` returns the
    /// current byte size of the mmap.
    fn current_map_size_mb(&self) -> usize {
        self.env.info().map_size / (1024 * 1024)
    }

    /// Resize the LMDB environment to `new_size_mb`.
    ///
    /// Mirrors `VectorStore::resize_environment` (`src/vectordb/store.rs`):
    /// `mdb_env_set_mapsize()` is safe to call when no transaction is active,
    /// so the caller (the retry loops in [`put`](Self::put) /
    /// [`put_batch`](Self::put_batch)) must have dropped the write txn that
    /// triggered `MDB_MAP_FULL` before reaching here. `heed::Env::resize` takes
    /// `&self`, which is why the cache's write methods can stay `&self`.
    ///
    /// Persists the new size into `metadata.json` (via
    /// [`merge_metadata_atomic`]) so a process restart reopens at the grown
    /// size — LMDB rejects an open whose `map_size` is smaller than the
    /// on-disk `data.mdb` file, so the persisted value must track every growth.
    fn resize_environment(&self, new_size_mb: usize) -> Result<()> {
        if new_size_mb > max_lmdb_map_size_mb() {
            return Err(anyhow::anyhow!(
                "Embedding cache: requested map size {}MB exceeds MAX_LMDB_MAP_SIZE_MB {}MB \
                 (set CODESEARCH_MAX_LMDB_MAP_SIZE_MB to raise this cap)",
                new_size_mb,
                max_lmdb_map_size_mb()
            ));
        }

        let new_size_bytes = new_size_mb * 1024 * 1024;
        tracing::warn!(
            "🔧 Resizing embedding cache LMDB env to {}MB (in-place, no reopen)",
            new_size_mb
        );

        // SAFETY: no transaction is active — the caller dropped the write txn
        // that returned MDB_MAP_FULL before invoking the retry loop. See the
        // safety note on `heed::Env::resize`.
        unsafe {
            self.env.resize(new_size_bytes)?;
        }

        // Persist so the next process open uses ≥ this size. A failure here is
        // non-fatal for the current write (the in-process env is already
        // resized), but it WOULD cause the next process to fail to open the
        // cache — so warn loudly rather than silently ignore.
        if let Err(e) = merge_metadata_atomic(&self.cache_dir, |obj| {
            obj.insert(
                "lmdb_map_size_mb".to_string(),
                serde_json::Value::Number(new_size_mb.into()),
            );
        }) {
            tracing::warn!(
                "Failed to persist embedding cache map size (next open may fail): {}",
                e
            );
        }

        tracing::info!("✅ Embedding cache LMDB env resized to {}MB", new_size_mb);

        Ok(())
    }

    /// Read the live stats for a model WITHOUT opening the LMDB environment.
    ///
    /// Returns `Some` only when a `PersistentEmbeddingCache` for `model_name`
    /// is currently open in this process (i.e. held alive by an
    /// `EmbeddingService`). Returns `None` otherwise — callers should then fall
    /// back to [`Self::file_stats`] (size/mtime only) or [`Self::open`] (when
    /// the cache is known to be free, e.g. standalone CLI).
    ///
    /// This is the safe path for in-process diagnostic callers (`doctor`)
    /// because it never touches the LMDB env and therefore cannot trigger
    /// `TrackedEnv`'s double-open guard.
    pub fn live_stats(model_name: &str) -> Option<PersistentCacheStats> {
        live_cache_stats().get(model_name).map(|r| r.clone())
    }

    /// Get embedding from cache by content hash
    pub fn get(&self, content_hash: &str) -> Result<Option<Vec<f32>>> {
        let rtxn = self.env.read_txn()?;
        Ok(self.db.get(&rtxn, content_hash)?)
    }
    #[allow(dead_code)]
    /// Store embedding in cache (with MDB_MAP_FULL auto-resize).
    ///
    /// Mirrors `VectorStore::build_index`: on `MDB_MAP_FULL`, drop the failed
    /// write txn, double the env map size, persist it, and retry — up to
    /// `max_attempts` times. The cap is [`max_lmdb_map_size_mb`]; once the
    /// resize target would exceed it, the original error is propagated and the
    /// caller (typically `EmbeddingService::embed_chunks`) logs a WARN and
    /// continues without caching — embeddings are still computed and returned.
    pub fn put(&self, content_hash: &str, embedding: &[f32]) -> Result<()> {
        let mut attempts = 0;
        let max_attempts = 3;

        loop {
            attempts += 1;
            let result = self.put_impl(content_hash, embedding);
            match &result {
                Ok(_) => return result,
                Err(e) => {
                    if attempts >= max_attempts || !self.is_map_full_error(e.as_ref()) {
                        return result;
                    }
                    let new_size = self.current_map_size_mb().saturating_mul(2);
                    if new_size <= max_lmdb_map_size_mb() && new_size > self.current_map_size_mb() {
                        tracing::warn!(
                            "MDB_MAP_FULL in embedding cache put(), resizing {}MB → {}MB (attempt {}/{})",
                            self.current_map_size_mb(),
                            new_size,
                            attempts,
                            max_attempts
                        );
                        self.resize_environment(new_size)?;
                    } else {
                        tracing::warn!(
                            "MDB_MAP_FULL in embedding cache put(), already at max size {}MB \
                             (set CODESEARCH_MAX_LMDB_MAP_SIZE_MB to raise this cap)",
                            self.current_map_size_mb()
                        );
                        return result;
                    }
                }
            }
        }
    }

    /// Implementation of [`put`](Self::put) without the retry loop.
    ///
    /// An existing hash is skipped: the cache is content-addressed per model,
    /// so a re-put carries an identical value and must not move the entry to
    /// the newest insertion sequence.
    fn put_impl(&self, content_hash: &str, embedding: &[f32]) -> Result<()> {
        let mut wtxn = self.env.write_txn()?;
        if self.db.get(&wtxn, content_hash)?.is_none() {
            self.db.put(&mut wtxn, content_hash, &embedding.to_vec())?;
            self.append_order_row(&mut wtxn, content_hash)?;
        }
        wtxn.commit()?;
        self.refresh_live_stats();
        Ok(())
    }

    /// Append one order row for `content_hash`, allocating the sequence from
    /// the index's own last key inside the write transaction. Two processes
    /// writing the same model's cache serialize on the LMDB write lock, so
    /// the transaction sees the other process's committed rows; a
    /// process-local counter would hand out colliding sequence keys.
    fn append_order_row(&self, wtxn: &mut heed::RwTxn<'_>, content_hash: &str) -> Result<()> {
        let seq = match self.order_db.last(wtxn)? {
            Some((key, _)) => {
                key.parse::<u64>()
                    .map_err(|e| anyhow::anyhow!("corrupt insertion_order key {:?}: {}", key, e))?
                    + 1
            }
            None => 0,
        };
        self.order_db
            .put(wtxn, &format!("{:020}", seq), content_hash)?;
        Ok(())
    }

    /// Batch insert for efficiency (single transaction) with MDB_MAP_FULL
    /// auto-resize. See [`put`](Self::put) for the retry / resize contract.
    pub fn put_batch(&self, entries: &[(&str, &[f32])]) -> Result<()> {
        let mut attempts = 0;
        let max_attempts = 3;

        loop {
            attempts += 1;
            let result = self.put_batch_impl(entries);
            match &result {
                Ok(_) => return result,
                Err(e) => {
                    if attempts >= max_attempts || !self.is_map_full_error(e.as_ref()) {
                        return result;
                    }
                    let new_size = self.current_map_size_mb().saturating_mul(2);
                    if new_size <= max_lmdb_map_size_mb() && new_size > self.current_map_size_mb() {
                        tracing::warn!(
                            "MDB_MAP_FULL in embedding cache put_batch(), resizing {}MB → {}MB (attempt {}/{})",
                            self.current_map_size_mb(),
                            new_size,
                            attempts,
                            max_attempts
                        );
                        self.resize_environment(new_size)?;
                    } else {
                        tracing::warn!(
                            "MDB_MAP_FULL in embedding cache put_batch(), already at max size {}MB \
                             (set CODESEARCH_MAX_LMDB_MAP_SIZE_MB to raise this cap)",
                            self.current_map_size_mb()
                        );
                        return result;
                    }
                }
            }
        }
    }

    /// Implementation of [`put_batch`](Self::put_batch) without the retry
    /// loop. Same skip-if-exists contract as [`put_impl`](Self::put_impl).
    fn put_batch_impl(&self, entries: &[(&str, &[f32])]) -> Result<()> {
        let mut wtxn = self.env.write_txn()?;
        for (hash, embedding) in entries {
            if self.db.get(&wtxn, hash)?.is_some() {
                continue;
            }
            self.db.put(&mut wtxn, hash, &embedding.to_vec())?;
            self.append_order_row(&mut wtxn, hash)?;
        }
        wtxn.commit()?;
        self.refresh_live_stats();
        Ok(())
    }

    /// Get cache statistics
    pub fn stats(&self) -> Result<PersistentCacheStats> {
        let rtxn = self.env.read_txn()?;
        let count = self.db.len(&rtxn)?;
        let file_size = std::fs::metadata(self.cache_dir.join("data.mdb"))
            .map(|m| m.len())
            .unwrap_or(0);
        let last_access = std::fs::metadata(self.cache_dir.join("data.mdb"))
            .and_then(|m| m.modified())
            .ok()
            .map(DateTime::from);
        Ok(PersistentCacheStats {
            entries: count as usize,
            file_size_bytes: file_size,
            last_access,
        })
    }

    /// Evict entries when the cache exceeds `max_entries`.
    ///
    /// Deletes oldest-inserted entries first (via the insertion-order index),
    /// trimming to 90% of the cap so a steady write rate does not re-trigger
    /// eviction on every batch. Entries without an order row (pre-index
    /// caches, or rows dropped by an older binary's eviction) fall back to
    /// lexicographic hash order, which still bounds size. Returns the number
    /// of entries deleted.
    pub fn evict_if_needed(&self, max_entries: usize) -> Result<usize> {
        let count = self.len()?;
        if count <= max_entries {
            return Ok(0);
        }
        let target = max_entries.saturating_sub(max_entries / 10).max(1);
        let to_delete = count.saturating_sub(target);

        // Oldest first: the order index walks in insertion sequence.
        let victims: Vec<(String, String)> = {
            let rtxn = self.env.read_txn()?;
            let mut out = Vec::new();
            for row in self.order_db.iter(&rtxn)? {
                let (seq, hash) = row?;
                out.push((seq.to_string(), hash.to_string()));
                if out.len() >= to_delete {
                    break;
                }
            }
            out
        };

        // Legacy entries have no order rows: fill the remainder with the
        // lexicographically-first hashes not already among the victims.
        let mut extra: Vec<String> = Vec::new();
        if victims.len() < to_delete {
            let victim_hashes: std::collections::HashSet<&str> =
                victims.iter().map(|(_, h)| h.as_str()).collect();
            let rtxn = self.env.read_txn()?;
            for row in self.db.iter(&rtxn)? {
                let (key, _) = row?;
                if !victim_hashes.contains(key) {
                    extra.push(key.to_string());
                    if extra.len() >= to_delete - victims.len() {
                        break;
                    }
                }
            }
        }

        let mut deleted = 0usize;
        let mut wtxn = self.env.write_txn()?;
        for (seq, hash) in &victims {
            // A stale order row (its hash was already evicted by an older
            // binary) only cleans up its own row and does not count.
            if self.db.delete(&mut wtxn, hash)? {
                deleted += 1;
            }
            self.order_db.delete(&mut wtxn, seq)?;
        }
        for hash in &extra {
            self.db.delete(&mut wtxn, hash)?;
            deleted += 1;
        }
        wtxn.commit()?;
        self.refresh_live_stats();
        Ok(deleted)
    }

    /// Clear all cached embeddings
    pub fn clear(&self) -> Result<()> {
        let mut wtxn = self.env.write_txn()?;
        self.db.clear(&mut wtxn)?;
        self.order_db.clear(&mut wtxn)?;
        wtxn.commit()?;
        self.refresh_live_stats();
        Ok(())
    }
    #[allow(dead_code)]
    /// Get number of entries in cache
    pub fn len(&self) -> Result<usize> {
        let rtxn = self.env.read_txn()?;
        Ok(self.db.len(&rtxn)? as usize)
    }
    #[allow(dead_code)]
    /// Check if cache is empty
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Get cache directory path
    #[allow(dead_code)] // Reserved for debugging
    pub fn cache_dir(&self) -> &PathBuf {
        &self.cache_dir
    }
}

impl Drop for PersistentEmbeddingCache {
    fn drop(&mut self) {
        // Body runs BEFORE field drops (Rust drop order: body, then fields in
        // declaration order). `self.model_name` is still valid here. Remove the
        // live-stats entry so `live_stats` correctly reports `None` once the
        // cache is closed (rather than serving stale numbers forever).
        //
        // Note: `self.env` (TrackedEnv) drops AFTER this body returns. That is
        // fine — LIVE_CACHE_STATS is independent of heed's env tracking, so the
        // brief window where our stats slot is gone but heed's env is still
        // alive cannot cause any inconsistency.
        live_cache_stats().remove(&self.model_name);
    }
}

/// Persistent cache statistics
#[derive(Debug, Clone)]
pub struct PersistentCacheStats {
    pub entries: usize,
    pub file_size_bytes: u64,
    pub last_access: Option<DateTime<Utc>>,
}
#[allow(dead_code)]
impl PersistentCacheStats {
    /// Get file size in MB
    pub fn file_size_mb(&self) -> f64 {
        self.file_size_bytes as f64 / (1024.0 * 1024.0)
    }

    /// Estimate vector payload memory using the caller's runtime dimension.
    pub fn estimated_memory_mb(&self, dimensions: usize) -> f64 {
        self.entries as f64 * dimensions as f64 * std::mem::size_of::<f32>() as f64
            / (1024.0 * 1024.0)
    }
}

impl QueryCacheStats {
    #[allow(dead_code)] // Part of debugging/monitoring API
    pub fn hit_rate(&self) -> f32 {
        let total = self.hits + self.misses;
        if total == 0 {
            return 0.0;
        }
        self.hits as f32 / total as f32
    }

    #[allow(dead_code)] // Part of debugging/monitoring API
    pub fn total_requests(&self) -> u64 {
        self.hits + self.misses
    }
}

/// Cache statistics
#[derive(Debug, Clone)]
#[allow(dead_code)] // Part of public API for debugging/monitoring
pub struct CacheStats {
    #[allow(dead_code)] // Part of public API for debugging/monitoring
    pub size: usize,
    pub hits: u64,
    pub misses: u64,
    #[allow(dead_code)] // Part of public API for debugging/monitoring
    pub max_memory_mb: usize,
    #[allow(dead_code)] // Part of public API for debugging/monitoring
    pub max_entries: usize,
}

impl CacheStats {
    #[allow(dead_code)] // Part of public API for debugging/monitoring
    pub fn hit_rate(&self) -> f32 {
        let total = self.hits + self.misses;
        if total == 0 {
            return 0.0;
        }
        self.hits as f32 / total as f32
    }

    #[allow(dead_code)] // Reserved for stats display
    pub fn total_requests(&self) -> u64 {
        self.hits + self.misses
    }
}

/// Cached batch embedder that uses an embedding cache with memory limits
pub struct CachedBatchEmbedder {
    pub batch_embedder: super::batch::BatchEmbedder,
    #[allow(dead_code)] // Part of public API for debugging/monitoring
    cache: EmbeddingCache,
}

impl CachedBatchEmbedder {
    /// Create a new cached batch embedder with default memory limit
    #[allow(dead_code)] // Reserved for cached embedding mode
    pub fn new(batch_embedder: super::batch::BatchEmbedder) -> Self {
        Self {
            batch_embedder,
            cache: EmbeddingCache::new(),
        }
    }

    /// Create with custom memory limit (in MB)
    pub fn with_memory_limit(
        batch_embedder: super::batch::BatchEmbedder,
        max_memory_mb: usize,
    ) -> Self {
        Self {
            batch_embedder,
            cache: EmbeddingCache::with_memory_limit_mb(max_memory_mb),
        }
    }

    /// Embed chunks using cache when possible
    pub fn embed_chunks(&mut self, chunks: Vec<Chunk>) -> Result<Vec<EmbeddedChunk>> {
        if chunks.is_empty() {
            return Ok(Vec::new());
        }

        let total = chunks.len();
        let mut embedded_chunks = Vec::with_capacity(total);
        let mut chunks_to_embed = Vec::new();
        let mut cache_indices = Vec::new();

        // Check cache first (silent - no verbose output)
        for (idx, chunk) in chunks.iter().enumerate() {
            if let Some(embedding) = self.cache.get(chunk) {
                embedded_chunks.push(EmbeddedChunk::new(chunk.clone(), embedding));
            } else {
                chunks_to_embed.push(chunk.clone());
                cache_indices.push(idx);
            }
        }

        // Embed remaining chunks
        if !chunks_to_embed.is_empty() {
            let newly_embedded = self.batch_embedder.embed_chunks(chunks_to_embed)?;

            // Store in cache (automatic eviction if memory limit reached)
            for embedded in &newly_embedded {
                self.cache.put_embedded(embedded);
            }

            embedded_chunks.extend(newly_embedded);
        }

        Ok(embedded_chunks)
    }

    /// Embed a single chunk with caching
    #[allow(dead_code)] // Reserved for single-chunk caching
    pub fn embed_chunk(&mut self, chunk: Chunk) -> Result<EmbeddedChunk> {
        if let Some(embedding) = self.cache.get(&chunk) {
            return Ok(EmbeddedChunk::new(chunk, embedding));
        }

        let embedded = self.batch_embedder.embed_chunk(chunk)?;
        self.cache.put_embedded(&embedded);

        Ok(embedded)
    }

    /// Get cache statistics
    #[allow(dead_code)] // Part of public API for debugging/monitoring
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }

    /// Clear cache
    #[allow(dead_code)] // Reserved for cache reset
    pub fn clear_cache(&self) {
        self.cache.clear();
    }

    /// Get embedding dimensions
    pub fn dimensions(&self) -> usize {
        self.batch_embedder.dimensions()
    }

    /// Get cache reference
    #[allow(dead_code)] // Part of public API for debugging/monitoring
    pub fn cache(&self) -> &EmbeddingCache {
        &self.cache
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunker::ChunkKind;

    #[test]
    fn test_cache_creation() {
        let cache = EmbeddingCache::new();
        assert_eq!(
            cache.max_memory_mb,
            crate::constants::DEFAULT_CACHE_MAX_MEMORY_MB
        );
        assert_eq!(cache.len(), 0);
        assert!(cache.is_empty());
    }

    #[test]
    fn test_cache_with_memory_limit() {
        let cache = EmbeddingCache::with_memory_limit_mb(100);
        assert_eq!(cache.max_memory_mb, 100);
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn test_cache_put_get() {
        let cache = EmbeddingCache::new();

        let chunk = Chunk::new(
            "fn test() {}".to_string(),
            0,
            1,
            ChunkKind::Function,
            "test.rs".to_string(),
        );

        let embedding = vec![1.0, 2.0, 3.0];

        // Initially not in cache
        assert!(cache.get(&chunk).is_none());

        // Put in cache
        cache.put(&chunk, embedding.clone());

        // Now should be in cache
        assert!(cache.contains(&chunk));
        let retrieved = cache.get(&chunk).unwrap();
        assert_eq!(retrieved, embedding);

        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn test_cache_stats() {
        let cache = EmbeddingCache::new();

        let chunk1 = Chunk::new(
            "fn test1() {}".to_string(),
            0,
            1,
            ChunkKind::Function,
            "test.rs".to_string(),
        );

        let chunk2 = Chunk::new(
            "fn test2() {}".to_string(),
            2,
            3,
            ChunkKind::Function,
            "test.rs".to_string(),
        );

        cache.put(&chunk1, vec![1.0, 2.0, 3.0]);

        // Hit
        cache.get(&chunk1);

        // Miss
        cache.get(&chunk2);

        // Hit
        cache.get(&chunk1);

        let stats = cache.stats();
        assert_eq!(stats.hits, 2);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.total_requests(), 3);
        assert!((stats.hit_rate() - 0.666).abs() < 0.01);
    }

    #[test]
    fn test_cache_clear() {
        let cache = EmbeddingCache::new();

        let chunk = Chunk::new(
            "fn test() {}".to_string(),
            0,
            1,
            ChunkKind::Function,
            "test.rs".to_string(),
        );

        cache.put(&chunk, vec![1.0, 2.0, 3.0]);
        assert_eq!(cache.len(), 1);

        cache.clear();
        assert_eq!(cache.len(), 0);
        assert!(cache.is_empty());
    }

    #[test]
    fn test_embedded_chunk_put() {
        let cache = EmbeddingCache::new();

        let chunk = Chunk::new(
            "fn test() {}".to_string(),
            0,
            1,
            ChunkKind::Function,
            "test.rs".to_string(),
        );

        let embedded = EmbeddedChunk::new(chunk.clone(), vec![1.0, 2.0, 3.0]);

        cache.put_embedded(&embedded);

        assert!(cache.contains(&chunk));
        let retrieved = cache.get(&chunk).unwrap();
        assert_eq!(retrieved, vec![1.0, 2.0, 3.0]);
    }

    #[test]
    fn test_cache_deduplication() {
        let cache = EmbeddingCache::new();

        // Same content = same hash
        let chunk1 = Chunk::new(
            "fn test() {}".to_string(),
            0,
            1,
            ChunkKind::Function,
            "test.rs".to_string(),
        );

        let chunk2 = Chunk::new(
            "fn test() {}".to_string(),
            10,
            11,
            ChunkKind::Function,
            "other.rs".to_string(),
        );

        // Both should have same hash
        assert_eq!(chunk1.hash, chunk2.hash);

        // Put with chunk1
        cache.put(&chunk1, vec![1.0, 2.0, 3.0]);

        // Should be able to retrieve with chunk2 (same content hash)
        assert!(cache.contains(&chunk2));
        let retrieved = cache.get(&chunk2).unwrap();
        assert_eq!(retrieved, vec![1.0, 2.0, 3.0]);
    }

    #[test]
    fn test_memory_usage_tracking() {
        let cache = EmbeddingCache::new();

        let chunk = Chunk::new(
            "fn test() {}".to_string(),
            0,
            1,
            ChunkKind::Function,
            "test.rs".to_string(),
        );

        // Add embedding with 3 floats = 12 bytes
        cache.put(&chunk, vec![1.0, 2.0, 3.0]);

        let bytes = cache.memory_usage_bytes();
        assert!(bytes > 0);

        let mb = cache.memory_usage_mb();
        assert!(mb > 0.0 && mb < 1.0); // Should be < 1 MB
    }

    #[test]
    fn test_cache_with_memory_limit_eviction() {
        // Create a very small cache (1KB)
        let cache = EmbeddingCache::with_memory_limit_mb(1);

        // This can fit at most ~1-2 embeddings (each ~1536 bytes for 384-dim)
        for i in 0..10 {
            let chunk = Chunk::new(
                format!("fn test{}() {{}}", i),
                0,
                1,
                ChunkKind::Function,
                "test.rs".to_string(),
            );

            // Create a 384-dim embedding
            let embedding: Vec<f32> = (0..384).map(|x| x as f32).collect();
            cache.put(&chunk, embedding);
        }

        // Cache should have automatically evicted old entries to stay within limit
        let stats = cache.stats();
        assert!(stats.size < 10, "Cache should have evicted entries");
    }

    #[test]
    fn test_live_stats_registry_lifecycle() {
        // Use a unique model name so this test never collides with a real cache
        // or with parallel test runs.
        let model_name = format!(
            "__test_live_stats_tmp_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );

        // Before opening: no live stats for this model.
        assert!(
            PersistentEmbeddingCache::live_stats(&model_name).is_none(),
            "live_stats should be None before any cache is opened"
        );

        // Redirect the cache into a tempdir so this test NEVER writes into the
        // real user cache (~/.codesearch/embedding_cache/). The TempDir removes
        // itself on drop — including on panic — so there is no manual cleanup
        // that can leak (BUG3).
        let temp_dir = tempfile::TempDir::new().expect("failed to create temp dir");
        let cache_dir = temp_dir.path().join(&model_name);

        // Open populates the registry via refresh_live_stats().
        let cache = PersistentEmbeddingCache::open_with_cache_dir(&model_name, cache_dir).unwrap();
        let live = PersistentEmbeddingCache::live_stats(&model_name)
            .expect("live_stats should be Some immediately after open");
        assert_eq!(
            live.entries, 0,
            "freshly opened cache should have 0 entries"
        );

        // put_batch updates the registry.
        let emb: Vec<f32> = (0..384).map(|x| x as f32).collect();
        let entries: Vec<(&str, &[f32])> = vec![("hash1", &emb), ("hash2", &emb), ("hash3", &emb)];
        cache.put_batch(&entries).unwrap();
        let live = PersistentEmbeddingCache::live_stats(&model_name).unwrap();
        assert_eq!(
            live.entries, 3,
            "live_stats should reflect entries written via put_batch"
        );

        // clear updates the registry back to zero.
        cache.clear().unwrap();
        let live = PersistentEmbeddingCache::live_stats(&model_name).unwrap();
        assert_eq!(live.entries, 0, "live_stats should be 0 after clear");

        // Dropping the cache removes the registry entry (Drop impl) and closes
        // the LMDB env, releasing the mmap so temp_dir can remove the files.
        drop(cache);
        assert!(
            PersistentEmbeddingCache::live_stats(&model_name).is_none(),
            "live_stats should be None after the cache is dropped"
        );

        // temp_dir removes the cache dir on drop (even on panic). No manual
        // `remove_dir_all` that could leak on an early-return/panic path.
        drop(temp_dir);
    }

    #[test]
    fn test_cache_dir_absent_after_panic_via_tempdir() {
        // FINDINGS #5 (BUG3 regression): a panic during use of the injectable
        // cache dir must clean up via TempDir's Drop during unwind, leaving the
        // PRODUCTION cache path (`cache_dir_for`) untouched. Before BUG3 a test
        // pointed at the real `~/.codesearch/embedding_cache/<name>` with a bare
        // last-line `remove_dir_all`, which leaked on panic (247 leaked dirs).
        use std::panic;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let model = format!("panic-test-{}-{}", std::process::id(), now.as_nanos());

        // Compute the production path once; clean up any residue from a
        // previous leaked run so the assertion below is meaningful.
        let prod_path = PersistentEmbeddingCache::cache_dir_for(&model).ok();
        if let Some(ref p) = prod_path {
            let _ = std::fs::remove_dir_all(p);
        }

        let result = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            let temp_dir = tempfile::TempDir::new().unwrap();
            let cache_dir = temp_dir.path().join(&model);
            // Open into the redirected dir (the BUG3 seam), then panic mid-use.
            let _cache = PersistentEmbeddingCache::open_with_cache_dir(&model, cache_dir).unwrap();
            panic!("simulated mid-test failure");
            // `_cache` then `temp_dir` drop during unwind (reverse order), so the
            // LMDB env closes before the tempdir removes the files.
        }));
        assert!(result.is_err(), "inner closure should have panicked");

        // The production path must NOT exist — TempDir unwound and the prod
        // path was never opened.
        if let Some(ref p) = prod_path {
            assert!(
                !p.exists(),
                "production cache dir leaked despite the panic: {}",
                p.display()
            );
        }
    }

    #[test]
    fn injectable_cache_dir_leaves_production_path_untouched() {
        // FINDINGS #6 (BUG3 isolation guard): opening via the injectable seam
        // into a TempDir must leave the PRODUCTION cache path empty and clean up
        // the TempDir on normal drop. Production code routes through `open`
        // (real home); tests route through `open_with_cache_dir` (tempdir) — the
        // two never meet. (A true repo-wide CI guard would snapshot
        // `~/.codesearch` before/after the whole suite; this focused test locks
        // the seam's isolation invariant.)
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let model = format!("guard-test-{}-{}", std::process::id(), now.as_nanos());

        let prod_path = PersistentEmbeddingCache::cache_dir_for(&model).ok();

        {
            let temp_dir = tempfile::TempDir::new().unwrap();
            let cache_dir = temp_dir.path().join(&model);
            let cache = PersistentEmbeddingCache::open_with_cache_dir(&model, cache_dir).unwrap();
            // Drop the LMDB cache first (closes the env / releases the mmap).
            drop(cache);
            // `temp_dir` drops at scope end. On Windows the LMDB mmap handle can
            // briefly delay the tempdir's removal, so we do NOT assert tempdir
            // cleanup here (the existing `test_live_stats_registry_lifecycle`
            // trusts Drop the same way) — only the PRODUCTION-path invariant.
        }

        // The production path must NOT exist — the tempdir-backed open never
        // touched the real home cache dir.
        if let Some(ref p) = prod_path {
            assert!(
                !p.exists(),
                "production cache dir was touched by the tempdir-backed open: {}",
                p.display()
            );
        }
    }

    #[test]
    fn test_resize_environment_grows_map_and_persists() {
        // Unit test for the resize mechanic itself (Stage 2 of #189):
        // resize_environment must grow the in-process mmap AND persist the new
        // size to metadata.json so the next process reopens at it.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let model = format!("resize-grow-{}-{}", std::process::id(), now.as_nanos());

        let temp_dir = tempfile::TempDir::new().unwrap();
        let cache_dir = temp_dir.path().join(&model);
        let cache =
            PersistentEmbeddingCache::open_with_cache_dir(&model, cache_dir.clone()).unwrap();

        // Fresh cache opens at the default (512MB).
        let initial = cache.current_map_size_mb();
        assert_eq!(initial, DEFAULT_EMBEDDING_CACHE_LMDB_MAP_SIZE_MB);

        // Grow to 2× the default — well under the cap.
        cache.resize_environment(initial * 2).unwrap();
        assert_eq!(
            cache.current_map_size_mb(),
            initial * 2,
            "current_map_size_mb must reflect the resize immediately"
        );

        // metadata.json must carry the grown size.
        let persisted = read_persisted_cache_map_size(&cache_dir);
        assert_eq!(
            persisted,
            Some(initial * 2),
            "resize must persist to metadata.json so a restart reopens at the grown size"
        );

        drop(cache);
        drop(temp_dir);
    }

    #[test]
    fn test_put_batch_auto_resizes_on_map_full() {
        // End-to-end integration test for the MDB_MAP_FULL retry loop
        // (Stage 2 of #189): when a put_batch hits MDB_MAP_FULL, the cache must
        // auto-resize and retry, returning Ok.
        //
        // Strategy: open at the default (512MB), then shrink to 1MB via
        // resize_environment. This is safe because the cache is empty —
        // data.mdb is only a handful of meta pages, well under 1MB. Then a
        // single put_batch of ~1000 entries (≈1.6MB of 384-dim vectors) exceeds
        // the 1MB map, forcing MDB_MAP_FULL. The retry loop doubles to 2MB and
        // the retry succeeds.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let model = format!("autoresize-{}-{}", std::process::id(), now.as_nanos());

        let temp_dir = tempfile::TempDir::new().unwrap();
        let cache_dir = temp_dir.path().join(&model);
        let cache =
            PersistentEmbeddingCache::open_with_cache_dir(&model, cache_dir.clone()).unwrap();

        // Shrink to 1MB — small enough that a modest batch fills it.
        cache.resize_environment(1).unwrap();
        assert_eq!(cache.current_map_size_mb(), 1);

        // ~1000 entries × (384 floats × 4 bytes + ~70-byte key) ≈ 1.6 MB.
        let keys: Vec<String> = (0..1000).map(|i| format!("hash_{i}")).collect();
        let emb: Vec<f32> = (0..384).map(|x| x as f32).collect();
        let entries: Vec<(&str, &[f32])> =
            keys.iter().map(|k| (k.as_str(), emb.as_slice())).collect();

        let result = cache.put_batch(&entries);
        assert!(
            result.is_ok(),
            "put_batch should succeed after auto-resize, got: {:?}",
            result.err()
        );

        // The map must have grown past the 1MB we shrank to.
        let grown = cache.current_map_size_mb();
        assert!(
            grown >= 2,
            "map should have grown from 1MB to at least 2MB after MDB_MAP_FULL retry, got {}MB",
            grown
        );

        // The persisted size must reflect the growth.
        let persisted = read_persisted_cache_map_size(&cache_dir);
        assert_eq!(persisted, Some(grown));

        // Data integrity: a sample of entries must be retrievable.
        let fetched = cache.get("hash_0").unwrap();
        assert!(
            fetched.is_some(),
            "hash_0 must be in the cache after the resize"
        );
        assert_eq!(fetched.unwrap(), emb);

        drop(cache);
        drop(temp_dir);
    }

    #[test]
    fn test_open_reopens_at_persisted_map_size() {
        // Restart invariant (Stage 2 of #189): a process restart must reopen
        // the cache at the map size persisted by the prior process. LMDB
        // rejects an open whose map_size is smaller than the on-disk data.mdb,
        // so the persisted size must be honoured.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let model = format!("reopen-{}-{}", std::process::id(), now.as_nanos());

        let temp_dir = tempfile::TempDir::new().unwrap();
        let cache_dir = temp_dir.path().join(&model);

        // Simulate a prior process that grew the cache: pre-write metadata.json
        // with a size larger than the default.
        std::fs::create_dir_all(&cache_dir).unwrap();
        let metadata = serde_json::json!({"lmdb_map_size_mb": 1024});
        std::fs::write(
            cache_dir.join("metadata.json"),
            serde_json::to_string(&metadata).unwrap(),
        )
        .unwrap();

        let cache = PersistentEmbeddingCache::open_with_cache_dir(&model, cache_dir)
            .expect("open should succeed with a persisted map size > default");

        // Open logic: max(persisted=1024, default=512) = 1024, capped at max
        // (16384) = 1024.
        assert_eq!(
            cache.current_map_size_mb(),
            1024,
            "cache should reopen at the persisted size, not the default"
        );

        drop(cache);
        drop(temp_dir);
    }

    #[test]
    fn test_eviction_removes_oldest_not_lowest_hashes() {
        // The pre-index eviction deleted the lexicographically-first hashes,
        // so freshly written low-hash entries were evicted again immediately.
        // Oldest-first eviction must remove the earliest INSERTED entries and
        // keep the new low-hash ones.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let model = format!("evict-order-{}-{}", std::process::id(), now.as_nanos());

        let temp_dir = tempfile::TempDir::new().unwrap();
        let cache_dir = temp_dir.path().join(&model);
        let cache = PersistentEmbeddingCache::open_with_cache_dir(&model, cache_dir).unwrap();
        let emb: Vec<f32> = (0..384).map(|x| x as f32).collect();

        let high: Vec<String> = (0..10).map(|i| format!("ff{:062}", i)).collect();
        let low: Vec<String> = (0..5).map(|i| format!("00{:062}", i)).collect();
        for hash in &high {
            cache.put(hash, &emb).unwrap();
        }
        for hash in &low {
            cache.put(hash, &emb).unwrap();
        }
        assert_eq!(cache.len().unwrap(), 15);

        cache.evict_if_needed(10).unwrap();

        assert_eq!(
            cache.len().unwrap(),
            9,
            "eviction must trim to 90% of the cap"
        );
        for hash in &low {
            assert!(
                cache.get(hash).unwrap().is_some(),
                "newly written low-hash entry {} must survive eviction",
                hash
            );
        }
        for hash in high.iter().take(6) {
            assert!(
                cache.get(hash).unwrap().is_none(),
                "oldest entry {} must be evicted first",
                hash
            );
        }
        for hash in high.iter().skip(6) {
            assert!(cache.get(hash).unwrap().is_some());
        }

        drop(cache);
        drop(temp_dir);
    }

    #[test]
    fn test_eviction_trims_below_cap_and_stays_quiet() {
        // One over-cap eviction trims to 90%; afterwards, steady writes must
        // not re-trigger deletion on every batch.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let model = format!("evict-trim-{}-{}", std::process::id(), now.as_nanos());

        let temp_dir = tempfile::TempDir::new().unwrap();
        let cache_dir = temp_dir.path().join(&model);
        let cache = PersistentEmbeddingCache::open_with_cache_dir(&model, cache_dir).unwrap();
        let emb: Vec<f32> = (0..384).map(|x| x as f32).collect();

        for i in 0..30 {
            cache.put(&format!("bb{:062}", i), &emb).unwrap();
        }
        assert_eq!(cache.evict_if_needed(10).unwrap(), 21);
        assert_eq!(cache.len().unwrap(), 9);
        assert_eq!(cache.evict_if_needed(10).unwrap(), 0);

        cache
            .put(
                "cc0620000000000000000000000000000000000000000000000000000000",
                &emb,
            )
            .unwrap();
        assert_eq!(cache.evict_if_needed(10).unwrap(), 0);

        drop(cache);
        drop(temp_dir);
    }

    #[test]
    fn test_legacy_cache_rebuilds_order_index_on_open() {
        // A cache written before the order index existed (order rows wiped
        // here to simulate it) must stay readable: the reopen rebuilds the
        // index from the embeddings rows, and entries written after the
        // rebuild outlive the rebuilt (older) rows under eviction.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let model = format!("evict-legacy-{}-{}", std::process::id(), now.as_nanos());

        let temp_dir = tempfile::TempDir::new().unwrap();
        let cache_dir = temp_dir.path().join(&model);
        let cache =
            PersistentEmbeddingCache::open_with_cache_dir(&model, cache_dir.clone()).unwrap();
        let emb: Vec<f32> = (0..384).map(|x| x as f32).collect();

        for i in 0..5 {
            cache.put(&format!("bb{:062}", i), &emb).unwrap();
        }
        {
            let mut wtxn = cache.env.write_txn().unwrap();
            cache.order_db.clear(&mut wtxn).unwrap();
            wtxn.commit().unwrap();
        }
        drop(cache);

        let cache = PersistentEmbeddingCache::open_with_cache_dir(&model, cache_dir).unwrap();
        assert_eq!(
            cache.len().unwrap(),
            5,
            "existing entries must stay readable"
        );

        // "aa..." sorts lexicographically first — the old eviction would have
        // deleted it first; oldest-first must keep it.
        cache
            .put(
                "aa0620000000000000000000000000000000000000000000000000000000",
                &emb,
            )
            .unwrap();
        cache.evict_if_needed(3).unwrap();
        assert!(
            cache
                .get("aa0620000000000000000000000000000000000000000000000000000000")
                .unwrap()
                .is_some(),
            "entry written after the rebuild must survive eviction"
        );
        assert_eq!(cache.len().unwrap(), 3);

        drop(cache);
        drop(temp_dir);
    }

    #[test]
    fn test_reput_existing_hash_keeps_original_order_row() {
        // The skip-if-exists contract: a re-put carries an identical value and
        // must not append a second order row, or re-embedded content would
        // stay permanently fresh under oldest-first eviction.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let model = format!("evict-reput-{}-{}", std::process::id(), now.as_nanos());

        let temp_dir = tempfile::TempDir::new().unwrap();
        let cache_dir = temp_dir.path().join(&model);
        let cache = PersistentEmbeddingCache::open_with_cache_dir(&model, cache_dir).unwrap();
        let emb: Vec<f32> = (0..384).map(|x| x as f32).collect();

        let aa = format!("aa{:062}", 0);
        let bb = format!("bb{:062}", 0);
        let cc = format!("cc{:062}", 0);
        cache.put(&aa, &emb).unwrap();
        cache.put(&bb, &emb).unwrap();
        cache.put(&aa, &emb).unwrap();
        cache.put(&cc, &emb).unwrap();
        assert_eq!(cache.len().unwrap(), 3);
        {
            let rtxn = cache.env.read_txn().unwrap();
            assert_eq!(
                cache.order_db.len(&rtxn).unwrap(),
                3,
                "a re-put must not append a second order row"
            );
        }

        cache.evict_if_needed(2).unwrap();

        assert!(
            cache.get(&aa).unwrap().is_none(),
            "a re-put must not refresh the entry's insertion order: the original oldest row must evict"
        );
        assert!(cache.get(&bb).unwrap().is_some());
        assert!(cache.get(&cc).unwrap().is_some());

        drop(cache);
        drop(temp_dir);
    }
}
