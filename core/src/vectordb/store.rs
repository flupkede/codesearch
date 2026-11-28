use crate::constants::max_lmdb_map_size_mb;
use crate::embed::EmbeddedChunk;
use crate::info_print;
use crate::vectordb::ann::{AnnBackend, AnnState, LocalAnn, ANN_UNAVAILABLE_MSG};
use crate::vectordb::config::{
    active_config as active_vector_config, BackendKind, VectorBackendConfig, VectorBackendError,
};
use crate::vectordb::identity::{self, BackendIdentity};
use anyhow::{anyhow, Result};

/// Current database schema version.
///
/// Stored in `metadata.json` alongside other per-database settings.
/// Increment when the on-disk format changes (e.g., UUID chunk IDs, vector
/// format change). The open path checks this and reports mismatches so the
/// caller can trigger a rebuild.
const SCHEMA_VERSION: u32 = 1;

/// Leaf error `search` returns when chunks exist but the HNSW graph does
/// not — a first build still in progress, or a crashed build. Shared with
/// the MCP classifier (`is_index_not_built`) so the coupling is one
/// constant, not a wording two files must edit in lockstep.
pub(crate) const INDEX_NOT_BUILT_MSG: &str =
    "Index not built. Call build_index() after inserting chunks.";
use crate::lmdb_registry::{create_named_db, open_named_db, TrackedEnv};
use crate::utils::rename_retry::{
    is_transient_rename_error, RENAME_RETRY_ATTEMPTS, RENAME_RETRY_DELAY_MS,
};
use arroy::distances::Cosine;
use arroy::internals::{KeyCodec, NodeCodec};
use arroy::{Database as ArroyDatabase, ItemId, Reader};
use heed::byteorder::BigEndian;
use heed::types::*;
use heed::{Database, EnvFlags, EnvOpenOptions};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use tracing::{error, warn};

/// Read the persisted LMDB map size from metadata.json in the database directory.
/// Returns DEFAULT_LMDB_MAP_SIZE_MB if no persisted value is found.
pub(crate) fn read_persisted_map_size(db_path: &Path) -> usize {
    let metadata_path = db_path.join("metadata.json");
    if let Ok(content) = fs::read_to_string(&metadata_path) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(mb) = json.get("lmdb_map_size_mb").and_then(|v| v.as_u64()) {
                return mb as usize;
            }
        }
    }
    crate::constants::DEFAULT_LMDB_MAP_SIZE_MB
}

/// The unix ms of the last successful compaction from metadata.json
/// (0 = never compacted). The idle reaper's auto-compact gate reads this.
pub(crate) fn read_last_compact_unix_ms(db_path: &Path) -> u64 {
    let metadata_path = db_path.join("metadata.json");
    if let Ok(content) = fs::read_to_string(&metadata_path) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(ms) = json.get("last_compact_unix_ms").and_then(|v| v.as_u64()) {
                return ms;
            }
        }
    }
    0
}

/// Process-global pin of the LMDB map size chosen for each canonical DB path.
///
/// heed keeps its OWN process-global registry of opened environments and
/// rejects a reopen whose recorded `map_size` differs from a still-live env
/// for that path ("an environment is already opened with different options").
/// Because heed's env close is *deferred*, a reopen (e.g. the idle reaper
/// dropping a repo while a force-reindex reopens it) can briefly observe the
/// prior env. If the two opens disagree on `map_size` — which happens when a
/// runtime resize grew the map but the persisted/default lookup returns a
/// different value — heed raises that error and the open fails with a 500.
///
/// To make opens deterministic regardless of metadata-persistence state or
/// runtime resizes, the first resolved size for a path is pinned here and all
/// subsequent opens reuse it (monotonically non-decreasing, capped at MAX).
static MAP_SIZE_PINS: std::sync::OnceLock<dashmap::DashMap<std::path::PathBuf, usize>> =
    std::sync::OnceLock::new();

fn map_size_pins() -> &'static dashmap::DashMap<std::path::PathBuf, usize> {
    MAP_SIZE_PINS.get_or_init(dashmap::DashMap::new)
}

/// Stable per-path key for the map-size pin. Uses the canonical path so every
/// spelling of the same physical directory maps to one pin; falls back to the
/// lexical path when the directory cannot be canonicalized yet (still stable
/// for repeated opens of the same alias).
fn map_size_pin_key(db_path: &Path) -> std::path::PathBuf {
    crate::cache::safe_canonicalize(db_path).unwrap_or_else(|_| db_path.to_path_buf())
}

/// Pin (or raise) the process map size for `db_path` and return the effective
/// value. Monotonically non-decreasing and capped at `MAX_LMDB_MAP_SIZE_MB`.
fn pin_map_size(db_path: &Path, candidate: usize) -> usize {
    let candidate = candidate.min(max_lmdb_map_size_mb());
    let pins = map_size_pins();
    let mut entry = pins.entry(map_size_pin_key(db_path)).or_insert(candidate);
    if candidate > *entry {
        *entry = candidate;
    }
    *entry
}

/// Resolve the effective LMDB map size using the max of persisted, env-var, and
/// default — then pin it per-path for the process lifetime so every open of the
/// same path uses a consistent size (see [`MAP_SIZE_PINS`]).
fn resolve_map_size(db_path: &Path) -> usize {
    let persisted = read_persisted_map_size(db_path);
    let from_env = std::env::var("CODESEARCH_LMDB_MAP_SIZE_MB")
        .ok()
        .and_then(|s| s.parse::<usize>().ok());
    let candidate = from_env
        .unwrap_or(persisted)
        .max(persisted)
        .max(crate::constants::DEFAULT_LMDB_MAP_SIZE_MB);
    pin_map_size(db_path, candidate)
}

/// Read a metadata field from metadata.json.
/// Returns `None` if the file or key doesn't exist.
fn read_metadata_u32(db_path: &Path, key: &str) -> Option<u32> {
    let metadata_path = db_path.join("metadata.json");
    let content = fs::read_to_string(&metadata_path).ok()?;
    let json = serde_json::from_str::<serde_json::Value>(&content).ok()?;
    json.get(key).and_then(|v| v.as_u64()).map(|v| v as u32)
}

/// Atomically write a JSON file using temp+rename pattern.
/// Writes to a per-process-unique temp file in the same directory, fsyncs it,
/// then renames to `<path>`. The unique temp name (pid + monotonic counter)
/// ensures two concurrent writers don't clobber a shared temp file. The temp
/// file is flushed to disk with `sync_all` BEFORE the rename, so a power-loss
/// cannot leave a zero-length or garbage file in place of the old metadata;
/// combined with `rename` being atomic on the same filesystem, a reader always
/// observes either the complete old or the complete new content.
/// On failure the temp file is best-effort removed.
pub fn atomic_write_json(path: &Path, json: &serde_json::Value) -> Result<()> {
    use std::io::Write;

    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_name = format!("metadata.json.{}.{}.tmp", std::process::id(), seq);
    let tmp_path = match path.parent() {
        Some(dir) => dir.join(tmp_name),
        None => path.with_extension("json.tmp"),
    };
    let data = serde_json::to_string_pretty(json)?;

    // Write + fsync the temp file before the atomic rename.
    let write_result = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp_path)?;
        f.write_all(data.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(e.into());
    }

    // Retry the rename itself on a transient handle-holder (see
    // `is_transient_rename_error`) before giving up. Bounded and short: this
    // is not a lock-contention backoff, just riding out a momentary AV/indexer
    // handle on the destination file.
    let mut last_err = None;
    for attempt in 0..RENAME_RETRY_ATTEMPTS {
        match fs::rename(&tmp_path, path) {
            Ok(()) => return Ok(()),
            Err(e) if is_transient_rename_error(&e) && attempt + 1 < RENAME_RETRY_ATTEMPTS => {
                warn!(
                    "atomic_write_json: rename to {} hit a transient error (attempt {}/{}): {}",
                    path.display(),
                    attempt + 1,
                    RENAME_RETRY_ATTEMPTS,
                    e
                );
                std::thread::sleep(std::time::Duration::from_millis(RENAME_RETRY_DELAY_MS));
                last_err = Some(e);
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(e.into());
            }
        }
    }
    // Unreachable in practice (the loop always returns above), but keep the
    // compiler happy and preserve the last error if it somehow falls through.
    let _ = fs::remove_file(&tmp_path);
    Err(last_err
        .map(Into::into)
        .unwrap_or_else(|| anyhow!("atomic_write_json: rename failed with no captured error")))
}

/// Read-modify-write metadata.json, crash-atomically.
/// Reads existing metadata (or starts with empty object), applies `merge_fn`,
/// then writes via temp+rename so a crash mid-write never leaves a partial file.
///
/// NOTE: This protects against torn writes (crash atomicity), not against lost
/// updates between concurrent writers — the read→mutate→write sequence is not
/// guarded by a lock. Callers must serialize writes to the same `db_path`
/// (today they are, via the per-repo vector_store lock). If parallel per-repo
/// rebuilds are ever introduced, add an explicit per-repo write mutex here.
pub fn merge_metadata_atomic(
    db_path: &Path,
    merge_fn: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) -> Result<()> {
    let metadata_path = db_path.join("metadata.json");

    // Read existing metadata or start fresh
    let mut json: serde_json::Value = if metadata_path.exists() {
        let content = fs::read_to_string(&metadata_path)?;
        serde_json::from_str(&content)
            .unwrap_or_else(|_| serde_json::Value::Object(Default::default()))
    } else {
        serde_json::Value::Object(Default::default())
    };

    // Apply merge
    if let Some(obj) = json.as_object_mut() {
        merge_fn(obj);
    }

    // Write atomically
    atomic_write_json(&metadata_path, &json)?;
    Ok(())
}

/// Write a metadata field into metadata.json (atomic read-modify-write).
fn write_metadata_u32(db_path: &Path, key: &str, value: u32) -> Result<()> {
    let key = key.to_string();
    merge_metadata_atomic(db_path, move |obj| {
        obj.insert(key, serde_json::Value::Number(value.into()));
    })
}

/// Ensure the database schema version matches the current version.
///
/// - New database → writes `SCHEMA_VERSION` and returns Ok.
/// - Existing database without version → treated as v1 (baseline), writes it.
/// - Version matches → Ok.
/// - Version older → returns error (rebuild required).
/// - Version newer → returns error (upgrade codesearch).
fn ensure_schema_version(db_path: &Path) -> Result<()> {
    let stored = read_metadata_u32(db_path, "schema_version");
    match stored {
        None => {
            // New database or pre-versioning database.
            // If the DB already has chunks (next_id > 0 in caller), we still
            // assign v1 — existing indexes are considered v1 baseline.
            tracing::info!(
                "Initializing schema_version = {} for database at {}",
                SCHEMA_VERSION,
                db_path.display()
            );
            write_metadata_u32(db_path, "schema_version", SCHEMA_VERSION)?;
            Ok(())
        }
        Some(v) if v == SCHEMA_VERSION => {
            tracing::debug!(
                "Database schema_version = {} (current) at {}",
                v,
                db_path.display()
            );
            Ok(())
        }
        Some(v) if v < SCHEMA_VERSION => {
            tracing::warn!(
                "Database at {} has schema v{}, current is v{}. Rebuild required.",
                db_path.display(),
                v,
                SCHEMA_VERSION
            );
            Err(anyhow!(
                "Database schema outdated: found v{}, need v{}. Run `codesearch index --force` to rebuild.",
                v,
                SCHEMA_VERSION
            ))
        }
        Some(v) => {
            tracing::error!(
                "Database at {} has schema v{}, newer than supported v{}. Upgrade codesearch.",
                db_path.display(),
                v,
                SCHEMA_VERSION
            );
            Err(anyhow!(
                "Database schema v{} is newer than supported v{}. Upgrade codesearch.",
                v,
                SCHEMA_VERSION
            ))
        }
    }
}

