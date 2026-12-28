//! Process-wide limits for heavy indexing work.
//!
//! `codesearch serve` hosts many repos, and each repo's refresh/reindex pass
//! is CPU- and memory-heavy: file reads, tree-sitter chunking, ONNX
//! embedding, HNSW graph construction. Without a process-wide budget, N repos
//! with work start N concurrent passes — every core is saturated, and N
//! file/chunk windows are held in memory at once even though ONNX inference
//! itself already serialises on the per-model mutex.
//!
//! This module provides one shared budget ([`JobGate`]) plus the per-inference
//! and per-batch knobs that bound what a single job costs:
//!
//! | Variable | Default | Meaning |
//! |---|---|---|
//! | `CODESEARCH_INDEX_JOBS` | `2` | Max concurrent heavy *background* repo jobs per process (interactive jobs get one reserved extra slot) |
//! | `CODESEARCH_EMBED_THREADS` | unset (ONNX default = all cores) | ONNX intra-op threads per session |
//! | `CODESEARCH_DEVICE` | `auto` (GPU with CPU fallback) | `cpu` forces CPU-only; `gpu` warns when no GPU provider is compiled in |
//! | `CODESEARCH_BATCH_SIZE` | adaptive by model dims | Local ONNX embedding mini-batch; values < 16 fall back to the default |
//! | `CODESEARCH_EMBED_PAUSE_MS` | `0` | Pause between background embedding mini-batches |
//! | `CODESEARCH_MIN_FREE_MB` | `0` (off) | Free-memory floor before a job may start |
//! | `CODESEARCH_MAX_CHUNKS_PER_BATCH` | `0` (off) | Hard cap on chunks held per refresh batch |
//! | `CODESEARCH_ONNX_ARENA` | off | ONNX arena allocator (never returns memory to the OS) |
//! | `CODESEARCH_EMBED_UNLOAD_IDLE_SECS` | `1800` (0 = never) | Idle time before an embedding model is unloaded |
//! | `CODESEARCH_FTS_WRITER_MB` | `50` (min 15) | FTS writer heap per thread; lowering it multiplies segments |
//! | `CODESEARCH_FTS_MAX_SEGMENTS` | `8` (0 = off) | Segment count past which a commit compacts the index |
//!
//! All values are read from the environment so a systemd unit or shell can set
//! them without a config file. See the README section "Indexing limits" for
//! recommended values on shared machines.
//!
//! The gate is attached to [`crate::index::SharedStores`] at open time in
//! serve mode; standalone processes (CLI index, `codesearch mcp`) leave it
//! `None` and behave exactly as before.

use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

/// Max concurrent heavy repo jobs in this process (>= 1).
pub const INDEX_JOBS_ENV: &str = "CODESEARCH_INDEX_JOBS";
/// ONNX intra-op thread count per embedding session (>= 1; unset = all cores).
pub const EMBED_THREADS_ENV: &str = "CODESEARCH_EMBED_THREADS";
/// Embedding device selection: `auto` (default: GPU with CPU fallback), `cpu` or `gpu`.
pub const EMBED_DEVICE_ENV: &str = "CODESEARCH_DEVICE";
/// Default core budget for full-index passes (force / new-repo / branch
/// builds): `1` = the CPU twin claims ALL cores, `0` (the default) = keep
/// the two-core desktop reserve. The branch-switch pass and the explicit
/// `b` boost always claim all cores and bypass this default.
pub const FULL_INDEX_BOOST_ENV: &str = "CODESEARCH_FULL_INDEX_BOOST";
/// Local ONNX embedding mini-batch size override (>= 16; smaller or invalid
/// values fall back to the adaptive default — a batch below the floor defeats
/// batching, and 0 would panic the chunker).
pub const EMBED_BATCH_SIZE_ENV: &str = "CODESEARCH_BATCH_SIZE";
/// Milliseconds to pause between background embedding mini-batches.
pub const EMBED_PAUSE_MS_ENV: &str = "CODESEARCH_EMBED_PAUSE_MS";
/// Free-memory floor (MB) before a heavy job may start (0 = disabled).
pub const MIN_FREE_MB_ENV: &str = "CODESEARCH_MIN_FREE_MB";
/// Hard cap on chunks held in memory per refresh batch (0 = disabled).
pub const MAX_CHUNKS_PER_BATCH_ENV: &str = "CODESEARCH_MAX_CHUNKS_PER_BATCH";
/// ONNX arena allocator for inference (1/true/on = on, 0/false/off = off).
pub const ONNX_ARENA_ENV: &str = "CODESEARCH_ONNX_ARENA";
/// Seconds an embedding model may sit unused before the reaper unloads it
/// (0 = never unload).
pub const EMBED_UNLOAD_IDLE_SECS_ENV: &str = "CODESEARCH_EMBED_UNLOAD_IDLE_SECS";
/// FTS writer heap per thread, in MB (values below tantivy's 15 MB floor
/// clamp up to the floor).
pub const FTS_WRITER_MB_ENV: &str = "CODESEARCH_FTS_WRITER_MB";
/// Max FTS segments after which a commit compacts the index (0 = off).
pub const FTS_MAX_SEGMENTS_ENV: &str = "CODESEARCH_FTS_MAX_SEGMENTS";