/// Persist the current LMDB map size into metadata.json (atomic read-modify-write).
pub(crate) fn persist_map_size(db_path: &Path, map_size_mb: usize) -> Result<()> {
    merge_metadata_atomic(db_path, |obj| {
        obj.insert(
            "lmdb_map_size_mb".to_string(),
            serde_json::Value::Number(map_size_mb.into()),
        );
    })
}

/// Chunk metadata stored in the database
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkMetadata {
    pub content: String,
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub kind: String,
    pub signature: Option<String>,
    pub docstring: Option<String>,
    pub context: Option<String>,
    pub hash: String,
    /// Lines of code immediately before this chunk (for context)
    #[serde(default)]
    pub context_prev: Option<String>,
    /// Lines of code immediately after this chunk (for context)
    #[serde(default)]
    pub context_next: Option<String>,
    /// Searchable text combining signature, name, and content for better searchability
    #[serde(default)]
    pub searchable_text: String,
}

impl ChunkMetadata {
    fn from_embedded_chunk(chunk: &EmbeddedChunk) -> Self {
        // Build searchable text from signature, docstring, and content
        let searchable_text = {
            let mut parts = Vec::new();

            // Add signature if available (e.g., "fn handle_file_modified(path: PathBuf)")
            if let Some(sig) = &chunk.chunk.signature {
                parts.push(sig.clone());
            }

            // Add docstring if available
            if let Some(doc) = &chunk.chunk.docstring {
                parts.push(doc.clone());
            }

            // Add kind (e.g., "Function", "Struct", "Impl")
            parts.push(format!("{:?}", chunk.chunk.kind));

            // Add content
            parts.push(chunk.chunk.content.clone());

            parts.join("\n")
        };

        Self {
            content: chunk.chunk.content.clone(),
            path: chunk.chunk.path.clone(),
            start_line: chunk.chunk.start_line,
            end_line: chunk.chunk.end_line,
            kind: format!("{:?}", chunk.chunk.kind),
            signature: chunk.chunk.signature.clone(),
            docstring: chunk.chunk.docstring.clone(),
            context: if chunk.chunk.context.is_empty() {
                None
            } else {
                Some(chunk.chunk.context.join(" > "))
            },
            hash: chunk.chunk.hash.clone(),
            context_prev: chunk.chunk.context_prev.clone(),
            context_next: chunk.chunk.context_next.clone(),
            searchable_text,
        }
    }
}

/// Vector database using arroy + heed (LMDB)
///
/// Single-file database with:
/// - Vector search via arroy (ANN with random projections)
/// - Metadata storage via heed (LMDB)
/// - ACID transactions
/// - Memory-mapped for performance
pub struct VectorStore {
    /// Shared with the ANN backend: heed allows one `Env::open` per directory
    /// per process, so the store and its backend must use the same environment.
    env: Arc<TrackedEnv>,
    /// Kept for LMDB page statistics only; all vector operations go through
    /// `ann`, which owns the sole searchable representation of the vectors.
    vectors: ArroyDatabase<'static, Cosine>,
    chunks: Database<'static, U32<BigEndian>, SerdeBincode<ChunkMetadata>>,
    /// Persisted high-water mark of chunk ids ever handed out ("meta" DB,
    /// key [`META_KEY_ID_HWM`]). `None` only in read-only mode on a legacy
    /// store created before the mark existed.
    ///
    /// Without this, `next_id` is derived from `chunks.last()` on every open,
    /// so deleting the chunks holding the highest ids lowers `max_key` and the
    /// next reopen hands those ids to unrelated content — `get_chunk(old_id)`
    /// then silently returns the wrong file. The mark never decreases on
    /// delete; deleted ids stay dead forever (safe `Ok(None)` misses).
    id_hwm_db: Option<Database<'static, Str, SerdeBincode<u32>>>,
    next_id: u32,
    dimensions: usize,
    /// Derived vector index. Chunk metadata, ids and search-result assembly
    /// stay local; only the embeddings live behind this seam.
    ann: Box<dyn AnnBackend>,
    /// Monotonic generation of the local chunk catalogue, bumped by `clear()`.
    /// Remote object ids are derived from namespace + generation + embedding
    /// fingerprint + chunk id, so a rebuild must never reuse an old generation.
    index_generation: u64,
    pub map_size_mb: usize,
}

/// Key in the "meta" database holding the highest chunk id ever assigned.
const META_KEY_ID_HWM: &str = "id_hwm";

/// Chunks per write transaction in [`VectorStore::rewrite_chunk_paths`].
pub const PATH_REWRITE_BATCH: usize = 1000;

/// Derive `next_id` so ids are NEVER reused across reopens.
///
/// Takes the max of (highest live key + 1) and (persisted high-water mark + 1):
/// - live keys alone regress when top-of-range chunks are deleted;
/// - the mark alone is absent on legacy stores (falls back to live keys —
///   pre-mark behaviour, unchanged until the first write persists the mark).
///
/// A full rebuild wipes the DB and the mark with it, which is correct: a new
/// generation may restart at 0, and stale references then fail as `Ok(None)`
/// (safe miss) instead of resolving to unrelated content.
fn next_id_from(
    chunks: &Database<'static, U32<BigEndian>, SerdeBincode<ChunkMetadata>>,
    hwm: Option<u32>,
    txn: &heed::RoTxn,
) -> Result<u32> {
    let from_live = match chunks.last(txn)? {
        Some((max_key, _)) => max_key + 1,
        None => 0,
    };
    let from_mark = hwm.map(|h| h.saturating_add(1)).unwrap_or(0);
    Ok(from_live.max(from_mark))
}

/// Lightweight chunk metadata used for file-outline style navigation.
#[derive(Debug, Clone)]
pub struct ChunkMeta {
    pub id: u32,
    pub kind: String,
    pub signature: Option<String>,
    pub start_line: usize,
    pub end_line: usize,
}

impl VectorStore {
    /// Create or open a vector store with the process-active backend config.
    ///
    /// # Arguments
    /// * `db_path` - Path to the database directory (e.g., ".codesearch.db")
    /// * `dimensions` - Dimensionality of embeddings (e.g., 384, 768)
    pub fn new(db_path: &Path, dimensions: usize) -> Result<Self> {
        Self::new_with_config(db_path, dimensions, active_vector_config())
    }

    /// Create or open a vector store with an explicit backend configuration.
    ///
    /// The configuration is validated first. A non-local backend that is not
    /// implemented yet (LiteLLM) fails here, before any path or file is
    /// touched — it must never silently fall back to the local arroy index.
    pub fn new_with_config(
        db_path: &Path,
        dimensions: usize,
        config: &VectorBackendConfig,
    ) -> Result<Self> {
        let backend = prepare_backend(config)?;
        info_print!("📦 Opening vector database at: {}", db_path.display());

        // Create database directory (LMDB expects a directory, not a file)
        std::fs::create_dir_all(db_path)?;

        // Clean up any stale .del files from previous crashed runs
        cleanup_stale_del_files(db_path)?;

        // Check schema version before opening LMDB.
        // This catches outdated databases that need a rebuild.
        ensure_schema_version(db_path)?;

        // Record or validate the backend identity before any vector state is
        // read. A store built by another backend, model, dimensions or
        // namespace is an explicit rebuild error, never a silent reuse.
        let identity = BackendIdentity::new(backend, dimensions, &config.vector_namespace);
        let index_generation = identity::load_and_validate(db_path, &identity, true)?;

        // Open LMDB environment
        // Read persisted map_size from metadata.json if available, so that
        // multiple repos in the same process use a consistent map size after
        // one repo has been resized.  Use the max of persisted, env-var, and
        // default to never shrink below what was previously allocated.
        let map_size_mb = resolve_map_size(db_path);
        // SAFETY: heed's `EnvOpenOptions::open` is unsafe because the caller must
        // ensure no other process maps this LMDB environment with incompatible options
        // at the same time. codesearch enforces single-writer-per-DB at the application
        // level (one `serve` process per machine, and the CLI rejects concurrent
        // reindex). The map_size is reconciled across opens via `resolve_map_size`
        // above, so we never reopen with a smaller map than was previously persisted.
        // TrackedEnv additionally prevents double-open within the same process.
        let mut opts = EnvOpenOptions::new();
        opts.map_size(map_size_mb * 1024 * 1024).max_dbs(10);
        // SAFETY: see `BASE_ENV_FLAGS` — `NO_TLS` only changes how LMDB tracks
        // reader slots, never the on-disk format.
        unsafe { opts.flags(crate::lmdb_registry::BASE_ENV_FLAGS) };
        let env = Arc::new(unsafe {
            TrackedEnv::open(
                &opts,
                db_path,
                &format!("VectorStore({})", db_path.display()),
            )?
        });

        // Open or create databases — heed 0.23: each creation commits its
        // own transaction, before the bootstrap txn below.
        let vectors = create_named_db::<KeyCodec, NodeCodec<Cosine>>(&env, "vectors")?;
        let chunks: Database<'static, U32<BigEndian>, SerdeBincode<ChunkMetadata>> =
            create_named_db(&env, "chunks")?;
        let id_hwm_db: Database<'static, Str, SerdeBincode<u32>> = create_named_db(&env, "meta")?;
        let wtxn = env.write_txn()?;

        // Get the next ID from the maximum existing key + 1 and the persisted
        // high-water mark, whichever is higher — see `next_id_from`. Using
        // len() is wrong after delete+insert cycles: deleted IDs create gaps
        // so len() < max_key + 1, causing ID collisions on re-open; using
        // max_key alone is wrong after TOP-OF-RANGE deletes, which lower
        // max_key and would hand those ids to unrelated new content.
        let hwm: Option<u32> = id_hwm_db.get(&wtxn, META_KEY_ID_HWM)?;
        let next_id = next_id_from(&chunks, hwm, &wtxn)?;

        wtxn.commit()?;

        // Check if database is already indexed by trying to open a reader
        let indexed = if next_id > 0 {
            let rtxn = env.read_txn()?;
            match Reader::open(&rtxn, 0, vectors) {
                Ok(_) => {
                    tracing::debug!("Index detected: Reader::open succeeded");
                    true
                }
                Err(e) => {
                    tracing::debug!("Index not detected: Reader::open failed: {:?}", e);
                    false
                }
            }
        } else {
            false
        };

        info_print!("✅ Database opened (next_id: {})", next_id);

        let ann: Box<dyn AnnBackend> = Box::new(LocalAnn::new(
            Arc::clone(&env),
            vectors,
            dimensions,
            indexed,
        ));

        Ok(Self {
            env,
            vectors,
            chunks,
            id_hwm_db: Some(id_hwm_db),
            next_id,
            dimensions,
            ann,
            index_generation,
            map_size_mb,
        })
    }

    /// Open a vector store in read-only mode (for searches while another process writes)
    ///
    /// # Arguments
    /// * `db_path` - Path to the database directory (e.g., ".codesearch.db")
    /// * `dimensions` - Dimensionality of embeddings (e.g., 384, 768)
    pub fn open_readonly(db_path: &Path, dimensions: usize) -> Result<Self> {
        Self::open_readonly_with_config(db_path, dimensions, active_vector_config())
    }

    /// Read-only open with an explicit backend configuration. See
    /// [`Self::new_with_config`] for the non-local rejection rule.
    pub fn open_readonly_with_config(
        db_path: &Path,
        dimensions: usize,
        config: &VectorBackendConfig,
    ) -> Result<Self> {
        let backend = prepare_backend(config)?;
        tracing::debug!(
            "📦 Opening vector database (read-only) at: {}",
            db_path.display()
        );

        if !db_path.exists() {
            return Err(anyhow::anyhow!(
                "Database does not exist at: {}",
                db_path.display()
            ));
        }

        // Check schema version before opening LMDB
        ensure_schema_version(db_path)?;

        // Validate identity without writing: a legacy index stays untouched on
        // a read-only open.
        let identity = BackendIdentity::new(backend, dimensions, &config.vector_namespace);
        let index_generation = identity::load_and_validate(db_path, &identity, false)?;

        // Open LMDB environment in read-only mode
        // Use same map-size resolution as new() for consistency
        let map_size_mb = resolve_map_size(db_path);
        // SAFETY: heed's `EnvOpenOptions::open` is unsafe because of LMDB's mmap
        // contract; see the SAFETY comment on the read-write `new()` above. This
        // open is read-only (`EnvFlags::READ_ONLY`), so it cannot conflict with a
        // concurrent writer's map_size, only with stale handles after a resize —
        // which is acceptable because the writer's resize logic explicitly
        // rebuilds the env (see `resize_map` below) before any reader is invited
        // to reopen.
        // TrackedEnv additionally prevents double-open within the same process.
        let mut opts = EnvOpenOptions::new();
        opts.map_size(map_size_mb * 1024 * 1024).max_dbs(10);
        // SAFETY: READ_ONLY is safe for concurrent read access; `NO_TLS` is
        // required for it to be *usable* — without it a second live read txn on
        // the same thread fails with MDB_BAD_RSLOT. See `BASE_ENV_FLAGS`.
        unsafe { opts.flags(crate::lmdb_registry::BASE_ENV_FLAGS | EnvFlags::READ_ONLY) };
        let env = Arc::new(unsafe {
            TrackedEnv::open(
                &opts,
                db_path,
                &format!("VectorStore(readonly, {})", db_path.display()),
            )?
        });

        // Open databases (read-only, no create). Each `open_named_db` runs and
        // commits its OWN read transaction — heed 0.23 requires that commit to
        // persist the dbi handles env-globally — so the transaction used for
        // the data reads below must start only AFTER all of them: one started
        // earlier does not know the handles and every use fails with EINVAL
        // (os error 22).
        let vectors: ArroyDatabase<'static, Cosine> =
            open_named_db::<KeyCodec, NodeCodec<Cosine>>(&env, "vectors")?
                .ok_or_else(|| anyhow::anyhow!("vectors database not found"))?;
        let chunks: Database<'static, U32<BigEndian>, SerdeBincode<ChunkMetadata>> =
            open_named_db(&env, "chunks")?
                .ok_or_else(|| anyhow::anyhow!("chunks database not found"))?;
        // The mark DB may be absent on legacy stores (created before ids were
        // made monotonic) — `None` then, and `next_id_from` falls back to the
        // live-keys derivation. Read-only never inserts, so the mark is only
        // informational here anyway.
        let id_hwm_db: Option<Database<'static, Str, SerdeBincode<u32>>> =
            open_named_db(&env, "meta")?;

        let rtxn = env.read_txn()?;

        // Get the next ID from the maximum existing key + 1 and the persisted
        // high-water mark, whichever is higher — see `next_id_from`.
        let hwm: Option<u32> = match &id_hwm_db {
            Some(db) => db.get(&rtxn, META_KEY_ID_HWM)?,
            None => None,
        };
        let next_id = next_id_from(&chunks, hwm, &rtxn)?;

        // Check if database is already indexed
        let indexed = if next_id > 0 {
            Reader::open(&rtxn, 0, vectors).is_ok()
        } else {
            false
        };

        // MUST commit, not drop. LMDB keeps a database handle opened inside a
        // transaction private to that transaction "until the transaction is
        // successfully committed"; if the transaction is *aborted* instead, the
        // handle is closed automatically. Dropping an `RoTxn` aborts it, which
        // silently invalidated `vectors` / `chunks` above — every later use then
        // failed with a bare EINVAL (os error 22).
        //
        // That is why this only ever broke in read-only mode: `new()` opens its
        // databases in a WRITE txn that is committed, so its handles stay valid.
        // In production it surfaced as read-only vendors reporting
        // `indexed: null` / `max_chunk_id: 0` while every search against them
        // failed, even though the HNSW graph was present (`indexed` is cached
        // here, before the invalidation, so it still read `true`).
        // heed 0.23: `RoTxn::commit` is private — dropping aborts, which
        // releases the reader slot the same way. The 'static handles survive:
        // their open transaction was already committed.
        drop(rtxn);

        tracing::debug!(
            "✅ Database opened read-only (next_id: {}, indexed: {})",
            next_id,
            indexed
        );

        let ann: Box<dyn AnnBackend> = Box::new(LocalAnn::new(
            Arc::clone(&env),
            vectors,
            dimensions,
            indexed,
        ));

        Ok(Self {
            env,
            vectors,
            chunks,
            id_hwm_db,
            next_id,
            dimensions,
            ann,
            index_generation,
            map_size_mb,
        })
    }

    /// Check if an error is an MDB_MAP_FULL error
    /// MDB_MAP_FULL error code is -28
    fn is_map_full_error(&self, error: &dyn std::error::Error) -> bool {
        // MDB_MAP_FULL error code is -28 (0xFFFFFFE4)
        error.to_string().contains("MDB_MAP_FULL") || error.to_string().contains("map full")
    }

    /// Resize the LMDB environment to a new map size.
    ///
    /// Uses `heed::Env::resize()` which calls `mdb_env_set_mapsize()` under the
    /// hood.  This resizes in-place without closing and reopening the
    /// environment, which avoids the "an environment is already opened with
    /// different options" error when a live serve process needs to grow the map.
    fn resize_environment(&mut self, new_size_mb: usize) -> Result<()> {
        if new_size_mb > max_lmdb_map_size_mb() {
            return Err(anyhow::anyhow!(
                "Requested map size {}MB exceeds MAX_LMDB_MAP_SIZE_MB {}MB \
                 (set CODESEARCH_MAX_LMDB_MAP_SIZE_MB to raise this cap)",
                new_size_mb,
                max_lmdb_map_size_mb()
            ));
        }

        let new_size_bytes = new_size_mb * 1024 * 1024;

        tracing::warn!("🔧 Resizing LMDB environment to {}MB", new_size_mb);

        // SAFETY: mdb_env_set_mapsize() is safe to call when no transaction is
        // active.  Our caller holds &mut self and just got MDB_MAP_FULL on an
        // insert — any write transaction that triggered the error has already
        // been dropped by the caller before invoking the retry logic.
        // The `&mut self` covers this store only: LMDB requires no *process*
        // transaction to be live, which holds because every reader of this
        // path goes through the same `RwLock<VectorStore>` (shared env via
        // `lmdb_registry`) and is therefore excluded by our write lock.
        unsafe {
            self.env.resize(new_size_bytes)?;
        }

        self.map_size_mb = new_size_mb;

        // Raise the process-global per-path pin so any later reopen of this path
        // (e.g. after idle eviction) resolves to the grown size and matches the
        // still-live heed env, instead of racing into "an environment is already
        // opened with different options".
        pin_map_size(self.env.path(), new_size_mb);

        // Persist the new map size so subsequent opens in the same process
        // use the same value (avoids "already opened with different options").
        if let Err(e) = persist_map_size(self.env.path(), new_size_mb) {
            tracing::warn!("Failed to persist LMDB map size: {}", e);
        }

        tracing::info!(
            "✅ LMDB environment resized to {}MB (in-place, no reopen)",
            new_size_mb
        );

        Ok(())
    }

    /// Insert embedded chunks into the database
    ///
    /// Returns the number of chunks inserted
    #[allow(dead_code)] // Reserved for batch insert operations
    pub fn insert_chunks(&mut self, chunks: Vec<EmbeddedChunk>) -> Result<usize> {
        let count = chunks.len();
        if count == 0 {
            return Ok(0);
        }
        info_print!("📊 Inserting {} chunks...", count);
        let ids = self.insert_chunks_with_ids(chunks)?;
        Ok(ids.len())
    }

    /// Build the vector index with auto-resize on MDB_MAP_FULL
    ///
    /// Must be called after inserting chunks and before searching.
    /// This is the heaviest LMDB write operation (arroy tree build),
    /// so it includes retry logic for MDB_MAP_FULL errors.
    pub fn build_index(&mut self) -> Result<()> {
        let mut attempts = 0;
        let max_attempts = 3;

        loop {
            attempts += 1;

            let result = self.build_index_impl();

            match &result {
                Ok(_) => return result,
                Err(e) => {
                    if !self.is_map_full_error(e.as_ref()) {
                        return result;
                    }
                    if attempts >= max_attempts {
                        error!(
                            "❌ MDB_MAP_FULL persists in build_index() after {} attempt(s) at \
                             {}MB — giving up: {}",
                            attempts, self.map_size_mb, e
                        );
                        return result;
                    }

                    let new_size = self.map_size_mb * 2;
                    if new_size <= max_lmdb_map_size_mb() {
                        warn!(
                            "MDB_MAP_FULL error in build_index(), resizing to {}MB (attempt {}/{})",
                            new_size, attempts, max_attempts
                        );
                        self.resize_environment(new_size)?;
                        warn!(
                            "↻ Retrying build_index() at {}MB (attempt {}/{})",
                            self.map_size_mb,
                            attempts + 1,
                            max_attempts
                        );
                    } else {
                        warn!(
                            "MDB_MAP_FULL error in build_index(), already at max size {}MB \
                             (set CODESEARCH_MAX_LMDB_MAP_SIZE_MB to raise this cap)",
                            self.map_size_mb
                        );
                        return result;
                    }
                }
            }
        }
    }