/// Default for [`index_jobs`]: two heavy background repo jobs at a time.
///
/// Embedding already serialises on the per-model mutex, so a second job
/// mostly overlaps its CPU-bound phases (chunking, SCIP, HNSW build) with
/// the other's embedding waits. The interactive reserve slot (todo #317)
/// keeps the actively-queried repo out of the queue entirely, and the
/// post-#317 memory work (batch caps, no arena, model reaping) lowered the
/// per-job footprint enough that one extra concurrent job no longer
/// multiplies peak memory dangerously. Lower it back to 1 with
/// `CODESEARCH_INDEX_JOBS=1` on constrained machines.
pub const DEFAULT_INDEX_JOBS: usize = 2;

const DEFAULT_EMBED_PAUSE_MS: u64 = 0;
const DEFAULT_MIN_FREE_MB: u64 = 0;
/// Default for [`onnx_arena`]: the arena OFF. ONNX Runtime's arena grows via
/// `kNextPowerOfTwo` and never returns memory to the OS, so one indexing pass
/// pins ~2 GB for the process lifetime — a permanent cost on an idle serve
/// that outweighs the inference speed win.
pub const DEFAULT_ONNX_ARENA: bool = false;
/// Default for [`embed_unload_idle`]: unload a model after 30 idle minutes.
/// An ONNX session holds hundreds of MB; without this a serve that touched
/// several models keeps them all resident forever.
pub const DEFAULT_EMBED_UNLOAD_IDLE_SECS: u64 = 1800;
/// Default FTS writer heap per thread: tantivy's 50 MB. Commit 6988f99
/// reverted a 15 MB heap because smaller heaps mean more segments and more
/// merges, which killed writers on Windows — lower the env var deliberately.
pub const DEFAULT_FTS_WRITER_HEAP_BYTES: usize = 50_000_000;
/// Tantivy refuses writer heaps below this.
pub const MIN_FTS_WRITER_HEAP_BYTES: usize = 15_000_000;
/// Default segment threshold for the explicit post-commit compaction: with
/// `NoMergePolicy` every commit otherwise adds a segment forever, and search
/// cost grows with the segment count.
pub const DEFAULT_FTS_MAX_SEGMENTS: usize = 8;
/// Reader doc-store cache blocks (tantivy default 100). 10 bounds per-reader
/// memory on a serve holding many repos' readers.
pub const DEFAULT_FTS_DOC_STORE_CACHE_BLOCKS: usize = 10;
/// Default bound on chunks held in memory per refresh batch. 0 would disable
/// the cap, but that is how one 13k-chunk ImportData file pushed a whole
/// build against MDB_MAP_FULL twice (serve log 10/11, survived on the final
/// insert retry). 4096 chunks is a few MB of text plus vectors — large
/// enough that ordinary waves are a single batch, small enough that peak
/// memory stays bounded; a single file larger than the cap still makes
/// progress (it is inserted whole, relying on the insert's resize retry).
const DEFAULT_MAX_CHUNKS_PER_BATCH: usize = 4096;