    /// Implementation of build_index without retry logic
    fn build_index_impl(&mut self) -> Result<()> {
        self.ann.build()
    }
    pub fn search(&self, query_embedding: &[f32], limit: usize) -> Result<Vec<SearchResult>> {
        if query_embedding.len() != self.dimensions {
            return Err(anyhow!(
                "Query embedding dimension mismatch: expected {}, got {}",
                self.dimensions,
                query_embedding.len()
            ));
        }

        // An unavailable backend is an outage, never "nothing indexed": it must
        // surface as its own error and can never become an empty result list.
        match self.ann.state() {
            AnnState::Unavailable => return Err(anyhow!(ANN_UNAVAILABLE_MSG)),
            AnnState::Ready => {}
            AnnState::NotBuilt | AnnState::Building => {
                let rtxn = self.env.read_txn()?;
                // An indexing run that ends with zero embeddable files never
                // builds the arroy tree; such repos are normal (packaging junk,
                // docs-only trees), so an empty store must answer "no hits", not
                // an error — otherwise every group fan-out reported each empty
                // repo as a per-repo failure on every query. Chunks present
                // without a graph stays a loud error: that is data missing its
                // index, not an empty repo.
                if self.chunks.last(&rtxn)?.is_none() {
                    return Ok(Vec::new());
                }
                return Err(anyhow!(crate::vectordb::INDEX_NOT_BUILT_MSG));
            }
        }

        let results = self.ann.search(query_embedding, limit)?;
        let rtxn = self.env.read_txn()?;

        // Fetch metadata for each result
        let mut search_results = Vec::new();

        for (id, distance) in results {
            if let Some(metadata) = self.chunks.get(&rtxn, &id)? {
                search_results.push(SearchResult {
                    id,
                    content: metadata.content,
                    path: metadata.path,
                    start_line: metadata.start_line,
                    end_line: metadata.end_line,
                    kind: metadata.kind,
                    signature: metadata.signature,
                    docstring: metadata.docstring,
                    context: metadata.context,
                    hash: metadata.hash,
                    distance,
                    score: 1.0 - distance, // Convert distance to similarity score
                    context_prev: metadata.context_prev,
                    context_next: metadata.context_next,
                    origin: None,
                    also_in: Vec::new(),
                });
            }
        }

        Ok(search_results)
    }

    /// Returns real LMDB page-level stats for accurate bloat detection.
    ///
    /// Sums the store's own databases' page stats (bytes in use) vs
    /// `env.real_disk_size()` (actual file size on disk) to compute the bloat
    /// ratio. No guessing needed. (heed 0.23 removed
    /// `Env::non_free_pages_size`; the per-database formula is unchanged.)
    pub fn lmdb_page_stats(&self) -> Result<LmdbPageStats> {
        let rtxn = self.env.read_txn()?;
        let mut used_bytes = 0u64;
        for stat in [self.vectors.stat(&rtxn)?, self.chunks.stat(&rtxn)?] {
            used_bytes += (stat.leaf_pages + stat.branch_pages + stat.overflow_pages) as u64
                * stat.page_size as u64;
        }
        if let Some(mark_db) = &self.id_hwm_db {
            let stat = mark_db.stat(&rtxn)?;
            used_bytes += (stat.leaf_pages + stat.branch_pages + stat.overflow_pages) as u64
                * stat.page_size as u64;
        }
        let disk_size = self.env.real_disk_size()?;
        Ok(LmdbPageStats {
            used_bytes,
            disk_size,
        })
    }

    /// Cheap health probe: `(total_chunks, indexed)` without the full-table scan
    /// [`Self::stats`] performs.
    ///
    /// `stats()` deserializes every `ChunkMetadata` in the store to count unique
    /// file paths — tens of thousands of records on a large corpus. Callers that
    /// only need to know "are there chunks, and is the HNSW graph present?" must
    /// use this instead: `chunks.len()` is an O(1) LMDB stat and `indexed` is a
    /// plain field. This matters on the memory/CPU-constrained serve replica,
    /// where the read-only warmup path exists precisely to do almost no work.
    pub fn index_health(&self) -> Result<(usize, bool)> {
        let rtxn = self.env.read_txn()?;
        let total_chunks = self.chunks.len(&rtxn)? as usize;
        Ok((total_chunks, self.ann.is_ready()))
    }

    pub fn stats(&self) -> Result<StoreStats> {
        let rtxn = self.env.read_txn()?;

        let total_chunks = self.chunks.len(&rtxn)?;

        // Count unique files
        let mut unique_files = std::collections::HashSet::new();
        for result in self.chunks.iter(&rtxn)? {
            let (_, metadata) = result?;
            unique_files.insert(metadata.path.clone());
        }

        // Get max chunk ID from the last key in LMDB (sorted)
        let max_chunk_id = self.chunks.last(&rtxn)?.map(|(k, _)| k).unwrap_or(0);

        Ok(StoreStats {
            total_chunks: total_chunks as usize,
            total_files: unique_files.len(),
            indexed: self.ann.is_ready(),
            dimensions: self.dimensions,
            max_chunk_id,
        })
    }

    /// Get all chunks grouped by file path
    ///
    /// Returns a map of file_path -> Vec<chunk_id> for every chunk in the store.
    /// Used by branch refresh to find orphaned chunks not tracked by FileMetaStore.
    /// Iterate all chunks in the store, returning (chunk_id, metadata) pairs.
    /// Used by the scan-path fallback for tokenless regex queries where BM25
    /// cannot produce useful candidates.
    pub fn iter_all_chunks(&self) -> Result<Vec<(u32, ChunkMetadata)>> {
        let rtxn = self.env.read_txn()?;
        let mut all = Vec::new();
        for result in self.chunks.iter(&rtxn)? {
            all.push(result?);
        }
        Ok(all)
    }

    pub fn get_chunks_by_file(&self) -> Result<std::collections::HashMap<String, Vec<u32>>> {
        let rtxn = self.env.read_txn()?;
        let mut file_chunks: std::collections::HashMap<String, Vec<u32>> =
            std::collections::HashMap::new();

        for result in self.chunks.iter(&rtxn)? {
            let (chunk_id, metadata) = result?;
            file_chunks
                .entry(metadata.path.clone())
                .or_default()
                .push(chunk_id);
        }

        Ok(file_chunks)
    }

    /// Rewrite the stored `path` of chunks in place — metadata only, vectors
    /// untouched. Returns every found record, already-rewritten ones included,
    /// so a caller retrying after a failed FTS mirror still mirrors them all.
    /// Missing ids are skipped.
    ///
    /// Batched: one transaction over every chunk of a large index would need
    /// copy-on-write space for the whole chunks table at once.
    pub fn rewrite_chunk_paths(
        &mut self,
        updates: &[(u32, String)],
    ) -> Result<Vec<(u32, ChunkMetadata)>> {
        let mut rewritten = Vec::with_capacity(updates.len());
        for batch in updates.chunks(PATH_REWRITE_BATCH) {
            let done = match self.rewrite_chunk_paths_batch(batch) {
                Err(e) if self.is_map_full_error(e.as_ref()) => {
                    let new_size = self.map_size_mb * 2;
                    warn!(
                        "MDB_MAP_FULL rewriting {} chunk path(s), resizing to {}MB",
                        batch.len(),
                        new_size
                    );
                    self.resize_environment(new_size)?;
                    self.rewrite_chunk_paths_batch(batch)?
                }
                other => other?,
            };
            rewritten.extend(done);
        }
        Ok(rewritten)
    }

    fn rewrite_chunk_paths_batch(
        &mut self,
        batch: &[(u32, String)],
    ) -> Result<Vec<(u32, ChunkMetadata)>> {
        let mut wtxn = self.env.write_txn()?;
        let mut rewritten = Vec::with_capacity(batch.len());
        for (id, path) in batch {
            let Some(mut meta) = self.chunks.get(&wtxn, id)? else {
                continue;
            };
            if meta.path != *path {
                meta.path = path.clone();
                self.chunks.put(&mut wtxn, id, &meta)?;
            }
            rewritten.push((*id, meta));
        }
        wtxn.commit()?;
        Ok(rewritten)
    }

    /// Delete chunks by their IDs
    ///
    /// Returns the number of chunks deleted
    pub fn delete_chunks(&mut self, chunk_ids: &[u32]) -> Result<usize> {
        // Auto-resize retry logic for MDB_MAP_FULL errors
        let mut attempts = 0;
        let max_attempts = 3;

        loop {
            attempts += 1;

            let result = self.delete_chunks_impl(chunk_ids);

            match &result {
                Ok(_) => return result,
                Err(e) => {
                    if !self.is_map_full_error(e.as_ref()) {
                        return result;
                    }
                    if attempts >= max_attempts {
                        error!(
                            "❌ MDB_MAP_FULL persists in delete_chunks() after {} attempt(s) at \
                             {}MB while deleting {} chunk(s) — giving up: {}",
                            attempts,
                            self.map_size_mb,
                            chunk_ids.len(),
                            e
                        );
                        return result;
                    }

                    // Double map size and retry
                    let new_size = self.map_size_mb * 2;
                    if new_size <= max_lmdb_map_size_mb() {
                        warn!("MDB_MAP_FULL error in delete_chunks() deleting {} chunk(s), resizing to {}MB (attempt {}/{})",
                              chunk_ids.len(), new_size, attempts, max_attempts);
                        self.resize_environment(new_size)?;
                        warn!(
                            "↻ Retrying delete of {} chunk(s) at {}MB (attempt {}/{})",
                            chunk_ids.len(),
                            self.map_size_mb,
                            attempts + 1,
                            max_attempts
                        );
                    } else {
                        error!(
                            "❌ MDB_MAP_FULL deleting {} chunk(s), already at the max map size \
                             {}MB (set CODESEARCH_MAX_LMDB_MAP_SIZE_MB to raise this cap)",
                            chunk_ids.len(),
                            self.map_size_mb
                        );
                        return result;
                    }
                }
            }
        }
    }

    /// Implementation of delete_chunks without retry logic
    ///
    /// The local catalogue is deleted first (ids stop resolving immediately),
    /// then the derived vectors. A backend failure restores the metadata so the
    /// catalogue never claims fewer chunks than the backend still holds; the
    /// outer retry loop then re-runs the same operation.
    fn delete_chunks_impl(&mut self, chunk_ids: &[u32]) -> Result<usize> {
        if chunk_ids.is_empty() {
            return Ok(0);
        }

        let rtxn = self.env.read_txn()?;
        let mut saved: Vec<(u32, ChunkMetadata)> = Vec::with_capacity(chunk_ids.len());
        for &id in chunk_ids {
            if let Some(meta) = self.chunks.get(&rtxn, &id)? {
                saved.push((id, meta));
            }
        }
        drop(rtxn);

        let mut wtxn = self.env.write_txn()?;
        for &id in chunk_ids {
            self.chunks.delete(&mut wtxn, &id)?;
        }
        wtxn.commit()?;

        match self.delete_vectors_resizing(chunk_ids) {
            Ok(deleted) => Ok(deleted),
            Err(e) => {
                let mut wtxn = self.env.write_txn()?;
                for (id, meta) in &saved {
                    self.chunks.put(&mut wtxn, id, meta)?;
                }
                wtxn.commit()?;
                Err(e)
            }
        }
    }