/// How often the memory admission check re-reads available memory.
const MEMORY_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// How long a job waits for memory before proceeding with a warning. A
/// permanent wait would be a deadlock (the running job's ONNX arena does not
/// return memory to the OS), so this is deliberately bounded.
const MEMORY_WAIT_MAX: Duration = Duration::from_secs(30);
/// Log when a job waited at least this long for a free slot.
const SLOW_ACQUIRE_LOG_AFTER: Duration = Duration::from_secs(2);

/// How recently a repo must have served a real tool call for its heavy jobs
/// to classify as interactive (todo #317, defect E): warmup/reaper opens never
/// stamp `last_tool_call`, so a serve-start warmup storm stays background
/// class while the repo an audit is actively querying jumps its queue.
pub const INTERACTIVE_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Decides whether a repo's heavy jobs count as interactive. Attached by the
/// serve at startup; `None` (standalone, tests) means every job is background
/// class — exactly the previous single-queue behaviour.
pub type InteractiveOracle = Arc<dyn Fn(&str) -> bool + Send + Sync>;

fn env_parsed<T: std::str::FromStr>(name: &str) -> Option<T> {
    std::env::var(name)
        .ok()
        .and_then(|s| s.trim().parse::<T>().ok())
}

/// Max concurrent heavy repo jobs. Values below 1 fall back to the default.
pub fn index_jobs() -> usize {
    env_parsed::<usize>(INDEX_JOBS_ENV)
        .filter(|&n| n >= 1)
        .unwrap_or(DEFAULT_INDEX_JOBS)
}

/// ONNX intra-op threads per embedding session.
///
/// `None` (unset, or a value below 1) leaves fastembed/ONNX Runtime at its
/// default, which uses every available core. Set a value to cap one inference
/// on a shared machine.
pub fn embed_threads() -> Option<usize> {
    env_parsed::<usize>(EMBED_THREADS_ENV).filter(|&n| n >= 1)
}

/// Explicit local ONNX embedding mini-batch size, or `None` for the adaptive
/// default. Values below the 16-text batching floor (and unparseable values)
/// fall back to the default: tiny batches defeat the purpose of batching, and
/// 0 would panic the chunker.
pub fn embed_batch_size() -> Option<usize> {
    env_parsed::<usize>(EMBED_BATCH_SIZE_ENV).filter(|&n| n >= 16)
}

/// Where local ONNX embedding inference runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedDevice {
    /// CPU execution provider only.
    Cpu,
    /// GPU execution provider (DirectML on Windows), with a CPU fallback
    /// when the provider is unavailable. Warns when the build has none.
    Gpu,
    /// GPU when a provider is compiled in, silent CPU fallback otherwise —
    /// the default (`CODESEARCH_DEVICE` unset, empty or `auto`).
    Auto,
}

/// Parse [`EMBED_DEVICE_ENV`]. Unset (or `auto`) means GPU with CPU fallback —
/// what every Windows build with the DirectML EP compiled in picks up without
/// configuration. An unrecognized value is an error, not a silent CPU
/// fallback: a typo must not look like an offload that never happens.
pub fn embed_device() -> anyhow::Result<EmbedDevice> {
    let Ok(value) = std::env::var(EMBED_DEVICE_ENV) else {
        return Ok(EmbedDevice::Auto);
    };
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("auto") {
        return Ok(EmbedDevice::Auto);
    }
    if value.eq_ignore_ascii_case("cpu") {
        return Ok(EmbedDevice::Cpu);
    }
    if value.eq_ignore_ascii_case("gpu") {
        return Ok(EmbedDevice::Gpu);
    }
    anyhow::bail!("Invalid {EMBED_DEVICE_ENV}='{value}'; use cpu, gpu or auto")
}