    /// Delete all chunks from a specific file
    ///
    /// Returns the IDs of deleted chunks
    /// Insert chunks and return their assigned IDs
    ///
    /// Useful for tracking which chunks belong to which file
    pub fn insert_chunks_with_ids(&mut self, chunks: Vec<EmbeddedChunk>) -> Result<Vec<u32>> {
        // Auto-resize retry logic for MDB_MAP_FULL errors
        let mut attempts = 0;
        let max_attempts = 3;

        loop {
            attempts += 1;

            // The aborted attempt committed nothing, so the ids it consumed
            // were never assigned: hand them back instead of letting every
            // retry push the id space (and arroy's item range) further out.
            let id_before = self.next_id;
            let result = self.insert_chunks_with_ids_impl(&chunks);

            match &result {
                Ok(_) => {
                    if attempts > 1 {
                        tracing::info!(
                            "✅ Insert of {} chunk(s) succeeded on attempt {}/{} at {}MB",
                            chunks.len(),
                            attempts,
                            max_attempts,
                            self.map_size_mb
                        );
                    }
                    return result;
                }
                Err(e) => {
                    self.next_id = id_before;
                    if !self.is_map_full_error(e.as_ref()) {
                        return result;
                    }
                    if attempts >= max_attempts {
                        // Previously this returned in silence, which is how a
                        // wedged final attempt looked identical to a crash.
                        tracing::error!(
                            "❌ MDB_MAP_FULL persists after {} attempt(s) at {}MB while inserting \
                             {} chunk(s) — giving up: {}",
                            attempts,
                            self.map_size_mb,
                            chunks.len(),
                            e
                        );
                        return result;
                    }

                    // Double map size and retry
                    let new_size = self.map_size_mb * 2;
                    if new_size <= max_lmdb_map_size_mb() {
                        warn!("MDB_MAP_FULL error in insert_chunks_with_ids() inserting {} chunk(s), resizing to {}MB (attempt {}/{})",
                              chunks.len(), new_size, attempts, max_attempts);
                        self.resize_environment(new_size)?;
                        warn!(
                            "↻ Retrying insert of {} chunk(s) at {}MB (attempt {}/{})",
                            chunks.len(),
                            self.map_size_mb,
                            attempts + 1,
                            max_attempts
                        );
                    } else {
                        error!(
                            "❌ MDB_MAP_FULL inserting {} chunk(s), already at the max map size \
                             {}MB (set CODESEARCH_MAX_LMDB_MAP_SIZE_MB to raise this cap)",
                            chunks.len(),
                            self.map_size_mb
                        );
                        return result;
                    }
                }
            }
        }
    }

    /// Implementation of insert_chunks_with_ids without retry logic
    ///
    /// Ordering: ids, chunk metadata and the id high-water mark land in one
    /// local transaction first (so ids are never handed out twice), then the
    /// derived vectors are written through the backend. If the backend fails,
    /// the catalogue insert is rolled back and the caller's retry loop restores
    /// `next_id` — no chunk may claim an embedding that was never stored.
    ///
    /// The backend call happens outside that transaction. For the local
    /// backend this is a second LMDB write; for a remote backend it is the seam
    /// where staged I/O must happen only after the store write guard is dropped.
    fn insert_chunks_with_ids_impl(&mut self, chunks: &[EmbeddedChunk]) -> Result<Vec<u32>> {
        if chunks.is_empty() {
            return Ok(vec![]);
        }

        // Validate every embedding before touching any state.
        for chunk in chunks {
            if chunk.embedding.len() != self.dimensions {
                return Err(anyhow!(
                    "Embedding dimension mismatch: expected {}, got {}",
                    self.dimensions,
                    chunk.embedding.len()
                ));
            }
        }

        let start_id = self.next_id;
        let ids: Vec<u32> = (start_id..start_id + chunks.len() as u32).collect();

        let mut wtxn = self.env.write_txn()?;
        let previous_hwm = match &self.id_hwm_db {
            Some(db) => db.get(&wtxn, META_KEY_ID_HWM)?,
            None => None,
        };
        for (id, chunk) in ids.iter().zip(chunks) {
            let metadata = ChunkMetadata::from_embedded_chunk(chunk);
            self.chunks.put(&mut wtxn, id, &metadata)?;
        }
        // Persist the high-water mark in the SAME transaction as the data:
        // if this txn aborts, neither the chunks nor the mark land, so the
        // mark can never claim ids that were not actually assigned.
        if let Some(db) = &self.id_hwm_db {
            let last = *ids.last().expect("non-empty insert");
            db.put(&mut wtxn, META_KEY_ID_HWM, &last)?;
        }
        wtxn.commit()?;
        self.next_id = start_id + chunks.len() as u32;

        let items: Vec<(u32, Vec<f32>)> = ids
            .iter()
            .copied()
            .zip(chunks.iter().map(|chunk| chunk.embedding.clone()))
            .collect();
        if let Err(e) = self.add_vectors_resizing(&items) {
            if let Err(rollback) = self.rollback_chunk_insert(&ids, previous_hwm) {
                return Err(anyhow!(
                    "Vector backend insert failed ({e:#}); rolling back the local chunk \
                     metadata also failed ({rollback:#})"
                ));
            }
            return Err(e);
        }

        Ok(ids)
    }

    /// Undo a catalogue insert whose embeddings were never stored.
    fn rollback_chunk_insert(&mut self, ids: &[u32], previous_hwm: Option<u32>) -> Result<()> {
        let mut wtxn = self.env.write_txn()?;
        for id in ids {
            self.chunks.delete(&mut wtxn, id)?;
        }
        if let Some(db) = &self.id_hwm_db {
            match previous_hwm {
                Some(hwm) => db.put(&mut wtxn, META_KEY_ID_HWM, &hwm)?,
                None => {
                    db.delete(&mut wtxn, META_KEY_ID_HWM)?;
                }
            }
        }
        wtxn.commit()?;
        Ok(())
    }

    /// Write vectors through the backend, growing the LMDB map when needed.
    fn add_vectors_resizing(&mut self, items: &[(u32, Vec<f32>)]) -> Result<()> {
        let mut attempts = 0;
        let max_attempts = 3;
        loop {
            attempts += 1;
            match self.ann.add(items) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if !self.is_map_full_error(e.as_ref()) || attempts >= max_attempts {
                        return Err(e);
                    }
                    let new_size = self.map_size_mb * 2;
                    if new_size > max_lmdb_map_size_mb() {
                        return Err(e);
                    }
                    warn!(
                        "MDB_MAP_FULL adding {} vector(s), resizing to {}MB (attempt {}/{})",
                        items.len(),
                        new_size,
                        attempts,
                        max_attempts
                    );
                    self.resize_environment(new_size)?;
                }
            }
        }
    }

    /// Delete vectors through the backend, growing the LMDB map when needed.
    fn delete_vectors_resizing(&mut self, ids: &[u32]) -> Result<usize> {
        let mut attempts = 0;
        let max_attempts = 3;
        loop {
            attempts += 1;
            match self.ann.delete(ids) {
                Ok(deleted) => return Ok(deleted),
                Err(e) => {
                    if !self.is_map_full_error(e.as_ref()) || attempts >= max_attempts {
                        return Err(e);
                    }
                    let new_size = self.map_size_mb * 2;
                    if new_size > max_lmdb_map_size_mb() {
                        return Err(e);
                    }
                    warn!(
                        "MDB_MAP_FULL deleting {} vector(s), resizing to {}MB (attempt {}/{})",
                        ids.len(),
                        new_size,
                        attempts,
                        max_attempts
                    );
                    self.resize_environment(new_size)?;
                }
            }
        }
    }

    /// Clear all data from the database
    #[allow(dead_code)] // Reserved for database reset operations
    pub fn clear(&mut self) -> Result<()> {
        info_print!("🗑️  Clearing database...");

        let mut wtxn = self.env.write_txn()?;

        // Clear the chunk catalogue and its id high-water mark; the derived
        // vectors are cleared through the backend below.
        self.chunks.clear(&mut wtxn)?;

        // A deliberate wipe starts a new id generation: drop the high-water
        // mark with the data so the counter may restart at 0. Stale references
        // into the wiped generation then fail as `Ok(None)` (safe miss) —
        // they can never resolve to the new generation's unrelated content.
        if let Some(db) = &self.id_hwm_db {
            db.delete(&mut wtxn, META_KEY_ID_HWM)?;
        }

        wtxn.commit()?;
        self.ann.clear()?;

        self.next_id = 0;
        // Remote object ids are derived from the generation, so it must never
        // be reused across a wipe. Persist the bump only after both stores
        // succeeded, and keep it monotonic even on legacy indexes (missing = 0).
        self.index_generation = identity::bump_generation(self.env.path())?;

        info_print!("✅ Database cleared");
        Ok(())
    }

    /// Get a chunk by ID
    pub fn get_chunk(&self, id: u32) -> Result<Option<ChunkMetadata>> {
        let rtxn = self.env.read_txn()?;
        Ok(self.chunks.get(&rtxn, &id)?)
    }

    /// Get lightweight metadata for all chunks in a file.
    ///
    /// Path matching uses normalized path strings to avoid Windows path-format
    /// mismatches (`\\?\` prefix, slash direction differences).
    ///
    /// Deduplicates historical snapshot duplicates, keeping the highest
    /// chunk_id (most recent) per unique logical chunk:
    /// - When `signature` is present: dedup by `(kind, signature)` — the
    ///   signature identifies the logical entity regardless of line drift.
    /// - When `signature` is `None`: dedup by `(kind, start_line, end_line)`
    ///   — positional identity is the best we have for unnamed blocks.
    ///
    /// This is a defensive measure — the indexer should delete stale chunks
    /// before re-inserting, but incremental indexing bugs can leave orphans.
    ///
    /// TODO: For large indexes (100k+ chunks), the linear scan is O(n).
    /// Consider adding a path-based secondary index for production use at scale.
    pub fn chunks_for_file(&self, path: &str) -> Result<Vec<ChunkMeta>> {
        use std::collections::HashMap;

        let rtxn = self.env.read_txn()?;
        let needle = crate::cache::normalize_path_str(path);
        // Two maps: one keyed by signature (for named chunks), one by line
        // range (for unnamed blocks).  This avoids cross-contamination where
        // a null-sig entry could collide with a named entry.
        let mut by_sig: HashMap<(String, String), ChunkMeta> = HashMap::new();
        let mut by_range: HashMap<(String, usize, usize), ChunkMeta> = HashMap::new();

        for result in self.chunks.iter(&rtxn)? {
            let (id, meta) = result?;
            let chunk_path = crate::cache::normalize_path_str(&meta.path);
            if chunk_path == needle {
                let meta = ChunkMeta {
                    id,
                    kind: meta.kind,
                    signature: meta.signature,
                    start_line: meta.start_line,
                    end_line: meta.end_line,
                };
                if let Some(ref sig) = meta.signature {
                    let key = (meta.kind.clone(), sig.clone());
                    by_sig
                        .entry(key)
                        .and_modify(|existing| {
                            if meta.id > existing.id {
                                existing.id = meta.id;
                            }
                        })
                        .or_insert(meta);
                } else {
                    let key = (meta.kind.clone(), meta.start_line, meta.end_line);
                    by_range
                        .entry(key)
                        .and_modify(|existing| {
                            if meta.id > existing.id {
                                existing.id = meta.id;
                            }
                        })
                        .or_insert(meta);
                }
            }
        }

        let mut out: Vec<ChunkMeta> = by_sig.into_values().chain(by_range.into_values()).collect();
        out.sort_by_key(|c| c.start_line);
        Ok(out)
    }

    /// Get the stored embedding vector for a chunk id.
    pub fn get_embedding(&self, id: u32) -> Result<Option<Vec<f32>>> {
        self.ann.get_embedding(id)
    }

    /// Get a chunk as SearchResult (for hybrid search)
    pub fn get_chunk_as_result(&self, id: u32) -> Result<Option<SearchResult>> {
        let rtxn = self.env.read_txn()?;
        if let Some(meta) = self.chunks.get(&rtxn, &id)? {
            Ok(Some(SearchResult {
                id,
                content: meta.content,
                path: meta.path,
                start_line: meta.start_line,
                end_line: meta.end_line,
                kind: meta.kind,
                signature: meta.signature,
                docstring: meta.docstring,
                context: meta.context,
                hash: meta.hash,
                distance: 0.0,
                score: 0.0, // Will be set by caller
                context_prev: meta.context_prev,
                context_next: meta.context_next,
                origin: None,
                also_in: Vec::new(),
            }))
        } else {
            Ok(None)
        }
    }

    /// Get the database file size in bytes
    #[allow(dead_code)] // Reserved for stats display
    pub fn db_size(&self) -> Result<u64> {
        let info = self.env.info();
        Ok(info.map_size as u64)
    }

    /// Check if the index is built
    #[allow(dead_code)]
    pub fn is_indexed(&self) -> bool {
        self.ann.is_ready()
    }

    /// Lifecycle state of the derived vector index.
    pub fn backend_state(&self) -> AnnState {
        self.ann.state()
    }

    /// Monotonic generation of this chunk catalogue. Bumped by [`Self::clear`]
    /// (and therefore by `--force`); a directory wipe resets it to 0 by design.
    pub fn index_generation(&self) -> u64 {
        self.index_generation
    }

    /// Mutations staged by the backend that still need a network flush.
    /// Zero for the local backend.
    #[allow(dead_code)] // Used by the remote backend strand
    pub fn pending_backend_changes(&self) -> usize {
        self.ann.pending()
    }

    /// Apply staged backend mutations. Callers must hold no store write guard
    /// when calling this (remote backends perform their I/O here).
    #[allow(dead_code)] // Used by the remote backend strand
    pub fn flush_backend(&self) -> Result<()> {
        self.ann.flush()
    }

    /// Swap the ANN backend (tests only: proves the seam with an in-memory
    /// implementation without LMDB vectors or a network).
    #[cfg(test)]
    pub(crate) fn replace_backend_for_test(&mut self, backend: Box<dyn AnnBackend>) {
        self.ann = backend;
    }
}

/// Validate the backend configuration and return the backend kind.
///
/// A backend that is configured but not implemented yet fails here, before the
/// store touches the filesystem — never a silent fallback to `local`.
fn prepare_backend(config: &VectorBackendConfig) -> Result<BackendKind> {
    config.validate()?;
    let backend = config.backend();
    if backend != BackendKind::Local {
        return Err(anyhow::Error::new(VectorBackendError::NotImplemented {
            backend: backend.as_str(),
        }));
    }
    Ok(backend)
}

/// Search result with metadata
#[derive(Debug, Clone)]
#[allow(dead_code)] // Fields docstring/hash used for completeness
pub struct SearchResult {
    pub id: ItemId,
    pub content: String,
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub kind: String,
    pub signature: Option<String>,
    pub docstring: Option<String>,
    pub context: Option<String>,
    pub hash: String,
    pub distance: f32,
    pub score: f32, // 1.0 - distance (higher is better)
    /// Lines of code immediately before this chunk (for context)
    pub context_prev: Option<String>,
    /// Lines of code immediately after this chunk (for context)
    pub context_next: Option<String>,
    /// Origin alias this result came from in a multi-repo fan-out (`None`
    /// on single-store paths). Mapped to `source` on the MCP result item.
    pub origin: Option<String>,
    /// Aliases of OTHER family members (worktrees of the same clone) whose
    /// identical copy of this chunk (same relative path + content hash) was
    /// collapsed into this hit.
    pub also_in: Vec<String>,
}

/// Statistics about the vector store
#[derive(Debug, Clone)]
/// Real LMDB page-level statistics for accurate bloat detection.
pub struct LmdbPageStats {
    /// Bytes occupied by live pages — summed per-database via `stat()`
    /// (heed 0.23 removed `Env::non_free_pages_size`).
    pub used_bytes: u64,
    /// Actual file size on disk — from `env.real_disk_size()`.
    pub disk_size: u64,
}

pub struct StoreStats {
    pub total_chunks: usize,
    pub total_files: usize,
    pub indexed: bool,
    pub dimensions: usize,
    /// The highest chunk ID in the store (or 0 if empty).
    /// NOTE: This may be > total_chunks when chunks have been deleted.
    pub max_chunk_id: u32,
}