/// Parse [`FULL_INDEX_BOOST_ENV`]: the default core budget for full-index
/// passes (force / new-repo / first builds). Default OFF — the desktop's
/// two-core reserve is respected; `1` claims all cores for unattended
/// rebuilds. The branch-switch pass and the explicit `b` boost bypass this
/// default entirely. An unrecognized value is an error, not a silent
/// budget: a typo must not be the thing that decides whether the machine
/// saturates.
pub fn full_index_boost() -> anyhow::Result<bool> {
    let Ok(value) = std::env::var(FULL_INDEX_BOOST_ENV) else {
        return Ok(false);
    };
    let value = value.trim();
    if value.is_empty() {
        // Same as unset: the desktop's two-core reserve is respected.
        return Ok(false);
    }
    if value.eq_ignore_ascii_case("1")
        || value.eq_ignore_ascii_case("true")
        || value.eq_ignore_ascii_case("on")
    {
        return Ok(true);
    }
    if value.eq_ignore_ascii_case("0")
        || value.eq_ignore_ascii_case("false")
        || value.eq_ignore_ascii_case("off")
    {
        return Ok(false);
    }
    anyhow::bail!("Invalid {FULL_INDEX_BOOST_ENV}='{value}'; use 1 or 0")
}

/// Environment variable pinning the DirectML adapter
/// (`CODESEARCH_DIRECTML_DEVICE`): a DXGI adapter index or an adapter-name
/// substring.
pub const DIRECTML_DEVICE_ENV: &str = "CODESEARCH_DIRECTML_DEVICE";

/// Parsed [`DIRECTML_DEVICE_ENV`] value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectmlDevice {
    /// Explicit DXGI adapter index. DXGI order is boot- and driver-dependent
    /// on hybrid laptops, so an index pin can silently move to another
    /// physical GPU after a reboot — the startup log names the resolved
    /// adapter so a moved pin is visible.
    Index(i32),
    /// Case-insensitive substring of the DXGI adapter description (e.g.
    /// "intel", "nvidia"), resolved against the enumerated adapters at
    /// embedder init — immune to adapter-order changes.
    Name(String),
}

/// Parse [`DIRECTML_DEVICE_ENV`]. Unset/empty means DirectML's own default
/// selection, which is driver-dependent on hybrid laptops — the adapter
/// Windows enumerates first is not guaranteed to be the integrated one. A
/// non-negative integer pins the DXGI index; any other value is an
/// adapter-name substring resolved later against the enumerated adapters. A
/// negative index is an error, not a silent default: a typo must not land
/// embedding on a different adapter than the one configured.
pub fn directml_device() -> anyhow::Result<Option<DirectmlDevice>> {
    let Ok(value) = std::env::var(DIRECTML_DEVICE_ENV) else {
        return Ok(None);
    };
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    match value.parse::<i32>() {
        Ok(id) if id >= 0 => Ok(Some(DirectmlDevice::Index(id))),
        Ok(_) => anyhow::bail!(
            "Invalid {DIRECTML_DEVICE_ENV}='{value}'; use a non-negative DXGI adapter index \
             or an adapter-name substring like 'intel'"
        ),
        Err(_) => Ok(Some(DirectmlDevice::Name(value.to_owned()))),
    }
}

/// Environment variable capping the GPU duty cycle of background embedding
/// (`CODESEARCH_GPU_DUTY_TARGET`).
pub const GPU_DUTY_TARGET_ENV: &str = "CODESEARCH_GPU_DUTY_TARGET";

/// Parse [`GPU_DUTY_TARGET_ENV`]: the fraction of wall time ALL background
/// embedding together may occupy on the GPU (default 0.6 — the iGPU usually
/// drives the display too, and 0.9 left desktop composition stalling
/// machine-wide during embedding passes; 0.6 leaves composition the
/// minority share). The yielding pool runs every GPU mini-batch under one
/// process-wide budget: a batch of `busy` pushes the next allowed start to
/// `end + busy × (1/duty − 1)`, so concurrent passes share the budget
/// instead of filling each other's pauses; `1.0` disables the pause. CPU
/// embedding keeps the fixed [`EMBED_PAUSE_MS_ENV`] pause. An invalid value
/// is an error naming the variable, never a silent default.
pub fn gpu_duty_target() -> anyhow::Result<f64> {
    const DEFAULT: f64 = 0.6;
    let Ok(value) = std::env::var(GPU_DUTY_TARGET_ENV) else {
        return Ok(DEFAULT);
    };
    let value = value.trim();
    if value.is_empty() {
        return Ok(DEFAULT);
    }
    let duty: f64 = value.parse().map_err(|_| {
        anyhow::anyhow!(
            "Invalid {GPU_DUTY_TARGET_ENV}='{value}'; use a fraction between 0.1 and 1.0"
        )
    })?;
    if !(0.1..=1.0).contains(&duty) {
        anyhow::bail!(
            "Invalid {GPU_DUTY_TARGET_ENV}='{value}'; use a fraction between 0.1 and 1.0"
        );
    }
    Ok(duty)
}

/// Duty-cycle pause between background embedding mini-batches.
pub fn embed_pause() -> Duration {
    Duration::from_millis(env_parsed::<u64>(EMBED_PAUSE_MS_ENV).unwrap_or(DEFAULT_EMBED_PAUSE_MS))
}

/// Free-memory floor in MB for starting a heavy job (0 = disabled).
pub fn min_free_mb() -> u64 {
    env_parsed::<u64>(MIN_FREE_MB_ENV).unwrap_or(DEFAULT_MIN_FREE_MB)
}

/// Hard cap on chunks held in memory per refresh batch (0 = disabled).
pub fn max_chunks_per_batch() -> usize {
    env_parsed::<usize>(MAX_CHUNKS_PER_BATCH_ENV).unwrap_or(DEFAULT_MAX_CHUNKS_PER_BATCH)
}

/// Whether the ONNX session uses an arena allocator. `1`/`true`/`on` enable
/// it, `0`/`false`/`off` disable it, anything else (including unset) falls
/// back to [`DEFAULT_ONNX_ARENA`].
pub fn onnx_arena() -> bool {
    match env_parsed::<String>(ONNX_ARENA_ENV)
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "1" | "true" | "on" => true,
        "0" | "false" | "off" => false,
        _ => DEFAULT_ONNX_ARENA,
    }
}

/// How long an embedding model may sit unused before the idle reaper unloads
/// it (0 = never). See [`crate::embed::EmbeddingServicePool::unload_idle`].
pub fn embed_unload_idle() -> Duration {
    Duration::from_secs(
        env_parsed::<u64>(EMBED_UNLOAD_IDLE_SECS_ENV).unwrap_or(DEFAULT_EMBED_UNLOAD_IDLE_SECS),
    )
}

/// FTS writer heap per thread in bytes, clamped to tantivy's minimum.
/// Lowering this trades writer RAM for more, smaller segments — see
/// [`DEFAULT_FTS_WRITER_HEAP_BYTES`].
pub fn fts_writer_heap_bytes() -> usize {
    match env_parsed::<usize>(FTS_WRITER_MB_ENV) {
        Some(mb) => mb.saturating_mul(1_000_000).max(MIN_FTS_WRITER_HEAP_BYTES),
        None => DEFAULT_FTS_WRITER_HEAP_BYTES,
    }
}

/// Segment count past which a commit triggers an explicit compaction
/// (0 = never). See [`crate::fts::FtsStore::compact_if_fragmented`].
pub fn fts_max_segments() -> usize {
    env_parsed::<usize>(FTS_MAX_SEGMENTS_ENV).unwrap_or(DEFAULT_FTS_MAX_SEGMENTS)
}

/// Available (reclaimable) system memory in MB, read fresh on each call.
pub fn available_memory_mb() -> u64 {
    let mut sys = match sysinfo::System::new() {
        Ok(s) => s,
        Err(e) => {
            // Unmeasurable must not block jobs behind the memory floor: the
            // wait loop has its own deadline and starts anyway.
            tracing::debug!("sysinfo unavailable ({e}); skipping the free-memory floor");
            return u64::MAX;
        }
    };
    sys.refresh_memory();
    sys.available_memory() / (1024 * 1024)
}