/// Clean up stale .del files from previous crashed runs
///
/// LMDB creates .del files when deleting items, but if the process crashes
/// or is interrupted, these files can be left behind and cause errors on
/// the next run. This function removes any .del files before opening the DB.
fn cleanup_stale_del_files(db_path: &Path) -> Result<()> {
    if !db_path.exists() {
        return Ok(());
    }

    let entries = fs::read_dir(db_path)?;
    let mut cleaned = 0;

    for entry in entries {
        let entry = entry?;
        let path = entry.path();

        // Check if file ends with .del
        if path.extension().and_then(|s| s.to_str()) == Some("del") {
            // Remove the .del file
            fs::remove_file(&path)?;
            cleaned += 1;
        }
    }

    if cleaned > 0 {
        tracing::debug!("Cleaned up {} stale .del files", cleaned);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunker::{Chunk, ChunkKind};
    use crate::embed::EmbeddedChunk;
    use tempfile::tempdir;

    /// A failed insert must leave the id counter where it was: the transaction
    /// aborted, so those ids were never handed out. Under the MDB_MAP_FULL
    /// retry this compounded — every attempt burned another `chunks.len()` ids
    /// and pushed arroy's item range further out on a database that already
    /// could not take the data. Provoked here with a dimension mismatch,
    /// which fails the same `_impl` mid-loop without a 512MB fixture.
    #[test]
    fn a_failed_insert_hands_back_the_ids_it_consumed() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("ids.db");
        let mut store = VectorStore::new(&db_path, 4).unwrap();

        store
            .insert_chunks_with_ids(vec![drift_chunk("src/a.rs", "fn a() {}", 0)])
            .expect("baseline insert");
        let before = store.next_id;

        let bad = vec![
            drift_chunk("src/b.rs", "fn b() {}", 1),
            EmbeddedChunk::new(
                Chunk::new(
                    "fn c() {}".to_string(),
                    2,
                    2,
                    ChunkKind::Other,
                    "src/c.rs".to_string(),
                ),
                vec![1.0, 0.0], // wrong dimension: fails after the first chunk
            ),
        ];
        store
            .insert_chunks_with_ids(bad)
            .expect_err("dimension mismatch must fail the insert");

        assert_eq!(
            store.next_id, before,
            "ids consumed by the aborted attempt must be handed back"
        );
    }

    /// `lmdb_page_stats()` feeds doctor's bloat detection; the heed 0.23
    /// migration replaced `Env::non_free_pages_size` with a per-database
    /// `stat()` sum. Pin the arithmetic: an insert must occupy pages and the
    /// live-page total must stay within the file on disk.
    #[test]
    fn page_stats_count_occupied_pages_after_insert() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("stats.db");
        let mut store = VectorStore::new(&db_path, 4).unwrap();
        let empty = store.lmdb_page_stats().expect("stats on a fresh store");

        store
            .insert_chunks_with_ids(vec![drift_chunk("src/a.rs", "fn a() {}", 0)])
            .expect("fixture insert");
        let after = store.lmdb_page_stats().expect("stats after insert");

        assert!(
            after.used_bytes > empty.used_bytes,
            "insert must occupy pages"
        );
        assert!(after.used_bytes > 0, "live pages must be counted");
        assert!(
            after.disk_size >= after.used_bytes,
            "live pages cannot exceed the file on disk"
        );
    }

    /// Empty-but-complete: a store whose indexing ended with zero chunks
    /// never built the arroy tree. Such a repo is normal (packaging junk,
    /// docs-only trees) and must answer queries with an empty vec — the old
    /// hard error made every group fan-out report each empty repo as a
    /// per-repo failure on every query.
    #[test]
    fn search_on_a_chunkless_store_returns_empty_instead_of_an_error() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("empty.db");
        let store = VectorStore::new(&db_path, 4).unwrap();
        assert!(
            !store.is_indexed(),
            "fixture: nothing was ever inserted or built"
        );

        let hits = store
            .search(&[0.1, 0.2, 0.3, 0.4], 10)
            .expect("an empty store is searchable, it just finds nothing");
        assert!(hits.is_empty());
    }

    /// Chunks without a graph is a genuinely broken state (crashed build,
    /// partial index) and must stay loud — silently empty would hide data
    /// loss behind what looks like "no match in this repo".
    #[test]
    fn search_with_chunks_but_no_graph_still_errors() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("unbuilt.db");
        let mut store = VectorStore::new(&db_path, 4).unwrap();
        store
            .insert_chunks_with_ids(vec![drift_chunk("src/a.rs", "fn a() {}", 0)])
            .expect("insert");
        assert!(!store.is_indexed());

        let err = store
            .search(&[0.1, 0.2, 0.3, 0.4], 10)
            .expect_err("chunks present without a graph must fail loudly");
        assert!(
            format!("{err:#}").contains("Index not built"),
            "got: {err:#}"
        );
    }

    #[test]
    fn test_vector_store_creation() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("test.db");

        let store = VectorStore::new(&db_path, 384);
        assert!(store.is_ok());

        let store = store.unwrap();
        assert_eq!(store.dimensions, 384);
        assert!(!store.is_indexed());
    }

    /// Once a path's map size is pinned, later resolutions for the same path
    /// return the SAME value even if metadata.json later advertises a smaller
    /// size — so reopens never request a size that mismatches a still-live heed
    /// env. This is the core invariant preventing the "already opened with
    /// different options" 500.
    #[test]
    fn pinned_map_size_is_stable_and_monotonic_per_path() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("pinned.db");
        std::fs::create_dir_all(&db_path).unwrap();

        // First resolve pins the default (no metadata yet).
        let first = resolve_map_size(&db_path);
        assert_eq!(first, crate::constants::DEFAULT_LMDB_MAP_SIZE_MB);

        // A runtime resize raises the pin; subsequent resolves must reflect it.
        let grown = crate::constants::DEFAULT_LMDB_MAP_SIZE_MB + 256;
        pin_map_size(&db_path, grown);
        assert_eq!(resolve_map_size(&db_path), grown);

        // Writing a SMALLER persisted size must NOT shrink the live pin
        // (a smaller request against a live larger env is exactly what heed
        // rejects), proving the pin is monotonic.
        persist_map_size(&db_path, crate::constants::DEFAULT_LMDB_MAP_SIZE_MB).unwrap();
        assert_eq!(resolve_map_size(&db_path), grown);
    }

    /// The pin is capped at MAX_LMDB_MAP_SIZE_MB so a hand-edited metadata.json
    /// (or env var) cannot push the map size past the supported ceiling.
    #[test]
    fn pinned_map_size_is_capped_at_max() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("capped.db");
        std::fs::create_dir_all(&db_path).unwrap();

        let cap = max_lmdb_map_size_mb();
        let pinned = pin_map_size(&db_path, cap + 4096);
        assert_eq!(pinned, cap);
    }

    #[test]
    fn test_insert_and_search() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("test.db");

        let mut store = VectorStore::new(&db_path, 4).unwrap();

        // Create test chunks with different embeddings
        let chunks = vec![
            EmbeddedChunk::new(
                Chunk::new(
                    "fn authenticate() {}".to_string(),
                    0,
                    1,
                    ChunkKind::Function,
                    "auth.rs".to_string(),
                ),
                vec![1.0, 0.0, 0.0, 0.0], // Close to query
            ),
            EmbeddedChunk::new(
                Chunk::new(
                    "fn calculate() {}".to_string(),
                    2,
                    3,
                    ChunkKind::Function,
                    "math.rs".to_string(),
                ),
                vec![0.0, 1.0, 0.0, 0.0], // Far from query
            ),
        ];

        // Insert
        let count = store.insert_chunks(chunks).unwrap();
        assert_eq!(count, 2);

        // Build index
        store.build_index().unwrap();
        assert!(store.is_indexed());

        // Search with query similar to first chunk
        let query = vec![0.9, 0.1, 0.0, 0.0];
        let results = store.search(&query, 2).unwrap();

        assert_eq!(results.len(), 2);
        // First result should be the authenticate function (closer to query)
        assert!(results[0].content.contains("authenticate"));
        assert!(results[0].score > results[1].score);
    }

    #[test]
    fn test_stats() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("test.db");

        let mut store = VectorStore::new(&db_path, 4).unwrap();

        let chunks = vec![
            EmbeddedChunk::new(
                Chunk::new(
                    "fn test1() {}".to_string(),
                    0,
                    1,
                    ChunkKind::Function,
                    "file1.rs".to_string(),
                ),
                vec![1.0, 0.0, 0.0, 0.0],
            ),
            EmbeddedChunk::new(
                Chunk::new(
                    "fn test2() {}".to_string(),
                    0,
                    1,
                    ChunkKind::Function,
                    "file2.rs".to_string(),
                ),
                vec![0.0, 1.0, 0.0, 0.0],
            ),
        ];

        store.insert_chunks(chunks).unwrap();
        store.build_index().unwrap();

        let stats = store.stats().unwrap();
        assert_eq!(stats.total_chunks, 2);
        assert_eq!(stats.total_files, 2);
        assert!(stats.indexed);
        assert_eq!(stats.dimensions, 4);
    }

    #[test]
    fn test_clear() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("test.db");

        let mut store = VectorStore::new(&db_path, 4).unwrap();

        let chunks = vec![EmbeddedChunk::new(
            Chunk::new(
                "fn test() {}".to_string(),
                0,
                1,
                ChunkKind::Function,
                "test.rs".to_string(),
            ),
            vec![1.0, 0.0, 0.0, 0.0],
        )];

        store.insert_chunks(chunks).unwrap();
        store.build_index().unwrap();

        let stats = store.stats().unwrap();
        assert_eq!(stats.total_chunks, 1);

        store.clear().unwrap();

        let stats = store.stats().unwrap();
        assert_eq!(stats.total_chunks, 0);
        assert!(!stats.indexed);
    }

    #[test]
    fn test_get_chunk() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("test.db");

        let mut store = VectorStore::new(&db_path, 4).unwrap();

        let chunks = vec![EmbeddedChunk::new(
            Chunk::new(
                "fn test() {}".to_string(),
                0,
                1,
                ChunkKind::Function,
                "test.rs".to_string(),
            ),
            vec![1.0, 0.0, 0.0, 0.0],
        )];

        store.insert_chunks(chunks).unwrap();

        let metadata = store.get_chunk(0).unwrap();
        assert!(metadata.is_some());

        let metadata = metadata.unwrap();
        assert_eq!(metadata.content, "fn test() {}");
        assert_eq!(metadata.path, "test.rs");
    }

    #[test]
    fn test_persistence() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("test.db");

        // First session: insert and close
        {
            let mut store = VectorStore::new(&db_path, 4).unwrap();

            let chunks = vec![EmbeddedChunk::new(
                Chunk::new(
                    "fn test() {}".to_string(),
                    0,
                    1,
                    ChunkKind::Function,
                    "test.rs".to_string(),
                ),
                vec![1.0, 0.0, 0.0, 0.0],
            )];

            store.insert_chunks(chunks).unwrap();
            store.build_index().unwrap();
        }

        // Second session: reopen and verify
        {
            let store = VectorStore::new(&db_path, 4).unwrap();

            let stats = store.stats().unwrap();
            assert_eq!(stats.total_chunks, 1);

            let metadata = store.get_chunk(0).unwrap();
            assert!(metadata.is_some());
        }
    }

    #[test]
    fn test_chunks_for_file_returns_sorted_candidates_by_filter() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("test.db");

        let mut store = VectorStore::new(&db_path, 4).unwrap();
        let chunks = vec![
            EmbeddedChunk::new(
                Chunk::new(
                    "fn a() {}".to_string(),
                    0,
                    1,
                    ChunkKind::Function,
                    "src/a.rs".to_string(),
                ),
                vec![1.0, 0.0, 0.0, 0.0],
            ),
            EmbeddedChunk::new(
                Chunk::new(
                    "fn b() {}".to_string(),
                    2,
                    3,
                    ChunkKind::Function,
                    "src/a.rs".to_string(),
                ),
                vec![0.9, 0.1, 0.0, 0.0],
            ),
            EmbeddedChunk::new(
                Chunk::new(
                    "fn c() {}".to_string(),
                    0,
                    1,
                    ChunkKind::Function,
                    "src/other.rs".to_string(),
                ),
                vec![0.0, 1.0, 0.0, 0.0],
            ),
        ];

        store.insert_chunks(chunks).unwrap();

        let metas = store.chunks_for_file("src/a.rs").unwrap();
        assert_eq!(metas.len(), 2);
        assert!(metas.iter().all(|m| m.kind == "Function"));
    }

    #[test]
    fn test_get_embedding_returns_vector_after_build() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("test.db");

        let mut store = VectorStore::new(&db_path, 4).unwrap();
        let chunks = vec![EmbeddedChunk::new(
            Chunk::new(
                "fn emb() {}".to_string(),
                0,
                1,
                ChunkKind::Function,
                "src/emb.rs".to_string(),
            ),
            vec![1.0, 0.0, 0.0, 0.0],
        )];

        store.insert_chunks(chunks).unwrap();
        store.build_index().unwrap();

        let emb = store.get_embedding(0).unwrap();
        assert!(emb.is_some());
        assert_eq!(emb.unwrap().len(), 4);
    }

    /// Helper: a 1-chunk insert carrying a distinguishing path, returning the
    /// id assigned to it.
    fn insert_one(store: &mut VectorStore, path: &str) -> u32 {
        let ids = store
            .insert_chunks_with_ids(vec![EmbeddedChunk::new(
                Chunk::new(
                    format!("fn {path}() {{}}"),
                    0,
                    1,
                    ChunkKind::Function,
                    path.to_string(),
                ),
                vec![1.0, 0.0, 0.0, 0.0],
            )])
            .unwrap();
        assert_eq!(ids.len(), 1);
        ids[0]
    }

    /// Deleting the chunks that hold the HIGHEST ids must not let a reopen
    /// hand those ids to new content. Pre-mark behaviour recomputed
    /// `next_id = max_key + 1` on every open, so the delete lowered max_key
    /// and the next insert silently reused a dead id — `get_chunk(old_id)`
    /// then returned the WRONG file with no error (the custom-kb
    /// wrong-file-resolution defect class, todo #51).
    #[test]
    fn reopen_after_top_of_range_delete_does_not_reuse_ids() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("hwm-top.db");

        let mut store = VectorStore::new(&db_path, 4).unwrap();
        assert_eq!(insert_one(&mut store, "gen1/a.rs"), 0);
        assert_eq!(insert_one(&mut store, "gen1/b.rs"), 1);

        // Delete the top-of-range chunk (id 1) — lowers max_key to 0.
        assert_eq!(store.delete_chunks(&[1]).unwrap(), 1);
        drop(store);

        // Reopen: next_id must come from the persisted high-water mark (1),
        // NOT from the lowered max_key (0). The new chunk gets id 2.
        let mut store = VectorStore::new(&db_path, 4).unwrap();
        assert_eq!(insert_one(&mut store, "gen2/c.rs"), 2);

        // The deleted id stays dead: a safe miss, never unrelated content.
        let stale = store.get_chunk(1).unwrap();
        assert!(stale.is_none(), "deleted id 1 must stay dead");
        // And it did not alias the new content either.
        assert_eq!(store.get_chunk(2).unwrap().unwrap().path, "gen2/c.rs");
    }

    /// The sharpest variant: delete EVERYTHING. Live keys are then empty, so
    /// the legacy derivation would restart at id 0 and hand it to unrelated
    /// new content. The mark must keep the counter past every dead id.
    /// (Custom-kb routinely hits delete+add via renames and repo rewrites.)
    #[test]
    fn reopen_after_full_delete_never_restarts_from_zero() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("hwm-full.db");

        let mut store = VectorStore::new(&db_path, 4).unwrap();
        assert_eq!(insert_one(&mut store, "gen1/a.rs"), 0);
        assert_eq!(insert_one(&mut store, "gen1/b.rs"), 1);
        assert_eq!(insert_one(&mut store, "gen1/c.rs"), 2);

        assert_eq!(store.delete_chunks(&[0, 1, 2]).unwrap(), 3);
        drop(store);

        let mut store = VectorStore::new(&db_path, 4).unwrap();
        assert_eq!(insert_one(&mut store, "gen2/d.rs"), 3);
        for dead in 0..3 {
            assert!(
                store.get_chunk(dead).unwrap().is_none(),
                "deleted id {dead} must stay dead"
            );
        }
    }

    /// A deliberate `clear()` wipes the mark with the data: the next
    /// generation may restart at 0, and old references miss safely.
    #[test]
    fn clear_resets_the_id_generation() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("hwm-clear.db");

        let mut store = VectorStore::new(&db_path, 4).unwrap();
        assert_eq!(insert_one(&mut store, "gen1/a.rs"), 0);
        store.clear().unwrap();
        drop(store);

        let mut store = VectorStore::new(&db_path, 4).unwrap();
        assert_eq!(insert_one(&mut store, "gen2/b.rs"), 0);
    }

    /// Legacy-store compat: a store whose "meta" DB carries no mark (written
    /// by pre-mark code) opens fine and derives next_id from live keys only —
    /// behaviour is unchanged until the first write persists the mark.
    #[test]
    fn reopen_without_mark_falls_back_to_live_keys() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("hwm-legacy.db");

        let mut store = VectorStore::new(&db_path, 4).unwrap();
        assert_eq!(insert_one(&mut store, "gen1/a.rs"), 0);
        assert_eq!(insert_one(&mut store, "gen1/b.rs"), 1);

        // Simulate a legacy store: strip the mark, keep the data.
        {
            let mut wtxn = store.env.write_txn().unwrap();
            store
                .id_hwm_db
                .as_ref()
                .unwrap()
                .delete(&mut wtxn, META_KEY_ID_HWM)
                .unwrap();
            wtxn.commit().unwrap();
        }
        drop(store);

        let mut store = VectorStore::new(&db_path, 4).unwrap();
        // No mark, max_key = 1 → legacy derivation: next id is 2. (With the
        // top chunk deleted this WOULD reuse id 1 — that is the documented,
        // unchanged legacy risk for stores written before the mark existed.)
        assert_eq!(insert_one(&mut store, "gen2/c.rs"), 2);
    }

    // === cross-generation chunk-id drift (mechanism repro → FIXED) ===
    //
    // History: ids were autoincrement (`next_id = max_key + 1` recomputed on
    // every open), so deleting the chunks holding the HIGHEST ids lowered
    // `max_key` and the next reopen handed those ids to unrelated content —
    // `get_chunk(old_id)` returned the wrong file with no error. On the cloud
    // peer every scale-to-zero wake replays custom-kb's incremental git
    // history on a restored snapshot (delete + re-insert at the top of the
    // range is routine there), which is why this mattered for chunk-id
    // stability across cold starts. See develterf_dlwr/todo#51.
    //
    // The original repro on `fix/custom-kb-chunk-id-drift`
    // (`reopen_after_top_of_range_delete_reassigns_ids_to_new_content`)
    // asserted the OLD reassignment behaviour; it is superseded by the
    // high-water-mark tests above (`reopen_after_top_of_range_delete_does_
    // not_reuse_ids`, `reopen_after_full_delete_never_restarts_from_zero`)
    // which pin the FIXED behaviour. The boundary control below is kept
    // verbatim: low-range deletes were always safe and must stay safe.

    fn drift_chunk(path: &str, content: &str, id: usize) -> EmbeddedChunk {
        EmbeddedChunk::new(
            Chunk::new(
                content.to_string(),
                id,
                id,
                ChunkKind::Other,
                path.to_string(),
            ),
            vec![1.0, 0.0, 0.0, 0.0],
        )
    }

    #[test]
    fn reopen_after_low_range_delete_keeps_remaining_ids_stable() {
        // Boundary control: deleting BELOW the top of the range leaves
        // max_key untouched, so surviving ids stay stable across reopens and
        // new inserts never collide with them. Under the high-water mark this
        // holds trivially (the mark only ever raises next_id) — the test
        // pins that the mark did not CHANGE this always-safe case.
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("drift-low.db");

        {
            let mut store = VectorStore::new(&db_path, 4).unwrap();
            store
                .insert_chunks_with_ids(vec![
                    drift_chunk("a.md", "content A0", 0),
                    drift_chunk("a.md", "content A1", 1),
                    drift_chunk("b.md", "content B0", 2),
                    drift_chunk("b.md", "content B1", 3),
                ])
                .unwrap();
            // A (ids 0,1) deleted; B keeps the top of the range.
            store.delete_chunks(&[0, 1]).unwrap();
        }

        let mut store2 = VectorStore::new(&db_path, 4).unwrap();
        assert_eq!(store2.next_id, 4, "max_key (B's id 3) keeps next_id at 4");

        // B's ids still resolve to B after the reopen.
        let chunk = store2.get_chunk(2).unwrap().expect("id 2 must resolve");
        assert_eq!(chunk.path, "b.md");

        // New inserts start above the surviving range — no reuse.
        let c_ids = store2
            .insert_chunks_with_ids(vec![drift_chunk("c.md", "content C0", 0)])
            .unwrap();
        assert_eq!(c_ids, vec![4]);
    }

    // ── Backend identity and generation ──────────────────────────────────

    fn identity_config(namespace: &str) -> VectorBackendConfig {
        VectorBackendConfig {
            vector_namespace: namespace.to_owned(),
            ..VectorBackendConfig::default()
        }
    }

    fn read_metadata(db_path: &Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(db_path.join("metadata.json")).unwrap()).unwrap()
    }

    #[test]
    fn identity_is_written_once_and_accepted_on_reopen() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("identity.db");

        {
            let store = VectorStore::new(&db_path, 4).unwrap();
            assert_eq!(store.index_generation(), 0);
        }

        let metadata = read_metadata(&db_path);
        assert_eq!(metadata["vector_backend"], "local");
        assert_eq!(metadata["vector_dimensions"], 4);
        assert_eq!(metadata["vector_namespace"], "default");
        assert_eq!(metadata["index_generation"], 0);
        assert!(
            metadata["vector_embedding_fingerprint"]
                .as_str()
                .unwrap()
                .starts_with("fastembed:"),
            "local fingerprint identifies the embedding model"
        );

        let reopened = VectorStore::new(&db_path, 4).expect("matching identity reopens");
        assert_eq!(reopened.index_generation(), 0);
    }

    #[test]
    fn namespace_mismatch_is_an_explicit_rebuild_error() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("namespace.db");

        {
            let _store = VectorStore::new_with_config(&db_path, 4, &identity_config("alpha"))
                .expect("first open records namespace alpha");
        }

        let err = match VectorStore::new_with_config(&db_path, 4, &identity_config("beta")) {
            Ok(_) => panic!("a different namespace must not reuse the index"),
            Err(e) => e,
        };
        let rendered = format!("{err:#}");
        assert!(rendered.contains("identity mismatch"), "{rendered}");
        assert!(rendered.contains("--force"), "{rendered}");
    }

    #[test]
    fn clear_bumps_the_generation_and_it_survives_reopen() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("generation.db");
        let mut store = VectorStore::new(&db_path, 4).unwrap();
        assert_eq!(store.index_generation(), 0);

        store.clear().expect("first clear");
        assert_eq!(store.index_generation(), 1);
        store.clear().expect("second clear");
        assert_eq!(store.index_generation(), 2);
        assert_eq!(read_metadata(&db_path)["index_generation"], 2);
        drop(store);

        let reopened = VectorStore::new(&db_path, 4).unwrap();
        assert_eq!(
            reopened.index_generation(),
            2,
            "the generation must not restart when the store reopens"
        );
    }

    #[test]
    fn a_legacy_index_without_a_generation_reads_zero() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("legacy-generation.db");
        let store = VectorStore::new(&db_path, 4).unwrap();
        drop(store);

        // Simulate an index written before `index_generation` existed.
        let mut metadata = read_metadata(&db_path);
        metadata.as_object_mut().unwrap().remove("index_generation");
        std::fs::write(
            db_path.join("metadata.json"),
            serde_json::to_vec(&metadata).unwrap(),
        )
        .unwrap();

        let reopened = VectorStore::new(&db_path, 4).expect("legacy index stays readable");
        assert_eq!(reopened.index_generation(), 0);
    }

    #[test]
    fn a_non_local_backend_fails_before_touching_the_filesystem() {
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("remote.db");
        let config = VectorBackendConfig {
            vector_backend: "litellm".into(),
            vector_base_url: Some("https://litellm.example.com".into()),
            vector_api_key_env: Some("LITELLM_API_KEY".into()),
            vector_store: Some("codesearch".into()),
            vector_provider: Some("milvus".into()),
            ..VectorBackendConfig::default()
        };

        let err = match VectorStore::new_with_config(&db_path, 4, &config) {
            Ok(_) => panic!("litellm must not silently fall back to local"),
            Err(e) => e,
        };
        let structured = err
            .downcast_ref::<VectorBackendError>()
            .expect("structured NotImplemented error");
        assert!(matches!(
            structured,
            VectorBackendError::NotImplemented { backend: "litellm" }
        ));
        assert!(format!("{err:#}").contains("not implemented yet"));
        assert!(
            !db_path.exists(),
            "the store must not create a local database for a remote backend"
        );
    }

    // ── Mock backend through the store seam ──────────────────────────────

    #[test]
    fn a_non_local_backend_serves_the_store_search_path() {
        use crate::vectordb::ann::mock::MockAnn;

        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("mock-search.db");
        let mut store = VectorStore::new(&db_path, 4).unwrap();
        let ids = store
            .insert_chunks_with_ids(vec![
                drift_chunk("src/a.rs", "fn a() {}", 0),
                drift_chunk("src/b.rs", "fn b() {}", 1),
                drift_chunk("src/c.rs", "fn c() {}", 2),
            ])
            .unwrap();
        assert_eq!(ids, vec![0, 1, 2]);
        store.build_index().unwrap();

        let mock = MockAnn::new(4);
        mock.insert(0, vec![1.0, 0.0, 0.0, 0.0]);
        mock.insert(1, vec![0.0, 1.0, 0.0, 0.0]);
        mock.insert(2, vec![0.9, 0.1, 0.0, 0.0]);
        store.replace_backend_for_test(Box::new(mock));

        let hits = store.search(&[1.0, 0.0, 0.0, 0.0], 2).unwrap();
        let hit_ids: Vec<u32> = hits.iter().map(|hit| hit.id).collect();
        assert_eq!(hit_ids, vec![0, 2], "nearest first");
        assert_eq!(hits[0].score, 1.0);
        assert!(hits[1].score < 1.0 && hits[1].score > 0.0);
        assert_eq!(hits[0].path, "src/a.rs");
        assert_eq!(hits[1].path, "src/c.rs");
    }

    #[test]
    fn an_unavailable_backend_is_an_error_not_an_empty_result() {
        use crate::vectordb::ann::mock::MockAnn;

        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("unavailable.db");
        let mut store = VectorStore::new(&db_path, 4).unwrap();
        store
            .insert_chunks_with_ids(vec![drift_chunk("src/a.rs", "fn a() {}", 0)])
            .unwrap();
        store.build_index().unwrap();
        store.replace_backend_for_test(Box::new(MockAnn::with_state(4, AnnState::Unavailable)));

        assert_eq!(store.backend_state(), AnnState::Unavailable);
        let err = store.search(&[1.0, 0.0, 0.0, 0.0], 5).expect_err("outage");
        let rendered = format!("{err:#}");
        assert!(rendered.contains("unavailable"), "{rendered}");
        assert!(
            !rendered.contains(crate::vectordb::INDEX_NOT_BUILT_MSG),
            "an outage must not read as an unbuilt index: {rendered}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn metadata_files_never_contain_a_secret_value() {
        const SECRET: &str = "sk-vector-secret-0987654321";
        let _guard = crate::testing::EnvRestore::set(&[("CODESEARCH_TEST_VECTOR_KEY", SECRET)]);
        let temp_dir = tempdir().unwrap();
        let db_path = temp_dir.path().join("secrets.db");
        let config = VectorBackendConfig {
            vector_api_key_env: Some("CODESEARCH_TEST_VECTOR_KEY".into()),
            ..VectorBackendConfig::default()
        };
        let mut store = VectorStore::new_with_config(&db_path, 4, &config).unwrap();
        store.clear().unwrap();

        let metadata = std::fs::read_to_string(db_path.join("metadata.json")).unwrap();
        assert!(
            !metadata.contains(SECRET),
            "metadata.json must never carry a secret value: {metadata}"
        );
        assert!(
            !metadata.contains("CODESEARCH_TEST_VECTOR_KEY"),
            "metadata.json must not carry credential references either: {metadata}"
        );
    }
}