/// Bounds how many heavy repo jobs run concurrently in one process.
///
/// A "heavy job" is a whole refresh / reindex / vector-index build pass, not a
/// single inference or a query. Query embeddings never take this gate, so
/// interactive search stays responsive while a background job runs.
///
/// Two classes share the gate (todo #317, defect E): **background** jobs
/// (serve-start warmup, idle-repo watcher batches — the incident's 17-repo
/// queue) are capped at `index_jobs` concurrent runs, exactly as before.
/// **Interactive** jobs — a repo that served a real tool call within
/// [`INTERACTIVE_WINDOW`], per the attached [`InteractiveOracle`] — may also
/// take one reserved extra slot, so the actively-queried repo's refresh never
/// queues behind a warmup storm. Total concurrency is bounded at
/// `index_jobs + 1`. (No `Debug`: the oracle is a closure.)
pub struct JobGate {
    /// Union of background + the one reserved interactive slot.
    permits: Arc<Semaphore>,
    /// Background jobs must hold one of these as well — this is what caps
    /// them at `index_jobs` and leaves the reserve free for interactive jobs.
    background: Arc<Semaphore>,
    index_jobs: usize,
    min_free_mb: u64,
    memory_wait: Duration,
    /// Set by the serve after startup; see [`InteractiveOracle`].
    interactive: std::sync::RwLock<Option<InteractiveOracle>>,
}

impl JobGate {
    /// Build a gate from the environment (the normal serve path).
    pub fn from_env() -> Arc<Self> {
        Self::with_config(index_jobs(), min_free_mb())
    }

    /// Build a gate with an explicit job count and memory floor.
    pub fn with_config(index_jobs: usize, min_free_mb: u64) -> Arc<Self> {
        Self::with_config_and_wait(index_jobs, min_free_mb, MEMORY_WAIT_MAX)
    }

    /// Build a gate with a custom memory wait ceiling. Test seam: production
    /// callers use [`Self::from_env`].
    pub fn with_config_and_wait(
        index_jobs: usize,
        min_free_mb: u64,
        memory_wait: Duration,
    ) -> Arc<Self> {
        let index_jobs = index_jobs.max(1);
        Arc::new(Self {
            permits: Arc::new(Semaphore::new(index_jobs + 1)),
            background: Arc::new(Semaphore::new(index_jobs)),
            index_jobs,
            min_free_mb,
            memory_wait,
            interactive: std::sync::RwLock::new(None),
        })
    }

    /// Number of concurrent job slots this gate allows for background jobs
    /// (interactive jobs get one reserved extra slot on top).
    pub fn index_jobs(&self) -> usize {
        self.index_jobs
    }

    /// Attach the interactive classifier (serve startup). Replacing an
    /// existing oracle is allowed — the serve is the only writer.
    pub fn set_interactive_oracle(&self, oracle: InteractiveOracle) {
        if let Ok(mut slot) = self.interactive.write() {
            *slot = Some(oracle);
        }
    }

    /// Whether `alias` classifies as interactive right now. No oracle or no
    /// alias (standalone processes, tests) means background class.
    fn is_interactive(&self, alias: Option<&str>) -> bool {
        let Some(alias) = alias else {
            return false;
        };
        match self.interactive.read() {
            Ok(guard) => guard.as_ref().is_some_and(|oracle| oracle(alias)),
            Err(_) => false,
        }
    }

    /// Acquire one job slot, then (when enabled) wait, bounded, for the free
    /// memory floor. The caller holds the returned permit for the whole job.
    ///
    /// Prefer [`Self::acquire_or_cancel`] for jobs that carry a cancellation
    /// token; this variant waits unbounded because there is nothing to cancel
    /// it with.
    pub async fn acquire(&self) -> JobPermit {
        self.acquire_for(None, &CancellationToken::new())
            .await
            .expect("a never-cancelled token can never abort the acquire")
    }

    /// Cancellation-aware acquisition without a repo alias: background class.
    pub async fn acquire_or_cancel(&self, cancel: &CancellationToken) -> Option<JobPermit> {
        self.acquire_for(None, cancel).await
    }

    /// Cancellation-aware acquisition for a repo alias: interactive class
    /// when the oracle says the repo was queried recently, background
    /// otherwise.
    ///
    /// Returns `None` without consuming a slot when the token was already
    /// cancelled or fires before a slot is granted. A job cancelled while
    /// queued must abort rather than park: parking kept a removed or cancelled
    /// job's `Arc<SharedStores>` (and its LMDB env) alive for the permit
    /// holder's whole run, leaving "locked by another process" / double-open
    /// failures behind with nothing left to release them.
    pub async fn acquire_for(
        &self,
        alias: Option<&str>,
        cancel: &CancellationToken,
    ) -> Option<JobPermit> {
        let wait_start = Instant::now();
        if cancel.is_cancelled() {
            return None;
        }
        let interactive = self.is_interactive(alias);
        // Background jobs take their class slot FIRST: while they wait on
        // the union semaphore the reserve stays reserved, so an interactive
        // job arriving later still gets its slot immediately.
        let background_permit = if interactive {
            None
        } else {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return None,
                permit = self.background.clone().acquire_owned() => {
                    Some(permit.expect("background semaphore is never closed"))
                }
            }
        };
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                // Release the class slot before aborting: a cancelled
                // waiter that kept it blocked a live job's admission.
                drop(background_permit);
                return None;
            }
            permit = self.permits.clone().acquire_owned() => {
                permit.expect("job gate semaphore is never closed")
            }
        };
        let waited = wait_start.elapsed();
        if waited >= SLOW_ACQUIRE_LOG_AFTER {
            tracing::info!(
                "⏳ Indexing job waited {:.1}s for a free slot ({} background slot(s) + 1 interactive; {} class; CODESEARCH_INDEX_JOBS)",
                waited.as_secs_f64(),
                self.index_jobs,
                if interactive { "interactive" } else { "background" },
            );
        }
        if self.min_free_mb > 0 {
            self.wait_for_memory().await;
        }
        // The memory wait above is bounded; a cancellation that lands during
        // it still wins — release the slots rather than start cancelled work.
        if cancel.is_cancelled() {
            return None;
        }
        Some(JobPermit {
            _permit: permit,
            _background: background_permit,
        })
    }

    async fn wait_for_memory(&self) {
        let free = available_memory_mb();
        if free >= self.min_free_mb {
            return;
        }
        tracing::info!(
            "⏳ Free memory is {} MB, below the {} MB floor (CODESEARCH_MIN_FREE_MB); \
             waiting up to {:.0}s before starting the job",
            free,
            self.min_free_mb,
            self.memory_wait.as_secs_f64()
        );
        let deadline = Instant::now() + self.memory_wait;
        loop {
            tokio::time::sleep(MEMORY_POLL_INTERVAL).await;
            let free = available_memory_mb();
            if free >= self.min_free_mb {
                return;
            }
            if Instant::now() >= deadline {
                tracing::warn!(
                    "⚠️  Free memory still below CODESEARCH_MIN_FREE_MB \
                     ({} MB available, {} MB required); starting the job anyway",
                    free,
                    self.min_free_mb
                );
                return;
            }
        }
    }
}

/// Held for the duration of one heavy job; dropping it releases the slot(s).
#[derive(Debug)]
pub struct JobPermit {
    _permit: OwnedSemaphorePermit,
    /// The background-class slot, when this job is background class.
    _background: Option<OwnedSemaphorePermit>,
}

/// Cancellation-aware acquisition outcome for a heavy job.
///
/// `#[must_use]`: dropping a [`Self::Ready`] value releases the job slot
/// immediately (the job would run ungated), and ignoring [`Self::Cancelled`]
/// means starting work that was already cancelled. Always match on it.
#[derive(Debug)]
#[must_use]
pub enum JobAcquire {
    /// The job may proceed. The permit is `None` when no gate is attached
    /// (standalone processes keep their previous unbounded behaviour).
    Ready(Option<JobPermit>),
    /// The cancellation token fired before a slot was granted; no slot was
    /// consumed and the job must abort promptly, dropping its stores.
    Cancelled,
}

#[cfg(test)]
#[path = "limits_tests.rs"]
mod tests;
