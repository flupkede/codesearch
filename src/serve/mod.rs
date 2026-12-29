//! `codesearch serve` — MCP streamable HTTP server mode.
//!
//! Binds on `{host}:{port}` (default `127.0.0.1:39725`) and serves:
//! - `GET /health` → JSON health check
//! - `POST /repos` → register + index + warmup a new repo
//! - `DELETE /repos/{alias}` → stop FSW + evict + unregister + delete DB
//! - `POST /repos/{alias}/reindex` → trigger incremental or force reindex
//! - MCP streamable HTTP at `/mcp` via rmcp tower service
//!
//! Holds a `DashMap<String, Arc<SharedStores>>` keyed by repo alias.
//! Lazy-opens stores on first query. Conflicted repos are isolated.

mod prewarm;
mod rest_mirrors;
mod tui;
mod tui_common;
mod tui_remote;
mod wake;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use axum::response::{IntoResponse, Json as AxumJson};
use colored::Colorize;

use async_trait::async_trait;

use crate::mcp::{ServeHandle, SymbolRefreshOutcome};

// Status types live in core (the MCP `status` tool reads them); serve keeps
// computing and rendering them, so re-export under the old paths.
pub(crate) use crate::mcp::status_snapshot;
pub(crate) use crate::mcp::status_snapshot::{CSharpIndexStatus, RepoStateLabel, RepoStatusInfo};
use dashmap::{DashMap, DashSet};
use rmcp::transport::{
    streamable_http_server::session::local::LocalSessionManager, StreamableHttpServerConfig,
    StreamableHttpService,
};
use serde_json::json;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::cache::safe_canonicalize;
use crate::constants::{
    ALLOWED_HOSTS_ENV, ALLOWED_ROOTS_ENV, CHUNK_PATH, DB_DIR_NAME, DEFAULT_SERVE_PORT,
    DISABLE_HOST_VALIDATION_ENV, EXPLORE_PATH, FIND_IMPACT_PATH, FIND_PATH, HEALTHZ_PATH,
    HEALTH_PATH, INDEXING_MARKER_HEARTBEAT_SECS, INDEXING_PATH, LANG_CSHARP, LANG_PYTHON,
    LANG_RUST, LANG_TYPESCRIPT, MAX_INDEXING_SECS, MAX_INDEXING_SECS_ENV, MAX_INDEXING_WAIT_SECS,
    MCP_ENDPOINT_PATH, MCP_IDLE_SESSION_SECS, PERSIST_DEBOUNCE_SECS, REAPER_INTERVAL_SECS,
    REFRESH_SYMBOLS_PATH, REMOTES_PATH, REPO_IDLE_TIMEOUT_ENV, REPO_IDLE_TIMEOUT_SECS, SEARCH_PATH,
    SERVE_API_KEY_ENV, SERVE_PORT_ENV, SERVE_URL_FILE, SHUTDOWN_PATH, STATUS_PATH,
};
use crate::db_discovery::repos::{
    config_dir, git_common_dir_for, list_worktree_paths, ReposConfig,
};
use crate::index::{
    CSharpRebuildNotifier, IndexManager, IndexingHeartbeat, IndexingStatusCallback, SharedStores,
    SymbolRebuildSignal,
};
use crate::mcp::types::HealthResponse;
use crate::symbols::{
    csharp, RebuildScope, RebuildSummary, SymbolIndexState, SymbolIndexerRegistry,
};

// ---------------------------------------------------------------------------
// Network auth configuration (captured at startup, passed to middleware)
// ---------------------------------------------------------------------------

/// Configuration for the `require_auth_for_network` middleware.
///
/// Captured once at serve startup so the middleware doesn't re-read env vars
/// on every request. Passed via `axum::Extension`.
#[derive(Clone)]
struct NetworkAuthConfig {
    /// Whether the server is bound to a non-localhost address.
    is_network_bind: bool,
    /// The API key to validate (captured from env var at startup).
    /// `None` means no auth (localhost-only mode).
    api_key: Option<String>,
}

/// Check whether a host address is a localhost address.
fn is_localhost_host(host: &str) -> bool {
    host == "127.0.0.1" || host == "::1" || host.eq_ignore_ascii_case("localhost")
}

/// Outcome of a SUCCESSFUL C# symbol rebuild, derived from the rebuild's
/// index warnings: clean → Ready (error cleared), survived failures →
/// Partial with a bounded detail line for the TUI info panel. Pure so the
/// status contract is testable without running a helper.
fn csharp_success_outcome(index_warnings: &[String]) -> (CSharpIndexStatus, Option<String>) {
    if index_warnings.is_empty() {
        (CSharpIndexStatus::Ready, None)
    } else {
        let detail = index_warnings
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(" | ");
        (CSharpIndexStatus::Partial, Some(detail))
    }
}

/// Symbol-index status shown for a repo: a running build wins over any cached
/// value (a stale `Ready` must not outlive a rebuild), otherwise the cache,
/// otherwise a fresh probe. Pure so the precedence is testable.
pub(crate) fn resolve_csharp_status(
    cached: Option<CSharpIndexStatus>,
    indexing: bool,
    probe: impl FnOnce() -> CSharpIndexStatus,
) -> CSharpIndexStatus {
    if indexing {
        CSharpIndexStatus::Indexing
    } else {
        cached.unwrap_or_else(probe)
    }
}

/// Classification of a FAILED symbol rebuild, deciding how the serve layer
/// renders the outcome. Pure so the contract is table-testable without
/// running a helper (same reason as [`csharp_success_outcome`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymbolRebuildFailureKind {
    /// `dotnet restore` never finished within the retry cap: the previous
    /// index stays live — warning (Partial), never a red error.
    RestoreExhausted,
    /// LMDB storage-format corruption: wipe + recovery path.
    LmdbCorruption,
    /// Any other failure: red Error.
    Generic,
}

/// Restore-exhaustion is checked FIRST: the typed error carries its own
/// contract (LMDB untouched, previous index live) that the corruption
/// matcher must not override.
fn classify_symbol_rebuild_failure(
    msg: &str,
    e: &anyhow::Error,
    is_csharp: bool,
) -> SymbolRebuildFailureKind {
    if is_csharp && csharp::is_restore_exhausted(e) {
        SymbolRebuildFailureKind::RestoreExhausted
    } else if ServeState::is_lmdb_format_corruption(msg) {
        SymbolRebuildFailureKind::LmdbCorruption
    } else {
        SymbolRebuildFailureKind::Generic
    }
}

/// How long after the last text-indexing activity the general status keeps
/// showing "Indexing". The status snapshot samples every ~2 s, so a 1-2 s
/// flush can land entirely between samples — without the hold a repo under
/// continuous editing reads "Idle" while every flush still burns an embed
/// wave.
const INDEXING_DISPLAY_HOLD_SECS: u64 = 5;

/// The general "Indexing" label decision: a live text-indexing marker wins;
/// otherwise the hold window since the last watcher activity keeps it lit.
/// Pure so the hold contract is table-testable.
fn text_label_indexing(marker: bool, last_active: Option<Instant>, now: Instant) -> bool {
    marker
        || last_active.is_some_and(|t| {
            now.duration_since(t) <= Duration::from_secs(INDEXING_DISPLAY_HOLD_SECS)
        })
}

/// Format a tool call name and elapsed time into a human-readable string.
fn format_tool_call_ago(tool_name: &str, elapsed: std::time::Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{} ({}s ago)", tool_name, secs)
    } else if secs < 3600 {
        format!("{} ({}m ago)", tool_name, secs / 60)
    } else {
        format!(
            "{} ({}h {}m ago)",
            tool_name,
            secs / 3600,
            (secs % 3600) / 60
        )
    }
}

/// Per-repo state managed by the serve instance.
pub(crate) enum RepoState {
    /// Writable repo — full file watching + git HEAD watching active.
    Write {
        stores: Arc<SharedStores>,
        /// Stored for its `Drop` side-effect: dropping the IndexManager stops
        /// the background file watcher thread and releases the write lock.
        #[allow(dead_code)]
        index_manager: Option<Arc<IndexManager>>,
        cancel_token: CancellationToken,
    },
    /// Opened and vector-index built, but NO file system watcher running.
    /// Transitions to `Write` on first actual query (lazy FSW start).
    Warm { stores: Arc<SharedStores> },
    /// Another process holds the write lock. Read-only access, no live updates.
    Readonly { stores: Arc<SharedStores> },
    /// Both write and readonly open failed.
    Conflicted,
}

/// Result of one bounded compaction run ([`ServeState::compact_repo`] and
/// the auto-compact path both consume it).
#[derive(Debug)]
enum CompactBounded {
    Done(codesearch_core::vectordb::compact::CompactionOutcome),
    /// `task` is the still-running compact — dropping it detaches (the
    /// abandoned run keeps the env until it dies), awaiting it drains the
    /// blocking thread. Runtime drop joins in-flight blocking tasks, so a
    /// caller that ignores the handle can hang on a wedged copy.
    TimedOut {
        secs: u64,
        task: tokio::task::JoinHandle<
            anyhow::Result<codesearch_core::vectordb::compact::CompactionOutcome>,
        >,
    },
    Failed(String),
}

impl std::fmt::Debug for RepoState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RepoState::Write { .. } => f.debug_struct("RepoState::Write").finish(),
            RepoState::Warm { .. } => f.debug_struct("RepoState::Warm").finish(),
            RepoState::Readonly { .. } => f.debug_struct("RepoState::Readonly").finish(),
            RepoState::Conflicted => f.debug_struct("RepoState::Conflicted").finish(),
        }
    }
}

/// Result of [`ServeState::try_open_stores`].
///
/// - [`OpenedStores::Write`]: opened in write mode; NOT yet registered in `repos`. Caller decides state.
/// - [`OpenedStores::Readonly`]: opened in readonly mode; ALREADY registered as [`RepoState::Readonly`].
pub(crate) enum OpenedStores {
    Write(Arc<SharedStores>),
    Readonly(Arc<SharedStores>),
}

/// Which flow holds an indexing marker in [`ServeState::active_reindexes`].
///
/// Owners make marker completion scoped: the file-watcher callback ends the
/// [`IndexingOwner::Watcher`] marker only, so it can never erase a concurrent
/// reindex's or warmup's marker (the plain-bool callback bug).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum IndexingOwner {
    /// Background warmup refresh (`warmup_repo`).
    Warmup,
    /// File-watcher-triggered refresh batches (`make_indexing_status_callback`).
    Watcher,
    /// User-initiated reindex (HTTP handler, TUI, force reindex).
    Reindex,
    /// Watcher-triggered SCIP symbol rebuild (`trigger_symbol_rebuild`).
    Symbol,
    /// Cold-open HNSW build inside `get_or_open_stores` (todo #317): guards
    /// the Warm pre-insert so no concurrent query transitions Warm → Write
    /// (second FSW) while the opening caller's build is still running.
    ColdOpen,
}

/// Per-alias indexing markers: owner → when it last started or renewed.
type ActiveReindexes = DashMap<String, std::collections::HashMap<IndexingOwner, Instant>>;

/// The watcher's open text-indexing windows of one alias: how many, and
/// since when the oldest one is open.
#[derive(Clone, Copy, Default)]
struct WatcherWindows {
    open: usize,
    oldest: Option<Instant>,
}

/// Per-alias find_impact latency accumulators (todo #317 tripwire).
/// Relaxed atomics: display-only counters, no ordering requirements.
pub(crate) struct FindImpactLatency {
    calls: AtomicU64,
    slow_calls: AtomicU64,
    last_ms: AtomicU64,
    max_ms: AtomicU64,
}

impl Default for FindImpactLatency {
    fn default() -> Self {
        Self {
            calls: AtomicU64::new(0),
            slow_calls: AtomicU64::new(0),
            last_ms: AtomicU64::new(0),
            max_ms: AtomicU64::new(0),
        }
    }
}

impl FindImpactLatency {
    fn record(&self, ms: u64) {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if ms >= crate::constants::FIND_IMPACT_SLOW_MS {
            self.slow_calls.fetch_add(1, Ordering::Relaxed);
        }
        self.last_ms.store(ms, Ordering::Relaxed);
        self.max_ms.fetch_max(ms, Ordering::Relaxed);
    }
}

/// A tracked background indexing task.
///
/// `db_path` travels with the entry so the DB directory of a repo that was
/// removed mid-index can be cleaned up after the task finally exits, and
/// `started_at` lets the periodic sweeper report tasks that have been alive
/// past the stale threshold (a wedge signal for operators).
struct IndexTask {
    handle: tokio::task::JoinHandle<()>,
    token: CancellationToken,
    db_path: PathBuf,
    started_at: Instant,
}

/// Shared state for the serve mode.
pub(crate) struct ServeState {
    /// Repo alias → opened stores (or conflicted marker).
    repos: DashMap<String, RepoState>,
    /// Repo alias → timestamp of last query that touched this repo.
    /// Used by the idle-reaper to evict repos after `REPO_IDLE_TIMEOUT_SECS`.
    last_access: DashMap<String, std::time::Instant>,
    /// Repo alias → last-use time as unix millis (wall clock), updated by
    /// `touch_access` alongside `last_access`. `Instant` is monotonic and
    /// cannot be persisted, so this parallel map is what
    /// `persist_access_times` writes to the `access_times.json` sidecar for
    /// the next boot's phase-1 warmup order. Usage history, NOT the idle
    /// clock: never cleared on idle eviction; `persist_access_times` prunes
    /// unregistered aliases so the sidecar cannot outgrow the registry.
    last_access_wall: DashMap<String, u64>,
    /// Repo alias → cold-open single-flight lock (see [`Self::open_lock`]).
    ///
    /// A cold open (fast-path miss → `try_open_stores` → insert) must never run
    /// concurrently with another cold open of the SAME alias: the second LMDB
    /// open trips the double-open guard and caches `RepoState::Conflicted`,
    /// which the Conflicted self-heal can then never cure while the first
    /// opener's env is still alive — the winner of the race holds the env from
    /// `try_open_stores` until its insert, and a request stuck in between (e.g.
    /// a long HNSW build) wedges the repo for the process lifetime
    /// (todo #131, 2026-09-08 incident). Both cold-open entry points
    /// (`get_or_open_stores`, `warmup_repo`) hold this lock across their slow
    /// path and RE-CHECK the fast path after acquiring it, so the race loser
    /// waits and then hits the winner's cache entry. The `Arc` indirection
    /// keeps the DashMap shard guard short-lived — never held across the lock
    /// await.
    open_locks: DashMap<String, Arc<tokio::sync::Mutex<()>>>,
    /// Repo alias → `JoinHandle` of its background file-system-watcher (FSW) task.
    ///
    /// The FSW task holds its own clones of `Arc<SharedStores>` and
    /// `Arc<IndexManager>`. On Windows those Arcs keep the LMDB mmap files
    /// (`data.mdb` / `lock.mdb`) open, which blocks deletion of the DB
    /// directory — the OS refuses to delete a file mmap'd by the very process
    /// asking for the delete. Tracking the handle lets `remove_repo` /
    /// `restart_fsw` await the task's completion (after signalling stop via
    /// `stop_fsw`) so the LMDB `Environment` drops and releases the file
    /// handles BEFORE the DB directory is deleted. See `await_fsw_shutdown`.
    fsw_tasks: DashMap<String, tokio::task::JoinHandle<()>>,
    /// Repo alias → its tracked background *indexing* task (the heavy
    /// `add_repo`/`reindex` embed pass), separate from `fsw_tasks` because
    /// `restart_fsw` reuses the `fsw_tasks` slot for the continuous watcher
    /// loop.
    ///
    /// This exists to fix the index-cancellation no-op (BUG1): `add_repo` and
    /// `reindex` used to spawn detached, untracked `tokio::spawn` tasks that
    /// neither observed the cancel token nor could be awaited, so `remove_repo`
    /// reported success while a full-corpus embed pass kept running (and
    /// writing) on the removed alias — 6 GB / 52% CPU runaway. Registering the
    /// task here lets `await_index_task` (called from `remove_repo`) cancel the
    /// token AND wait for the task, so the task's `Arc<SharedStores>` (and the
    /// LMDB mmap handles it keeps alive) drop first. The entry is *never*
    /// dropped while the task may still run: when the cooperative wait cannot
    /// join it (uninterruptible `build_index`), the handle goes back into this
    /// map so [`Self::sweep_index_tasks`] can reap it — and clean up a removed
    /// repo's DB directory — once it finally exits.
    index_tasks: DashMap<String, IndexTask>,
    /// Repo alias → cancellation token for indexing passes that have no
    /// task-registered token of their own (the phase-1 warmup's incremental
    /// refresh). A `force` reindex cancels the entry so the pass aborts at
    /// its next batch boundary instead of the force being 409-rejected for
    /// the whole (possibly hours-long) warmup. The entry is removed on
    /// cancel so the next pass gets a fresh token.
    preempt_tokens: DashMap<String, CancellationToken>,
    /// Display-only phase-1 queue; never drives reaper or indexing guards.
    warmup_pending: DashSet<String>,
    /// Repo alias → last time [`Self::is_indexing`] / [`Self::sweep_index_tasks`]
    /// warned that a *live* task's marker crossed `MAX_INDEXING_SECS`.
    /// Throttles the wedge warning to once per alias per few minutes.
    stale_live_warned: DashMap<String, Instant>,
    /// Aliases detected with LMDB storage-format corruption (e.g.
    /// `MDB_BAD_VALSIZE` after a storage-layer major upgrade such as
    /// arroy 0.5→0.8 / heed 0.20→0.22), queued for a wipe + full force
    /// reindex. Processed strictly one at a time by the recovery worker —
    /// each rebuild runs a full CPU-bound embed pass, so parallel
    /// recoveries would thrash the machine. See
    /// [`Self::enqueue_format_recovery`] / [`Self::recover_repo_format`].
    format_recovery_queue: std::sync::Mutex<std::collections::VecDeque<String>>,
    /// Aliases already wiped by format recovery in this process. A genuine
    /// storage-major mismatch can only exist once per DB: after the wipe the
    /// data is rewritten by the running binary. A second `MDB_BAD_VALSIZE` on
    /// the same alias therefore means the error is written by *our* code, not
    /// by an old format, and wiping again only restarts a multi-hour reindex
    /// loop. See [`Self::recover_repo_format`].
    format_recovery_done: DashMap<String, ()>,
    /// Guarantees at most one recovery worker is alive. A worker that finds
    /// the queue empty flips this back to `false` under the queue lock, so an
    /// enqueue racing the worker's exit re-spawns cleanly (no lost wake-up).
    format_recovery_worker_started: std::sync::atomic::AtomicBool,
    /// Loaded repos config (alias → path).
    ///
    /// `Arc` so the cold-open FSW task — which outlives the `&self` borrow
    /// that spawned it — can consult registration at cleanup time and decide
    /// whether a cancelled build's DB dir is truly orphaned. Same
    /// cheap-clone-for-detached-tasks pattern as `csharp_index_status`.
    config: Arc<std::sync::RwLock<ReposConfig>>,
    /// Last observed mtime of the repos config file.
    config_mtime: std::sync::RwLock<Option<std::time::SystemTime>>,
    /// Optional override for the repos config path (used in tests to avoid env vars).
    config_path_override: Option<PathBuf>,
    /// Removals the last config reload observed, awaiting the reaper's
    /// containing-watcher restart. `reload_if_changed` runs on many callers
    /// and whichever fires first consumes the mtime diff, so the pairs are
    /// parked here instead of being lost with a discarded return value.
    removed_repos_pending: std::sync::Mutex<Vec<(String, PathBuf)>>,
    /// Containing-watcher restarts deferred because the container was
    /// mid-indexing when its turn came. Distinct from
    /// `removed_repos_pending`: these entries must NEVER be drained (the
    /// container is alive) — only restarted, on a later reaper sweep.
    watcher_restarts_pending: std::sync::Mutex<Vec<(String, PathBuf)>>,
    /// Aliases currently being indexed, per owner. Owners exist so one flow's
    /// completion marker cannot erase another's: the file-watcher callback
    /// used to clear the whole entry with a plain bool, wiping a concurrent
    /// force reindex's marker mid-run. The `Instant` is the last heartbeat so
    /// stale (leaked) entries can be detected and self-healed; see
    /// [`Self::begin_indexing`] / [`Self::is_indexing`] and
    /// [`MAX_INDEXING_SECS`].
    ///
    /// Wrapped in `Arc` so that [`Self::make_indexing_status_callback`] can
    /// capture a cheap clone that **shares** the underlying map (a bare
    /// `DashMap::clone()` is a deep copy and would silently disconnect the
    /// file-watcher callback from this field).
    active_reindexes: Arc<ActiveReindexes>,
    /// Per-repo last moment a watcher text-indexing flow was active — stamped
    /// on BOTH begin and end by [`Self::make_indexing_status_callback`].
    /// Drives the "Indexing" display hold ([`INDEXING_DISPLAY_HOLD_SECS`]):
    /// the status snapshot samples every ~2 s, so a 1-2 s flush lands between
    /// samples and a continuously-editing repo read "Idle" while embedding
    /// burned CPU. Display-only — the reindex 409 guard reads
    /// `active_reindexes` exclusively and is unaffected by the hold.
    indexing_last_active: Arc<DashMap<String, std::time::Instant>>,
    /// Open watcher text-indexing windows per repo. Overlapping watcher
    /// flows (detached branch refresh, FSW batch flush, symbol pass) share
    /// one [`IndexingOwner::Watcher`] marker, so the first to finish must
    /// not clear it for the rest: the marker stands while any window is
    /// open. `Arc` for the same reason as `active_reindexes`.
    indexing_windows: Arc<DashMap<String, WatcherWindows>>,
    /// Wakes `GET /indexing?wait=<seconds>` long-polls whenever any repo's
    /// indexing markers change: a reindex starts, a watcher flush ends, a
    /// stale marker is reaped. `notify_waiters` stores nothing, so a poll
    /// that registered before the change is exactly what observes it. Free
    /// when nobody is waiting.
    indexing_notify: Arc<tokio::sync::Notify>,
    /// Per-repo change count since serve started (incremented by index/reindex operations).
    repo_changes: DashMap<String, AtomicU64>,
    /// Per-repo last tool call: (tool_name, timestamp).
    last_tool_call: DashMap<String, (String, std::time::Instant)>,
    /// Per-federated-peer last activity time — the last time a real tool call was
    /// dispatched to that peer (`federated_search` / `federated_project_search` /
    /// federated_get_chunk`). Drives the embedded TUI's event-driven refresh:
    /// when a peer's value advances, the TUI pokes an immediate `/status` poll
    /// of just that peer instead of waiting for the slow baseline poll. This is
    /// federation-only and never touches local-repo activity tracking.
    remote_peer_activity: DashMap<String, std::time::Instant>,
    /// find_impact tripwire (todo #317): per-alias wall-clock latency of the
    /// REST mirror, so gate starvation and cold-open storms show in /status
    /// instead of only as a hung audit. Recorded in
    /// [`rest_find_impact_handler`] via [`Self::record_find_impact_latency`].
    find_impact_latency: DashMap<String, FindImpactLatency>,
    /// Per-alias cold-open count since serve start — the "Opened repo in
    /// write mode" storm signal (166x in the #317 incident).
    cold_open_counts: DashMap<String, AtomicU64>,
    /// Last-known HNSW graph state per alias, sampled at every cold open (the
    /// `needs_build` probe): `true` = the graph was dirty at open time. Makes
    /// the #317 NeedBuild trigger observable without store locks in the
    /// status pass.
    vector_graph_dirty: DashMap<String, bool>,
    /// Currently active MCP sessions.
    active_sessions: AtomicU64,
    /// Total MCP sessions since serve started.
    total_sessions: AtomicU64,
    /// Shared sysinfo instance for CPU measurement — must persist across calls
    /// so cpu_usage() can compute a delta (first call always returns 0%).
    sysinfo_system: std::sync::Mutex<sysinfo::System>,
    /// Shared symbol indexer registry — used by HTTP reindex handler and MCP
    /// `find_impact` to reuse helper-detection cache instead of creating fresh
    /// instances per request.
    symbol_registry: Arc<SymbolIndexerRegistry>,
    /// Shared, per-model embedding-service pool — used by MCP sessions AND the
    /// REST handlers so each ONNX embedding model is loaded ONCE per serve
    /// instance (lazily, on the first semantic query) and reused across all
    /// requests. Without this, per-request `CodesearchService` construction
    /// (REST handlers) would reload the model on every call (~100ms–2s).
    ///
    /// A pool rather than a single service because serve is multi-repo and
    /// indexes may be built with different models: every query must be embedded
    /// with the model of the repo it targets. Mirrors the `symbol_registry`
    /// pattern.
    embedding_pool: Arc<crate::embed::EmbeddingServicePool>,
    /// Process-wide heavy-job gate (`CODESEARCH_INDEX_JOBS`): bounds how many
    /// repos run a refresh / reindex / HNSW build at once. It is attached to
    /// every [`SharedStores`] this state opens, so cold opens, warmup and
    /// file-watcher refreshes all draw from the same budget. Queries never
    /// take it. See [`crate::limits`].
    job_gate: Arc<crate::limits::JobGate>,
    /// Serve-wide default embedding model for newly created indexes
    /// (`codesearch serve --model <name>`), or `None` for the built-in default.
    ///
    /// This never overrides an index that already records its own model, and it
    /// is deliberately NOT the query fallback for an index that records none:
    /// a legacy index with no `model_short_name` is queried with the built-in
    /// default and reported with a warning (see
    /// `CodesearchService::resolve_query_model`). Applying this flag there would
    /// break a working legacy repo the moment an operator set it. The default
    /// applies only when `POST /repos` creates a brand-new index without an
    /// explicit `model`, and to the scope-free status summary.
    default_model: Option<crate::embed::EmbeddingModel>,
    /// Aliases for which the unrecorded-model query warning has already been
    /// emitted, so a long-running serve logs it once per repo instead of once
    /// per query. See [`Self::mark_legacy_model_warned`].
    legacy_model_warned: DashMap<String, ()>,
    /// Per-repo total tool call count.
    tool_call_counts: DashMap<String, AtomicU64>,
    /// Per-repo C# symbol index status (cached, updated on rebuild/detect).
    /// Wrapped in `Arc` so the watcher-loop notifier closure can capture a cheap clone
    /// without requiring `Arc<ServeState>` in methods that only have `&self`.
    csharp_index_status: Arc<DashMap<String, CSharpIndexStatus>>,
    /// Per-repo C# symbol index last error message (set when status is Error, cleared on success).
    /// Wrapped in `Arc` for the same reason as `csharp_index_status`.
    csharp_index_error: Arc<DashMap<String, String>>,
    /// Symbol rebuilds in flight, keyed `"{lang}:{alias}"` → claim Instant.
    /// Guards against double-triggered full rebuilds (find_impact self-heal
    /// racing phase-2/reindex/watcher): two concurrent rebuilds interleave
    /// their LMDB clear/write passes. Stale claims self-heal past the
    /// indexing timeout, like `active_reindexes` markers.
    symbol_rebuild_in_flight: DashMap<String, std::time::Instant>,
    /// Aliases whose degraded index (index_warnings in meta) already got its
    /// automatic retry this serve process. Without this, a still-broken
    /// build environment would rebuild on every evaluation — the next serve
    /// start retries once more, which is the operator-visible bound.
    degraded_rebuild_attempted: DashSet<String>,
    /// Debounced deadline for persisting repos config metadata (unix millis).
    persist_deadline_unix_ms: AtomicU64,
    /// Ensures only one debounce worker task runs.
    persist_worker_started: AtomicBool,
    /// Test-only counter for reload invocations that actually swapped config.
    #[cfg(test)]
    reload_count: std::sync::atomic::AtomicUsize,
    /// Instant when ServeState was created — used to compute uptime for TUI header.
    started_at: std::time::Instant,
    /// Precomputed status snapshot the read endpoints answer from: a
    /// background task measures (filesystem probes, sysinfo), handlers
    /// never do. Under a heavy rebuild wave the measuring workers are
    /// OS-starved; inline measurement made /status itself take tens of
    /// seconds across the fleet (the "status must always answer" fix).
    status_snapshot: Arc<status_snapshot::StatusSnapshotHandle>,
    /// Worktree-discovery throttle: unix ms of the last pass, behind its own
    /// async mutex so a boot pass and a status-refresher pass never both
    /// run. Initialized to boot time — the first pass runs one interval
    /// after start, clear of the startup phases (a registration landing
    /// mid-phase-1 can be pruned as "database missing" by a warmup that has
    /// not seen its stores yet).
    worktree_discovery: tokio::sync::Mutex<u64>,
}

/// Clears the display-only warmup queue if the startup task is cancelled.
struct WarmupPendingGuard {
    state: Arc<ServeState>,
    aliases: Vec<String>,
}

impl WarmupPendingGuard {
    fn new(state: &Arc<ServeState>, aliases: &[String]) -> Self {
        for alias in aliases {
            state.warmup_pending.insert(alias.clone());
        }
        Self {
            state: Arc::clone(state),
            aliases: aliases.to_vec(),
        }
    }

    fn complete(&self, alias: &str) {
        self.state.warmup_pending.remove(alias);
    }
}

impl Drop for WarmupPendingGuard {
    fn drop(&mut self) {
        for alias in &self.aliases {
            self.state.warmup_pending.remove(alias);
        }
    }
}

impl std::fmt::Debug for ServeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let config = self.config.read().unwrap();
        f.debug_struct("ServeState")
            .field("repo_count", &self.repos.len())
            .field("config_repos", &config.repos.len())
            .finish()
    }
}

/// Decision returned by [`ServeState::evaluate_csharp_rebuild`].
///
/// Using an enum rather than `&'static str` prevents fragile string
/// comparisons at call sites (previously `reason == "fresh, last_scip>=last_changed"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RebuildDecision {
    /// SCIP index exists and timestamps show no changes since last build.
    Fresh,
    /// No `.sln` file found; C# indexing is not applicable for this repo.
    NoSolutionFile,
    /// The repo lacks this language's entrypoint (e.g. no `tsconfig.json`) —
    /// the generic per-language gate's counterpart of `NoSolutionFile`.
    NotApplicable,
    /// The scip-csharp helper binary is not available.
    HelperUnavailable,
    /// An indexing task for this alias is already running.
    AlreadyInFlight,
    /// The config lock was poisoned; retry later.
    ConfigPoisoned,
    /// No SCIP index exists yet; a first build is needed.
    NoIndex,
    /// The repo has changed since the last SCIP build.
    ChangedSinceLastBuild,
}

impl RebuildDecision {
    fn needs_rebuild(self) -> bool {
        matches!(self, Self::NoIndex | Self::ChangedSinceLastBuild)
    }
}

impl ServeState {
    fn new(config: ReposConfig, config_path_override: Option<PathBuf>) -> Self {
        // sysinfo 0.40's constructor is fallible; failing it means the OS
        // refuses basic system queries — nothing downstream can work, so a
        // clear startup panic beats a hub with dead CPU metrics.
        let mut sys = sysinfo::System::new().expect("sysinfo System::new");
        sys.refresh_cpu_list(sysinfo::CpuRefreshKind::nothing());
        Self {
            repos: DashMap::new(),
            last_access: DashMap::new(),
            last_access_wall: DashMap::new(),
            open_locks: DashMap::new(),
            fsw_tasks: DashMap::new(),
            index_tasks: DashMap::new(),
            preempt_tokens: DashMap::new(),
            warmup_pending: DashSet::new(),
            stale_live_warned: DashMap::new(),
            format_recovery_queue: std::sync::Mutex::new(std::collections::VecDeque::new()),
            format_recovery_done: DashMap::new(),
            format_recovery_worker_started: std::sync::atomic::AtomicBool::new(false),
            config: Arc::new(std::sync::RwLock::new(config)),
            config_mtime: std::sync::RwLock::new(None),
            config_path_override,
            removed_repos_pending: std::sync::Mutex::new(Vec::new()),
            watcher_restarts_pending: std::sync::Mutex::new(Vec::new()),
            active_reindexes: Arc::new(DashMap::new()),
            indexing_last_active: Arc::new(DashMap::new()),
            indexing_windows: Arc::new(DashMap::new()),
            indexing_notify: Arc::new(tokio::sync::Notify::new()),
            repo_changes: DashMap::new(),
            last_tool_call: DashMap::new(),
            remote_peer_activity: DashMap::new(),
            find_impact_latency: DashMap::new(),
            cold_open_counts: DashMap::new(),
            vector_graph_dirty: DashMap::new(),
            active_sessions: AtomicU64::new(0),
            total_sessions: AtomicU64::new(0),
            sysinfo_system: std::sync::Mutex::new(sys),
            symbol_registry: Arc::new(SymbolIndexerRegistry::new()),
            embedding_pool: Arc::new(crate::embed::EmbeddingServicePool::new(
                crate::constants::get_global_models_cache_dir().ok(),
            )),
            job_gate: crate::limits::JobGate::from_env(),
            default_model: None,
            legacy_model_warned: DashMap::new(),
            tool_call_counts: DashMap::new(),
            csharp_index_status: Arc::new(DashMap::new()),
            csharp_index_error: Arc::new(DashMap::new()),
            symbol_rebuild_in_flight: DashMap::new(),
            degraded_rebuild_attempted: DashSet::new(),
            persist_deadline_unix_ms: AtomicU64::new(0),
            persist_worker_started: AtomicBool::new(false),
            #[cfg(test)]
            reload_count: std::sync::atomic::AtomicUsize::new(0),
            started_at: std::time::Instant::now(),
            status_snapshot: Arc::new(status_snapshot::StatusSnapshotHandle::new()),
            worktree_discovery: tokio::sync::Mutex::new(Self::unix_now_ms()),
        }
    }

    /// Per-alias cold-open single-flight lock. Cloned out of the map so the
    /// DashMap shard guard is never held across the lock's `.await`.
    fn open_lock(&self, alias: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.open_locks
            .entry(alias.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// [`Self::open_lock`] acquired with a deadline, for query paths: a cold
    /// open or warmup that holds it for long must surface as an error, never as
    /// a request that hangs until the client gives up.
    async fn acquire_open_lock_bounded(
        &self,
        alias: &str,
    ) -> std::result::Result<tokio::sync::OwnedMutexGuard<()>, String> {
        let wait = Duration::from_secs(crate::constants::REPO_OPEN_WAIT_SECS);
        tokio::time::timeout(wait, self.open_lock(alias).lock_owned())
            .await
            .map_err(|_| {
                format!(
                    "Repository '{}' is still being opened (waited {}s) — retry shortly (startup symbol rebuilds may be saturating the machine; CSHARP_SCIP_CONCURRENCY or CODESEARCH_PHASE2_SYMBOL_REBUILD=0 relieves this)",
                    alias,
                    wait.as_secs()
                )
            })
    }

    /// Fast-path lookup: `Some(result)` when `alias` already has opened stores
    /// in the cache, `None` when a cold open is needed. Shared by the pre-lock
    /// fast path and the re-check after the single-flight acquire — identical
    /// semantics both times, including the Warm → Write transition on touch.
    fn try_cached_stores(
        &self,
        alias: &str,
        touch: bool,
    ) -> Option<std::result::Result<Arc<SharedStores>, String>> {
        let entry = self.repos.get(alias)?;
        if touch {
            self.touch_access(alias);
        }
        Some(match entry.value() {
            RepoState::Write { stores, .. } | RepoState::Readonly { stores } => Ok(stores.clone()),
            RepoState::Warm { stores } => {
                // Lazy FSW start: transition Warm → Write only on real query access.
                // Fan-out/candidate-detection callers pass touch=false and must not
                // trigger Warm → Write or start FSW.
                let stores = stores.clone();
                // While warmup's refresh runs, the FSW must not start: its own
                // refresh would race warmup's unsaved file meta, and its
                // indexing callback would clear warmup's marker.
                if !touch || self.is_indexing(alias) {
                    return Some(Ok(stores));
                }
                drop(entry); // release DashMap read guard before mutation

                // Only one caller should do the transition; use a compare-and-swap pattern.
                // Check if someone else already transitioned it.
                if let Some(mut mut_entry) = self.repos.get_mut(alias) {
                    if let RepoState::Write { stores, .. } = mut_entry.value() {
                        return Some(Ok(stores.clone()));
                    }
                    if let RepoState::Warm { stores } = mut_entry.value() {
                        let stores = stores.clone();
                        let path = {
                            let config = match self.config.read() {
                                Ok(c) => c,
                                Err(e) => return Some(Err(format!("Mutex poisoned: {}", e))),
                            };
                            match config.resolve(alias) {
                                Some(p) => p,
                                None => {
                                    return Some(Err(format!("Unknown alias '{}'", alias)));
                                }
                            }
                        };

                        // Start FSW in background for this repo
                        self.spawn_fsw_for_warm(alias, &path, stores.clone(), &mut mut_entry);
                        return Some(Ok(stores));
                    }
                    // Someone else transitioned it already
                    if let RepoState::Readonly { stores } = mut_entry.value() {
                        return Some(Ok(stores.clone()));
                    }
                    if let RepoState::Conflicted = mut_entry.value() {
                        return Some(Err(Self::conflicted_msg(alias)));
                    }
                }
                Ok(stores)
            }
            RepoState::Conflicted => Err(Self::conflicted_msg(alias)),
        })
    }

    /// Return a clone of the shared symbol indexer registry Arc.
    /// Used by MCP sessions (CodesearchService::new_for_serve) and
    /// HTTP reindex handler (trigger_symbol_rebuild) to reuse
    /// helper-detection cache instead of creating fresh instances per request.
    pub(crate) fn symbol_registry(&self) -> Arc<SymbolIndexerRegistry> {
        Arc::clone(&self.symbol_registry)
    }

    /// Return a clone of the shared, per-model embedding-service pool.
    /// Shared across MCP sessions AND REST handlers so each ONNX model is loaded
    /// once per serve instance (lazily on first semantic query) instead of being
    /// reloaded per request/session.
    pub(crate) fn embedding_pool(&self) -> Arc<crate::embed::EmbeddingServicePool> {
        Arc::clone(&self.embedding_pool)
    }

    /// One idle-reaper sweep: evict idle repos, reap finished index tasks,
    /// recover readonly fallbacks, spawn compacts, unload embedding models
    /// idle past their window and persist last-use times. Split from the
    /// reaper loop so the wiring is directly testable.
    pub(crate) async fn reaper_sweep(self: &Arc<Self>) {
        // Pick up external repos.json edits (an `index rm` that did not reach
        // this serve, a hand edit) even when no query comes: without this the
        // removed repo stays open — LMDB mmap plus the FSW task's watch handle
        // on the worktree — until its 30-minute idle eviction, and the
        // worktree cannot be deleted in between. The drain runs before the
        // idle eviction so a removed repo is released on the first sweep
        // after the edit, not on the idle clock.
        if let Err(e) = self.reload_if_changed() {
            warn!("reaper config reload failed: {e}");
        }
        // Take whichever removals the last reload observed — an earlier
        // caller may have consumed the mtime diff, so the pairs are parked
        // in the state rather than carried by the return value.
        let removed: Vec<(String, PathBuf)> = self
            .removed_repos_pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        // A parked pair can go stale: an alias removed by an external edit
        // and re-registered before this sweep must keep its live state (the
        // open entry and its in-flight build share one token) — drain only
        // what is still unregistered. The containing-watcher restart runs
        // for every pair either way: a container whose exclusion set was
        // built while the child was absent still needs the re-derived set.
        let still_gone: Vec<String> = removed
            .iter()
            .filter(|(alias, _)| {
                self.config
                    .read()
                    .map(|c| !c.repos.contains_key(alias))
                    .unwrap_or(true)
            })
            .map(|(a, _)| a.clone())
            .collect();
        self.drain_aliases(&still_gone).await;
        // The watchers of open repos that contained a removed root hold a
        // construction-time nested-root snapshot: recreate them so the set
        // matches the registry again. The restart's refresh re-walks the
        // now-unexcluded subtree, so the parent's index regains the content.
        for (alias, path) in &removed {
            self.restart_fsw_of_containing_repos(alias, path).await;
        }
        // Deferred restarts: containers that were mid-indexing on an earlier
        // sweep. The helper re-evaluates the guard and re-parks if needed.
        let restarts: Vec<(String, PathBuf)> = self
            .watcher_restarts_pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for (alias, path) in &restarts {
            self.restart_fsw_of_containing_repos(alias, path).await;
        }
        // Reconcile beyond the mtime-gated diff: a config edit landing inside
        // a cold open re-creates a ghost AFTER the reload consumed the mtime
        // (the open's insert into `repos` happens last), and the diff-based
        // drain above never sees it again. Draining every open entry the
        // config no longer registers makes the sweep independent of reload
        // timing. A poisoned config lock skips ONLY the reconcile — an empty
        // registered set here would drain every open repo.
        let ghosts: Vec<String> = match self.config.read() {
            Ok(c) => {
                let registered: std::collections::HashSet<String> =
                    c.repos.keys().cloned().collect();
                self.repos
                    .iter()
                    .map(|e| e.key().clone())
                    .filter(|a| !registered.contains(a))
                    .collect()
            }
            Err(_) => {
                warn!("reaper reconcile skipped: config lock poisoned");
                Vec::new()
            }
        };
        self.drain_aliases(&ghosts).await;
        let evicted = self.evict_idle_repos().await;
        self.sweep_index_tasks();
        self.recover_readonly_fallbacks();
        self.spawn_auto_compacts(&evicted).await;
        // Free ONNX sessions no query has touched lately; the next query for
        // an unloaded model reloads on demand. The unload runs on the blocking
        // pool: dropping an ONNX session can take seconds, and inline on this
        // async worker it stalled every task scheduled behind the reaper for
        // the teardown duration.
        let pool = self.embedding_pool();
        let unloaded = match tokio::task::spawn_blocking(move || {
            pool.unload_idle(crate::limits::embed_unload_idle())
        })
        .await
        {
            Ok(unloaded) => unloaded,
            Err(e) => {
                warn!("embedding unload task failed: {e}");
                Vec::new()
            }
        };
        for model in unloaded {
            info!(
                "🧠 Unloaded idle embedding model {model:?} \
                 (CODESEARCH_EMBED_UNLOAD_IDLE_SECS)"
            );
        }
        // Persist last-use times (unix-ms sidecar) so the next boot's phase-1
        // warmup orders most-recently-used first.
        self.persist_access_times();
    }

    /// Attach the serve-wide default embedding model (`codesearch serve --model`).
    ///
    /// Set once at startup, before the state is shared. `None` leaves the
    /// built-in default in place.
    pub(crate) fn with_default_model(
        mut self,
        model: Option<crate::embed::EmbeddingModel>,
    ) -> Self {
        self.default_model = model;
        self
    }

    /// The serve-wide default embedding model for newly created indexes, or
    /// `None` for the built-in default. See [`Self::with_default_model`].
    pub(crate) fn default_model(&self) -> Option<crate::embed::EmbeddingModel> {
        self.default_model
    }

    /// Resolve the embedding model an alias's index was built with.
    ///
    /// Returns `None` when the alias is unknown or its index has no
    /// `model_short_name` (unindexed / legacy), so callers can fall back to
    /// [`crate::embed::EmbeddingModel::default`]. This is the read side of the
    /// per-repo model contract: a query against `alias` MUST be embedded with
    /// the model returned here, or the vector search fails with a dimension
    /// mismatch (768-dim EmbeddingGemma index, 384-dim default query) or
    /// silently compares incomparable vector spaces.
    pub(crate) fn model_for_alias(&self, alias: &str) -> Option<crate::embed::EmbeddingModel> {
        let cfg = self.config_snapshot();
        let project_path = cfg.resolve(alias)?;
        crate::embed::EmbeddingModel::from_index_metadata(&project_path.join(DB_DIR_NAME))
    }

    /// Record that `alias` was queried with the built-in default because its
    /// index records no embedding model, returning `true` on the first call for
    /// that alias.
    ///
    /// An unrecorded model is unknowable, so the fallback warning is logged once
    /// per repo per serve lifetime rather than on every query — a busy hub would
    /// otherwise flood the log with the same line. The caller-facing response
    /// warning is not deduped: an agent should see the assumption on each answer.
    pub(crate) fn mark_legacy_model_warned(&self, alias: &str) -> bool {
        self.legacy_model_warned
            .insert(alias.to_string(), ())
            .is_none()
    }

    /// The latest precomputed status snapshot, or `None` before the first
    /// background pass completes. Read endpoints answer from this — never
    /// by measuring inline (the /status timeout fix).
    pub(crate) fn latest_status_snapshot(&self) -> Option<Arc<status_snapshot::StatusSnapshot>> {
        self.status_snapshot.get()
    }

    /// Return the instant when serve started, used to compute uptime.
    pub(crate) fn started_at(&self) -> std::time::Instant {
        self.started_at
    }

    /// Build a `CSharpRebuildNotifier` for the given repo `alias`.
    ///
    /// The notifier captures `Arc` clones of the two status maps so it can be sent
    /// into the file-watcher background task without holding a reference to `&self`.
    /// The watcher calls it with [`SymbolRebuildSignal::Started`] just before a
    /// rebuild runs (→ `Indexing`) and again with `Succeeded`/`Abandoned`/
    /// `Failed` when it finishes (→ `Ready`/`Partial`/`Error`), updating
    /// `csharp_index_status` / `csharp_index_error` — making both the
    /// in-progress and terminal states visible in the TUI and in `/status`
    /// without any extra polling.
    fn make_csharp_notifier(&self, alias: &str) -> CSharpRebuildNotifier {
        let status_map = Arc::clone(&self.csharp_index_status);
        let error_map = Arc::clone(&self.csharp_index_error);
        let alias_key = alias.to_string();
        Arc::new(move |signal: SymbolRebuildSignal| match signal {
            SymbolRebuildSignal::Started => {
                // Flip the C# indicator to "Indexing" for the duration of the
                // watcher-triggered rebuild, matching `trigger_symbol_rebuild`.
                status_map.insert(alias_key.clone(), CSharpIndexStatus::Indexing);
            }
            SymbolRebuildSignal::Succeeded { index_warnings } => {
                // Same contract as trigger_symbol_rebuild's success arm: a
                // rebuild that survived workspace failures is Partial (red
                // C#⚠) with the failures as the info detail — never green.
                let (status, detail) = csharp_success_outcome(&index_warnings);
                status_map.insert(alias_key.clone(), status);
                if let Some(detail) = detail {
                    error_map.insert(alias_key.clone(), detail);
                } else {
                    error_map.remove(&alias_key);
                }
            }
            SymbolRebuildSignal::Abandoned(msg) => {
                // Restore never finished within the retry cap: the previous
                // index stays live, so a warning (yellow C#⚠ + detail) —
                // never a red Error. Not Ready either: the index is stale.
                error_map.insert(alias_key.clone(), msg);
                status_map.insert(alias_key.clone(), CSharpIndexStatus::Partial);
            }
            SymbolRebuildSignal::Failed(msg) => {
                error_map.insert(alias_key.clone(), msg);
                status_map.insert(alias_key.clone(), CSharpIndexStatus::Error);
            }
        })
    }

    /// Build an `IndexingStatusCallback` for the given repo `alias`.
    ///
    /// The callback captures a clone of `active_reindexes` so it can be sent
    /// into the file-watcher background task. The watcher calls this closure to
    /// add/remove the [`IndexingOwner::Watcher`] marker around every refresh —
    /// branch-change refresh, text-batch flush, and symbol rebuild — making
    /// "Indexing" visible in the TUI status column. Owner-scoped on purpose:
    /// the completion half must not erase another flow's marker.
    fn make_indexing_status_callback(&self, alias: &str) -> IndexingStatusCallback {
        let reindexes = self.active_reindexes.clone();
        let last_active = self.indexing_last_active.clone();
        let windows = self.indexing_windows.clone();
        let max_age = self.indexing_timeout();
        let notify = self.indexing_notify.clone();
        let alias_key = alias.to_string();
        Arc::new(move |active: bool| {
            // Stamp on BOTH arms (every call): the hold must run from the
            // flush END, so the inactive call re-stamps after the work.
            last_active.insert(alias_key.clone(), Instant::now());
            {
                // The window guard stays held across the marker update: it
                // serialises overlapping begin/end calls for this alias, so
                // an end can never remove a begin's fresh marker. Nothing
                // else takes `active_reindexes` before this map.
                let mut w = windows.entry(alias_key.clone()).or_default();
                // A window older than the marker timeout has already lost
                // its marker (a `Watcher` marker is never renewed), so a
                // count that still includes it is a leaked begin — a flow
                // that panicked between its two calls. Drop the count with
                // it, or one leak keeps "Indexing" lit for the life of the
                // process.
                if w.open > 0 && w.oldest.is_some_and(|t| t.elapsed() >= max_age) {
                    *w = WatcherWindows::default();
                }
                if active {
                    if w.open == 0 {
                        w.oldest = Some(Instant::now());
                    }
                    w.open += 1;
                    reindexes
                        .entry(alias_key.clone())
                        .or_default()
                        .insert(IndexingOwner::Watcher, Instant::now());
                } else {
                    w.open = w.open.saturating_sub(1);
                    if w.open == 0 {
                        w.oldest = None;
                        if let Some(mut owners) = reindexes.get_mut(&alias_key) {
                            owners.remove(&IndexingOwner::Watcher);
                        }
                        // Atomic empty-cleanup (see end_indexing): a concurrent
                        // begin_indexing insert must never be erased by this remove.
                        reindexes.remove_if(&alias_key, |_, m| m.is_empty());
                    }
                }
            }
            // Freshness changed either way: release any /indexing?wait= poll.
            notify.notify_waiters();
        })
    }

    /// Mark `alias` as actively indexing for `owner`, returning `true` if the
    /// caller may proceed. Returns `false` when **any** owner holds a live
    /// marker (i.e. another indexing run is genuinely in progress) — in that
    /// case the caller should return HTTP 409. Stale markers from leaked
    /// tasks are dropped first, but a marker whose tracked task is still
    /// alive is never treated as stale: queued-behind-the-gate jobs can wait
    /// far past `MAX_INDEXING_SECS` without being leaks.
    ///
    /// This is the guard used by `reindex_handler`, `add_repo_handler`, and
    /// `spawn_force_reindex` to reject concurrent reindexes.
    fn begin_indexing(&self, alias: &str, owner: IndexingOwner) -> bool {
        let now = Instant::now();
        let max = self.indexing_timeout();
        // Liveness is read before locking the marker map so the two DashMaps
        // are never locked in a nested order.
        let task_live = self.index_task_is_live(alias);
        let mut owners = self.active_reindexes.entry(alias.to_string()).or_default();
        owners.retain(|owner, ts| {
            if now.duration_since(*ts) < max {
                return true;
            }
            if task_live && *owner == IndexingOwner::Reindex {
                // Not a leak: renew rather than drop, or a concurrent begin
                // could double-run the repo. Only the tracked index task
                // (Reindex) supplies liveness evidence; other owners' stale
                // markers are dropped as before.
                *ts = now;
                true
            } else {
                false
            }
        });
        let started = owners.is_empty();
        if started {
            owners.insert(owner, now);
        }
        drop(owners);
        if started {
            // The repo just became "indexing": wake /indexing?wait= callers.
            self.indexing_changed();
            return true;
        }
        // Genuinely in progress — reject.
        false
    }

    /// Remove `owner`'s indexing marker for `alias`. Called when that flow's
    /// background task finishes (success, error, or panic). Other owners'
    /// markers are untouched — the file-watcher's completion must not end a
    /// concurrent reindex's marker.
    fn end_indexing(&self, alias: &str, owner: IndexingOwner) {
        if let Some(mut owners) = self.active_reindexes.get_mut(alias) {
            owners.remove(&owner);
        }
        // Atomic empty-cleanup: the `remove_if` predicate+removal holds the
        // shard lock, so a `begin_indexing` that inserts a fresh marker
        // between the inner removal and this call keeps its marker.
        self.active_reindexes.remove_if(alias, |_, m| m.is_empty());
        // The repo may be settled now: wake /indexing?wait= callers, which
        // re-read the state and return.
        self.indexing_changed();
    }

    /// Wake every `GET /indexing?wait=` long-poll.
    ///
    /// Called after a marker is added or removed, never on a heartbeat
    /// renew (the answer "still indexing" has not changed). `notify_waiters`
    /// stores nothing, so a poll that has not registered yet simply reads the
    /// new state when it does.
    fn indexing_changed(&self) {
        self.indexing_notify.notify_waiters();
    }

    /// Live indexing progress for `alias`, from the in-process registry the
    /// indexing loops publish to. Registry reads are atomic loads keyed by a
    /// DashMap lookup — no store lock, no LMDB — so this is safe to call from
    /// any request path. Takes the caller's config snapshot so a handler
    /// answering for many repos resolves once, not per repo.
    pub(crate) fn indexing_progress_from(
        &self,
        config: &ReposConfig,
        alias: &str,
    ) -> Option<crate::index::progress::IndexProgressSnapshot> {
        let project_path = config.resolve(alias)?;
        crate::index::progress::snapshot(&project_path.join(DB_DIR_NAME))
    }

    /// Renew `owner`'s indexing marker for `alias` — the per-batch heartbeat a
    /// long refresh uses to stay alive past the stale-marker threshold
    /// (`is_indexing` would otherwise evict it mid-run and let the reaper and
    /// FSW race the live refresh). Upsert on purpose: if the marker was
    /// already evicted by a race, re-inserting still protects the remainder
    /// of the refresh.
    fn renew_indexing(&self, alias: &str, owner: IndexingOwner) {
        self.active_reindexes
            .entry(alias.to_string())
            .or_default()
            .insert(owner, Instant::now());
    }

    /// Refresh `owner`'s marker only while it still exists. Unlike
    /// [`Self::renew_indexing`] it never re-inserts, so a heartbeat tick that
    /// races `end_indexing` cannot resurrect a finished marker (which would
    /// block the reaper and every `begin_indexing` for a full timeout).
    fn refresh_indexing_if_held(&self, alias: &str, owner: IndexingOwner) {
        if let Some(mut owners) = self.active_reindexes.get_mut(alias) {
            if let Some(ts) = owners.get_mut(&owner) {
                *ts = Instant::now();
            }
        }
    }

    /// True iff an error chain indicates LMDB storage-format corruption —
    /// data written by an older storage-major (arroy/heed) that the current
    /// one refuses to read — rather than a transient or unrelated failure.
    fn is_lmdb_format_corruption(msg: &str) -> bool {
        let m = msg.to_ascii_lowercase();
        m.contains("mdb_bad_valsize")
            || m.contains("unsupported size of key")
            || m.contains("wrong dupfixed size")
    }

    /// Queue `alias` for a sequential wipe + force reindex after LMDB format
    /// corruption was detected. Deduplicates; spawns the single recovery
    /// worker on the first enqueue.
    /// Returns `false` when the wipe was refused because this process already
    /// wiped `alias` once (see [`Self::format_recovery_done`]).
    fn enqueue_format_recovery(self: &Arc<Self>, alias: &str) -> bool {
        if self.format_recovery_done.contains_key(alias) {
            return false;
        }
        {
            let mut queue = self
                .format_recovery_queue
                .lock()
                .expect("format_recovery_queue lock poisoned");
            if queue.iter().any(|a| a == alias) {
                return true;
            }
            queue.push_back(alias.to_string());
        }
        // Swap AFTER the push so the worker-exit path (which flips the flag
        // back to `false` while still holding the queue lock) can never race
        // us into a lost wake-up: either we observe `true` and the live
        // worker picks up the fresh entry, or we flip `false→true` and spawn.
        if !self
            .format_recovery_worker_started
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            let state = Arc::clone(self);
            tokio::spawn(state.format_recovery_worker());
        }
        true
    }

    /// Pops queued aliases and recovers them ONE AT A TIME until the queue
    /// runs dry, then exits (a later enqueue restarts a worker).
    async fn format_recovery_worker(self: Arc<Self>) {
        loop {
            let alias = {
                let mut queue = self
                    .format_recovery_queue
                    .lock()
                    .expect("format_recovery_queue lock poisoned");
                match queue.pop_front() {
                    Some(a) => a,
                    None => {
                        // Flip the flag while still holding the queue lock so
                        // a concurrent enqueue cannot interleave between the
                        // empty pop and the flag reset (lost wake-up).
                        self.format_recovery_worker_started
                            .store(false, std::sync::atomic::Ordering::Release);
                        return;
                    }
                }
            };
            if let Err(e) = self.recover_repo_format(&alias).await {
                tracing::error!("🔧 Format recovery failed for '{}': {}", alias, e);
            }
        }
    }

    /// Wipe + force reindex one repo whose on-disk storage was written by an
    /// older storage-major. Mirrors `remove_repo`'s eviction sequence (stop
    /// FSW → evict → await watcher/index shutdowns) but keeps the alias
    /// registered; then deletes the DB directory (bounded retry for transient
    /// Windows lock holders) and reuses the TUI force-reindex machinery — its
    /// `try_open_stores` path recreates fresh stores when the directory is
    /// gone, so the rebuild lands on the new arroy/heed formats.
    async fn recover_repo_format(self: &Arc<Self>, alias: &str) -> Result<(), String> {
        let project_path = {
            let config = self
                .config
                .read()
                .map_err(|_| "config lock poisoned".to_string())?;
            if config.repo_read_only.get(alias) == Some(&true) {
                return Err(format!(
                    "'{}' is marked read-only; rebuild its index on the owning writer",
                    alias
                ));
            }
            config
                .resolve(alias)
                .ok_or_else(|| format!("unknown alias '{}'", alias))?
        };
        let db_path = project_path.join(DB_DIR_NAME);

        // Evict in-memory holders so the LMDB env closes before the delete
        // (Windows refuses to delete mmap'd files). Same order as remove_repo.
        {
            let _stores = self.stop_fsw(alias);
        }
        self.repos.remove(alias);
        self.last_access.remove(alias);
        self.await_fsw_shutdown(alias).await;
        if !self.await_index_task(alias).await {
            // The task is still alive (typically parked in the uninterruptible
            // build_index). Wiping the DB dir from under it is unsafe — it can
            // wedge the task while it holds the store handles and the
            // process-wide job permit. Refuse and let the next corruption
            // detection retry once the task exits.
            return Err(format!(
                "in-flight indexing task for '{}' did not stop within the cooperative \
                 budget; refusing to wipe its DB dir",
                alias
            ));
        }

        // Release the process-lifetime shared env(s) under the DB dir before
        // the wipe — same reason as remove_repo's delete flow.
        crate::lmdb_registry::close_shared_envs_under(&db_path);

        let deadline =
            Instant::now() + Duration::from_secs(crate::constants::DB_DELETE_RETRY_BUDGET_SECS);
        let mut backoff_ms = crate::constants::DB_DELETE_RETRY_INITIAL_MS;
        loop {
            match std::fs::remove_dir_all(&db_path) {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound || !db_path.exists() => break,
                Err(e) if Self::is_db_locked_error(&e) && Instant::now() < deadline => {
                    tracing::debug!(
                        "Format recovery: DB dir for '{}' still locked, retrying: {}",
                        alias,
                        e
                    );
                    tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                    backoff_ms = (backoff_ms * 2).min(2_000);
                }
                Err(e) => {
                    return Err(format!(
                        "could not wipe {} after corruption: {}",
                        db_path.display(),
                        e
                    ))
                }
            }
        }
        // Recorded at the wipe, not at a successful rebuild: the one thing a
        // repeat must not do is wipe twice, whatever the rebuild's outcome.
        self.format_recovery_done.insert(alias.to_string(), ());
        tracing::info!(
            "🔧 Format recovery: wiped stale-format DB dir for '{}' — rebuilding",
            alias
        );

        match tui::spawn_force_reindex(alias.to_string(), self, false) {
            tui::ReindexLaunch::Started => {
                // Sequential guarantee: wait until this alias stops indexing
                // before the worker loop picks the next one. Poll — the
                // active-reindexes entry can go stale (MAX_INDEXING_SECS) on
                // very long rebuilds, so cap generously and surface a timeout
                // rather than hanging the whole recovery queue.
                let cap = self.indexing_timeout() * 8;
                let started = Instant::now();
                while self.is_indexing(alias) {
                    if started.elapsed() >= cap {
                        return Err(format!(
                            "rebuild for '{}' exceeded the {}s recovery cap",
                            alias,
                            cap.as_secs()
                        ));
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                self.confirm_rebuild_finished(alias)?;
                tracing::info!("🔧 Format recovery: rebuild complete for '{}'", alias);
                Ok(())
            }
            tui::ReindexLaunch::AlreadyRunning => {
                // A rebuild is already in flight for this alias; wait it out.
                // If it was a plain rebuild it may fail on the corrupt dir
                // again — the next rebuild trigger re-detects and re-queues.
                let cap = self.indexing_timeout() * 8;
                let started = Instant::now();
                while self.is_indexing(alias) {
                    if started.elapsed() >= cap {
                        return Err(format!(
                            "in-flight rebuild for '{}' exceeded the {}s recovery cap",
                            alias,
                            cap.as_secs()
                        ));
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                // No completion check here: the in-flight rebuild is not ours,
                // and a leftover `index_tasks` entry from an earlier cancelled
                // task would make `confirm_rebuild_finished` report a healthy
                // index as cancelled.
                Ok(())
            }
            tui::ReindexLaunch::Failed => Err(format!(
                "could not start the recovery rebuild for '{}' (see log)",
                alias
            )),
        }
    }

    /// Distinguish a rebuild that finished from one whose indexing marker was
    /// merely evicted as stale.
    ///
    /// The recovery wait loop polls [`Self::is_indexing`], which self-heals a
    /// leaked marker after [`MAX_INDEXING_SECS`] and (since the handle-leak
    /// fix) cancels the task behind it. Both look identical to the loop, so
    /// without this check a rebuild that was cancelled 28 minutes in still
    /// logged "rebuild complete" and the repo stayed empty until someone
    /// noticed. Reporting the failure lets the worker log it and leaves the
    /// repo to be re-queued by the next corruption detection.
    fn confirm_rebuild_finished(&self, alias: &str) -> Result<(), String> {
        let cancelled = self
            .index_tasks
            .get(alias)
            .is_some_and(|entry| entry.value().token.is_cancelled());
        if cancelled {
            return Err(format!(
                "rebuild for '{}' was cancelled before it completed (stale indexing marker); \
                 the index is left empty",
                alias
            ));
        }
        Ok(())
    }

    /// True when a tracked indexing task for `alias` has not finished.
    ///
    /// Live-task evidence overrides marker age: a task queued behind the
    /// process-wide job gate can wait far longer than `MAX_INDEXING_SECS`
    /// without being a leak, and treating it as one (evict marker + cancel)
    /// cancels healthy queued work whenever the backlog drains slower than the
    /// threshold.
    fn index_task_is_live(&self, alias: &str) -> bool {
        self.index_tasks
            .get(alias)
            .is_some_and(|entry| !entry.value().handle.is_finished())
    }

    /// Throttled gate for the "live task past the stale threshold" warning:
    /// true at most once per alias per five minutes.
    fn stale_warn_due(&self, alias: &str) -> bool {
        const WARN_EVERY: Duration = Duration::from_secs(300);
        let now = Instant::now();
        let due = match self.stale_live_warned.get_mut(alias) {
            Some(mut last) => {
                if now.duration_since(*last) < WARN_EVERY {
                    false
                } else {
                    *last = now;
                    true
                }
            }
            None => true,
        };
        if due {
            self.stale_live_warned.insert(alias.to_string(), now);
        }
        due
    }

    /// Returns `true` if `alias` is currently indexing for any owner.
    ///
    /// Markers older than [`MAX_INDEXING_SECS`] are aged out unless their
    /// owner carries liveness evidence: a `Reindex` marker backed by a live
    /// tracked index task is renewed instead. That keeps the self-healing
    /// behavior for panicked or crashed tasks while never cancelling
    /// live-but-slow work — a task queued on the process-wide job gate or a
    /// long `build_index` routinely exceeds the threshold, and a backlog of
    /// queued reindexes must drain instead of being cancelled as "leaked".
    ///
    /// Eviction runs under the shard's write lock (`get_mut` + `retain`), so a
    /// concurrent `begin_indexing`/`renew_indexing` that refreshed a marker in
    /// the meantime is never wrongly evicted: its timestamp is fresh when the
    /// predicate runs, or its insert lands before/after the atomic
    /// `remove_if` empty-cleanup (which holds the same shard lock across
    /// predicate + removal).
    pub(crate) fn is_indexing(&self, alias: &str) -> bool {
        let max = self.indexing_timeout();
        // Liveness is read before locking the marker map so the two DashMaps
        // are never locked in a nested order.
        let task_live = self.index_task_is_live(alias);
        let mut evicted: Vec<IndexingOwner> = Vec::new();
        let mut renewed: Vec<IndexingOwner> = Vec::new();
        let mut any_left = false;
        if let Some(mut owners) = self.active_reindexes.get_mut(alias) {
            let now = Instant::now();
            owners.retain(|owner, ts| {
                if now.duration_since(*ts) < max {
                    return true;
                }
                if task_live && *owner == IndexingOwner::Reindex {
                    *ts = now;
                    renewed.push(*owner);
                    true
                } else {
                    evicted.push(*owner);
                    false
                }
            });
            any_left = !owners.is_empty();
        }
        if !any_left {
            // Atomic empty-cleanup (see end_indexing): a begin_indexing that
            // raced this eviction keeps its fresh marker.
            self.active_reindexes.remove_if(alias, |_, m| m.is_empty());
        }
        if !renewed.is_empty() && self.stale_warn_due(alias) {
            tracing::warn!(
                "⏳ Indexing marker(s) for '{}' exceeded {}s but the tracked task is still \
                 live (queued on the job gate, or a long-running build) — renewing, not \
                 cancelling. Owners: {:?}",
                alias,
                max.as_secs(),
                renewed
            );
        }
        if !evicted.is_empty() {
            tracing::warn!(
                "🧹 Evicted stale indexing marker(s) for '{}' (older than {}s, owners \
                 {:?}) — no tracked task is alive; reaping",
                alias,
                max.as_secs(),
                evicted
            );
            self.reap_finished_index_task(alias);
            // The answer just became stale=false for a /indexing?wait= poll.
            self.indexing_changed();
        }
        any_left
    }

    /// Whether the only live indexing marker for `alias` is a `Warmup` one —
    /// the phase-1 startup refresh, which converges text only and never runs
    /// the drift check. The wake sweep must not drop a pending branch-switch
    /// wake behind it (todo #329): the symbol convergence would be lost until
    /// the next call. Read-only: no marker eviction (call `is_indexing` for
    /// the evicting variant).
    pub(crate) fn warmup_only_indexing(&self, alias: &str) -> bool {
        match self.active_reindexes.get(alias) {
            Some(owners) if !owners.is_empty() => {
                owners.iter().all(|(o, _)| *o == IndexingOwner::Warmup)
            }
            _ => false,
        }
    }

    /// Any TEXT-indexing owner (warmup, watcher, reindex) holds a marker for
    /// `alias`. Only these flows rewrite the text index, so only these own
    /// the general "Indexing" status; a symbol-only marker keeps the repo on
    /// its resting state and drives the language columns instead.
    ///
    /// Read-only by design: call after [`Self::is_indexing`], which evicts
    /// stale markers, so a dead marker cannot light the status here.
    fn has_text_indexing_marker(&self, alias: &str) -> bool {
        self.active_reindexes
            .get(alias)
            .map(|owners| owners.keys().any(|o| *o != IndexingOwner::Symbol))
            .unwrap_or(false)
    }

    /// A symbol (SCIP) rebuild holds its marker for `alias` — drives the
    /// C#/TS columns, never the general status.
    fn has_symbol_indexing_marker(&self, alias: &str) -> bool {
        self.active_reindexes
            .get(alias)
            .map(|owners| owners.contains_key(&IndexingOwner::Symbol))
            .unwrap_or(false)
    }

    /// Reap the tracked index task for `alias` once its handle has finished.
    ///
    /// Called after stale markers are evicted (there is no live task by
    /// definition) and from the periodic [`Self::sweep_index_tasks`]. A
    /// running task is never cancelled here, however old its marker: only
    /// [`Self::remove_repo`] cancels, and only for its own alias.
    fn reap_finished_index_task(&self, alias: &str) {
        let Some(entry) = self.index_tasks.get(alias) else {
            return;
        };
        if !entry.value().handle.is_finished() {
            return;
        }
        let db_path = entry.value().db_path.clone();
        drop(entry);
        if self
            .index_tasks
            .remove_if(alias, |_, v| v.handle.is_finished())
            .is_some()
        {
            self.stale_live_warned.remove(alias);
            // A finished task that left markers behind panicked or errored
            // without `end_indexing`; with no task left they are stale state.
            // Only the Reindex owner belongs to the index task — the other
            // owners (Warmup, Watcher, Symbol) manage their own lifecycle.
            if !self.index_tasks.contains_key(alias) {
                if let Some(mut owners) = self.active_reindexes.get_mut(alias) {
                    owners.remove(&IndexingOwner::Reindex);
                }
                self.active_reindexes.remove_if(alias, |_, m| m.is_empty());
                self.indexing_changed();
            }
            // Covers the removed-mid-build case where the task exited via a
            // path that never reached its post-build self-clean.
            self.self_clean_if_unregistered(alias, &db_path);
        }
    }

    /// Periodic sweep of tracked index tasks (runs on the idle-reaper tick).
    ///
    /// Finishes what cooperative removal could not: reaps entries whose tasks
    /// finally exited (clearing leftover markers and deleting a removed
    /// repo's DB directory), re-asserts cancellation for tasks whose repo is
    /// gone, and loudly reports tasks alive far past the stale threshold —
    /// the wedge signal an operator needs. Live tasks are never cancelled
    /// here.
    fn sweep_index_tasks(&self) {
        let entries: Vec<(String, bool, Duration)> = self
            .index_tasks
            .iter()
            .map(|e| {
                let v = e.value();
                (
                    e.key().clone(),
                    v.handle.is_finished(),
                    v.started_at.elapsed(),
                )
            })
            .collect();
        let max = self.indexing_timeout();
        for (alias, finished, age) in entries {
            if finished {
                self.reap_finished_index_task(&alias);
                continue;
            }
            let registered = self
                .config
                .read()
                .map(|c| c.resolve(&alias).is_some())
                .unwrap_or(true);
            if !registered {
                // A removed alias's task has no reason to keep going. The
                // token was cancelled by remove_repo; re-assert it
                // (idempotent, cooperative) so the entry can be reaped at its
                // next cancellation point.
                if let Some(entry) = self.index_tasks.get(&alias) {
                    if !entry.value().token.is_cancelled() {
                        entry.value().token.cancel();
                        tracing::warn!(
                            "🧹 Index task for removed repo '{}' is still live — \
                             cancellation re-asserted",
                            alias
                        );
                    }
                }
                continue;
            }
            if age > max && self.stale_warn_due(&alias) {
                tracing::warn!(
                    "⏳ Index task for '{}' has been live for {}s with no completion — \
                     possible wedge; it stays tracked and will be reaped when it exits",
                    alias,
                    age.as_secs()
                );
            }
        }
    }

    /// Returns the configured maximum indexing duration, honouring the
    /// `CODESEARCH_MAX_INDEXING_SECS` env override (falls back to
    /// [`MAX_INDEXING_SECS`]).
    fn indexing_timeout(&self) -> Duration {
        std::env::var(MAX_INDEXING_SECS_ENV)
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&secs: &u64| secs > 0)
            .map(Duration::from_secs)
            .unwrap_or_else(|| Duration::from_secs(MAX_INDEXING_SECS))
    }

    fn now_unix_secs() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
    }

    fn now_unix_millis() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    /// How long the phase-2 wave must still park before starting its next
    /// compile, given the most recent real tool call. `None` = go ahead.
    ///
    /// Foreground priority (card #291): a search on a not-yet-opened repo
    /// must win against the wave — with every core busy compiling, its 20s
    /// open deadline expires before the open finishes. Parks until the
    /// machine has seen no genuine tool call for 30s (`most_recent_tool_call`
    /// ignores health probes and keep-warm pings, so only real queries gate
    /// the wave).
    fn foreground_park_remaining(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        const QUIET_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);
        self.most_recent_tool_call().and_then(|last| {
            let quiet_for = now.checked_duration_since(last).unwrap_or_default();
            Some(QUIET_WINDOW.saturating_sub(quiet_for)).filter(|w| !w.is_zero())
        })
    }

    /// Park until [`Self::foreground_park_remaining`] reports quiet.
    async fn wait_for_foreground_quiet(&self) {
        const POLL: std::time::Duration = std::time::Duration::from_secs(5);
        while let Some(wait) = self.foreground_park_remaining(std::time::Instant::now()) {
            tokio::time::sleep(wait.min(POLL)).await;
        }
    }

    fn has_solution_file(repo_path: &Path) -> bool {
        std::fs::read_dir(repo_path)
            .ok()
            .into_iter()
            .flat_map(|it| it.flatten())
            .any(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("sln"))
    }

    fn bootstrap_last_changed(repo_path: &Path) -> Option<i64> {
        if repo_path.join(".git").exists() {
            if let Ok(out) = std::process::Command::new("git")
                .arg("-C")
                .arg(repo_path)
                .arg("log")
                .arg("-1")
                .arg("--format=%ct")
                .arg("HEAD")
                .output()
            {
                if out.status.success() {
                    if let Ok(ts) = String::from_utf8_lossy(&out.stdout).trim().parse::<i64>() {
                        return Some(ts);
                    }
                }
            }
        }

        Self::bootstrap_last_changed_via_fs(repo_path)
    }

    fn bootstrap_last_changed_via_fs(repo_path: &Path) -> Option<i64> {
        fn is_ignored_dir(name: &str) -> bool {
            matches!(
                name,
                "bin" | "obj" | "node_modules" | ".git" | ".codesearch.db"
            )
        }
        fn is_candidate(path: &Path) -> bool {
            matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("sln" | "csproj" | "cs")
            )
        }

        let mut stack = vec![repo_path.to_path_buf()];
        let mut scanned = 0usize;
        let mut best: Option<i64> = None;

        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if scanned >= 10_000 {
                    return best;
                }
                scanned += 1;

                let path = entry.path();
                if path.is_dir() {
                    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                        if is_ignored_dir(name) {
                            continue;
                        }
                    }
                    stack.push(path);
                    continue;
                }

                if !is_candidate(&path) {
                    continue;
                }
                let Ok(meta) = std::fs::metadata(&path) else {
                    continue;
                };
                let Ok(modified) = meta.modified() else {
                    continue;
                };
                let secs = modified
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64;
                best = Some(best.map_or(secs, |b| b.max(secs)));
            }
        }

        best
    }

    /// Evaluates whether a C# SCIP rebuild is needed and why.
    ///
    /// Always bootstraps `last_changed_unix` when missing — even for repos
    /// that have no index yet — so phase-2 can sort *all* candidates by
    /// recency. Without this, every first-build candidate has
    /// `last_changed_unix = 0`, making `candidates.sort_by(last_changed)`
    /// effectively a no-op and the actual processing order dictated by
    /// HashMap iteration of `config.repos`. That's why a stale repo could
    /// land first instead of the most-recently-touched one.
    fn evaluate_csharp_rebuild(
        self: &Arc<Self>,
        alias: &str,
        repo_path: &Path,
        db_path: &Path,
    ) -> RebuildDecision {
        if !Self::has_solution_file(repo_path) {
            return RebuildDecision::NoSolutionFile;
        }

        let Some(indexer) = self.symbol_registry.get(LANG_CSHARP) else {
            return RebuildDecision::HelperUnavailable;
        };
        if !indexer.is_available() {
            return RebuildDecision::HelperUnavailable;
        }

        let status = self
            .csharp_index_status
            .get(alias)
            .map(|e| *e.value())
            .unwrap_or(CSharpIndexStatus::None);
        if matches!(status, CSharpIndexStatus::Indexing) {
            return RebuildDecision::AlreadyInFlight;
        }

        // Bootstrap last_changed_unix UP FRONT (before the has_index branch),
        // so the sort key is meaningful for both first-builds and refreshes.
        //
        // IMPORTANT: bootstrap_last_changed spawns a git subprocess and walks
        // the filesystem (≤10,000 entries). Running that work while holding the
        // config write-lock would block every concurrent config.read() call for
        // the duration of the scan. Fix: check whether bootstrapping is needed
        // under a *read* lock, perform the slow I/O outside any lock, then take
        // the write lock only for the brief config update.
        let needs_bootstrap = {
            let cfg = match self.config.read() {
                Ok(c) => c,
                Err(_) => return RebuildDecision::ConfigPoisoned,
            };
            cfg.meta(alias).last_changed_unix.is_none()
        };
        // Slow git/fs work runs here — no lock held.
        let bootstrapped_ts = if needs_bootstrap {
            Self::bootstrap_last_changed(repo_path).or_else(|| Some(Self::now_unix_secs()))
        } else {
            None
        };

        let (last_changed, last_scip, touched_bootstrap) = {
            let mut cfg = match self.config.write() {
                Ok(c) => c,
                Err(_) => return RebuildDecision::ConfigPoisoned,
            };
            let mut meta = cfg.meta(alias);
            let mut touched = false;
            if meta.last_changed_unix.is_none() {
                // Another task may have bootstrapped between our read and write;
                // the double-check here is intentional (TOCTOU-safe via the write lock).
                meta.last_changed_unix = bootstrapped_ts;
                if let Some(ts) = meta.last_changed_unix {
                    touched = cfg.touch_last_changed(alias, ts);
                }
            }
            (
                meta.last_changed_unix.unwrap_or(0),
                meta.last_scip_indexed_unix.unwrap_or(0),
                touched,
            )
        };

        if touched_bootstrap {
            self.schedule_persist_repos_config();
        }

        if !indexer.has_index(db_path) {
            return RebuildDecision::NoIndex;
        }

        // Fresh-by-timestamp is not correct: an index built by an older
        // binary predates both the warning capture and the helper's
        // load-behaviour fixes (the deployed binary must never serve an
        // index it did not produce), and an index built WITH surviving
        // workspace failures carries those warnings in its meta. Both
        // rebuild automatically — the version path on every binary change,
        // the degraded path once per serve process so a still-broken
        // environment cannot loop; the next serve start retries once.
        if !indexer.index_matches_builder(db_path) {
            return RebuildDecision::ChangedSinceLastBuild;
        }
        if !indexer.index_warnings(db_path).is_empty()
            && self.degraded_rebuild_attempted.insert(alias.to_string())
        {
            return RebuildDecision::ChangedSinceLastBuild;
        }

        if last_changed > last_scip {
            RebuildDecision::ChangedSinceLastBuild
        } else {
            RebuildDecision::Fresh
        }
    }

    /// Claim the `(alias, language)` symbol-rebuild slot. Returns `false`
    /// when a fresh claim exists (a rebuild is genuinely running); a claim
    /// older than the indexing timeout is taken over (leaked by a crashed
    /// task, same self-heal as [`Self::begin_indexing`]).
    fn begin_symbol_rebuild(&self, alias: &str, lang: &str) -> bool {
        let now = std::time::Instant::now();
        let max = self.indexing_timeout();
        let key = format!("{lang}:{alias}");
        match self.symbol_rebuild_in_flight.entry(key) {
            dashmap::mapref::entry::Entry::Occupied(mut occupied) => {
                if now.duration_since(*occupied.get()) < max {
                    return false;
                }
                *occupied.get_mut() = now;
                true
            }
            dashmap::mapref::entry::Entry::Vacant(vacant) => {
                vacant.insert(now);
                true
            }
        }
    }

    /// Release the `(alias, language)` symbol-rebuild slot claimed by
    /// [`Self::begin_symbol_rebuild`].
    fn end_symbol_rebuild(&self, alias: &str, lang: &str) {
        self.symbol_rebuild_in_flight
            .remove(&format!("{lang}:{alias}"));
    }

    /// Whether an `(alias, language)` symbol rebuild is genuinely running —
    /// a fresh slot claim, the inverse of `begin`'s takeover rule.
    fn symbol_rebuild_running(&self, alias: &str, lang: &str) -> bool {
        self.symbol_rebuild_in_flight
            .get(&format!("{lang}:{alias}"))
            .is_some_and(|ts| ts.value().elapsed() < self.indexing_timeout())
    }

    /// Blocking single-language refresh behind the `refresh_symbol_index`
    /// MCP tool. The alias is re-resolved from config like the self-heal —
    /// remote-mounted projects are never refreshed locally. Fresh is a
    /// no-op (checked BEFORE helper availability: a current index needs no
    /// helper). The rebuild runs in a detached task so a timeout leaves its
    /// marker + in-flight slot held by the still-running pass; an immediate
    /// retry sees `Busy` instead of interleaving LMDB writes.
    pub(crate) async fn refresh_symbol_index(
        self: &Arc<Self>,
        alias: &str,
        lang: &str,
        timeout_secs: u64,
    ) -> SymbolRefreshOutcome {
        let Some(path) = self.config.read().ok().and_then(|c| c.resolve(alias)) else {
            return SymbolRefreshOutcome::Failed {
                error: format!("Unknown alias '{alias}'"),
            };
        };
        if !path.exists() {
            return SymbolRefreshOutcome::Failed {
                error: format!(
                    "Project path for '{alias}' does not exist: {}",
                    path.display()
                ),
            };
        }
        let db_path = path.join(DB_DIR_NAME);
        let Some(indexer) = self.symbol_registry.get(lang) else {
            return SymbolRefreshOutcome::Failed {
                error: format!("No symbol indexer registered for '{lang}'"),
            };
        };
        if !indexer.applies_to(&path) {
            return SymbolRefreshOutcome::NotApplicable {
                hint: indexer.applicability_hint().to_string(),
            };
        }

        // Fresh check — meta and git reads are blocking, off the runtime.
        // The closure owns a registry clone: `Registry::get` returns a
        // borrowed `&dyn SymbolIndexer`, and `spawn_blocking` demands
        // 'static.
        let (head, indexed, has_idx, degraded) = {
            let reg = self.symbol_registry.clone();
            let l = lang.to_string();
            let p = path.clone();
            let d = db_path.clone();
            tokio::task::spawn_blocking(move || match reg.get(&l) {
                Some(ix) => (
                    crate::symbols::current_git_head(&p),
                    ix.index_head_sha(&d),
                    ix.has_index(&d),
                    // A degraded-restore record must survive while the
                    // feed is dead (todo #377): the watcher ignores obj/,
                    // so at the same HEAD nothing else would ever trigger
                    // the rebuild that re-observes the restore state.
                    ix.restore_degraded(&d).is_some(),
                ),
                None => (None, None, false, false),
            })
            .await
            .unwrap_or((None, None, false, false))
        };
        if crate::symbols::fresh_shortcut(has_idx, indexed.clone(), head.clone(), degraded) {
            if let Some(sha) = indexed {
                return SymbolRefreshOutcome::Fresh {
                    index_head_sha: sha,
                };
            }
        }
        if !indexer.is_available() {
            return SymbolRefreshOutcome::HelperMissing {
                hint: indexer.applicability_hint().to_string(),
            };
        }
        if self.symbol_rebuild_running(alias, lang) {
            return SymbolRefreshOutcome::Busy;
        }

        let (tx, rx) =
            tokio::sync::oneshot::channel::<Option<Result<RebuildSummary, anyhow::Error>>>();
        let st = Arc::clone(self);
        let a = alias.to_string();
        let l = lang.to_string();
        let p = path.clone();
        let d = db_path.clone();
        tokio::spawn(async move {
            // The slot claim happens INSIDE trigger_symbol_rebuild, after
            // this task starts — the pre-spawn `symbol_rebuild_running`
            // check above cannot close the concurrent-start window. The
            // Option closes it: a refused claim (the only skip reason left
            // here — applicability was already checked) answers `busy`
            // instead of misreading the untouched index as a failure.
            let outcome = trigger_symbol_rebuild(&a, &p, &d, &st, &l).await;
            let _ = tx.send(outcome);
        });
        let started = std::time::Instant::now();
        if timeout_secs == 0 {
            match rx.await {
                Ok(None) => return SymbolRefreshOutcome::Busy,
                Ok(Some(Err(e))) => {
                    return SymbolRefreshOutcome::Failed {
                        error: format!("{e:#}"),
                    }
                }
                _ => {}
            }
        } else {
            match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), rx).await {
                // Elapsed: the caller abandons the WAIT; the pass keeps
                // running detached holding the slot.
                Err(_) => return SymbolRefreshOutcome::TimedOut { timeout_secs },
                Ok(Ok(None)) => return SymbolRefreshOutcome::Busy,
                // The pass ran and failed. The previous index can still be at
                // HEAD, so the sha-only verify below would pose it as a
                // rebuild — the pass result is the honest answer.
                Ok(Ok(Some(Err(e)))) => {
                    return SymbolRefreshOutcome::Failed {
                        error: format!("{e:#}"),
                    }
                }
                // Ran and succeeded, or a dropped sender (task panicked):
                // fall through — the verify below reports what the index
                // actually says.
                _ => {}
            }
        }
        let duration_ms = started.elapsed().as_millis() as u64;

        // The pass is fire-and-forget by design; the truth lives in the
        // index. Success means the recorded sha now equals HEAD — anything
        // else is a failed/skipped pass and says so instead of posing as a
        // refresh.
        let (new_sha, warnings) = {
            let reg = self.symbol_registry.clone();
            let l = lang.to_string();
            let d = db_path.clone();
            tokio::task::spawn_blocking(move || match reg.get(&l) {
                Some(ix) => (ix.index_head_sha(&d), ix.index_warnings(&d)),
                None => (None, Vec::new()),
            })
            .await
            .unwrap_or((None, Vec::new()))
        };
        match (new_sha, head) {
            (Some(sha), Some(head)) if sha == head => SymbolRefreshOutcome::Rebuilt {
                index_head_sha: sha,
                duration_ms,
                warnings,
            },
            (Some(sha), head) => SymbolRefreshOutcome::Failed {
                error: format!(
                    "rebuild finished but the index is at '{sha}', HEAD is {} — the helper \
                     likely failed; see serve logs",
                    head.as_deref().unwrap_or("<unknown>")
                ),
            },
            (None, _) => SymbolRefreshOutcome::Failed {
                error: "rebuild finished but recorded no head sha — see serve logs".to_string(),
            },
        }
    }

    /// Generic per-language rebuild gate. C# keeps its dedicated evaluator
    /// (last_scip/last_changed bookkeeping, TUI status map); every other
    /// language rebuilds only a *missing* index — drift stays
    /// watcher/branch-change driven, mirroring the deliberate no-thrash
    /// policy documented on `SymbolIndexer::index_head_sha`.
    fn evaluate_symbol_rebuild(
        self: &Arc<Self>,
        lang: &str,
        alias: &str,
        repo_path: &Path,
        db_path: &Path,
    ) -> RebuildDecision {
        if lang.eq_ignore_ascii_case(LANG_CSHARP) {
            return self.evaluate_csharp_rebuild(alias, repo_path, db_path);
        }
        let Some(indexer) = self.symbol_registry.get(lang) else {
            return RebuildDecision::HelperUnavailable;
        };
        // Applicability before availability: the entrypoint check is cheap and
        // deterministic (mirrors `evaluate_csharp_rebuild`'s .sln-first order),
        // while helper availability depends on the machine.
        if !indexer.applies_to(repo_path) {
            return RebuildDecision::NotApplicable;
        }
        if !indexer.is_available() {
            return RebuildDecision::HelperUnavailable;
        }
        if !self.begin_symbol_rebuild(alias, lang) {
            return RebuildDecision::AlreadyInFlight;
        }
        self.end_symbol_rebuild(alias, lang);
        if !indexer.has_index(db_path) {
            return RebuildDecision::NoIndex;
        }
        RebuildDecision::Fresh
    }

    pub(crate) fn schedule_persist_repos_config(self: &Arc<Self>) {
        let deadline = Self::now_unix_millis() + (PERSIST_DEBOUNCE_SECS * 1000);
        self.persist_deadline_unix_ms
            .store(deadline, Ordering::Relaxed);

        if self
            .persist_worker_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let state = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let deadline = state.persist_deadline_unix_ms.load(Ordering::Relaxed);
                if deadline == 0 {
                    continue;
                }
                let now = Self::now_unix_millis();
                if now < deadline {
                    continue;
                }

                state.run_persist_pass().await;

                state.persist_deadline_unix_ms.store(0, Ordering::Relaxed);
                state.persist_worker_started.store(false, Ordering::Release);

                // Avoid race where a schedule landed between save() and worker stop.
                let pending = state.persist_deadline_unix_ms.load(Ordering::Acquire);
                if pending > Self::now_unix_millis()
                    && state
                        .persist_worker_started
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    continue;
                }
                break;
            }
        });
    }

    /// One debounced-write pass over the in-memory repos config.
    ///
    /// The snapshot clone and the file write deliberately happen WITHOUT the
    /// config lock (the write is blocking I/O), so a registration landing in
    /// between exists only in memory while the stale snapshot lands on disk —
    /// a lost update. `persist_config` adopting its own mtime already keeps
    /// readers from clobbering memory with that stale file; this pass then
    /// re-verifies memory against the persisted snapshot and rewrites until
    /// they agree, so the disk converges too. Bounded: under a continuous
    /// stream of mutations it gives up after a few passes and the next
    /// scheduled pass picks up whatever remained.
    async fn run_persist_pass(self: &Arc<Self>) {
        const MAX_DIVERGENT_PASSES: usize = 5;
        for attempt in 1..=MAX_DIVERGENT_PASSES {
            let cfg = match self.config.read() {
                Ok(c) => c.clone(),
                Err(e) => {
                    tracing::warn!("repos persist skipped: config lock poisoned: {}", e);
                    return;
                }
            };
            // Route through persist_config so the override path is honored
            // (keeps the metadata-persist worker hermetic in tests; identical
            // to cfg.save() in production where the override is None).
            let state_pass = self.clone();
            // Clone for the blocking write: `cfg` itself stays here for the
            // post-write divergence check below.
            let snapshot = cfg.clone();
            let save_res =
                tokio::task::spawn_blocking(move || state_pass.persist_config(&snapshot)).await;
            match save_res {
                Ok(Ok(())) => tracing::debug!("repos.json metadata persisted"),
                Ok(Err(e)) => {
                    tracing::warn!("repos persist failed: {}", e);
                    return;
                }
                Err(e) => {
                    tracing::warn!("repos persist task join failed: {}", e);
                    return;
                }
            }
            let diverged = match self.config.read() {
                Ok(current) => *current != cfg,
                // A poisoned lock says nothing about divergence; don't spin.
                Err(_) => false,
            };
            if !diverged {
                return;
            }
            tracing::warn!(
                "repos.json diverged from memory during persist (pass {attempt}); rewriting"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tracing::warn!(
            "repos persist gave up after {MAX_DIVERGENT_PASSES} divergent passes; \
             the next scheduled pass will rewrite"
        );
    }

    /// True when `path` exists but its ONLY content is the database
    /// directory — the leftover shell a worktree removal leaves behind when
    /// the deletion stops at the LMDB files a live hub still holds. Such a
    /// directory has no indexable content: the repo is gone, only its locks
    /// and index bytes remain. A registered-but-never-opened directory has
    /// NO db dir and does not match; an in-flight build (which creates the
    /// db dir early) is excluded by the caller's `is_indexing` guard.
    /// Degenerate corner: a registered repo whose sources were deleted by
    /// hand reads as a shell and is reclaimed — re-registering rebuilds it.
    fn is_db_only_shell(path: &std::path::Path) -> bool {
        let Ok(entries) = std::fs::read_dir(path) else {
            return false;
        };
        let mut has_db = false;
        for entry in entries.flatten() {
            if entry.file_name() == DB_DIR_NAME {
                // A db FILE is not the index layout; only the dir counts.
                if !entry.path().is_dir() {
                    return false;
                }
                has_db = true;
            } else {
                return false;
            }
        }
        has_db
    }

    /// Reconcile registered repo paths against the filesystem.
    ///
    /// For each alias whose stored path no longer exists (folder renamed/moved,
    /// or a worktree deleted while the hub keeps running), attempt a best-effort
    /// git-identity relocation. What cannot be relocated is unregistered, its
    /// in-memory state evicted, and `repos.json` rewritten. A second stale
    /// class is the leftover SHELL: a directory reduced to nothing but its
    /// `.codesearch.db` because the tree deletion stopped at the files the
    /// hub's LMDB envs still held — the path "exists", so the prune above
    /// would keep the alias forever. Both classes then release the shared
    /// LMDB envs (the strong cache would otherwise pin the env — and the
    /// Windows file locks — for the process lifetime) and finish the
    /// interrupted deletion of the leftover db dir, so `wt remove`/Explorer
    /// can finally complete.
    /// Boot warmup has its own prune, but a long-lived serve never reboots —
    /// without this pass a deleted worktree ghosted `status kind=projects`
    /// forever. Explicit manual cleanup remains available via `codesearch
    /// index prune`.
    pub(crate) fn reconcile_all_paths(&self) {
        let aliases = self.aliases();
        if aliases.is_empty() {
            return;
        }

        let removed = {
            let mut config = match self.config.write() {
                Ok(c) => c,
                Err(e) => {
                    warn!("reconcile: config lock poisoned: {}", e);
                    return;
                }
            };

            let (relocated, mut removed) = config.prune_stale();

            for (alias, new_path) in &relocated {
                info!("reconcile: relocated '{}' → {}", alias, new_path.display());
            }
            for (alias, stale_path) in &removed {
                info!(
                    "reconcile: unregistered stale '{}' (path no longer exists: {})",
                    alias,
                    stale_path.display()
                );
            }

            // Leftover shells: detect and reclaim. `is_indexing` skips an
            // in-flight build, whose fresh db dir would read as a shell; it
            // reads no config state, so it is safe under this write guard.
            for alias in &aliases {
                if removed.iter().any(|(a, _)| a == alias) {
                    continue;
                }
                let Some(path) = config.resolve(alias) else {
                    continue;
                };
                if !Self::is_db_only_shell(&path) || self.is_indexing(alias) {
                    continue;
                }
                if config.unregister_alias(alias) {
                    info!(
                        "reconcile: reclaiming leftover shell '{}' (only content is the db dir: {})",
                        alias,
                        path.display()
                    );
                    removed.push((alias.clone(), path));
                }
            }

            for (alias, _) in &removed {
                // Same eviction shape as reload_if_changed: fire the Write task's
                // cancel token while removing its RepoState, then detach the FSW
                // handle so a draining task never races the config swap. The
                // eviction drops the stores env synchronously (the store's
                // `TrackedEnv` closes on the last `Arc` drop), unlocking the
                // main db files; the shared SCIP env is released below.
                if let Some((_, RepoState::Write { cancel_token, .. })) = self.repos.remove(alias) {
                    cancel_token.cancel();
                }
                self.last_access.remove(alias);
                self.fsw_tasks.remove(alias);
            }

            if !relocated.is_empty() || !removed.is_empty() {
                if let Err(e) = self.persist_config(&config) {
                    warn!("reconcile: failed to persist reconciled registry: {}", e);
                }
            }
            removed
        };

        // Release shared envs whose directory vanished (the path-gone class
        // above, or stale cache entries from earlier unregister paths):
        // `close_shared_envs_under` cannot reach those — it canonicalizes the
        // caller's path and `safe_canonicalize` fails on a vanished one.
        let swept = crate::lmdb_registry::close_vanished_shared_envs();
        if !swept.is_empty() {
            info!(
                "reconcile: released {} vanished shared LMDB env(s)",
                swept.len()
            );
        }

        // Finish the interrupted deletion. The path-gone class's db dir is
        // already gone (no-op); a shell's locks were just released. Removing
        // the parent only succeeds once it is empty — never anyone's content.
        for (alias, stale_path) in &removed {
            Self::remove_orphaned_db_dir(alias, &stale_path.join(DB_DIR_NAME));
            let _ = std::fs::remove_dir(stale_path);
        }
    }

    /// Register worktrees of registered repos that no alias covers.
    ///
    /// The post-checkout hook is fire-and-forget: a `git worktree add` whose
    /// POST lands while the hub is down (restart window, dead port) leaves
    /// no registration and no trace. This pass lists the worktrees of every
    /// registered repo and routes the uncovered ones through the ordinary
    /// add-repo path, so the throwaway guards, the tombstone refusal and
    /// the index build behave exactly as if the hook had fired.
    ///
    /// Throttled to [`crate::constants::WORKTREE_DISCOVERY_INTERVAL_SECS`]:
    /// the status refresher calls this on its own sub-10s cadence and each
    /// pass spawns one `git worktree list` per registered repo. To keep a
    /// worktree out on purpose, `index rm --forget` it — a plain `index rm`
    /// returns on the next pass, exactly as it would on that worktree's
    /// next checkout.
    pub(crate) async fn discover_worktrees(self: &Arc<Self>) {
        let mut last_run = self.worktree_discovery.lock().await;
        let now = Self::unix_now_ms();
        if !worktree_discovery_due(*last_run, now) {
            return;
        }
        *last_run = now;

        let registered: Vec<PathBuf> = {
            let _ = self.reload_if_changed();
            match self.config.read() {
                Ok(c) => c.repos.values().filter(|p| p.is_dir()).cloned().collect(),
                Err(_) => return,
            }
        };

        // One `git worktree list` per registered repo on the blocking pool.
        // The same clone listed from its main and from each registered
        // worktree yields the same paths; the candidate filter dedupes.
        let listed = match tokio::task::spawn_blocking(move || {
            registered
                .iter()
                .flat_map(|p| list_worktree_paths(p))
                .collect::<Vec<_>>()
        })
        .await
        {
            Ok(listed) => listed,
            Err(e) => {
                warn!("worktree discovery: listing task failed: {e}");
                return;
            }
        };

        let candidates = match self.config.read() {
            Ok(c) => uncovered_worktree_roots(&listed, &c.repos),
            Err(_) => return,
        };

        for path in candidates {
            // A listed-but-vanished root (deleted between listing and now):
            // the next pass picks it up if it reappears — nothing to do.
            if !path.is_dir() {
                continue;
            }
            // Allowed-roots refusals are configuration, not news: skip them
            // quietly instead of warning once per interval.
            if let Err(e) = validate_path_within_allowed_roots(&path) {
                tracing::debug!("worktree discovery: skipping '{}': {e}", path.display());
                continue;
            }
            info!(
                "worktree discovery: registering '{}' — a worktree of a registered repo that no \
                 alias covers",
                path.display()
            );
            let (status, body) = add_repo_handler(
                axum::extract::State(self.clone()),
                axum::extract::Json(AddRepoRequest {
                    path: path.clone(),
                    alias: None,
                    model: None,
                    force: None,
                }),
            )
            .await;
            if status == axum::http::StatusCode::ACCEPTED {
                tracing::info!(
                    "worktree discovery: registered '{}' as '{}'",
                    path.display(),
                    body.0.get("alias").and_then(|a| a.as_str()).unwrap_or("-")
                );
            } else {
                warn!(
                    "worktree discovery: registering '{}' failed ({}): {} — register it \
                     manually with an explicit alias if this keeps repeating",
                    path.display(),
                    status,
                    body.0
                );
            }
        }
    }

    /// Phase 1: warm all repos sequentially, awaiting incremental refresh per repo.
    /// Stale entries (database missing or repo path gone) are auto-pruned from repos.json.
    pub(crate) async fn run_phase_1_warmup_all(self: &Arc<Self>) {
        let state = Arc::clone(self);
        self.run_phase_1_warmup_all_with(move |alias| {
            let state = Arc::clone(&state);
            async move { state.warmup_repo(&alias).await }
        })
        .await;
    }

    async fn run_phase_1_warmup_all_with<F, Fut>(self: &Arc<Self>, warmup: F)
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<(), String>>,
    {
        // Order by persisted last use: the repos an agent actively queried
        // before the restart warm first. Registry order was effectively random
        // (HashMap keys), so the working set reliably warmed last. A repo with
        // no recorded use warms last; ties break on alias.
        let access = self.load_access_times();
        let aliases = Self::warmup_order(self.aliases(), &access);
        // Age gate: repos unused for more than the max age stay cold — they
        // lazy-open on the first tool call that names them. Warming every
        // registered repo mapped every index into the working set at boot.
        let max_age_days = Self::warmup_max_age_days();
        let (aliases, skipped) =
            Self::warmup_partition(aliases, &access, Self::unix_now_ms(), max_age_days);
        if !skipped.is_empty() {
            info!(
                "🔥 Phase 1 warmup: skipping {} repo(s) unused for more than {} day(s) \
                 (lazy-open on first call): {}",
                skipped.len(),
                max_age_days,
                skipped.join(", ")
            );
        }
        if aliases.is_empty() {
            if !skipped.is_empty() {
                info!(
                    "🔥 Phase 1 warmup: nothing to warm ({} stale repo(s) skipped)",
                    skipped.len()
                );
            }
            return;
        }
        let head: Vec<String> = aliases.iter().take(5).cloned().collect();
        info!(
            "🔥 Phase 1 warmup: {} repos (no FSW), most recently used first (top: {})",
            aliases.len(),
            head.join(", ")
        );

        let pending = WarmupPendingGuard::new(self, &aliases);
        let mut pruned: Vec<String> = Vec::new();

        for alias in &aliases {
            match warmup(alias.clone()).await {
                Ok(()) => info!("phase-1: warmed '{}'", alias),
                Err(e) => {
                    // Auto-prune stale entries where the database or repo path no longer exists.
                    let should_prune = {
                        let config = self.config.read().ok();
                        let path = config.as_ref().and_then(|c| c.resolve(alias));
                        match path {
                            Some(p) => {
                                let db_missing = !p.join(DB_DIR_NAME).exists();
                                let path_gone = !p.exists();
                                db_missing || path_gone
                            }
                            None => {
                                // Alias resolves to nothing — definitely stale
                                true
                            }
                        }
                    };

                    if should_prune {
                        warn!("phase-1: pruning stale alias '{}' — {}", alias, e);
                        // Clean up any residual in-memory state
                        let _ = self.stop_fsw(alias);
                        self.repos.remove(alias);
                        self.last_access.remove(alias);
                        // Detach the FSW handle (stop_fsw already cancelled
                        // the task). The DB dir is already gone (the prune
                        // condition was db_missing || path_gone), so there is
                        // no delete to race with — the task just drains.
                        self.fsw_tasks.remove(alias);

                        // Unregister from repos.json — route through persist_config
                        // so the config_path_override is honoured (same as all
                        // other save sites in ServeState).
                        if let Ok(mut config) = self.config.write() {
                            if config.unregister_alias(alias) {
                                if let Err(save_err) = self.persist_config(&config) {
                                    warn!(
                                        "phase-1: failed to save repos.json after pruning '{}': {}",
                                        alias, save_err
                                    );
                                } else {
                                    pruned.push(alias.clone());
                                }
                            }
                        }
                    } else {
                        warn!("phase-1: warmup '{}' failed: {}", alias, e);
                    }
                }
            }
            pending.complete(alias);
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        if !pruned.is_empty() {
            info!(
                "🔥 Phase 1 warmup complete (pruned {} stale: {})",
                pruned.len(),
                pruned.join(", ")
            );
        } else {
            info!("🔥 Phase 1 warmup complete");
        }
    }

    /// Phase 2: semaphore-bounded concurrent SCIP rebuilds across all
    /// installed languages, sorted by recency. C# keeps its dedicated gate
    /// (`evaluate_csharp_rebuild`); other languages rebuild only a missing
    /// index (no-thrash: drift is watcher/branch-change driven).
    ///
    /// Honours the same warmup age gate as phase 1: a repo the age gate
    /// deliberately left unopened is not eagerly rebuilt either — each full
    /// C# rebuild compiles a whole solution, and a registry of stale repos
    /// turned every serve start into a compile storm that starved opens and
    /// searches (card #291). Stale repos converge via watcher/branch-change
    /// or an explicit reindex instead.
    pub(crate) async fn run_phase_2_symbols(self: &Arc<Self>) {
        if !Self::phase2_symbol_rebuild_enabled() {
            info!(
                "phase-2: disabled via {}=0 — rebuilds deferred to watcher/branch/explicit paths",
                crate::constants::PHASE2_SYMBOL_REBUILD_ENV
            );
            return;
        }
        let mut aliases = self.aliases();
        let max_age_days = Self::warmup_max_age_days();
        if max_age_days > 0 {
            let access = self.load_access_times();
            let now_ms = Self::unix_now_ms();
            let (fresh, skipped) = Self::warmup_partition(aliases, &access, now_ms, max_age_days);
            if !skipped.is_empty() {
                info!(
                    "phase-2: skipping {} repo(s) unused for more than {} day(s) — same age gate as phase-1: {}",
                    skipped.len(),
                    max_age_days,
                    skipped.join(", ")
                );
            }
            aliases = fresh;
        }
        let langs = self.symbol_registry.installed_languages();
        // (alias, lang, last_changed)
        let mut candidates: Vec<(String, String, i64)> = Vec::new();

        for alias in &aliases {
            let path = match self.config.read().ok().and_then(|c| c.resolve(alias)) {
                Some(p) => p,
                None => continue,
            };
            let db_path = path.join(DB_DIR_NAME);
            for lang in &langs {
                // On-demand backends (auto_full_rebuild == false) never get a
                // startup rebuild: a serve restart would batch-run the helper
                // over every registered repo — the exact cost the owner
                // constraint refuses. Drift and missing index stay visible in
                // find_impact answers; the explicit refresh does the work.
                if self
                    .symbol_registry
                    .get(lang)
                    .is_some_and(|ix| !ix.auto_full_rebuild())
                {
                    info!(
                        "phase-2: skip '{}' ({}) — on-demand index, explicit refresh only",
                        alias, lang
                    );
                    continue;
                }
                // evaluate_symbol_rebuild may spawn a git subprocess and walk
                // the filesystem — offload to the blocking pool so the async
                // runtime stays responsive while processing all candidates.
                let state2 = self.clone();
                let alias2 = alias.clone();
                let lang2 = lang.clone();
                let path2 = path.clone();
                let db_path2 = db_path.clone();
                let decision = match tokio::task::spawn_blocking(move || {
                    state2.evaluate_symbol_rebuild(&lang2, &alias2, &path2, &db_path2)
                })
                .await
                {
                    Ok(d) => d,
                    Err(e) => {
                        warn!(
                            "phase-2: symbol evaluate panicked for '{}' ({}): {:?}",
                            alias, lang, e
                        );
                        continue;
                    }
                };
                if !decision.needs_rebuild() {
                    // A fresh C# index flips the TUI C# indicator to Ready;
                    // other languages have no status map, nothing to update.
                    // Skipped while a build runs: Ready would mask it.
                    if decision == RebuildDecision::Fresh
                        && lang.as_str() == LANG_CSHARP
                        && !self.is_indexing(alias)
                    {
                        let mut status = self
                            .csharp_index_status
                            .get(alias)
                            .map(|e| *e.value())
                            .unwrap_or(CSharpIndexStatus::None);
                        if matches!(status, CSharpIndexStatus::None) {
                            status = CSharpIndexStatus::Ready;
                        }
                        self.csharp_index_status.insert(alias.to_string(), status);
                    }
                    info!("phase-2: skip '{}' ({}) — {:?}", alias, lang, decision);
                    continue;
                }
                let last_changed = self
                    .config
                    .read()
                    .ok()
                    .and_then(|c| c.meta(alias).last_changed_unix)
                    .unwrap_or(0);
                info!(
                    "phase-2: queued '{}' ({}) — {:?} (last_changed={})",
                    alias, lang, decision, last_changed
                );
                candidates.push((alias.clone(), lang.clone(), last_changed));
            }
        }

        candidates.sort_by_key(|c| std::cmp::Reverse(c.2));
        if candidates.is_empty() {
            info!("phase-2 complete: 0 candidates");
            return;
        }

        // Pre-mark queued C# candidates as Indexing so the TUI C# indicator
        // reflects pending rebuilds immediately, even before each repo acquires
        // its semaphore slot. trigger_symbol_rebuild will overwrite this with the
        // same value (no-op) and eventually with Ready or Error on completion.
        for (alias, lang, _) in &candidates {
            if lang.as_str() == LANG_CSHARP {
                self.csharp_index_status
                    .insert(alias.clone(), CSharpIndexStatus::Indexing);
            }
        }

        let concurrency = crate::constants::csharp_scip_concurrency();
        info!(
            "phase-2: {} candidates, concurrency={}",
            candidates.len(),
            concurrency
        );
        let sem = Arc::new(Semaphore::new(concurrency));
        let mut handles = Vec::with_capacity(candidates.len());

        for (alias, lang, _) in candidates {
            let sem = sem.clone();
            let state = self.clone();
            handles.push(tokio::spawn(async move {
                let permit = match sem.acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => {
                        if lang.as_str() == LANG_CSHARP {
                            state.csharp_index_status.remove(&alias);
                        }
                        return;
                    }
                };
                info!("phase-2: starting '{}' ({})", alias, lang);
                let path = match state.config.read().ok().and_then(|c| c.resolve(&alias)) {
                    Some(p) => p,
                    None => {
                        if lang.as_str() == LANG_CSHARP {
                            state.csharp_index_status.remove(&alias);
                        }
                        drop(permit);
                        return;
                    }
                };
                // Guard against stale entries whose folder was removed/renamed
                // and could not be relocated: skip rather than run SCIP on a
                // non-existent path.
                if !path.exists() {
                    warn!(
                        "phase-2: skip '{}' — path missing ({})",
                        alias,
                        path.display()
                    );
                    // Skip paths drop the queue pre-mark: no rebuild will
                    // start, so the row must not keep showing indexing.
                    if lang.as_str() == LANG_CSHARP {
                        state.csharp_index_status.remove(&alias);
                    }
                    drop(permit);
                    return;
                }
                let db_path = path.join(DB_DIR_NAME);
                // Foreground priority (card #291): never start a compile
                // while real queries are flowing — park until quiet, then
                // take the slot.
                if state
                    .foreground_park_remaining(std::time::Instant::now())
                    .is_some()
                {
                    info!(
                        "phase-2: '{}' ({}) parked — foreground queries active",
                        alias, lang
                    );
                    state.wait_for_foreground_quiet().await;
                }
                let _ = trigger_symbol_rebuild(&alias, &path, &db_path, &state, &lang).await;
                drop(permit);
            }));
        }

        for handle in handles {
            let _ = handle.await;
        }
        info!("phase-2 complete");
    }

    /// Build an actionable conflict error message.
    fn conflicted_msg(alias: &str) -> String {
        format!(
            "Repo '{}' is currently locked by another codesearch process with write access. \
             Stop that process (or let it finish) and retry. If you only need read access, \
             the next query will retry automatically.",
            alias
        )
    }

    /// Cache `RepoState::Conflicted` for a repo whose open just failed, and
    /// build the error message naming the real blocker.
    ///
    /// When this serve process itself still holds the LMDB env (an
    /// evicted-but-referenced stores clone, a leaked task), the generic
    /// "locked by another codesearch process" advice is wrong twice over:
    /// there is no other process to stop, and the holder is one of ours.
    /// The next query retries either way — `get_or_open_stores` and
    /// `warmup_repo` clear cached conflicts before re-opening.
    fn cache_conflict(&self, alias: &str, db_path: &std::path::Path, cause: &str) -> String {
        let holders = crate::lmdb_registry::open_holders_under(db_path);
        self.repos.insert(alias.to_string(), RepoState::Conflicted);
        if holders.is_empty() {
            warn!("Failed to open repo '{}': {}", alias, cause);
            return Self::conflicted_msg(alias);
        }
        warn!(
            "Failed to open repo '{}' — its LMDB env is still held in-process ({}): {}",
            alias,
            holders.join(", "),
            cause
        );
        format!(
            "Repo '{}' is still held open in-process ({}) — a leaked or still-draining \
             task from this serve keeps its LMDB env alive. The next query retries \
             automatically; if this persists, restart serve.",
            alias,
            holders.join(", ")
        )
    }

    /// Drop a cached `RepoState::Conflicted` so the caller falls through to a
    /// fresh open attempt. Returns true when a conflict was cleared. A cached
    /// conflict is a stale failure, never a terminal state — the full
    /// analysis lives on `get_or_open_stores`.
    fn clear_cached_conflict(&self, alias: &str) -> bool {
        self.repos
            .remove_if(alias, |_, v| matches!(v, RepoState::Conflicted))
            .is_some()
    }

    /// Reload repos config from disk if the file has changed.
    ///
    /// Returns the (alias, registered path) pairs the new config dropped.
    /// This fn deliberately does
    /// NOT touch the open state for them: the query-path callers only need
    /// the config view, and dropping an open repo here would detach its FSW
    /// task — an unbounded drain holding the LMDB env and the repo's
    /// directory-watch handle, exactly what the agent deleting that worktree
    /// right after an `index rm` trips over. The reaper owns the drop: it
    /// calls [`Self::drain_removed_repos`], which cancels, removes and
    /// JOINS, so the handles are released within the cooperative budget even
    /// when no query ever comes.
    fn reload_if_changed(&self) -> anyhow::Result<Vec<(String, PathBuf)>> {
        let config_path = match self.config_path_override.as_ref() {
            Some(p) => p.clone(),
            None => match ReposConfig::path() {
                Ok(p) => p,
                Err(_) => return Ok(Vec::new()),
            },
        };

        // Canonicalize to resolve symlinks, prevent path traversal, and strip
        // Windows UNC prefix (\\?\) so paths compare correctly against stored values.
        // CodeQL: path derives from env var (CODESEARCH_REPOS_CONFIG) — validate before use.
        let config_path = match safe_canonicalize(&config_path) {
            Ok(p) => p,
            Err(_) => return Ok(Vec::new()), // file doesn't exist yet — nothing to reload
        };

        let mtime = std::fs::metadata(&config_path)
            .and_then(|m| m.modified())
            .ok();

        let current_mtime = *self
            .config_mtime
            .read()
            .map_err(|e| anyhow::anyhow!("Mutex poisoned: {}", e))?;
        if mtime == current_mtime {
            return Ok(Vec::new()); // no change
        }

        // Load new config; on parse error, keep old config but update mtime to avoid retry storm
        let new_config = match ReposConfig::load_from(&config_path) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    "Failed to reload repos config: {}. Keeping current config.",
                    e
                );
                *self
                    .config_mtime
                    .write()
                    .map_err(|e| anyhow::anyhow!("Mutex poisoned: {}", e))? = mtime;
                return Ok(Vec::new());
            }
        };

        // Compute removed aliases with their registered paths under read
        // lock (don't hold it long). The path is the one the OLD config
        // registered: the drain needs it to restart the watchers of open
        // repos that contained the removed root (their nested-root exclusion
        // set is a construction-time snapshot).
        let removed: Vec<(String, PathBuf)> = {
            let old = self
                .config
                .read()
                .map_err(|e| anyhow::anyhow!("Mutex poisoned: {}", e))?;
            old.repos
                .iter()
                .filter(|(k, _)| !new_config.repos.contains_key(*k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };

        // Park the removals for the reaper's containing-watcher restart:
        // whichever caller consumes this mtime diff first discards the
        // return value, and the reaper must still see the pairs. Poison
        // recovery is safe — the Vec carries no invariant.
        if !removed.is_empty() {
            self.removed_repos_pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(removed.iter().cloned());
        }

        // Swap in the new config and mtime.
        // Note: these are two separate writes, so a concurrent reader could observe
        // the new config with the old mtime (or vice versa). This causes at most a
        // spurious extra reload on the next call, which is benign.
        *self
            .config
            .write()
            .map_err(|e| anyhow::anyhow!("Mutex poisoned: {}", e))? = new_config;
        *self
            .config_mtime
            .write()
            .map_err(|e| anyhow::anyhow!("Mutex poisoned: {}", e))? = mtime;

        #[cfg(test)]
        {
            self.reload_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        Ok(removed)
    }

    /// Drop the given aliases' open state and join their FSW tasks.
    ///
    /// Callers are the components that must make the handles GONE, not
    /// merely cancelled: the reaper's reload diff and ghost reconcile, and
    /// the query-path backstop for a removed alias still open. An
    /// `index rm` that did not reach this serve (a direct repos.json edit,
    /// `--keep-config`, serve briefly unreachable at rm time) leaves the
    /// repo open here — LMDB mmap plus the FSW task's directory-watch
    /// handle on the worktree — and the agent deleting that worktree right
    /// after trips over both until this drain runs (≤ one reaper interval,
    /// no query needed). The join is bounded, so a stuck task detaches with
    /// a warning instead of wedging the reaper.
    async fn drain_aliases(&self, aliases: &[String]) {
        for alias in aliases {
            // Remove first, cancel second — safe here: the token is shared
            // with the task, and restart_fsw refuses an alias absent from
            // config, so no restarted task can outlive the drain. (The old
            // reload-path comment demanded the opposite order because it
            // dropped the RepoState while the task read it; remove() returns
            // the owned entry, so nothing reads a dropped state.)
            // Warm/Readonly/Conflicted entries have no FSW task and just
            // drop with the remove.
            if let Some((_, RepoState::Write { cancel_token, .. })) = self.repos.remove(alias) {
                cancel_token.cancel();
            }
            self.last_access.remove(alias);
            self.await_fsw_shutdown(alias).await;
            tracing::info!("🕐 Drained repo '{}' (removed from repos config)", alias);
        }
    }

    /// Restart the FSW of every open repo whose root contains `changed_root`.
    ///
    /// A watcher's nested-root exclusion set is a construction-time snapshot
    /// of the registry: registering or unregistering a repo INSIDE another
    /// repo's root leaves the container's live watcher stale — still watching
    /// a newly registered child, or still ignoring a removed one (whose files
    /// would then be in no index at all). Recreating the watcher re-derives
    /// the set, and the restart's refresh re-walks with it. Warm repos have
    /// no watcher yet and derive a fresh one on their next Warm→Write.
    async fn restart_fsw_of_containing_repos(
        self: &Arc<Self>,
        changed_alias: &str,
        changed_root: &Path,
    ) {
        let changed = PathBuf::from(crate::cache::normalize_path(changed_root));
        let affected: Vec<String> = {
            let config = match self.config.read() {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("Config lock poisoned, skipping watcher restart: {}", e);
                    return;
                }
            };
            config
                .repos
                .iter()
                .filter(|(alias, root)| {
                    alias.as_str() != changed_alias
                        && crate::file::path_contains(
                            &changed,
                            &PathBuf::from(crate::cache::normalize_path(root)),
                        )
                })
                .map(|(alias, _)| alias.clone())
                .collect()
        };
        for alias in affected {
            // Only a Write-state repo has a live watcher to stale; Warm has
            // none and stop_fsw would hand back its stores without a token
            // to cancel, turning the restart into an unintended Warm→Write.
            let is_write = self
                .repos
                .get(&alias)
                .map(|e| matches!(e.value(), RepoState::Write { .. }))
                .unwrap_or(false);
            if !is_write {
                continue;
            }
            // A repo mid-indexing owns its watcher window (the rebuild clears
            // the stores a concurrent refresh would race; compact_repo
            // refuses the same way). Re-park as a restart-pending entry,
            // keyed by the CHANGED child's alias — the helper's filter
            // excludes the changed alias itself, so parking the container
            // here would drop exactly the repo that needs the restart. The
            // reaper's next sweep retries once the marker clears or
            // self-heals. Never parked as a removal — the container is alive.
            if self.is_indexing(&alias) {
                self.watcher_restarts_pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((changed_alias.to_string(), changed_root.to_path_buf()));
                continue;
            }
            let Some(stores) = self.stop_fsw(&alias) else {
                continue;
            };
            tracing::info!(
                "Restarting FSW of '{}' to pick up the registry change under its root",
                alias
            );
            self.restart_fsw(&alias, stores).await;
        }
    }

    /// Remove a repo: stop FSW, evict from memory, unregister from config, delete DB.
    ///
    /// This is the shared logic used by both the HTTP `DELETE /repos/{alias}` handler
    /// and the TUI confirmation flow.
    /// [`Self::remove_repo`] with an injectable cooperative budget for the
    /// index-task wait (tests use a short one; production passes
    /// `BG_TASK_COOPERATIVE_TIMEOUT_SECS`).
    ///
    /// NOTE: production callers (the HTTP DELETE handler, which the TUI and
    /// remote TUI route through) call [`Self::remove_repo_with_budget`]
    /// directly — the handler adds the removal tombstone on top. There is
    /// deliberately no production `remove_repo` wrapper left: a caller that
    /// skips the handler would skip the tombstone and resurrect the repo
    /// via worktree discovery.
    /// `keep_config` skips only the unregister step: the files are deleted and
    /// the handles released exactly as in a full removal, but the repos.json
    /// entry survives — the CLI's `--keep-config` semantics. Before this flag
    /// the CLI skipped delegation for `--keep-config` entirely and fell back
    /// to its local path, which cannot release serve's LMDB mmap or FSW watch
    /// handle: the worktree stayed undeletable until the idle eviction.
    pub(crate) async fn remove_repo_with_budget(
        self: &Arc<Self>,
        alias: &str,
        index_task_budget: Duration,
        keep_config: bool,
    ) -> Result<RepoRemovalOutcome> {
        // 1. Resolve project path from config
        let project_path = {
            let config = self
                .config
                .read()
                .map_err(|e| anyhow::anyhow!("Config lock poisoned: {}", e))?;
            config
                .resolve(alias)
                .ok_or_else(|| anyhow::anyhow!("Unknown alias '{}'", alias))?
        };

        let db_path = project_path.join(DB_DIR_NAME);

        // 2. Stop FSW and evict from memory.
        {
            let stores = self.stop_fsw(alias);
            drop(stores);
        }
        self.repos.remove(alias);
        self.last_access.remove(alias);
        // Await the FSW task's exit so its Arc<SharedStores>/Arc<IndexManager>
        // clones drop → the LMDB Environment closes → Windows releases the mmap
        // file handles BEFORE we delete the DB directory below. stop_fsw above
        // already cancelled the task; this waits for it to actually finish.
        self.await_fsw_shutdown(alias).await;
        tracing::info!("Evicted repo '{}' from memory", alias);

        // 2b. Await the background *indexing* task (add_repo/reindex embed pass)
        // too. Before this, a freshly-added repo's full-corpus reindex ran in a
        // detached, untracked task that ignore its cancel token — so the lines
        // above cancelled a token nobody listened to, this await found nothing
        // to wait on, and the embed pass kept running (writing chunks, holding
        // the LMDB mmap open) long after remove_repo reported success.
        // await_index_task cancels the task's OWN token and waits for its
        // exit, so its Arc<SharedStores> drops before the DB delete below. It
        // returns false when the task could not be joined within the
        // cooperative budget (e.g. parked in an uninterruptible build): the DB
        // delete is then DEFERRED instead of pulling the directory out from
        // under the live build.
        let index_task_exited = self
            .await_index_task_with_budget(alias, index_task_budget)
            .await;

        // 3. Unregister from repos.json — skipped for keep_config: the caller
        // wants the files gone and the handles released, but the registration
        // kept (CLI `--keep-config` semantics).
        if !keep_config {
            {
                let mut config = self
                    .config
                    .write()
                    .map_err(|e| anyhow::anyhow!("Config lock poisoned: {}", e))?;
                config.unregister_alias(alias);
                if let Err(e) = self.persist_config(&config) {
                    tracing::warn!(
                        "Failed to save repos config after removing '{}': {}",
                        alias,
                        e
                    );
                }
            }

            // The watchers of open repos that contained the removed root hold
            // a construction-time nested-root snapshot: recreate them so the
            // removed subtree is watched and re-walked again. Outside the
            // guard block above: the guard is not Send and the restart awaits.
            self.restart_fsw_of_containing_repos(alias, &project_path)
                .await;
        }

        // 4. Delete the database directory with retries.
        //
        // `await_fsw_shutdown` above dropped the *persistent* holders (the FSW
        // task + this RepoState), which is the fix for the Windows
        // sharing-violation. A *transient* holder can still defeat a single
        // delete attempt: a search / warmup in flight at this instant may hold
        // its own clone of the Arc<SharedStores> (or an inner
        // Arc<RwLock<VectorStore>> captured in a spawn_blocking), keeping the
        // LMDB env open past the await. The retry-loop below is the fallback
        // for that race; if it still fails (warned, non-fatal) the DB dir
        // stays on disk and is cleaned up on the next serve restart. The repo
        // is already unregistered from config, so this is cosmetic.
        //
        // BUG2: this step used to swallow every `remove_dir_all` failure and
        // return `Ok(())`, so the HTTP handler always reported "DB deleted"
        // even when the directory was still on disk (e.g. ~118 MB locked by a
        // transient search holding the LMDB mmap). We now track the real
        // outcome and surface it via `RepoRemovalOutcome` so the caller can
        // report honestly.
        // Release the process-lifetime shared env(s) under the DB dir (the
        // SCIP cache) BEFORE the delete/wait flow: otherwise the strong cache
        // keeps the directory locked for the process lifetime and every wait
        // on `open_holders_under` burns the whole retry budget.
        crate::lmdb_registry::close_shared_envs_under(&db_path);
        let mut db_deleted = !db_path.exists();
        let mut db_delete_error: Option<String> = None;
        // True when the DB dir's cleanup is owned by the still-running index
        // task's post-build guard (or the sweeper) — the dir must stay in
        // place for them, so step 4b must not quarantine it either.
        let mut delete_deferred = false;
        if db_path.exists() && !index_task_exited {
            // The index task is still alive (typically parked in the
            // uninterruptible `build_index`). Deleting the directory out from
            // under it can wedge a serve process: the task's
            // mmapped LMDB/arroy/Tantivy files vanished mid-build, it never
            // reached a cancellation point, and it then held its
            // `Arc<SharedStores>` plus the process-wide job permit for the
            // process lifetime. Defer instead: the task's post-build guard
            // (`self_clean_if_unregistered`) deletes the dir once it observes
            // the removal, and [`Self::sweep_index_tasks`] retries if a panic
            // skips that path.
            tracing::warn!(
                "Database dir for '{}' left in place: its index task is still running \
                 (cleanup deferred to the task's post-build guard / sweeper)",
                alias
            );
            db_delete_error = Some("index task still running; DB cleanup deferred".to_string());
            delete_deferred = true;
        } else if db_path.exists() {
            // Deadline-bounded exponential-backoff retry. We ONLY retry on
            // lock-class errors (sharing/lock violation or access-denied on
            // Windows, or a message hinting the dir is in use) — a genuine
            // non-lock failure (e.g. a non-directory path, or a permission
            // refusal that won't resolve) must surface immediately instead of
            // burning the whole budget. The budget covers the window in which
            // a just-aborted indexing task is still dropping its
            // `Arc<SharedStores>` and the OS is closing the LMDB mmap handles
            // on Windows; once those release, the retry succeeds.
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_secs(crate::constants::DB_DELETE_RETRY_BUDGET_SECS);
            let mut backoff_ms = crate::constants::DB_DELETE_RETRY_INITIAL_MS;
            let mut attempt = 0usize;
            loop {
                attempt += 1;
                match std::fs::remove_dir_all(&db_path) {
                    Ok(()) => {
                        tracing::info!("Deleted database for '{}': {}", alias, db_path.display());
                        db_deleted = true;
                        db_delete_error = None;
                        break;
                    }
                    Err(e) => {
                        // If the dir is already gone, treat that as success:
                        // a concurrent deleter won the race. This happens in
                        // exactly the in-build scenario this fix targets — the
                        // detached indexing task's post-build guard ran
                        // `drop(stores)` + `remove_orphaned_db_dir` and removed
                        // the dir before our retry saw it. The goal (dir not on
                        // disk) is achieved, so report honestly that it is gone
                        // rather than misreporting a "not found" as a failure.
                        if e.kind() == std::io::ErrorKind::NotFound || !db_path.exists() {
                            tracing::info!(
                                "Database dir for '{}' already gone (concurrent cleanup?): {}",
                                alias,
                                db_path.display()
                            );
                            db_deleted = true;
                            db_delete_error = None;
                            break;
                        }
                        let msg = e.to_string();
                        db_delete_error = Some(msg.clone());
                        if !Self::is_db_locked_error(&e) || std::time::Instant::now() >= deadline {
                            tracing::warn!(
                                "Failed to delete database for '{}' after {} attempt(s) \
                                 (may be locked): {}",
                                alias,
                                attempt,
                                msg
                            );
                            break;
                        }
                        tracing::debug!(
                            "DB delete attempt {} for '{}' failed (locked, will retry): {}",
                            attempt,
                            alias,
                            msg
                        );
                        // A lock-class failure with the holders still IN THIS
                        // PROCESS is the common transient case (an in-flight
                        // search holding an `Arc<SharedStores>` clone, a
                        // `spawn_blocking` embed pass). Blind backoff burns
                        // attempts against a directory that cannot possibly
                        // delete yet; instead wait on the registry — the single
                        // source of truth for "can this process delete the dir
                        // right now" — until every in-process env under the DB
                        // dir is released, then retry immediately. Only when
                        // the registry is ALREADY empty (the holder is
                        // external: another process, AV scanner) fall back to
                        // the exponential backoff above.
                        let holders = crate::lmdb_registry::open_holders_under(&db_path);
                        if holders.is_empty() {
                            tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                            backoff_ms = (backoff_ms * 2)
                                .min(crate::constants::DB_DELETE_RETRY_BACKOFF_CAP_MS);
                        } else {
                            tracing::debug!(
                                "DB delete for '{}': waiting for {} in-process LMDB holder(s) \
                                 to release: {:?}",
                                alias,
                                holders.len(),
                                holders
                            );
                            let remaining = Self::await_lmdb_release(&db_path, deadline).await;
                            if remaining.is_empty() {
                                tracing::debug!(
                                    "DB delete for '{}': in-process holders released; \
                                     retrying immediately",
                                    alias
                                );
                            } else {
                                // Budget expired with holders still present —
                                // the loop's deadline check breaks on the next
                                // iteration's error arm.
                                tracing::debug!(
                                    "DB delete for '{}': budget expired with in-process \
                                     holder(s) still present: {:?}",
                                    alias,
                                    remaining
                                );
                            }
                        }
                    }
                }
            }
        }

        // 4b. Quarantine fallback. If the retry budget expired with the
        // directory still on disk (an external holder: another process, an AV
        // scanner), leaving it in place silently resurrects a "valid" index on
        // the next registration — metadata.json model stamps and stale chunk
        // stores read as ready, fan-out then serves an empty or stale store,
        // and re-registration against that mismatched legacy data ends in
        // arroy EINVAL (the pilot's false-ready repos and its os-error-22
        // wave). Renaming achieves DELETE's semantic goal atomically on unix:
        // existing holders keep their open file descriptors until they exit,
        // while a fresh registration sees no db dir at all and builds from
        // scratch. The quarantined sibling stays for manual cleanup, same
        // convention as the .codesearch.db.bak-* directories. Deferred
        // cleanups (live index task) are excluded — their post-build guard
        // owns the dir.
        let mut db_quarantined: Option<PathBuf> = None;
        if !db_deleted && !delete_deferred {
            let sibling = db_path.with_file_name(format!(
                "{}.removed-{}",
                DB_DIR_NAME,
                Self::now_unix_millis()
            ));
            match std::fs::rename(&db_path, &sibling) {
                Ok(()) => {
                    tracing::warn!(
                        "Database dir for '{}' survived the delete budget; quarantined to {} \
                         (safe to delete manually)",
                        alias,
                        sibling.display()
                    );
                    db_quarantined = Some(sibling);
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to quarantine database dir for '{}' (kept in place): {}",
                        alias,
                        e
                    );
                }
            }
        }

        Ok(RepoRemovalOutcome {
            project_path,
            db_path,
            db_deleted,
            db_delete_error,
            db_quarantined,
        })
    }

    /// Rewrite the repo's LMDB `data.mdb` with only its live pages.
    ///
    /// Same memory lifetimes as [`Self::remove_repo`]'s teardown (stop FSW,
    /// evict, await the FSW task, await the index task, release the shared
    /// env cache) — but the repo stays registered: after the compact the
    /// repo is cold and re-opens on the next query. The blocking copy runs
    /// on a spawn_blocking thread; an 8 GB env takes tens of seconds.
    pub(crate) async fn compact_repo(
        &self,
        alias: &str,
    ) -> Result<codesearch_core::vectordb::compact::CompactionOutcome> {
        let project_path = {
            let config = self
                .config
                .read()
                .map_err(|e| anyhow::anyhow!("Config lock poisoned: {}", e))?;
            config
                .resolve(alias)
                .ok_or_else(|| anyhow::anyhow!("Unknown alias '{}'", alias))?
        };
        if self.is_indexing(alias) {
            anyhow::bail!(
                "'{}' is currently indexing — compact after it finishes",
                alias
            );
        }

        let db_path = project_path.join(DB_DIR_NAME);
        // 1. Teardown (removal flow, minus unregister + delete).
        {
            let stores = self.stop_fsw(alias);
            drop(stores);
        }
        self.repos.remove(alias);
        self.last_access.remove(alias);
        self.clear_csharp_index_state(alias);
        self.await_fsw_shutdown(alias).await;
        let _ = self
            .await_index_task_with_budget(
                alias,
                std::time::Duration::from_secs(crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS),
            )
            .await;
        crate::lmdb_registry::close_shared_envs_under(&db_path);

        // 2. Compact on a blocking thread, bounded: the mdb copy takes the DB
        // write lock for the whole run, so an unbounded await here would let
        // a wedged lock hold the copy-source env open forever (todo #334).
        let db_path_clone = db_path.clone();
        let old_bytes = std::fs::metadata(db_path.join("data.mdb"))
            .map(|m| m.len())
            .unwrap_or(0);
        let outcome = match self
            .compact_bounded(
                db_path_clone,
                std::time::Duration::from_secs(crate::constants::compact_timeout_secs(old_bytes)),
            )
            .await
        {
            CompactBounded::Done(outcome) => outcome,
            CompactBounded::TimedOut { secs, task } => {
                Self::watch_abandoned_compact(db_path.display().to_string(), task);
                anyhow::bail!(
                        "compaction of '{}' did not finish within {secs}s — its copy-source env may be wedged; retry once the holder drops",
                        db_path.display()
                    )
            }
            CompactBounded::Failed(e) => anyhow::bail!("{e}"),
        };

        tracing::info!(
            "🧹 compacted '{}': {:.0} MB freed",
            alias,
            outcome.freed_bytes() as f64 / (1024.0 * 1024.0)
        );
        Ok(outcome)
    }

    /// Log an abandoned (timed-out) compact run to its end: the TimedOut
    /// messages promise "retry once the holder drops", and this is the only
    /// signal that it actually did.
    fn watch_abandoned_compact(
        db_path: String,
        task: tokio::task::JoinHandle<
            anyhow::Result<codesearch_core::vectordb::compact::CompactionOutcome>,
        >,
    ) {
        tokio::spawn(async move {
            match task.await {
                Ok(Ok(_)) => {
                    tracing::info!("abandoned compact of {db_path} finished after its timeout");
                }
                Ok(Err(e)) => {
                    tracing::warn!("abandoned compact of {db_path} failed: {e:#}");
                }
                Err(join) => {
                    tracing::warn!("abandoned compact of {db_path} task panicked: {join}");
                }
            }
        });
    }

    /// Run [`compact_db_dir`] on a blocking thread under a hard timeout: the
    /// mdb copy takes the DB write lock for the whole run, so a wedged lock
    /// would otherwise hold the copy-source env open forever and wedge the
    /// repo behind the double-open guard (todo #334, 2026-12-12 incident).
    /// The timed-out thread cannot be safely killed — it keeps the env until
    /// it dies, but the holder guard in `compact_db_dir` now refuses later
    /// attempts while it lives, so the wedge is visible and self-limiting.
    async fn compact_bounded(
        &self,
        db_path: std::path::PathBuf,
        timeout: std::time::Duration,
    ) -> CompactBounded {
        let mut run = tokio::task::spawn_blocking(move || {
            codesearch_core::vectordb::compact::compact_db_dir(&db_path)
        });
        // Poll the JoinHandle by mutable borrow so a timeout leaves the
        // handle in our hands instead of dropping (detaching) the task.
        match tokio::time::timeout(timeout, &mut run).await {
            Ok(Ok(Ok(outcome))) => CompactBounded::Done(outcome),
            Ok(Ok(Err(e))) => CompactBounded::Failed(format!("{e:#}")),
            Ok(Err(join_err)) => {
                CompactBounded::Failed(format!("compact task panicked: {join_err}"))
            }
            Err(_) => CompactBounded::TimedOut {
                secs: timeout.as_secs(),
                task: run,
            },
        }
    }

    /// Idle-reaper maintenance: compact every freshly evicted alias whose
    /// `last_compact_unix_ms` is older than the interval. Runs in background
    /// tasks (a settle delay first — the eviction just cancelled its FSW
    /// task and it drains asynchronously); each task re-checks indexing
    /// state and skip-reports when the repo was re-opened meanwhile.
    /// A never-compacted repo just gets the stamp: its first real sweep runs
    /// one interval later instead of mid-implantati on at boot.
    pub(crate) async fn spawn_auto_compacts(self: &Arc<Self>, evicted: &[String]) {
        if evicted.is_empty() {
            return;
        }
        let max_age_days = Self::compact_interval_days();
        if max_age_days == 0 {
            return;
        }
        let cutoff_ms = max_age_days.saturating_mul(24 * 60 * 60 * 1000);
        for alias in evicted {
            let Some(db_path) = ({
                let config = self
                    .config
                    .read()
                    .map_err(|e| anyhow::anyhow!("Config lock poisoned: {}", e));
                match config {
                    Ok(config) => config.resolve(alias).map(|p| p.join(DB_DIR_NAME)),
                    Err(_) => None,
                }
            }) else {
                continue;
            };
            let last_compact =
                codesearch_core::vectordb::compact::read_last_compact_unix_ms(&db_path);
            if last_compact == 0 {
                let stamp = codesearch_core::vectordb::compact::stamp_last_compact(&db_path);
                if let Err(e) = stamp {
                    tracing::warn!("⚠️ cannot stamp last_compact for '{}': {e:#}", alias);
                }
                continue;
            }
            let now_ms = Self::now_unix_millis();
            if now_ms.saturating_sub(last_compact) < cutoff_ms {
                continue;
            }
            let state = Arc::clone(self);
            let alias = alias.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(
                    crate::constants::AUTO_COMPACT_SETTLE_SECS,
                ))
                .await;
                if state.is_indexing(&alias) || state.repos.contains_key(&alias) {
                    tracing::debug!("auto-compact '{}' skipped: reopened/indexing", alias);
                    return;
                }
                let Some(db_path) = state
                    .config
                    .read()
                    .ok()
                    .and_then(|c| c.resolve(&alias))
                    .map(|p| p.join(DB_DIR_NAME))
                else {
                    return;
                };
                let old_bytes = std::fs::metadata(db_path.join("data.mdb"))
                    .map(|m| m.len())
                    .unwrap_or(0);
                let timeout = std::time::Duration::from_secs(
                    crate::constants::compact_timeout_secs(old_bytes),
                );
                tracing::info!(
                    "🧹 auto-compact '{}': starting (data.mdb {:.0} MB)",
                    alias,
                    old_bytes as f64 / (1024.0 * 1024.0)
                );
                // Mirror the manual path: cache-only shared envs under the DB
                // dir must not collide with the compact's fresh open.
                crate::lmdb_registry::close_shared_envs_under(&db_path);
                match state.compact_bounded(db_path.clone(), timeout).await {
                    CompactBounded::Done(outcome) => {
                        tracing::info!(
                            "🧹 auto-compact '{}': {:.0} MB freed",
                            alias,
                            outcome.freed_bytes() as f64 / (1024.0 * 1024.0)
                        );
                    }
                    CompactBounded::Failed(e) => {
                        tracing::warn!("⚠️ auto-compact '{}' failed: {e}", alias);
                    }
                    CompactBounded::TimedOut { secs, task } => {
                        Self::watch_abandoned_compact(db_path.display().to_string(), task);
                        tracing::warn!(
                            "⚠️ auto-compact '{}' did not finish within {secs}s — its copy-source env is likely wedged; the next sweep retries once the holder drops",
                            alias
                        );
                    }
                }
            });
        }
    }

    /// Stop the file system watcher for a repo by cancelling its token.
    ///
    /// Returns the stores Arc if the repo was open in write or warm mode (so the caller
    /// can still use it for reindexing), or None if the repo wasn't found.
    fn stop_fsw(&self, alias: &str) -> Option<Arc<SharedStores>> {
        if let Some(mut entry) = self.repos.get_mut(alias) {
            match entry.value_mut() {
                RepoState::Write {
                    cancel_token,
                    stores,
                    ..
                } => {
                    cancel_token.cancel();
                    tracing::info!("Stopped FSW for '{}'", alias);
                    return Some(stores.clone());
                }
                RepoState::Warm { stores } => {
                    return Some(stores.clone());
                }
                RepoState::Readonly { .. } | RepoState::Conflicted => {
                    // Cannot force-reindex a readonly or conflicted store.
                    // Drop the entry from the DashMap so the LMDB TrackedEnv
                    // is released — the caller will reopen in write mode via
                    // try_open_stores(allow_create=true).
                    drop(entry);
                    self.close_repo(alias);
                    return None;
                }
            }
        }
        None
    }

    /// Drop cached C# symbol-index status/error for `alias`.
    ///
    /// `repo_statuses_lightweight()` prefers these cached entries over its
    /// on-disk probe, so a cached `Error` outlives the repo itself: a closed
    /// repo has no watcher left to retry a rebuild or emit `Succeeded`, and
    /// the red `C#!` it causes in the TUI freezes forever (observed on a repo
    /// whose rebuild lost a one-shot LMDB double-open race days earlier).
    /// Remove the entries letting the probe (helper available + index
    /// exists → Ready) restore the on-disk truth. Called from idle eviction
    /// and `close_repo` (force-reindex reopen). `remove_repo` deliberately
    /// does NOT call this: once the alias is unregistered the entries are
    /// display-unreachable (`repo_statuses_lightweight` iterates registered
    /// repos only), so a clear there would be dead code.
    fn clear_csharp_index_state(&self, alias: &str) {
        self.csharp_index_status.remove(alias);
        self.csharp_index_error.remove(alias);
    }

    /// Remove a repo from the DashMap, dropping its stores and releasing
    /// LMDB file handles. Used before force-reindex reopen.
    fn close_repo(&self, alias: &str) {
        self.clear_csharp_index_state(alias);
        if self.repos.remove(alias).is_some() {
            tracing::info!(
                "Idled repo '{}' (stores dropped, LMDB released; auto-reopens on next query)",
                alias
            );
        }
    }

    /// Await the completion of a repo's background FSW task (if any) and drop
    /// its handle.
    ///
    /// Bounded cooperative join of the FSW task registered for `alias`.
    /// Returns true when the task exited (or none was registered), false on
    /// timeout. We do NOT abort on timeout: an FSW refresh can also be parked
    /// inside an uninterruptible `build_index` on a `spawn_blocking` thread;
    /// aborting would detach that task and drop its post-build self-cleanup.
    /// On timeout the handle is detached — unless `keep_on_timeout`, in which
    /// case it is re-inserted so a later sweep can retry the join (the
    /// deferred-eviction path, todo #330).
    async fn join_fsw_task_bounded(&self, alias: &str, keep_on_timeout: bool) -> bool {
        let Some((_, mut handle)) = self.fsw_tasks.remove(alias) else {
            return true;
        };
        // Await through &mut so the owned handle survives a timeout and can be
        // re-inserted for the retry sweep.
        match tokio::time::timeout(
            std::time::Duration::from_secs(crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS),
            &mut handle,
        )
        .await
        {
            Ok(Ok(())) => {
                tracing::debug!("FSW task for '{}' exited cleanly", alias);
                true
            }
            Ok(Err(join_err)) => {
                tracing::warn!(
                    "FSW task for '{}' panicked during shutdown: {}",
                    alias,
                    join_err
                );
                true
            }
            Err(_) => {
                if keep_on_timeout {
                    self.fsw_tasks.insert(alias.to_string(), handle);
                    tracing::warn!(
                        "FSW task for '{}' did not exit within {}s cooperative window; \
                         eviction deferred — the join is retried on the next sweep",
                        alias,
                        crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS,
                    );
                } else {
                    tracing::warn!(
                        "FSW task for '{}' did not exit within {}s cooperative window; \
                         detaching — its post-build guard will self-clean the DB dir",
                        alias,
                        crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS,
                    );
                }
                false
            }
        }
    }

    /// Cancel-and-join helper for the non-eviction callers: the handle is
    /// always released (detached on timeout), matching the pre-#330 semantics.
    ///
    /// MUST be called AFTER the task has been signalled to stop — i.e. the
    /// caller has already invoked [`Self::stop_fsw`] (which cancels the
    /// `CancellationToken`) or otherwise cancelled the token. Once the task
    /// observes the cancellation and returns, the `Arc<SharedStores>` /
    /// `Arc<IndexManager>` clones it holds are dropped → the LMDB
    /// `Environment` drops synchronously (`mdb_env_close`) → Windows releases
    /// the mmap file handles → the DB directory can be deleted.
    ///
    /// Bounded to 5 s so a stuck task can never wedge `remove_repo`; on
    /// timeout the handle is dropped (detaching the task) and a warning is
    /// logged. The DB delete retry-loop in `remove_repo` remains as a
    /// fallback for that edge case.
    async fn await_fsw_shutdown(&self, alias: &str) {
        self.join_fsw_task_bounded(alias, false).await;
    }

    /// Cancel and wait (bounded) for the background *indexing* task for
    /// `alias` (`add_repo`/`reindex` embed pass), if one is registered in
    /// [`Self::index_tasks`].
    ///
    /// Cancels the task's token first (so an in-flight embed pass aborts at
    /// the next batch/phase boundary), then waits up to the cooperative
    /// budget for its exit. Returns `true` when the task exited within the
    /// budget, `false` when it is still running (typically parked inside the
    /// uninterruptible `build_index`).
    ///
    /// The entry is never lost: on timeout the still-pending handle goes back
    /// into [`Self::index_tasks`]. The old code removed the entry before
    /// waiting and dropped the handle on timeout, so a detached task held its
    /// `Arc<SharedStores>` (and the process-wide job permit) invisibly for the
    /// process lifetime — the leak class this tracking exists to prevent. Keeping
    /// the handle tracked lets [`Self::sweep_index_tasks`] reap it and clean
    /// up a removed repo's DB directory once it finally exits.
    async fn await_index_task(&self, alias: &str) -> bool {
        self.await_index_task_with_budget(
            alias,
            std::time::Duration::from_secs(crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS),
        )
        .await
    }

    /// [`Self::await_index_task`] with an injectable budget (tests use a short
    /// one; production passes `BG_TASK_COOPERATIVE_TIMEOUT_SECS`).
    async fn await_index_task_with_budget(&self, alias: &str, budget: Duration) -> bool {
        let Some((_, task)) = self.index_tasks.remove(alias) else {
            return true;
        };
        task.token.cancel();
        let IndexTask {
            mut handle,
            token,
            db_path,
            started_at,
        } = task;
        // Bounded cooperative wait; never abort. An indexing task can be
        // parked inside `build_index`'s synchronous arroy HNSW build, which
        // runs on a `spawn_blocking` thread and has no cancellation point
        // Tokio can interrupt. Aborting the OUTER `JoinHandle` would only
        // detach that blocking task (it keeps its own
        // `Arc<RwLock<VectorStore>>` clone, so the LMDB mmap stays open
        // regardless) AND drop the post-build continuation — including the
        // self-cleanup that deletes the orphaned `.codesearch.db` dir once the
        // build finishes.
        match tokio::time::timeout(budget, &mut handle).await {
            Ok(Ok(())) => {
                tracing::debug!("Index task for '{}' exited cleanly", alias);
                true
            }
            Ok(Err(join_err)) => {
                tracing::warn!(
                    "Index task for '{}' panicked during shutdown: {}",
                    alias,
                    join_err
                );
                true
            }
            Err(_) => {
                tracing::warn!(
                    "Index task for '{}' did not exit within {}s; keeping it tracked — the \
                     stale-task sweeper will reap it and clean up its DB dir once it exits",
                    alias,
                    budget.as_secs()
                );
                // `timeout(&mut handle)` leaves the handle owned; put it back
                // so the task can never become invisible.
                self.index_tasks.insert(
                    alias.to_string(),
                    IndexTask {
                        handle,
                        token,
                        db_path,
                        started_at,
                    },
                );
                false
            }
        }
    }

    /// Get-or-create the preemption token for `alias`'s token-less indexing
    /// passes (warmup). The pass holds the clone for its whole run; a `force`
    /// reindex cancels it via [`Self::cancel_preempt`].
    fn preempt_token(&self, alias: &str) -> CancellationToken {
        self.preempt_tokens
            .entry(alias.to_string())
            .or_default()
            .clone()
    }

    /// Cancel and drop `alias`'s preemption token. Removal matters: the next
    /// pass must get a fresh token, or every warmup after one preemption
    /// would abort instantly at its first boundary check.
    fn cancel_preempt(&self, alias: &str) {
        if let Some((_, token)) = self.preempt_tokens.remove(alias) {
            token.cancel();
        }
    }

    /// Force-only admission: cancel every cancellable in-flight indexing for
    /// `alias` (the warmup preemption token, plus any tracked reindex task
    /// via [`Self::await_index_task`]), wait up to `wait_budget` for the
    /// alias's indexing markers to clear (a cancelled pass observes its
    /// token only at the next batch boundary, and one large embed batch runs
    /// for minutes), then acquire the `Reindex` marker. Returns `false` when
    /// the holder did not exit within the budget — the caller then 409s
    /// exactly as before, never proceeding while another pass still owns
    /// the alias.
    async fn preempt_and_acquire(&self, alias: &str, wait_budget: Duration) -> bool {
        self.cancel_preempt(alias);
        self.await_index_task(alias).await;
        let deadline = tokio::time::Instant::now() + wait_budget;
        while self.is_indexing(alias) {
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(
                    "Force reindex for '{}' preempted in-flight work but it did not exit \
                     within {}s — rejecting",
                    alias,
                    wait_budget.as_secs()
                );
                return false;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        self.begin_indexing(alias, IndexingOwner::Reindex)
    }

    /// Classify an `io::Error` from `remove_dir_all` as a transient "DB is
    /// locked / in use" failure worth retrying (sharing/lock violation or
    /// access-denied on Windows, or a message hinting the dir is in use),
    /// versus a permanent failure (e.g. a non-directory path) that must
    /// surface immediately. Used by [`Self::remove_repo`]'s deadline-bounded
    /// delete retry so a genuine non-lock error doesn't burn the whole budget.
    fn is_db_locked_error(e: &std::io::Error) -> bool {
        // Windows sharing/lock violations surface as raw OS error codes:
        // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32),
        // ERROR_LOCK_VIOLATION (33).
        if let Some(raw) = e.raw_os_error() {
            if matches!(raw, 5 | 32 | 33) {
                return true;
            }
        }
        // Cross-platform fallback: the error message hints the dir is in use.
        let msg = e.to_string();
        msg.contains("being used")
            || msg.contains("is in use")
            || msg.contains("locked")
            || msg.contains("busy")
    }

    /// Wait until no in-process LMDB env remains open under `db_path`, polling
    /// [`crate::lmdb_registry::open_holders_under`] every
    /// [`crate::constants::DB_DELETE_ENV_RELEASE_POLL_MS`].
    ///
    /// Returns the holder descriptions still open when `deadline` was reached
    /// — an empty `Vec` means every in-process holder released in time and the
    /// directory is (as far as THIS process is concerned) immediately
    /// deletable again. Holders owned by OTHER processes are invisible to the
    /// registry by design; callers cover that case with plain backoff.
    ///
    /// The registry is the single source of truth this waits on: every holder
    /// shape that can keep the LMDB mmap open on Windows — an outer
    /// `Arc<SharedStores>` clone held by an in-flight search, an inner
    /// `Arc<RwLock<VectorStore>>` captured by a `spawn_blocking` embed pass, a
    /// `SCIP(...)` env in a `scip/` subdirectory — keeps its `TrackedEnv`
    /// (and therefore its registry slot) alive until it is truly dropped.
    async fn await_lmdb_release(db_path: &Path, deadline: std::time::Instant) -> Vec<String> {
        loop {
            let holders = crate::lmdb_registry::open_holders_under(db_path);
            if holders.is_empty() || std::time::Instant::now() >= deadline {
                return holders;
            }
            tokio::time::sleep(std::time::Duration::from_millis(
                crate::constants::DB_DELETE_ENV_RELEASE_POLL_MS,
            ))
            .await;
        }
    }

    /// Best-effort delete of an orphaned `.codesearch.db` directory, called
    /// from a background indexing task's post-build guard when its alias was
    /// removed (or cancelled) mid-build. The caller MUST drop its own
    /// `Arc<SharedStores>` clone BEFORE calling this — that closes the LMDB
    /// env synchronously (the `spawn_blocking` build already released its
    /// `Arc<RwLock<VectorStore>>` clone on return), so the directory is no
    /// longer locked on Windows and the remove can succeed. This is the
    /// guaranteed backstop for the in-build case: `remove_repo`'s own
    /// delete retry gives up once the alias is torn down, but the task that
    /// actually held the handle is the one best placed to delete the dir
    /// right after releasing it. Failures are non-fatal — the repo is already
    /// unregistered, and a serve restart reaps any leftover.
    fn remove_orphaned_db_dir(alias: &str, db_path: &std::path::Path) {
        // The strong shared-env cache may still hold the SCIP env for this
        // dir; release it or the delete below fails with a sharing violation.
        crate::lmdb_registry::close_shared_envs_under(db_path);
        match std::fs::remove_dir_all(db_path) {
            Ok(()) => tracing::info!(
                "Self-cleanup deleted orphaned DB dir for '{}': {}",
                alias,
                db_path.display()
            ),
            Err(_) if !db_path.exists() => {
                tracing::debug!("Self-cleanup: DB dir for '{}' already gone", alias)
            }
            Err(e) => tracing::warn!(
                "Self-cleanup could not delete orphaned DB dir for '{}' \
                 (it will be reaped on next serve restart): {}",
                alias,
                e
            ),
        }
    }

    /// Self-clean a just-released DB directory, but ONLY when `alias` is
    /// really gone from the config.
    ///
    /// The post-build guards reach their cleanup branch via
    /// [`Self::is_alias_live`], which is false for two different reasons: the
    /// repo was removed, or its token was cancelled while the repo stayed
    /// registered (idle eviction cancels the FSW token; the stale-marker
    /// cleanup cancels the index token). Deleting on the second reason wipes
    /// the index of a live repo — the very symptom these paths exist to avoid
    /// — so the registration check, not the token, decides.
    fn self_clean_if_unregistered(&self, alias: &str, db_path: &std::path::Path) {
        Self::self_clean_if_unregistered_with(&self.config, alias, db_path);
    }

    /// [`Self::self_clean_if_unregistered`] for callers holding only a clone
    /// of the config lock (the cold-open FSW task), not `&self`.
    fn self_clean_if_unregistered_with(
        config: &std::sync::RwLock<ReposConfig>,
        alias: &str,
        db_path: &std::path::Path,
    ) {
        // Poisoned lock defaults to "registered": here the fallback decides
        // whether to DELETE, so it must fail towards keeping the directory —
        // unlike `is_alias_live`, whose `false` merely means "stop".
        let registered = config
            .read()
            .map(|c| c.resolve(alias).is_some())
            .unwrap_or(true);
        if registered {
            tracing::info!(
                "Index task for '{}' ended but the repo is still registered — keeping its DB \
                 dir",
                alias
            );
            return;
        }
        Self::remove_orphaned_db_dir(alias, db_path);
    }

    /// True iff `alias` is still registered in the config AND its indexing
    /// `CancellationToken` has not been cancelled.
    ///
    /// Used by the `add_repo` background task to decide whether to proceed past
    /// `force_reindex_with_stores` into `build_index` / `restart_fsw`. If the
    /// repo was removed mid-index (`remove_repo` unregistered it and cancelled
    /// the token), the detached task must stop instead of resurrecting the
    /// alias — writing a fresh HNSW graph / starting a new FSW for a repo the
    /// user just deleted.
    fn is_alias_live(&self, alias: &str, token: &CancellationToken) -> bool {
        !token.is_cancelled()
            && self
                .config
                .read()
                .map(|c| c.resolve(alias).is_some())
                .unwrap_or(false)
    }

    /// Spawn the FSW background task for a repo after it has been stopped.
    ///
    /// Creates a fresh IndexManager, performs an initial incremental refresh,
    /// then starts the continuous file watcher loop. Updates the RepoState with
    /// the new cancel token and IndexManager.
    async fn restart_fsw(self: &Arc<Self>, alias: &str, stores: Arc<SharedStores>) {
        // Cancel whatever token the state still holds for this alias before
        // joining: a caller that skipped stop_fsw, or a raced second restart,
        // would otherwise leave the previous task running while the entry is
        // overwritten below — an uncancellable orphan watcher holding the
        // repo's LMDB handles until serve restart.
        if let Some(entry) = self.repos.get(alias) {
            if let RepoState::Write { cancel_token, .. } = entry.value() {
                cancel_token.cancel();
            }
        }

        // The caller already cancelled the previous FSW task via stop_fsw.
        // Await its exit so its Arc<SharedStores>/Arc<IndexManager> clones drop
        // before we spawn a new task against the same stores (and so the old
        // handle is removed from fsw_tasks before we insert a fresh one below).
        self.await_fsw_shutdown(alias).await;

        let path = {
            let config = match self.config.read() {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!(
                        "Cannot restart FSW for '{}': config lock poisoned: {}",
                        alias,
                        e
                    );
                    return;
                }
            };
            match config.resolve(alias) {
                Some(p) => p,
                None => {
                    tracing::error!("Cannot restart FSW: alias '{}' not in config", alias);
                    return;
                }
            }
        };
        let db_path = path.join(DB_DIR_NAME);
        let pool = self.embedding_pool();

        match IndexManager::new_without_refresh(&path, stores.clone(), Some(pool.clone())).await {
            Ok(im) => {
                let im_arc = Arc::new(im);
                let token = CancellationToken::new();
                let alias_bg = alias.to_string();
                let project_path = path.clone();
                let db_path_bg = db_path.clone();
                let stores_bg = stores.clone();
                let im_for_task = im_arc.clone();
                let token_for_task = token.clone();
                let notifier = self.make_csharp_notifier(alias);
                let indexing_cb = self.make_indexing_status_callback(alias);
                let state_for_task = Arc::clone(self);

                let fsw_handle = tokio::spawn(async move {
                    if let Err(e) = im_for_task.start_watching(&token_for_task).await {
                        tracing::warn!("Could not pre-start FSW for '{}': {}", alias_bg, e);
                    }

                    if let Err(e) = IndexManager::perform_incremental_refresh_with_stores(
                        &project_path,
                        &db_path_bg,
                        &stores_bg,
                        &token_for_task,
                        Some(&pool),
                        None,
                    )
                    .await
                    {
                        tracing::error!("Post-reindex refresh for '{}' failed: {}", alias_bg, e);
                    }

                    if token_for_task.is_cancelled() {
                        // The repo was removed (or cancelled) during the
                        // just-finished uninterruptible build phase of the
                        // refresh. `await_fsw_shutdown` detached this task on
                        // purpose; drop our handles — `im_for_task` holds a
                        // SharedStores ref via IndexManager and `stores_bg` is
                        // the direct clone — so the LMDB env closes, then
                        // self-clean the orphaned DB dir instead of leaving it
                        // on disk until a serve restart.
                        drop(im_for_task);
                        drop(stores_bg);
                        state_for_task.self_clean_if_unregistered(&alias_bg, &db_path_bg);
                        return;
                    }

                    if let Err(e) = im_for_task
                        .start_file_watcher(token_for_task, Some(notifier), Some(indexing_cb))
                        .await
                    {
                        tracing::error!("File watcher for '{}' stopped: {}", alias_bg, e);
                    }
                });

                self.fsw_tasks.insert(alias.to_string(), fsw_handle);

                if let Some(mut entry) = self.repos.get_mut(alias) {
                    // A raced second restart may have installed a newer task
                    // while this one awaited the old task's exit: cancel its
                    // token before overwriting, so the surviving watcher is
                    // always the cancellable one this block installs.
                    if let RepoState::Write { cancel_token, .. } = entry.value() {
                        cancel_token.cancel();
                    }
                    *entry.value_mut() = RepoState::Write {
                        stores,
                        index_manager: Some(im_arc),
                        cancel_token: token,
                    };
                }
                tracing::info!("Restarted FSW for '{}'", alias);
            }
            Err(e) => {
                tracing::warn!(
                    "IndexManager init failed for '{}': {} - FSW not restarted, searches still work",
                    alias, e
            );
            }
        }
    }

    /// Warm up a repo by opening its DB, building the vector index, and performing
    /// an incremental refresh — but WITHOUT starting the file system watcher.
    ///
    /// This is used during background pre-warming so the server accepts connections
    /// immediately while repos become search-ready one-by-one. When a repo in `Warm`
    /// state is first queried, `get_or_open_stores()` will transition it to `Write`
    /// and start the FSW lazily.
    pub(crate) async fn warmup_repo(
        self: &Arc<Self>,
        alias: &str,
    ) -> std::result::Result<(), String> {
        let _ = self.reload_if_changed();

        // Same stale-failure rule as `get_or_open_stores`: a cached
        // `Conflicted` is dropped so warmup re-attempts the open instead of
        // replaying the cached error — a repo that is only ever warmed would
        // otherwise stay conflicted for the serve lifetime.
        if self.clear_cached_conflict(alias) {
            tracing::info!(
                "Retrying open for '{}' (clearing cached conflict rather than replaying it)",
                alias
            );
        }

        // Fast path: already opened in any state
        if let Some(entry) = self.repos.get(alias) {
            match entry.value() {
                RepoState::Write { .. } | RepoState::Warm { .. } | RepoState::Readonly { .. } => {
                    return Ok(());
                }
                RepoState::Conflicted => return Err(Self::conflicted_msg(alias)),
            }
        }

        // Single-flight per alias (see get_or_open_stores): a warmup racing a
        // first query — or another warmup — must not reach try_open_stores
        // twice, or the loser trips the LMDB double-open guard and the repo
        // wedges as an incurable Conflicted (todo #131).
        let open_lock = self.open_lock(alias);
        let open_guard = open_lock.lock().await;
        if let Some(entry) = self.repos.get(alias) {
            match entry.value() {
                RepoState::Write { .. } | RepoState::Warm { .. } | RepoState::Readonly { .. } => {
                    return Ok(());
                }
                RepoState::Conflicted => return Err(Self::conflicted_msg(alias)),
            }
        }

        let (path, force_readonly) = {
            let config = self
                .config
                .read()
                .map_err(|e| format!("Mutex poisoned: {}", e))?;
            let p = config
                .resolve(alias)
                .ok_or_else(|| format!("Unknown alias '{}'", alias))?;
            let ro = config.repo_read_only.get(alias) == Some(&true);
            (p, ro)
        };

        let db_path = path.join(DB_DIR_NAME);

        // Open stores: existence check + write/readonly/conflicted logic.
        let stores = match self.try_open_stores(alias, &db_path, false, force_readonly, None)? {
            OpenedStores::Readonly(stores) => {
                // Already registered as Readonly by try_open_stores.
                //
                // A read-only store can never repair itself: `build_index()`
                // needs a write txn that MDB_RDONLY rejects, so if the snapshot
                // this repo was restored from was taken before its HNSW graph
                // was committed, `search()` fails with "Index not built" and the
                // repo silently answers 0 results forever. That is invisible in
                // `/status` (the repo reports "readonly", chunk counts look
                // healthy) and previously cost a multi-round debugging spiral —
                // so state it loudly, once, at warmup.
                // `index_health()` (not `stats()`) on purpose: this arm is the
                // cheap path that keeps the 2 GiB replica alive, and `stats()`
                // would deserialize every chunk just to count unique paths.
                match stores.vector_store.read().await.index_health() {
                    Ok((total_chunks, false)) if total_chunks > 0 => warn!(
                        "Warmup '{}': opened READ-ONLY but its vector index has no HNSW graph \
                         ({} chunks present). Semantic search will return 0 results for this \
                         repo. The graph must be built by a WRITE-mode run before the snapshot \
                         is taken; a read-only store cannot build one.",
                        alias, total_chunks
                    ),
                    Ok(_) => {}
                    Err(e) => warn!(
                        "Warmup '{}': opened READ-ONLY but could not read index health: {}",
                        alias, e
                    ),
                }
                // Touch for the reaper clock only: see touch_access_cold.
                self.touch_access_cold(alias);
                return Ok(());
            }
            OpenedStores::Write(s) => s,
        };

        // Build vector index from existing data.
        //
        // `build_index()` is a synchronous, CPU-heavy operation (HNSW graph
        // construction). Running it directly on a tokio worker thread starves
        // the async executor and makes `/health` time out during warmup, so it
        // is offloaded to `spawn_blocking`. Index health is read first under a
        // short `.read()` lock to decide whether a build is even needed —
        // `index_health()` rather than `stats()`, since the predicate needs
        // exactly `(total_chunks, indexed)` and `stats()` would deserialize
        // every chunk in the store just to count unique file paths.
        let needs_build = {
            let vstore = stores.vector_store.read().await;
            match vstore.index_health() {
                Ok((total_chunks, false)) if total_chunks > 0 => Some(total_chunks),
                Ok(_) => None,
                Err(e) => {
                    warn!("Warmup '{}': could not read index health: {}", alias, e);
                    None
                }
            }
        };
        if let Some(total_chunks) = needs_build {
            // HNSW construction is one of the heaviest single operations a repo
            // can do; draw the process-wide job permit around it.
            let _job_permit = stores.acquire_job_permit().await;
            info!(
                "Warmup '{}': building vector index ({} existing chunks)",
                alias, total_chunks
            );
            let vector_store = Arc::clone(&stores.vector_store);
            match tokio::task::spawn_blocking(move || {
                let mut vstore = vector_store.blocking_write();
                vstore.build_index()
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    warn!("Warmup '{}': failed to build vector index: {}", alias, e)
                }
                Err(e) => warn!(
                    "Warmup '{}': build vector index task panicked: {}",
                    alias, e
                ),
            }
        }

        // Begin the indexing marker BEFORE registering as Warm: FSW's gate
        // (`!touch || self.is_indexing(alias)`) is checked by a concurrent
        // query the instant the repo appears in `self.repos`, so the marker
        // must already be visible or FSW can start and race warmup's
        // unsaved file_meta.
        let warmup_marker_acquired = self.begin_indexing(alias, IndexingOwner::Warmup);

        // Register as Warm BEFORE the refresh and release the single-flight
        // lock: a refresh of a large repo takes minutes, and queries must be
        // answered from the existing data meanwhile instead of queueing on
        // `open_lock`. FSW is started lazily on first query.
        self.repos.insert(
            alias.to_string(),
            RepoState::Warm {
                stores: Arc::clone(&stores),
            },
        );
        // Start the idle timer for the reaper ONLY — the persisted
        // sidecar must not learn "used today" from a warmup open:
        // touch_access_cold feeds last_access without touching
        // last_access_wall. A real query resets via touch_access.
        self.touch_access_cold(alias);
        drop(open_guard);

        // Tracked like any reindex: status reports "indexing", the reaper
        // leaves the repo alone, and a concurrent reindex is not doubled.
        if !warmup_marker_acquired {
            info!(
                "Warmup '{}': another indexing run is active, skipping refresh",
                alias
            );
            return Ok(());
        }
        // Warmup runs at startup (pre-warm), never in response to a user action.
        // Its token lives in `preempt_tokens` rather than being a throwaway
        // `CancellationToken::new()`: a `force` reindex must be able to cancel
        // an in-flight warmup pass (which can run for hours on a large repo)
        // instead of being 409-rejected by it. A real user-initiated cancel
        // routes through the RepoState::Write token owned by the live task
        // instead.
        let preempt = self.preempt_token(alias);
        let pool = self.embedding_pool();
        // Large-repo warmups run past MAX_INDEXING_SECS; the per-batch heartbeat
        // keeps the marker alive so the reaper and FSW keep honouring it.
        let heartbeat: IndexingHeartbeat = {
            let state = Arc::clone(self);
            let alias_hb = alias.to_string();
            Arc::new(move || state.renew_indexing(&alias_hb, IndexingOwner::Warmup))
        };
        // Same transient-FTS redrive as the add/reindex paths: the warmup
        // commit is just as exposed to the AV/Search-Indexer lock race, and
        // a warmup failure without a retry leaves the repo re-embedded but
        // uncommitted (field incident: a warmup refresh, 15 Oct 2026).
        const FTS_TRANSIENT_BACKOFFS: [std::time::Duration; 2] = [
            std::time::Duration::from_secs(5),
            std::time::Duration::from_secs(20),
        ];
        let refreshed = IndexManager::retry_on_transient_fts(&FTS_TRANSIENT_BACKOFFS, || async {
            IndexManager::perform_incremental_refresh_with_stores(
                &path,
                &db_path,
                &stores,
                &preempt,
                Some(&pool),
                Some(&heartbeat),
            )
            .await
        })
        .await;
        self.end_indexing(alias, IndexingOwner::Warmup);
        if let Err(e) = refreshed {
            tracing::warn!("Warmup '{}': incremental refresh failed: {}", alias, e);
        }
        Ok(())
    }

    /// Try to open a repo by alias. Returns a clone of the Arc<SharedStores>
    /// if successful, or an error string if conflicted/unknown.
    ///
    /// `touch`: when true, records the access time for idle-eviction tracking.
    /// Pass false for fan-out paths (e.g., multi-repo status, get_chunk candidate
    /// scanning) that should NOT reset the idle timer on every repo.
    pub(crate) async fn get_or_open_stores(
        &self,
        alias: &str,
        touch: bool,
    ) -> std::result::Result<Arc<SharedStores>, String> {
        let _ = self.reload_if_changed();
        // Validate even the cached-store path: changing the active strategy
        // never authorizes queries against another vector space.
        if let Some(path) = self.config_snapshot().resolve(alias) {
            let db = path.join(DB_DIR_NAME);
            if db.join("metadata.json").exists() {
                crate::embed::EmbeddingModel::validate_strategy(&db)
                    .map_err(|e| format!("{e:#}"))?;
            }
        }

        // A cached `Conflicted` is a STALE FAILURE, not a terminal state: drop it
        // and fall through to a fresh open attempt below.
        //
        // Without this the repo stays broken for the entire lifetime of the serve
        // process, and NEITHER using it nor leaving it alone can heal it.
        //
        // `Conflicted` has exactly one documented exit — idle eviction in
        // `evict_idle_repos` — and that exit is unreachable. The reaper iterates
        // `last_access`, but every path that marks a repo Conflicted (`warmup_repo`
        // and the slow path below) propagates the error with `?` BEFORE reaching
        // its `touch_access` call. A repo that conflicts on first open therefore
        // never gets a `last_access` entry at all, so the reaper never considers
        // it — no matter how long it sits idle.
        //
        // Querying it does not help either: the fast path below replays the cached
        // error verbatim, and calls `touch_access` on the way. So the only queries
        // that would register the repo for eviction are also the ones that keep
        // resetting its idle timer.
        //
        // Net effect: a transient lock — e.g. an indexing run holding the DB when
        // one query happens to arrive — is indistinguishable from permanent
        // corruption, curable only by restarting serve, while `conflicted_msg`
        // promises the exact opposite ("the next query will retry automatically").
        //
        // Re-opening is cheap when it still fails (a refused file lock), and this
        // mirrors the missing-DB path, which already refuses to cache `Conflicted`
        // for the same reason (see `missing_db_not_cached_as_conflicted`).
        //
        // `remove_if` holds the shard's write lock for the predicate check +
        // removal (same primitive as `is_indexing` above), so this can only ever
        // delete an entry that is STILL `Conflicted` at the moment of removal.
        // A plain `get()` + unconditional `remove()` would be a check-then-act
        // race: between the check and the removal, another thread could install
        // a fresh `RepoState::Write` for this alias (e.g. `add_repo_handler` or
        // the force-reindex path), and the unconditional removal would delete
        // that live entry instead — dropping its `cancel_token` without
        // cancelling it, unlike every other removal site in this file.
        if self.clear_cached_conflict(alias) {
            tracing::info!(
                "Retrying open for '{}' (clearing cached conflict rather than replaying it)",
                alias
            );
        }

        // A repo removed from the config must not keep serving from the cache.
        // The reaper owns the routine drain (bounded release, no query needed),
        // but a query that names the removed alias releases it right here —
        // cancel, drop, join — and then fails as unknown, exactly as if it had
        // never been open. Without this the fast path below would serve the
        // ghost until the reaper's next sweep.
        if self.repos.contains_key(alias)
            && self
                .config
                .read()
                .map(|c| !c.repos.contains_key(alias))
                .unwrap_or(false)
        {
            // Path-less backstop: this drain runs when a query hits a
            // removed alias before the reaper's sweep. The removed root's
            // path is unknown here (the config already dropped it), so the
            // containing watcher's restart waits for the reaper's paired
            // reload diff instead of skipping it entirely.
            self.drain_aliases(&[alias.to_string()]).await;
            return Err(format!("Unknown alias '{}'", alias));
        }

        // Fast path: already opened
        if let Some(result) = self.try_cached_stores(alias, touch) {
            return result;
        }

        // Single-flight per alias: wait for any in-flight cold open of this
        // repo, then re-check the cache. Without this, two concurrent cold
        // opens both reach try_open_stores; the second trips the LMDB
        // double-open guard and caches Conflicted — incurable while the first
        // opener holds its env (todo #131).
        let _open_guard = self.acquire_open_lock_bounded(alias).await?;
        if let Some(result) = self.try_cached_stores(alias, touch) {
            return result;
        }

        // Slow path: need to open
        let (path, force_readonly) = {
            let config = self
                .config
                .read()
                .map_err(|e| format!("Mutex poisoned: {}", e))?;
            let p = config
                .resolve(alias)
                .ok_or_else(|| format!("Unknown alias '{}'", alias))?;
            let ro = config.repo_read_only.get(alias) == Some(&true);
            (p, ro)
        };

        let db_path = path.join(DB_DIR_NAME);

        // Open stores: existence check + write/readonly/conflicted logic.
        let opened = self.try_open_stores(alias, &db_path, false, force_readonly, None)?;
        // Tripwire (#317): reaching here means the repo was not cached, so
        // this is a real cold open — count it (the incident's 166x "Opened
        // repo in write mode" storm).
        self.cold_open_counts
            .entry(alias.to_string())
            .or_default()
            .fetch_add(1, Ordering::Relaxed);
        let stores = match opened {
            OpenedStores::Readonly(s) => {
                // Already registered as Readonly; touch and return. Fan-out
                // (touch=false) opens take the cold variant — a status
                // listing must not re-stamp the persisted sidecar (the
                // warmup age gate's input) any more than a warmup open does.
                if touch {
                    self.touch_access(alias);
                } else {
                    self.touch_access_cold(alias);
                }
                return Ok(s);
            }
            OpenedStores::Write(s) => s,
        };

        // Ensure the HNSW vector index is built from existing data.
        // `indexed` is NOT "false until we build": VectorStore::new probes the
        // persisted arroy graph at open time (`Reader::open(...).is_ok()`), so it is
        // already true for a store whose graph was committed by a previous run — which
        // is exactly how a read-only replica can serve a snapshot it cannot build.
        // It is false when the graph is absent OR when items were inserted after the
        // last build (arroy reports NeedBuild); without this, search fails with
        // "Index not built" until the background refresh completes.
        // build_index() is CPU-heavy — offload to the blocking pool so the async
        // runtime is not stalled while building the HNSW index for large repos.
        //
        // Foreground priority (card #291): the open must not queue behind a
        // heavy job holding the single slot. Probe BEFORE acquiring the
        // permit and take it only when an HNSW build is actually required —
        // a search on an unopened repo answers from the persisted graph
        // without touching the job gate. When a build is needed the permit
        // is still held across it; the in-permit re-check below keeps that
        // race-free.
        let needs_build = {
            let vector_store = Arc::clone(&stores.vector_store);
            match tokio::task::spawn_blocking(move || {
                let vstore = vector_store.blocking_read();
                vstore.index_health()
            })
            .await
            {
                Ok(Ok((total_chunks, false))) if total_chunks > 0 => true,
                Ok(_) => false,
                Err(e) => {
                    warn!("Could not read index health for '{}': {:#}", alias, e);
                    false
                }
            }
        };

        // Tripwire (#317): sample the graph state at open time — `true` means
        // the next build is required, the incident's trigger. Stored, not
        // probed, so the status pass needs no store locks.
        self.vector_graph_dirty
            .insert(alias.to_string(), needs_build);

        // Insert-first (todo #317, defect B): publish the freshly opened
        // stores BEFORE the permit wait and the possibly minutes-long HNSW
        // build, so concurrent and retrying callers hit the cache and are
        // answered from the persisted graph instead of each cold-opening the
        // repo again (the observed 166x "Opened repo in write mode" storm).
        // The ColdOpen marker keeps `try_cached_stores` from transitioning
        // Warm → Write — and so from spawning a second FSW — until our own
        // FSW setup below has replaced the entry. Mirrors `warmup_repo`,
        // which registers Warm before its refresh for the same reason.
        let mut cold_open_marker = false;
        if needs_build && self.begin_indexing(alias, IndexingOwner::ColdOpen) {
            cold_open_marker = true;
            self.repos.insert(
                alias.to_string(),
                RepoState::Warm {
                    stores: Arc::clone(&stores),
                },
            );
            // Reaper clock only — the real touch happens on the return paths
            // below; see touch_access_cold.
            self.touch_access_cold(alias);
            // The cache is populated, so a waiter on the alias open lock
            // re-checks and hits: holding the guard across the build would
            // only park it until the bounded-wait error.
            drop(_open_guard);
        }

        let _job_permit = if needs_build {
            Some(stores.acquire_job_permit().await)
        } else {
            None
        };
        if needs_build {
            let vector_store = Arc::clone(&stores.vector_store);
            let alias_owned = alias.to_string();
            match tokio::task::spawn_blocking(move || {
                let mut vstore = vector_store.blocking_write();
                // `index_health()`, not `stats()` — the predicate needs exactly
                // `(total_chunks, indexed)`, while `stats()` deserializes every
                // ChunkMetadata in the store just to count unique file paths.
                // Same two values from the same source, on a memory-sensitive path.
                match vstore.index_health() {
                    Ok((total_chunks, false)) if total_chunks > 0 => {
                        info!(
                            "Building vector index for '{}' ({} existing chunks)",
                            alias_owned, total_chunks
                        );
                        if let Err(e) = vstore.build_index() {
                            warn!("Failed to build vector index for '{}': {}", alias_owned, e);
                        }
                    }
                    Ok(_) => {} // already indexed or no chunks
                    Err(e) => warn!("Could not read index health for '{}': {}", alias_owned, e),
                }
            })
            .await
            {
                Ok(()) => {}
                Err(e) => warn!("warmup: build_index task panicked for '{}': {:?}", alias, e),
            }
        }

        let stores_arc = stores;

        // Fan-out / candidate-detection callers pass touch=false.
        // Open as Warm only — no FSW, no IndexManager overhead.
        // Always update last_access so the reaper can evict this repo after idle timeout.
        if !touch {
            self.repos.insert(
                alias.to_string(),
                RepoState::Warm {
                    stores: stores_arc.clone(),
                },
            );
            // Reaper clock only — the persisted sidecar must not learn
            // "used today" from a fan-out/status open, or every status
            // listing re-stamps the whole fleet and the next boot's warmup
            // gate (CODESEARCH_WARMUP_MAX_AGE_DAYS) sees every repo as
            // recently used. Same contract as the warmup/cold-open paths.
            self.touch_access_cold(alias);
            // End only after the insert: until the entry reflects the final
            // state, a live marker is what stops a concurrent touch=true
            // query from transitioning Warm → Write under us.
            if cold_open_marker {
                self.end_indexing(alias, IndexingOwner::ColdOpen);
            }
            return Ok(stores_arc);
        }

        // Explicit project query (touch=true) — start FSW, full Write mode.
        // On failure, still store as Write — searches keep working, live updates disabled.
        let (index_manager_opt, cancel_token) = {
            let alias_clone = alias.to_string();
            let pool = self.embedding_pool();
            match IndexManager::new_without_refresh(&path, stores_arc.clone(), Some(pool.clone()))
                .await
            {
                Ok(im) => {
                    let im_arc = Arc::new(im);
                    let token = CancellationToken::new();
                    let project_path = path.clone();
                    let db_path_clone = db_path.clone();
                    let stores_for_task = stores_arc.clone();
                    let im_for_task = im_arc.clone();
                    let token_for_task = token.clone();
                    let config_for_task = self.config.clone();
                    let notifier = self.make_csharp_notifier(alias);
                    let indexing_cb = self.make_indexing_status_callback(alias);

                    let fsw_handle = tokio::spawn(async move {
                        // Pre-start FSW so changes during initial refresh aren't lost
                        if let Err(e) = im_for_task.start_watching(&token_for_task).await {
                            tracing::warn!("Could not pre-start FSW for '{}': {}", alias_clone, e);
                        }

                        // Initial incremental refresh
                        if let Err(e) = IndexManager::perform_incremental_refresh_with_stores(
                            &project_path,
                            &db_path_clone,
                            &stores_for_task,
                            &token_for_task,
                            Some(&pool),
                            None,
                        )
                        .await
                        {
                            tracing::error!("Initial refresh for '{}' failed: {}", alias_clone, e);
                        }

                        if token_for_task.is_cancelled() {
                            // The incremental refresh above may have finished a
                            // build that `remove_repo` could not interrupt; this
                            // detached task is now the last holder of the LMDB
                            // handles (remove_repo already dropped the repos entry
                            // and gave up awaiting this task). Release both Arcs to
                            // close the env synchronously, then self-clean the
                            // orphaned DB dir — matching the add_repo/reindex
                            // post-build guards so the detach-on-timeout promise
                            // in `await_fsw_shutdown` actually holds.
                            drop(im_for_task);
                            drop(stores_for_task);
                            // The token alone does not imply removal: idle
                            // eviction cancels this same token while the repo
                            // stays registered, so the registration check —
                            // not the token — decides whether the dir is
                            // truly orphaned.
                            Self::self_clean_if_unregistered_with(
                                &config_for_task,
                                &alias_clone,
                                &db_path_clone,
                            );
                            return;
                        }

                        // Main file watcher loop — runs until cancel_token fires
                        if let Err(e) = im_for_task
                            .start_file_watcher(token_for_task, Some(notifier), Some(indexing_cb))
                            .await
                        {
                            tracing::error!("File watcher for '{}' stopped: {}", alias_clone, e);
                        }
                    });
                    self.fsw_tasks.insert(alias.to_string(), fsw_handle);

                    (Some(im_arc), token)
                }
                Err(e) => {
                    tracing::warn!(
                        "IndexManager init failed for '{}': {} — searches work, live updates disabled",
                        alias_clone,
                        e
                    );
                    let token = CancellationToken::new();
                    token.cancel();
                    (None, token)
                }
            }
        };

        self.repos.insert(
            alias.to_string(),
            RepoState::Write {
                stores: stores_arc.clone(),
                index_manager: index_manager_opt,
                cancel_token,
            },
        );
        // touch=true is guaranteed here (fan-out returns early above as Warm).
        self.touch_access(alias);
        // The entry is Write now: `try_cached_stores` answers from it directly
        // and no longer needs the marker's Warm-transition guard.
        if cold_open_marker {
            self.end_indexing(alias, IndexingOwner::ColdOpen);
        }
        Ok(stores_arc)
    }

    /// Spawn the file system watcher for a repo that was warmed up without FSW.
    ///
    /// Called from `get_or_open_stores()` when a `Warm` repo receives its first
    /// actual query. Transitions `Warm` → `Write` with a live FSW.
    fn spawn_fsw_for_warm(
        &self,
        alias: &str,
        project_path: &std::path::Path,
        stores: Arc<SharedStores>,
        entry: &mut dashmap::mapref::one::RefMut<String, RepoState>,
    ) {
        let alias_bg = alias.to_string();
        let path_bg = project_path.to_path_buf();
        let stores_bg = stores.clone();
        let notifier = self.make_csharp_notifier(alias);
        let indexing_cb = self.make_indexing_status_callback(alias);

        let cancel_token = CancellationToken::new();
        let token_for_task = cancel_token.clone();
        let pool_bg = self.embedding_pool();

        // Fire-and-forget: create IndexManager + start FSW in background.
        // We don't block the first query — the repo is already searchable from the Warm state.
        let fsw_handle = tokio::spawn(async move {
            if token_for_task.is_cancelled() {
                return;
            }

            match IndexManager::new_without_refresh(
                &path_bg,
                stores_bg.clone(),
                Some(pool_bg.clone()),
            )
            .await
            {
                Ok(im) => {
                    let im_arc = Arc::new(im);
                    let im_for_task = im_arc.clone();

                    if token_for_task.is_cancelled() {
                        return;
                    }

                    if let Err(e) = im_for_task.start_watching(&token_for_task).await {
                        tracing::warn!(
                            "Lazy FSW start for '{}': pre-start failed: {}",
                            alias_bg,
                            e
                        );
                    }

                    if token_for_task.is_cancelled() {
                        return;
                    }

                    // Initial incremental refresh, mirroring the cold-open task:
                    // a Warm repo's text index dates from warmup, so a branch
                    // switch (or any edit) since then is invisible — the fresh
                    // watcher baseline cannot see it either (todo #329).
                    let warm_db = path_bg.join(DB_DIR_NAME);
                    if let Err(e) = IndexManager::perform_incremental_refresh_with_stores(
                        &path_bg,
                        &warm_db,
                        &stores_bg,
                        &token_for_task,
                        Some(&pool_bg),
                        None,
                    )
                    .await
                    {
                        tracing::error!("Initial refresh for '{}' failed: {}", alias_bg, e);
                    }

                    if token_for_task.is_cancelled() {
                        return;
                    }

                    if let Err(e) = im_for_task
                        .start_file_watcher(token_for_task, Some(notifier), Some(indexing_cb))
                        .await
                    {
                        tracing::error!("Lazy FSW for '{}' stopped: {}", alias_bg, e);
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "Lazy FSW for '{}': IndexManager init failed: {} — live updates disabled",
                        alias_bg,
                        e
                    );
                }
            }
        });
        self.fsw_tasks.insert(alias.to_string(), fsw_handle);

        // Transition to Write immediately so future requests see this repo as active.
        // The IndexManager is created inside the spawned task, so we store None here.
        // The cancel_token is the real token used by that task and can stop FSW via stop_fsw().
        *entry.value_mut() = RepoState::Write {
            stores,
            index_manager: None,
            cancel_token,
        };
        tracing::info!("Lazy FSW started for '{}' (Warm → Write)", alias);
    }

    fn get_dimensions_for_path(&self, db_path: &std::path::Path) -> usize {
        let metadata_path = db_path.join("metadata.json");
        if let Ok(content) = std::fs::read_to_string(&metadata_path) {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(dims) = json.get("dimensions").and_then(|v| v.as_u64()) {
                    return dims as usize;
                }
            }
        }
        crate::constants::DEFAULT_EMBEDDING_DIMENSIONS // default
    }

    /// Opens (or creates) LMDB/Tantivy stores for the repo at db_path.
    ///
    /// `allow_create=false`: warmup / incremental reindex path — fails if DB is missing.
    /// `allow_create=true`:  force-reindex / add-repo path — creates fresh DB if missing.
    ///
    /// `dimension_override` forces the embeddings dimension (e.g. a model
    /// override on `POST /repos`); `None` reads it from `metadata.json`. The
    /// caller must have made the on-disk store consistent with the override
    /// (a fresh DB, or one whose data will be cleared by the reindex) — opening
    /// a store at a different dimension than its vectors were written with
    /// yields a dimension mismatch on the first insert.
    fn try_open_stores(
        &self,
        alias: &str,
        db_path: &Path,
        allow_create: bool,
        force_readonly: bool,
        dimension_override: Option<usize>,
    ) -> std::result::Result<OpenedStores, String> {
        if !db_path.exists() && !allow_create {
            let parent = db_path
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            return Err(format!(
                "Database not found at {}. This usually means the repo was removed externally. \
                 Run `codesearch index add {}` to recreate, or `codesearch index rm {}` to clean up the config entry.",
                db_path.display(),
                parent,
                parent
            ));
        }

        let dims = dimension_override.unwrap_or_else(|| self.get_dimensions_for_path(db_path));

        // Read-only requested via the per-repo `repo_read_only` config flag:
        // open readonly directly and never attempt a write open. This makes
        // warmup return early (no incremental-refresh embedding), which is the
        // point for large static corpora on a memory-constrained replica.
        if force_readonly {
            return match SharedStores::new_readonly(db_path, dims) {
                Ok(s) => {
                    info!("Opened repo in readonly mode (forced by config): {}", alias);
                    let stores_arc = Arc::new(s.with_job_gate(Arc::clone(&self.job_gate)));
                    self.repos.insert(
                        alias.to_string(),
                        RepoState::Readonly {
                            stores: stores_arc.clone(),
                        },
                    );
                    Ok(OpenedStores::Readonly(stores_arc))
                }
                Err(e) => Err(self.cache_conflict(alias, db_path, &format!("{e:#}"))),
            };
        }

        match SharedStores::new(db_path, dims) {
            Ok(s) => {
                info!("Opened repo in write mode: {}", alias);
                Ok(OpenedStores::Write(Arc::new(
                    s.with_job_gate(Arc::clone(&self.job_gate))
                        .with_alias(alias),
                )))
            }
            Err(write_err) => {
                if allow_create {
                    return Err(format!(
                        "Failed to open/create database for {}: {}",
                        alias, write_err
                    ));
                }
                // The fallback used to swallow this error — a startup window
                // losing the lock race to a CLI index run or a standalone MCP
                // process looked identical to a corrupt DB in the logs.
                warn!(
                    "Write open failed for {} ({}); falling back to readonly — recovers to write mode once the lock is released",
                    alias, write_err
                );
                match SharedStores::new_readonly(db_path, dims) {
                    Ok(s) => {
                        info!("Opened repo in readonly mode: {}", alias);
                        let stores_arc = Arc::new(
                            s.with_job_gate(Arc::clone(&self.job_gate))
                                .with_alias(alias),
                        );
                        self.repos.insert(
                            alias.to_string(),
                            RepoState::Readonly {
                                stores: stores_arc.clone(),
                            },
                        );
                        Ok(OpenedStores::Readonly(stores_arc))
                    }
                    Err(e) => Err(self.cache_conflict(alias, db_path, &format!("{e:#}"))),
                }
            }
        }
    }

    /// Get all registered aliases.
    pub(crate) fn aliases(&self) -> Vec<String> {
        let _ = self.reload_if_changed();
        let config = match self.config.read() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("Config lock poisoned: {}", e);
                return Vec::new();
            }
        };
        config.repos.keys().cloned().collect()
    }

    /// Get the lock status string for a given alias from the DashMap.
    /// Returns None if the alias is not yet opened (never queried).
    pub(crate) fn repo_lock_status(&self, alias: &str) -> Option<&'static str> {
        match self.repos.get(alias) {
            Some(entry) => match entry.value() {
                RepoState::Write { .. } => Some("write"),
                RepoState::Warm { .. } => Some("warm"),
                RepoState::Readonly { .. } => Some("readonly"),
                RepoState::Conflicted => Some("conflicted"),
            },
            None => None,
        }
    }

    /// True when this process itself keeps `alias`'s DB busy: an indexing run,
    /// or an LMDB env still held by an evicted-but-referenced `SharedStores`
    /// (e.g. an in-flight handler). A file-lock probe cannot tell that apart
    /// from another process, so status must ask this first.
    pub(crate) fn is_held_in_process(&self, alias: &str, db_path: &Path) -> bool {
        self.is_indexing(alias) || !crate::lmdb_registry::open_holders_under(db_path).is_empty()
    }

    /// Get the SharedStores for an already-opened repo (no DB open).
    /// Returns None if the repo is not opened or is in Conflicted state.
    pub(crate) fn get_opened_stores(&self, alias: &str) -> Option<Arc<SharedStores>> {
        self.repos.get(alias).and_then(|entry| match entry.value() {
            RepoState::Write { stores, .. } => Some(stores.clone()),
            RepoState::Warm { stores } => Some(stores.clone()),
            RepoState::Readonly { stores } => Some(stores.clone()),
            RepoState::Conflicted => None,
        })
    }

    /// Get the config (for listing all registered repos and groups).
    /// Triggers reload_if_changed first.
    pub(crate) fn config_snapshot(&self) -> ReposConfig {
        let _ = self.reload_if_changed();
        self.config
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Persist the repos config to disk, honoring `config_path_override`.
    ///
    /// Handlers MUST call this instead of `ReposConfig::save()` directly, so that
    /// writes land in the same file `reload_if_changed` reads from. In production
    /// `config_path_override` is `None`, making this identical to `config.save()`
    /// (the real `~/.codesearch/repos.json`). In tests the override points at a
    /// temp file, which keeps the register/remove paths hermetic and lets us
    /// assert on persistence without touching the user's real config.
    pub(crate) fn persist_config(&self, config: &ReposConfig) -> anyhow::Result<()> {
        match self.config_path_override.as_ref() {
            Some(path) => config.save_to(path)?,
            None => config.save()?,
        };
        // Adopt this write's mtime so reload_if_changed never mistakes our own
        // persist for an external edit of repos.json. Before this, every
        // debounced or handler write left the stored mtime stale, the next
        // reader (warmup / aliases / info / group resolve) reloaded the file we
        // ourselves had just written, and registrations that had landed in
        // memory after that snapshot were silently dropped — the pilot's
        // "ghost loss" of freshly registered aliases.
        let written_path = match self.config_path_override.as_ref() {
            Some(p) => Some(p.clone()),
            None => ReposConfig::path().ok(),
        };
        if let Some(path) = written_path {
            if let Ok(mtime) = std::fs::metadata(path).and_then(|m| m.modified()) {
                if let Ok(mut guard) = self.config_mtime.write() {
                    *guard = Some(mtime);
                }
            }
        }
        Ok(())
    }

    /// Resolve a group name to its constituent aliases.
    /// Returns an error if the group doesn't exist.
    ///
    /// The reserved name `ALL_GROUP_NAME` ("all") is a virtual group: it is never
    /// stored in `repos.json` but resolves dynamically to every registered alias.
    pub(crate) fn resolve_group_aliases(
        &self,
        group: &str,
    ) -> std::result::Result<Vec<String>, String> {
        let _ = self.reload_if_changed();
        let config = match self.config.read() {
            Ok(c) => c,
            Err(e) => return Err(format!("Config lock poisoned: {}", e)),
        };
        // Virtual "all" group: resolve to every registered alias (sorted for
        // deterministic ordering). Not stored in repos.json.
        if group == crate::constants::ALL_GROUP_NAME {
            let mut all: Vec<String> = config.repos.keys().cloned().collect();
            all.sort();
            return Ok(all);
        }
        config
            .groups
            .get(group)
            .map(|members| {
                // Worktree expansion: every registered repo sharing a member's
                // git identity joins the alias list (default on, per-group
                // opt-out). The virtual "all" branch above never expands.
                config.expand_group_members(group, members)
            })
            .ok_or_else(|| format!("Unknown group '{}'", group))
    }

    /// Lazily backfill `repos_meta[].git_common_dir` for a group's local
    /// members.
    ///
    /// Repos registered before the identity field existed have no recorded
    /// common dir; group expansion needs it. Computed off-thread (one git
    /// spawn per member), written back under the config write lock and
    /// persisted once, so a later deletion of the main tree cannot lose the
    /// identity again. Best-effort: a member whose identity cannot be
    /// resolved simply stays unexpanded. The virtual "all" group never
    /// expands, so it never backfills either.
    pub(crate) async fn backfill_group_identities(&self, group: &str) {
        if group == crate::constants::ALL_GROUP_NAME {
            return;
        }
        let missing: Vec<(String, std::path::PathBuf)> = {
            let config = self.config_snapshot();
            let Some(members) = config.groups.get(group) else {
                return;
            };
            members
                .iter()
                .filter(|m| !m.starts_with(crate::db_discovery::repos::REMOTE_REF_PREFIX))
                .filter_map(|alias| {
                    let path = config.repos.get(alias)?;
                    let known = config
                        .repos_meta
                        .get(alias)
                        .and_then(|m| m.git_common_dir.as_ref())
                        .is_some();
                    (!known).then(|| (alias.clone(), path.clone()))
                })
                .collect()
        };
        self.backfill_missing_identities(missing).await;
    }

    /// One-shot startup backfill: compute the git common dir for every
    /// registered repo still missing one (registered before identity capture
    /// existed, or added outside the group-resolution path). Without this, a
    /// pre-capture main tree cannot be elected main and its worktrees fall
    /// out of the family map until a group happens to include them.
    pub(crate) async fn backfill_all_missing_identities(&self) {
        let missing: Vec<(String, std::path::PathBuf)> = {
            let config = self.config_snapshot();
            config
                .repos
                .iter()
                .filter_map(|(alias, path)| {
                    let known = config
                        .repos_meta
                        .get(alias)
                        .and_then(|m| m.git_common_dir.as_ref())
                        .is_some();
                    (!known).then(|| (alias.clone(), path.clone()))
                })
                .collect()
        };
        self.backfill_missing_identities(missing).await;
    }

    async fn backfill_missing_identities(&self, missing: Vec<(String, std::path::PathBuf)>) {
        if missing.is_empty() {
            return;
        }
        let computed = tokio::task::spawn_blocking(move || {
            missing
                .into_iter()
                .map(|(alias, path)| (alias, git_common_dir_for(&path)))
                .collect::<Vec<_>>()
        })
        .await
        .ok();
        let Some(computed) = computed else {
            return;
        };
        let mut config = match self.config.write() {
            Ok(c) => c,
            Err(_) => return,
        };
        let mut changed = false;
        for (alias, identity) in computed {
            let Some(identity) = identity else {
                continue;
            };
            // Only fill when still absent: a concurrent registration may have
            // captured a fresher identity meanwhile.
            let entry = config.repos_meta.entry(alias).or_default();
            if entry.git_common_dir.is_none() {
                entry.git_common_dir = Some(identity);
                changed = true;
            }
        }
        // Persist while still holding the write guard, exactly like every
        // sibling persist site: persisting a clone after dropping the lock
        // could revert a concurrent writer's change back onto disk (the
        // "ghost loss" class persist_config's mtime adoption exists for).
        if changed {
            let _ = self.persist_config(&config);
        }
        drop(config);
    }

    /// Record that a repo was just accessed (query or reindex).
    /// Called from `get_or_open_stores(touch=true)`, `reindex_handler`,
    /// and `add_repo_handler`.
    pub(crate) fn touch_access(&self, alias: &str) {
        self.last_access
            .insert(alias.to_string(), std::time::Instant::now());
        self.last_access_wall
            .insert(alias.to_string(), Self::unix_now_ms());
    }

    /// Record an access for the REAPER CLOCK ONLY (no persisted sidecar
    /// entry). Warmup uses this: the warmup's own open must not re-stamp
    /// "last used = now" for every repo it opens — the persisted
    /// access_times.json is the warmup age gate's input, and a warmup that
    /// refreshed it kept every registered repo inside the age window
    /// forever, making `CODESEARCH_WARMUP_MAX_AGE_DAYS` ineffective.
    pub(crate) fn touch_access_cold(&self, alias: &str) {
        self.last_access
            .insert(alias.to_string(), std::time::Instant::now());
    }

    fn unix_now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn access_times_path() -> Option<std::path::PathBuf> {
        crate::constants::codesearch_home()
            .ok()
            .map(|home| home.join("access_times.json"))
    }

    /// Most-recently-used first. Never-used aliases go last; ties break on
    /// alias so the order is deterministic across boots.
    fn warmup_order(
        aliases: Vec<String>,
        access: &std::collections::HashMap<String, u64>,
    ) -> Vec<String> {
        let mut order: Vec<(String, u64)> = aliases
            .into_iter()
            .map(|alias| {
                let ts = access.get(&alias).copied().unwrap_or(0);
                (alias, ts)
            })
            .collect();
        order.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        order.into_iter().map(|(alias, _)| alias).collect()
    }

    /// Split `aliases` into `(to_warm, skipped)`: a repo warms only when its
    /// persisted last use is within `max_age_days`; `0` disables the gate.
    /// Never-used repos (no sidecar entry) stay cold — they open lazily on
    /// the first query that names them. Stale repos that are ALSO gone from
    /// disk stay registered here: the status-refresh self-heal unregisters
    /// those, warmup does not double-check paths it never opens.
    fn warmup_partition(
        aliases: Vec<String>,
        access: &std::collections::HashMap<String, u64>,
        now_ms: u64,
        max_age_days: u64,
    ) -> (Vec<String>, Vec<String>) {
        if max_age_days == 0 {
            return (aliases, Vec::new());
        }
        let cutoff_ms = max_age_days.saturating_mul(24 * 60 * 60 * 1000);
        aliases.into_iter().partition(|alias| {
            access
                .get(alias)
                .is_some_and(|ts| now_ms.saturating_sub(*ts) <= cutoff_ms)
        })
    }

    /// Effective phase-2 enablement (`0` = off). Only an exact `0` disables;
    /// anything else (unset, any other value) keeps phase-2 on — an
    /// opt-out, not a numeric gate, so no typo warning applies.
    fn phase2_symbol_rebuild_enabled() -> bool {
        std::env::var(crate::constants::PHASE2_SYMBOL_REBUILD_ENV).as_deref() != Ok("0")
    }

    /// Effective warmup max age in days (`0` = gate off). An unparsable
    /// override falls back to the default with a warning — a typo must not
    /// silently warm every registered repo.
    fn warmup_max_age_days() -> u64 {
        match std::env::var(crate::constants::WARMUP_MAX_AGE_DAYS_ENV) {
            Ok(raw) => match raw.trim().parse::<u64>() {
                Ok(days) => days,
                Err(_) => {
                    tracing::warn!(
                        "{}={} is not a number of days; using the default ({})",
                        crate::constants::WARMUP_MAX_AGE_DAYS_ENV,
                        raw,
                        crate::constants::DEFAULT_WARMUP_MAX_AGE_DAYS
                    );
                    crate::constants::DEFAULT_WARMUP_MAX_AGE_DAYS
                }
            },
            Err(_) => crate::constants::DEFAULT_WARMUP_MAX_AGE_DAYS,
        }
    }

    /// Effective auto-compact cadence in days (`0` = auto-compact off).
    /// Same typo discipline as [`Self::warmup_max_age_days`]: an unparsable
    /// override falls back to the default with a warning.
    fn compact_interval_days() -> u64 {
        match std::env::var(crate::constants::COMPACT_INTERVAL_DAYS_ENV) {
            Ok(raw) => match raw.trim().parse::<u64>() {
                Ok(days) => days,
                Err(_) => {
                    tracing::warn!(
                        "{}={} is not a number of days; using the default ({})",
                        crate::constants::COMPACT_INTERVAL_DAYS_ENV,
                        raw,
                        crate::constants::DEFAULT_COMPACT_INTERVAL_DAYS
                    );
                    crate::constants::DEFAULT_COMPACT_INTERVAL_DAYS
                }
            },
            Err(_) => crate::constants::DEFAULT_COMPACT_INTERVAL_DAYS,
        }
    }

    /// Write the wall-clock last-use map to `path` (atomic temp+rename via
    /// `atomic_write_json`). Prunes aliases no longer registered so the
    /// sidecar cannot outgrow the registry. Best-effort: a failed write only
    /// costs warmup-order fidelity, never functionality.
    fn persist_access_times_to(&self, path: &std::path::Path) {
        // Snapshot first: `touch_access` may insert into the map mid-iteration
        // (same shard-lock deadlock the reaper's snapshot avoids).
        let snapshot: Vec<(String, u64)> = self
            .last_access_wall
            .iter()
            .map(|entry| (entry.key().clone(), *entry.value()))
            .collect();
        let registered: std::collections::HashSet<String> = self.aliases().into_iter().collect();
        let mut map = serde_json::Map::new();
        for (alias, ts) in snapshot {
            if registered.contains(&alias) {
                map.insert(alias, serde_json::json!(ts));
            }
        }
        let payload = serde_json::Value::Object(map);
        if let Err(e) = crate::vectordb::atomic_write_json(path, &payload) {
            tracing::debug!(
                "persist_access_times: write to {} failed: {e:#}",
                path.display()
            );
        }
    }

    /// Persist to the default sidecar (`<codesearch_home>/access_times.json`).
    fn persist_access_times(&self) {
        match Self::access_times_path() {
            Some(path) => self.persist_access_times_to(&path),
            None => tracing::debug!("persist_access_times: no codesearch home, skipped"),
        }
    }

    /// Read a persisted last-use map. Missing/corrupt sidecar = empty map =
    /// warmup falls back to alias-sorted registry order, never an error.
    fn load_access_times_from(path: &std::path::Path) -> std::collections::HashMap<String, u64> {
        let Ok(text) = std::fs::read_to_string(path) else {
            return std::collections::HashMap::new();
        };
        serde_json::from_str(&text).unwrap_or_else(|e| {
            tracing::warn!(
                "access_times sidecar {} unreadable ({}); warmup order falls back to registry order",
                path.display(),
                e
            );
            std::collections::HashMap::new()
        })
    }

    fn load_access_times(&self) -> std::collections::HashMap<String, u64> {
        match Self::access_times_path() {
            Some(path) => Self::load_access_times_from(&path),
            None => std::collections::HashMap::new(),
        }
    }

    /// Seed `last_access_wall` from the persisted sidecar, once at startup.
    ///
    /// The reaper persists `last_access_wall` verbatim every interval, and
    /// that map starts empty at boot: without this seed its first tick
    /// writes an empty object over access_times.json, erasing the warmup
    /// age gate's input — the next boot then marks every repo stale and
    /// phase-1 warms nothing. A real query may already have stamped a
    /// fresher value between construction and this seed, so the max wins.
    fn seed_access_times_from(&self, path: &std::path::Path) {
        for (alias, ts) in Self::load_access_times_from(path) {
            let current = self.last_access_wall.get(&alias).map(|v| *v).unwrap_or(0);
            if ts > current {
                self.last_access_wall.insert(alias, ts);
            }
        }
    }

    /// [`Self::seed_access_times_from`] against the default sidecar.
    fn seed_access_times_from_disk(&self) {
        if let Some(path) = Self::access_times_path() {
            self.seed_access_times_from(&path);
        }
    }

    /// Record a tool call for a specific repo (for dashboard display).
    pub(crate) fn record_tool_call(&self, alias: &str, tool_name: &str) {
        self.last_tool_call.insert(
            alias.to_string(),
            (tool_name.to_string(), std::time::Instant::now()),
        );
        // Increment total call count
        self.tool_call_counts
            .entry(alias.to_string())
            .and_modify(|c| {
                c.fetch_add(1, Ordering::Relaxed);
            })
            .or_insert_with(|| AtomicU64::new(1));
    }

    /// Record one find_impact call's caller-visible wall-clock duration for
    /// the per-alias tripwire (todo #317). `alias` is the requested project
    /// alias ("unscoped" when the caller did not name one).
    pub(crate) fn record_find_impact_latency(&self, alias: &str, ms: u64) {
        self.find_impact_latency
            .entry(alias.to_string())
            .or_default()
            .record(ms);
    }

    /// Most recent real tool-call time across all repos, if any.
    ///
    /// Used by the cloud keep-warm task to decide whether the server is still
    /// "active". Only genuine tool calls update `last_tool_call`; health/status
    /// probes and the keep-warm self-ping do not, so this reflects real query
    /// activity — not the keep-warm traffic that keeps the replica alive.
    ///
    /// `None` therefore means "this replica has served no real query since it
    /// started", and keep-warm treats that as *do not ping* rather than falling
    /// back to the process start time. Substituting the start time would make
    /// every spurious wake (a probe, a dashboard poll) self-sustain for the
    /// whole idle window — and, because a real tool call always sets this,
    /// such a fallback can only ever fire when the wake was not real work.
    pub(crate) fn most_recent_tool_call(&self) -> Option<Instant> {
        self.last_tool_call
            .iter()
            .map(|entry| entry.value().1)
            .max()
    }

    /// Record that a federated tool call was dispatched to `peer_name`.
    ///
    /// Drives the embedded TUI's event-driven `/status` refresh (see
    /// [`Self::remote_peer_last_activity`]). Federation-only: local-repo tool
    /// calls go through [`Self::record_tool_call`] and are completely unaffected.
    pub(crate) fn record_remote_peer_activity(&self, peer_name: &str) {
        self.remote_peer_activity
            .insert(peer_name.to_string(), std::time::Instant::now());
    }

    /// Last time a federated tool call hit `peer_name`, if any.
    ///
    /// The embedded TUI polls this every render tick; an advance (a newer
    /// `Instant` than the value seen on the previous tick) means a real tool call
    /// just used that peer, so the TUI pokes an immediate per-peer `/status`
    /// refresh. This poke is the ONLY thing that ever makes the dashboard contact
    /// a federated peer — there is no baseline poll, so a peer nobody queries is
    /// left asleep (see `spawn_remote_discovery`).
    pub(crate) fn remote_peer_last_activity(&self, peer_name: &str) -> Option<Instant> {
        self.remote_peer_activity
            .get(peer_name)
            .map(|entry| *entry.value())
    }

    /// Record that changes were made to a repo (index/reindex).
    #[allow(dead_code)]
    pub(crate) fn record_changes(&self, alias: &str, count: u64) {
        self.repo_changes
            .entry(alias.to_string())
            .and_modify(|c| {
                c.fetch_add(count, Ordering::Relaxed);
            })
            .or_insert_with(|| AtomicU64::new(count));
    }

    /// Increment active session count. Returns the new session ID.
    pub(crate) fn session_connected(&self) -> u64 {
        self.active_sessions.fetch_add(1, Ordering::Relaxed);
        self.total_sessions.fetch_add(1, Ordering::Relaxed)
    }

    /// Decrement active session count.
    pub(crate) fn session_disconnected(&self) {
        self.active_sessions.fetch_sub(1, Ordering::Relaxed);
    }

    /// Get the current number of active sessions.
    pub(crate) fn active_session_count(&self) -> u64 {
        self.active_sessions.load(Ordering::Relaxed)
    }

    /// Durable symbol-index warnings for the info surfaces: read fresh from
    /// the on-disk meta of every symbol language, language-prefixed.
    /// Deliberately NOT filtered by installed languages — reading meta needs
    /// no helper, and a helper that vanished after a degraded rebuild must
    /// not hide the record. Unlike the in-memory C# status this survives a
    /// serve restart.
    pub(crate) fn collect_symbol_warnings(&self, db_path: &Path) -> Vec<String> {
        let mut warnings: Vec<String> = Vec::new();
        for lang in [LANG_CSHARP, LANG_TYPESCRIPT] {
            if let Some(indexer) = self.symbol_registry.get(lang) {
                let lang_warnings = indexer.index_warnings(db_path);
                if !lang_warnings.is_empty() {
                    warnings.extend(
                        lang_warnings
                            .into_iter()
                            .map(|w| format!("[{}] {w}", indexer.language())),
                    );
                }
            }
        }
        warnings
    }

    /// Per-language symbol-index status for the info surfaces — the same
    /// shared collector find_impact answers carry, so the TUI, REST and MCP
    /// surfaces cannot disagree about what "ready" means. Needs the project
    /// path (applicability) next to the db path.
    pub(crate) fn collect_symbol_index_status(
        &self,
        project_path: &Path,
        db_path: &Path,
    ) -> Vec<crate::symbols::SymbolIndexStatus> {
        crate::symbols::symbol_index_status(&self.symbol_registry, project_path, db_path)
    }

    /// Record a failed first build for a newly added repo: log the error
    /// with the heal command and release the Reindex marker. Deliberately
    /// does NOT unregister — a vanished repo (the old rollback) is
    /// unfixable by the operator who cannot even see it; a registered one
    /// heals via reindex.
    pub(crate) fn note_add_index_failure(
        &self,
        alias: &str,
        project_path: &Path,
        error: &anyhow::Error,
    ) {
        tracing::error!(
            "Index creation failed for '{}' ({}): {error:#} — the repo stays \
             registered with a partial index; reindex it to heal: \
             `codesearch index reindex {alias}` (or POST /repos/{alias}/reindex)",
            alias,
            project_path.display()
        );
        self.end_indexing(alias, IndexingOwner::Reindex);
    }

    /// Compute one full status pass for the background snapshot task —
    /// the ONLY place that measures (filesystem probes, sysinfo refresh).
    /// Runs on the blocking pool via [`spawn_status_refresher`]; the
    /// read endpoints answer from the stored result and must never call
    /// this on the request path.
    pub(crate) fn compute_status_snapshot(&self) -> status_snapshot::StatusSnapshot {
        let repos = self.repo_statuses_lightweight();
        let active_sessions = self.active_session_count();

        // Periodic registry heal: this pass is the only recurring
        // reconciliation in a long-lived serve (boot warmup runs once), and
        // it already runs on the blocking pool. It runs AFTER the status
        // pass on purpose: reconcile's aliases() may trigger a config
        // reload, and the statuses above must measure the config as-was —
        // the order the read endpoints implicitly rely on. Cheap when
        // nothing moved: one exists() probe per registered alias.
        self.reconcile_all_paths();

        // CPU usage — serve process PLUS all its descendants. The SCIP
        // helpers and their dotnet children do the heavy lifting during a
        // rebuild wave; measuring the serve process alone reads near-zero
        // exactly when the machine is busy. Refresh ALL processes once so
        // parent links are populated, then walk the tree from our pid and
        // sum the per-process usage (cpu_usage() computes its delta against
        // the previous pass on the shared System instance).
        let cpu = (|| -> Option<String> {
            use sysinfo::ProcessesToUpdate;
            let pid = sysinfo::get_current_pid().ok()?;
            let mut sys = self.sysinfo_system.lock().ok()?;
            sys.refresh_processes(ProcessesToUpdate::All, true);

            let mut tree: Vec<sysinfo::Pid> = vec![pid];
            let mut seen = std::collections::HashSet::new();
            seen.insert(pid);
            let mut grew = true;
            while grew {
                grew = false;
                for (p, proc_) in sys.processes() {
                    if seen.contains(p) {
                        continue;
                    }
                    if proc_.parent().is_some_and(|parent| seen.contains(&parent)) {
                        seen.insert(*p);
                        tree.push(*p);
                        grew = true;
                    }
                }
            }

            let total: f32 = tree
                .iter()
                .filter_map(|p| sys.process(*p))
                .map(|p| p.cpu_usage())
                .sum();
            let num_cpus = sys.cpus().len().max(1) as f32;
            Some(format!("{:.0}%", total / num_cpus))
        })()
        .unwrap_or_else(|| "—".to_string());

        let csharp_helper = self
            .symbol_registry
            .get(LANG_CSHARP)
            .map(|i| i.is_available())
            .unwrap_or(false);

        let ts_helper = self
            .symbol_registry
            .get(LANG_TYPESCRIPT)
            .map(|i| i.is_available())
            .unwrap_or(false);

        let rust_helper = self
            .symbol_registry
            .get(LANG_RUST)
            .map(|i| i.is_available())
            .unwrap_or(false);

        let python_helper = self
            .symbol_registry
            .get(LANG_PYTHON)
            .map(|i| i.is_available())
            .unwrap_or(false);

        let (snapshot_projects, snapshot_projects_warnings) =
            crate::mcp::compute_projects_snapshot(self);

        status_snapshot::StatusSnapshot {
            repos,
            projects: snapshot_projects,
            projects_warnings: snapshot_projects_warnings,
            active_sessions,
            cpu_percent: cpu,
            csharp_helper,
            ts_helper,
            rust_helper,
            python_helper,
            generated_at: std::time::Instant::now(),
        }
    }

    /// C# status when no rebuild populated the cache: helper available and
    /// the trait's shared classify ladder — file existence alone claimed
    /// Ready while the index was degraded/stale or a restore gate was live
    /// (observed live: "ready" beside a 21h-old degraded index).
    fn probe_csharp_index(&self, path: &Path, db_path: &Path) -> CSharpIndexStatus {
        let Some(indexer) = self.symbol_registry.get(LANG_CSHARP) else {
            return CSharpIndexStatus::None;
        };
        if !indexer.is_available() {
            return CSharpIndexStatus::None;
        }
        match indexer.classify(path, db_path) {
            SymbolIndexState::NotApplicable | SymbolIndexState::Absent => CSharpIndexStatus::None,
            SymbolIndexState::InstallPending => CSharpIndexStatus::Indexing,
            SymbolIndexState::RestorePending
            | SymbolIndexState::Stale
            | SymbolIndexState::Degraded => CSharpIndexStatus::Partial,
            SymbolIndexState::Ready => CSharpIndexStatus::Ready,
        }
    }

    /// The classify ladder → wire-vocabulary mapping for the on-demand
    /// backends (Rust/Python). Pure so the decision table is unit-testable
    /// without an LMDB fixture; the in-flight override lives in the caller.
    fn on_demand_index_status(
        state: Option<crate::symbols::SymbolIndexState>,
    ) -> CSharpIndexStatus {
        match state {
            Some(crate::symbols::SymbolIndexState::Ready) => CSharpIndexStatus::Ready,
            Some(crate::symbols::SymbolIndexState::Stale)
            | Some(crate::symbols::SymbolIndexState::Degraded) => CSharpIndexStatus::Partial,
            Some(crate::symbols::SymbolIndexState::RestorePending) => CSharpIndexStatus::Indexing,
            _ => CSharpIndexStatus::None,
        }
    }

    /// Get lightweight repo statuses: DashMap state plus the on-demand
    /// backends' classify ladders — no git subprocess anywhere, and the
    /// LMDB reads go through the shared-env registry (memory-mapped,
    /// bounded: N repos × 2 ladders). The C# column may probe a live
    /// index when no cached status exists.
    pub(crate) fn repo_statuses_lightweight(&self) -> Vec<(String, RepoStatusInfo)> {
        let config = match self.config.read() {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };

        let mut result = Vec::with_capacity(config.repos.len());
        for (alias, path) in &config.repos {
            let db_path = path.join(DB_DIR_NAME);
            let db_exists = db_path.exists();

            // Evict stale markers first (side effect the owner-scoped reads
            // below rely on); the any-owner boolean itself is no longer the
            // label key.
            self.is_indexing(alias);
            // Owner-scoped: only text-indexing flows light the general
            // "Indexing" label; symbol rebuilds own the language columns.
            // The display hold keeps the label lit through the quiet gap
            // between flush end and the next snapshot sample.
            let text_indexing = text_label_indexing(
                self.has_text_indexing_marker(alias),
                self.indexing_last_active.get(alias).map(|e| *e.value()),
                Instant::now(),
            );
            let symbol_indexing = self.has_symbol_indexing_marker(alias);

            let changes = match self.repos.get(alias) {
                Some(entry) => match entry.value() {
                    RepoState::Write { stores, .. }
                    | RepoState::Warm { stores }
                    | RepoState::Readonly { stores } => {
                        stores.changes_count.load(Ordering::Relaxed)
                    }
                    RepoState::Conflicted => 0,
                },
                None => self
                    .repo_changes
                    .get(alias)
                    .map(|c| c.load(Ordering::Relaxed))
                    .unwrap_or(0),
            };

            let last_tool = self
                .last_tool_call
                .get(alias)
                .map(|e| (e.value().0.clone(), e.value().1.elapsed()))
                .map(|(name, ago)| format_tool_call_ago(&name, ago));

            let tool_call_count = self
                .tool_call_counts
                .get(alias)
                .map(|c| c.load(Ordering::Relaxed))
                .unwrap_or(0);

            // The repo-level indexing flag only shows as a language's `Indexing`
            // where that language applies; elsewhere (e.g. a Rust-only repo) the
            // symbol column keeps its normal None/probe result. A cached status
            // exists only for repos where a rebuild ran, so it also counts.
            let cached_csharp = self.csharp_index_status.get(alias).map(|e| *e.value());
            let csharp_building = (symbol_indexing
                && (cached_csharp.is_some()
                    || self
                        .symbol_registry
                        .get(LANG_CSHARP)
                        .map(|i| i.applies_to(path))
                        .unwrap_or(false)))
                // The text index belongs to "C# ready": while the embedder
                // runs, the column reads indexing instead of a ready that
                // outlives the refresh. Only where a C# index state exists —
                // a .sln alone never lit the column.
                || (text_indexing && cached_csharp.is_some());
            let csharp_index = resolve_csharp_status(cached_csharp, csharp_building, || {
                self.probe_csharp_index(path, &db_path)
            });

            let csharp_error = if matches!(
                csharp_index,
                CSharpIndexStatus::Error | CSharpIndexStatus::Partial
            ) {
                self.csharp_index_error
                    .get(alias)
                    .map(|e: dashmap::mapref::one::Ref<String, String>| e.value().clone())
            } else {
                None
            };

            // TypeScript index status. Unlike C#, there is no live status cache
            // populated during rebuilds yet (stage 7 work), so we always probe:
            // helper available (npx/scip-typescript resolvable) + index dir
            // exists → Ready; otherwise None. The TUI icon reflects "an index
            // exists", which is exactly what matters for discoverability.
            let registry = &self.symbol_registry;
            let ts_building = symbol_indexing
                && registry
                    .get(LANG_TYPESCRIPT)
                    .map(|i| i.applies_to(path) && i.is_available())
                    .unwrap_or(false);
            let typescript_index = if ts_building {
                CSharpIndexStatus::Indexing
            } else {
                let has_ts_helper = registry
                    .get(LANG_TYPESCRIPT)
                    .map(|i| i.is_available())
                    .unwrap_or(false);
                if has_ts_helper && registry.has_index_for(LANG_TYPESCRIPT, &db_path) {
                    CSharpIndexStatus::Ready
                } else {
                    CSharpIndexStatus::None
                }
            };

            // Rust/Python read the trait's classify ladder (the one truth the
            // trait doc mandates — no copy of the TS has_index probe). The
            // on-demand backends have no live status cache: classify is all
            // local LMDB reads, no git. Stale/Degraded render as Partial —
            // the ⚠ is exactly the "answers may lag" caution an on-demand
            // index owes its reader.
            let on_demand_status = |lang: &str| -> CSharpIndexStatus {
                // symbol_rebuild_running applies the takeover rule's freshness
                // bound — a claim leaked by a crashed rebuild task must read
                // as NOT running, or the row says "indexing" forever.
                if self.symbol_rebuild_running(alias, lang) {
                    return CSharpIndexStatus::Indexing;
                }
                Self::on_demand_index_status(registry.get(lang).map(|i| i.classify(path, &db_path)))
            };
            let rust_index = on_demand_status(LANG_RUST);
            let python_index = on_demand_status(LANG_PYTHON);

            // Degraded-restore record (todo #377): environment state, so a
            // hint on the row — never the ⚠ ladder. Same shared-env LMDB
            // read as the classify ladders above; absent reads as None.
            let restore_degraded_hint = registry
                .get(LANG_CSHARP)
                .filter(|i| i.applies_to(path))
                .and_then(|i| i.restore_degraded(&db_path))
                .map(|record| record.hint());

            // Only TEXT-indexing flows light the general label. A queued or
            // running symbol rebuild (phase-2 pre-mark, watcher SCIP pass)
            // shows in the C#/TS columns only — a pure SCIP pass never made
            // the text index busy, and "Indexing" there read as "the normal
            // index is stuck". Both owner reads run after is_indexing's
            // stale eviction.
            let label = if text_indexing {
                RepoStateLabel::Indexing
            } else {
                match self.repos.get(alias) {
                    Some(entry) => match entry.value() {
                        RepoState::Write { .. } => RepoStateLabel::Open,
                        RepoState::Warm { .. } => RepoStateLabel::Warm,
                        RepoState::Readonly { .. } => RepoStateLabel::Readonly,
                        RepoState::Conflicted => RepoStateLabel::Error,
                    },
                    None => {
                        if !db_exists {
                            RepoStateLabel::NoIndex
                        } else if self.warmup_pending.contains(alias) {
                            RepoStateLabel::Wait
                        } else {
                            RepoStateLabel::Idle
                        }
                    }
                }
            };

            result.push((
                alias.clone(),
                RepoStatusInfo {
                    status: label,
                    changes,
                    last_tool_call: last_tool,
                    tool_call_count,
                    csharp_index,
                    csharp_error,
                    restore_degraded: restore_degraded_hint,
                    typescript_index,
                    rust_index,
                    python_index,
                    find_impact: self.find_impact_latency.get(alias).map(|e| {
                        let f = e.value();
                        status_snapshot::FindImpactLatencyInfo {
                            calls: f.calls.load(Ordering::Relaxed),
                            slow_calls: f.slow_calls.load(Ordering::Relaxed),
                            last_ms: f.last_ms.load(Ordering::Relaxed),
                            max_ms: f.max_ms.load(Ordering::Relaxed),
                        }
                    }),
                    cold_opens: self
                        .cold_open_counts
                        .get(alias)
                        .map(|e| e.value().load(Ordering::Relaxed))
                        .unwrap_or(0),
                    graph_needs_build: self.vector_graph_dirty.get(alias).map(|e| *e.value()),
                },
            ));
        }
        // Sort alphabetically by alias for consistent display in TUI
        result.sort_by_key(|a| a.0.to_ascii_lowercase());
        result
    }

    /// Print a formatted dashboard table to stderr.
    /// Only used for debugging; the TUI replaces this in production.
    #[allow(dead_code)]
    pub(crate) fn print_dashboard(&self) {
        let repos = self.repo_statuses_lightweight();
        if repos.is_empty() {
            return;
        }

        let active = self.active_sessions.load(Ordering::Relaxed);
        let total = self.total_sessions.load(Ordering::Relaxed);

        // Column widths (min 10 for status to fit "Readonly")
        let alias_w = repos.iter().map(|(a, _)| a.len()).max().unwrap_or(5).max(5);
        let status_w = 10;

        let sep = "─".repeat(alias_w + 2);
        let sep_s = "─".repeat(status_w + 2);
        let sep_c = "─".repeat(9);
        let sep_t = "─".repeat(26);

        let top = format!(
            "{}{}{}{}{}{}{}{}{}",
            "╭", sep, "┬", sep_s, "┬", sep_c, "┬", sep_t, "╮"
        );
        let mid = format!(
            "{}{}{}{}{}{}{}{}{}",
            "╞", sep, "╪", sep_s, "╪", sep_c, "╪", sep_t, "╡"
        );
        let bot = format!(
            "{}{}{}{}{}{}{}{}{}",
            "╰", sep, "┴", sep_s, "┴", sep_c, "┴", sep_t, "╯"
        );

        eprintln!();
        eprintln!("{}", top.bright_black());

        // Header
        eprintln!(
            "{} {:<w_alias$} {} {:<w_status$} {} {:>7} {} {:<24} {}",
            "│".bright_black(),
            "Project".bold(),
            "│".bright_black(),
            "Status".bold(),
            "│".bright_black(),
            "Changes".bold(),
            "│".bright_black(),
            "Last Tool Call".bold(),
            "│".bright_black(),
            w_alias = alias_w,
            w_status = status_w,
        );

        eprintln!("{}", mid.bright_black());

        // Rows
        for (alias, info) in &repos {
            // Format status as plain text first, then apply color.
            // This avoids ANSI escape codes interfering with padding alignment.
            let status_plain = match info.status {
                RepoStateLabel::Open => "Open",
                RepoStateLabel::Warm => "Warm",
                RepoStateLabel::Readonly => "Readonly",
                RepoStateLabel::Idle => "Idle",
                RepoStateLabel::Wait => "Wait",
                RepoStateLabel::Indexing => "Indexing",
                RepoStateLabel::Error => "Error",
                RepoStateLabel::NoIndex => "No Index",
            };
            let status_colored = info.status.colored();
            let status_padded = format!("{:<w_status$}", status_plain, w_status = status_w);
            // Replace the plain text with the colored version
            let status_display = status_padded.replace(status_plain, &status_colored.to_string());
            let tool_str = info.last_tool_call.as_deref().unwrap_or("—");
            eprintln!(
                "{} {:<w_alias$} {} {} {} {:>7} {} {:<24} {}",
                "│".bright_black(),
                alias,
                "│".bright_black(),
                status_display,
                "│".bright_black(),
                info.changes,
                "│".bright_black(),
                tool_str,
                "│".bright_black(),
                w_alias = alias_w,
            );
        }

        eprintln!("{}", bot.bright_black());

        // Overall status
        let has_error = repos
            .iter()
            .any(|(_, r)| matches!(r.status, RepoStateLabel::Error));
        let health = if has_error {
            "Error".red().bold().to_string()
        } else {
            "Healthy".green().bold().to_string()
        };

        let open_count = repos
            .iter()
            .filter(|(_, r)| matches!(r.status, RepoStateLabel::Open))
            .count();
        let warm_count = repos
            .iter()
            .filter(|(_, r)| matches!(r.status, RepoStateLabel::Warm))
            .count();
        let idle_count = repos
            .iter()
            .filter(|(_, r)| matches!(r.status, RepoStateLabel::Idle | RepoStateLabel::NoIndex))
            .count();

        eprintln!();
        eprintln!(
            "  {} {}   {} {}   {} {}   {} {}",
            "Status:".dimmed(),
            health,
            "Open:".dimmed(),
            format!("{}", open_count).green(),
            "Warm:".dimmed(),
            format!("{}", warm_count).yellow(),
            "Idle:".dimmed(),
            format!("{}", idle_count).dimmed(),
        );
        eprintln!(
            "  {} {}   {} {}",
            "Active Sessions:".dimmed(),
            format!("{}", active).cyan(),
            "Total Since Start:".dimmed(),
            format!("{}", total).dimmed(),
        );
        eprintln!();
    }

    /// Get the configured idle timeout duration.
    /// Reads from env var if set, falls back to the compile-time constant.
    fn idle_timeout(&self) -> std::time::Duration {
        std::env::var(REPO_IDLE_TIMEOUT_ENV)
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&s| s > 0)
            .map(std::time::Duration::from_secs)
            .unwrap_or_else(|| std::time::Duration::from_secs(REPO_IDLE_TIMEOUT_SECS))
    }

    /// Name every in-process holder that still keeps an evicted repo's LMDB
    /// env open after the FSW join.
    ///
    /// A surviving holder means a leaked or still-running task kept its
    /// `Arc<SharedStores>` clone alive past eviction: the repo cannot reopen
    /// until it drops (every attempt trips the double-open guard), so the
    /// next query's retry spins on a failure the log already called "DB
    /// closed". Naming the holders turns that silent wedge into one
    /// actionable warning line (2026-12-08 opencode incident: the repo
    /// rendered ✗ error for hours, curable only by a serve restart).
    ///
    /// MUST run after [`Self::await_fsw_shutdown`] — before the join a
    /// just-cancelled FSW task still legitimately holds the env for a
    /// moment, and warning then would fire on every eviction.
    ///
    /// Returns the holder descriptions so tests can assert on them.
    fn warn_evicted_env_survivors(&self, alias: &str) -> Vec<String> {
        self.warn_env_holders(alias, false)
    }

    /// Scan the in-process LMDB holders of `alias`'s DB dir and warn with the
    /// right context: after a completed eviction the repo cannot reopen until
    /// the holder drops; after a deferred eviction (join timed out, todo
    /// #330) the repo is still open and queryable and the join is retried.
    /// Returns the holder descriptions so tests can assert on them.
    fn warn_env_holders(&self, alias: &str, deferred: bool) -> Vec<String> {
        let Some(project_path) = self.config.read().ok().and_then(|c| c.resolve(alias)) else {
            return Vec::new();
        };
        let holders = crate::lmdb_registry::open_holders_under(&project_path.join(DB_DIR_NAME));
        if !holders.is_empty() {
            if deferred {
                tracing::warn!(
                    "⚠️ Eviction of '{}' deferred — its LMDB env is still held in-process ({}) — \
                     the repo stays open and queryable; the join is retried on the next sweep",
                    alias,
                    holders.join(", ")
                );
            } else {
                tracing::warn!(
                    "⚠️ Evicted '{}' but its LMDB env is still held in-process ({}) — \
                     the repo cannot reopen until the holder drops; the next query retries",
                    alias,
                    holders.join(", ")
                );
            }
        }
        holders
    }

    /// Whether an indexing pass is running for `alias` right now, per the
    /// in-process progress registry.
    ///
    /// The lazy-open initial refresh publishes a progress entry but takes no
    /// indexing marker, so `is_indexing` alone misses it — the reaper then
    /// evicted a repo whose first refresh was still embedding, killing the
    /// refresh's FTS commit with os error 5 (2026-12-06 incident).
    fn has_live_progress(&self, alias: &str) -> bool {
        let path = match self.config.read() {
            Ok(config) => config.resolve(alias),
            Err(_) => return false,
        };
        path.is_some_and(|p| crate::index::progress::lookup(&p.join(DB_DIR_NAME)).is_some())
    }

    /// Evict all repos that have been idle longer than the timeout.
    ///
    /// Closes DB handles, stops FSW, and releases memory. The repo will be
    /// automatically re-opened (and re-warmed) on the next query. The
    /// cancelled FSW task is joined (bounded) before this returns, so its
    /// `Arc<SharedStores>` clones — and the LMDB env — are gone once it
    /// does. A query racing the join window self-heals on its next retry;
    /// the permanent wedge needed an unbounded holder.
    /// Active reindexes are never evicted, and their idle clock restarts on
    /// every sweep they are seen indexing.
    ///
    /// Returns the evicted aliases so the reaper can chain auto-compact
    /// maintenance ([`Self::spawn_auto_compacts`]) onto the eviction.
    pub(crate) async fn evict_idle_repos(&self) -> Vec<String> {
        let timeout = self.idle_timeout();
        let now = std::time::Instant::now();

        // Snapshot first: refreshing `last_access` below must not run while the
        // map is being iterated (an insert on a read-locked shard deadlocks).
        let snapshot: Vec<(String, Instant)> = self
            .last_access
            .iter()
            .map(|entry| (entry.key().clone(), *entry.value()))
            .collect();
        let mut to_evict: Vec<String> = Vec::new();
        for (alias, last) in &snapshot {
            if self.is_indexing(alias) || self.has_live_progress(alias) {
                // Never evict a repo mid-build, and restart its idle clock: a
                // build longer than the timeout would otherwise leave the repo
                // "idle" the instant it finishes and evict it on the next sweep.
                // The progress-entry half covers the lazy-open initial refresh,
                // which publishes progress but takes no indexing marker.
                self.touch_access(alias);
            } else if now.duration_since(*last) >= timeout {
                to_evict.push(alias.clone());
            }
        }

        // Log reaper status even when nothing to evict (for debugging idle eviction)
        if !self.last_access.is_empty() {
            let idle_ages: Vec<(String, u64)> = self
                .last_access
                .iter()
                .map(|e| (e.key().clone(), now.duration_since(*e.value()).as_secs()))
                .collect();
            tracing::debug!(
                "🔍 Reaper check: {} repos tracked, {} eligible for eviction (timeout={}m). Ages: {:?}",
                self.last_access.len(),
                to_evict.len(),
                timeout.as_secs() / 60,
                idle_ages,
            );
        }

        if to_evict.is_empty() {
            return Vec::new();
        }

        // Only aliases whose eviction actually completed are returned: a
        // deferred one stays open (still serving) and must not feed the
        // post-eviction compaction/unload passes.
        let mut evicted: Vec<String> = Vec::new();
        for alias in &to_evict {
            // Cached C# symbol-index state must not outlive the repo (see
            // clear_csharp_index_state): without this, an Error entry frozen
            // from a lost double-open race renders red forever. Unconditional
            // on the selection — a ghost alias (aged last_access, no repo
            // state) is exactly the frozen-forever case.
            self.clear_csharp_index_state(alias);
            let Some((_, state_removed)) = self.repos.remove(alias) else {
                self.last_access.remove(alias);
                continue;
            };
            let (had_stores, cancel_token, closed_why) = match &state_removed {
                RepoState::Write { cancel_token, .. } => {
                    (true, Some(cancel_token.clone()), "FSW stopped, DB closed")
                }
                RepoState::Warm { .. } | RepoState::Readonly { .. } => (true, None, "DB closed"),
                RepoState::Conflicted => (false, None, "conflict state cleared"),
            };
            if let Some(token) = &cancel_token {
                token.cancel();
            }
            // Join the cancelled FSW task (no-op when there is none) instead
            // of detaching it: a query racing the detached drain cold-opened
            // the repo while the task still held the LMDB env, tripped the
            // double-open guard and cached Conflicted — every later retry
            // failed while the holder lived (2026-12-08 opencode incident,
            // repo rendered ✗ error until serve restarted). The join is
            // bounded, so a stuck task still detaches.
            let joined = self.join_fsw_task_bounded(alias, true).await;
            if joined {
                drop(state_removed); // release the state's own env hold before naming survivors
                self.last_access.remove(alias);
                info!("🕐 Evicted idle repo '{}' ({})", alias, closed_why);
                if had_stores {
                    self.warn_evicted_env_survivors(alias);
                }
                evicted.push(alias.clone());
                continue;
            }
            // The task still holds the env: leaving the repo removed
            // would make the next query cold-open into the double-open
            // guard and cache Conflicted for as long as the holder lives.
            // Re-insert as Warm so the repo stays open and queryable AND
            // the next query re-arms FSW through the existing Warm→Write
            // transition — the cancelled task exits at its next check, and
            // a busy repo would otherwise serve watcherless until it idled
            // out (todo #330 final review). last_access is untouched, so
            // the next sweep re-selects the alias and retries the join on
            // the old handle; a racing cold-open's Conflicted entry is
            // overwritten by the live state.
            let still_registered = self
                .config
                .read()
                .ok()
                .is_some_and(|c| c.resolve(alias).is_some());
            if still_registered {
                let stores = match state_removed {
                    RepoState::Write { stores, .. } => stores,
                    RepoState::Warm { stores } | RepoState::Readonly { stores } => stores,
                    RepoState::Conflicted => {
                        // No stores to keep open; the old Conflicted arm
                        // just dropped the alias's idle clock.
                        self.last_access.remove(alias);
                        continue;
                    }
                };
                self.repos.insert(alias.clone(), RepoState::Warm { stores });
            } else {
                // remove_repo landed inside the join window: the alias is
                // unregistered, so a re-inserted state would be a live env
                // holder the reaper never re-selects (no last_access) —
                // the worktree would stay locked until a query or restart.
                // Drop it; the stuck task's registration-gated self-clean
                // frees the DB dir when it exits. The re-inserted join
                // handle stays in fsw_tasks for drain_removed_repos to reap.
                self.last_access.remove(alias);
                info!(
                    "🕐 Eviction of '{}' deferred while it was being removed; dropped the orphaned state",
                    alias
                );
            }
            self.warn_env_holders(alias, true);
        }

        if !to_evict.is_empty() {
            info!(
                "🕐 Idle reaper: evicted {} repo(s), {} still open",
                evicted.len(),
                self.repos.len()
            );
        }
        evicted
    }

    /// Recover repos that were opened readonly by the lock-contention fallback
    /// (`try_open_stores` write-open failure) rather than by config: once the
    /// external writer lock is released, drop the cached readonly stores so
    /// the next query reopens in write mode. Without this, a repo that lost
    /// the startup open race stays readonly for the whole serve lifetime
    /// whenever it is queried often enough to never go idle — the idle reaper
    /// is the only other path that drops the cached readonly entry.
    ///
    /// Config-forced readonly repos are never touched. The probe is the
    /// `.writer.lock` flock check (`is_database_locked`) — no LMDB open; if a
    /// non-codesearch holder keeps the LMDB files locked anyway, the next
    /// open simply falls back to readonly again.
    ///
    /// Returns the recovered aliases.
    pub(crate) fn recover_readonly_fallbacks(&self) -> Vec<String> {
        // Snapshot first: removing entries during iteration deadlocks a
        // DashMap shard (same rule as evict_idle_repos).
        let readonly_aliases: Vec<String> = self
            .repos
            .iter()
            .filter_map(|entry| {
                matches!(entry.value(), RepoState::Readonly { .. }).then(|| entry.key().clone())
            })
            .collect();
        if readonly_aliases.is_empty() {
            return Vec::new();
        }

        let candidates: Vec<(String, std::path::PathBuf)> = {
            let config = match self.config.read() {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("Config lock poisoned: {}", e);
                    return Vec::new();
                }
            };
            readonly_aliases
                .into_iter()
                .filter(|alias| config.repo_read_only.get(alias) != Some(&true))
                .filter_map(|alias| config.resolve(&alias).map(|p| (alias, p.join(DB_DIR_NAME))))
                .collect()
        };

        let mut recovered = Vec::new();
        for (alias, db_path) in candidates {
            if codesearch_core::index::is_database_locked(&db_path) {
                continue;
            }
            // Match the removed value like the idle reaper: an external
            // remover (reload_if_changed, remove_repo, compact) may have
            // dropped the alias inside the snapshot window and a concurrent
            // cold open may have inserted a live Write entry — that entry
            // owns the writer lock and a running FSW task and must be left
            // untouched (dropping it would leak the FSW task and strand its
            // writer lock, making the repo permanently readonly).
            if let Some((_, RepoState::Readonly { .. })) = self.repos.remove(&alias) {
                self.fsw_tasks.remove(&alias); // no-op for Readonly, mirrors the reaper
                self.clear_csharp_index_state(&alias);
                self.last_access.remove(&alias);
                info!(
                    "🔓 Repo '{}' was opened readonly only because its write lock was held at the time; the lock is free now — dropping the readonly stores so the next query reopens in write mode",
                    alias
                );
                recovered.push(alias);
            }
        }
        recovered
    }
}

/// Health check handler: GET /health
async fn health_handler() -> AxumJson<serde_json::Value> {
    AxumJson(json!(HealthResponse {
        codesearch_server: true,
        version: env!("CARGO_PKG_VERSION").to_string(),
    }))
}

/// Unauthenticated liveness-probe handler: GET /healthz
///
/// Always returns `200 {"status":"ok"}` with no version or repo information.
/// Exempted from `require_auth_for_network`, so container-orchestrator probes
/// (e.g. Azure Container Apps) can reach it on a network bind without the
/// Bearer key. Keep this body free of any sensitive/identifying data.
async fn healthz_handler() -> AxumJson<serde_json::Value> {
    AxumJson(json!({ "status": "ok" }))
}

/// Query parameters for `GET /indexing`.
#[derive(serde::Deserialize)]
struct IndexingQuery {
    /// Absolute filesystem path of the search target (file or directory).
    path: String,
    /// Seconds the server may hold the request open while the repo is
    /// indexing (`?wait=120`): the response arrives as soon as the markers
    /// clear, so the caller waits on one request instead of polling. Absent
    /// or 0 answers immediately, which keeps older callers working and lets a
    /// caller detect a hub that predates the parameter (it answers at once
    /// with `indexing=true` and no `waited_ms`).
    #[serde(default)]
    wait: Option<f64>,
}

impl IndexingQuery {
    /// Requested hold in seconds, clamped to something a server will serve.
    ///
    /// A non-finite value (`?wait=NaN`) becomes "no wait". It has to be
    /// handled here: `f64::from_str` accepts NaN, `clamp` propagates it, and
    /// the handler would then reach `Duration::from_secs_f64(NaN)`, which
    /// panics and kills the connection task.
    fn wait_secs(&self) -> f64 {
        self.wait
            .filter(|wait| wait.is_finite())
            .unwrap_or(0.0)
            .clamp(0.0, MAX_INDEXING_WAIT_SECS)
    }
}

/// Response body for `GET /indexing`.
///
/// `covered=false` means the path is not inside any registered repo — the
/// caller should treat that as "no freshness signal" and behave exactly as
/// before this endpoint existed (backwards-compatible for older hooks).
#[derive(serde::Serialize)]
struct IndexingResponse {
    covered: bool,
    alias: Option<String>,
    indexing: bool,
    /// How long the server held the request open. A caller that asked for a
    /// wait and got 0 back is talking to a hub that ignores `?wait=` and
    /// should fall back to polling.
    waited_ms: u64,
}

/// Resolve `target` to the registered repo that contains it.
///
/// Longest root wins, so nested registered repos (a repo inside another
/// repo's tree) resolve to the inner one. Returns `None` for paths outside
/// every registered repo (including relative paths — callers must pass
/// absolute paths). The component-boundary containment test lives in
/// `crate::file::path_contains`, shared with the walker/watcher exclusion.
fn containing_repo_alias(
    repos: &std::collections::HashMap<String, PathBuf>,
    target: &Path,
) -> Option<String> {
    repos
        .iter()
        .filter(|(_, root)| crate::file::path_contains(target, root))
        .max_by_key(|(_, root)| root.components().count())
        .map(|(alias, _)| alias.clone())
}

/// Whether a worktree-discovery pass is due, given the unix-ms stamp of the
/// last one. Boot initializes the stamp to serve start, so the first pass
/// runs one full interval after boot — clear of the startup phases.
fn worktree_discovery_due(last_run_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(last_run_ms) >= crate::constants::WORKTREE_DISCOVERY_INTERVAL_SECS * 1000
}

/// Worktree roots from the listings that no registered repo covers and no
/// throwaway rule refuses — the discovery pass's candidate set.
///
/// Order-preserving and deduplicated (one clone's paths arrive once per
/// registered sibling). Skipped, silently by design (the add-repo path
/// would only refuse them again one pass later): roots already inside a
/// registered repo (exact match or an umbrella registration), hidden
/// components, OS-temp paths, and roots whose directory-name alias carries
/// an `index rm --forget` tombstone — exact hook parity: a checkout in any
/// of those never registers either.
fn uncovered_worktree_roots(
    listed: &[PathBuf],
    repos: &std::collections::HashMap<String, PathBuf>,
) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for path in listed {
        let key = crate::cache::normalize_path_str(&path.to_string_lossy()).to_lowercase();
        if !seen.insert(key) {
            continue;
        }
        if containing_repo_alias(repos, path).is_some() {
            continue;
        }
        if crate::db_discovery::repos::has_hidden_component(path)
            || crate::db_discovery::repos::is_temp_dir_path(path)
        {
            continue;
        }
        let alias = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if crate::db_discovery::repos::tombstone_date(&alias).is_some() {
            continue;
        }
        out.push(path.clone());
    }
    out
}

impl ServeState {
    /// Freshness for an absolute filesystem path: which registered repo
    /// contains it (if any), and is that repo mid-reindex right now?
    ///
    /// The `is_indexing` side lazily evicts stale markers, so a leaked
    /// indexing task cannot report "indexing" forever.
    fn freshness_for_path(&self, target: &str) -> (Option<String>, bool) {
        let config = match self.config.read() {
            Ok(c) => c,
            Err(_) => return (None, false),
        };
        match containing_repo_alias(&config.repos, Path::new(target)) {
            Some(alias) => {
                let indexing = self.is_indexing(&alias);
                (Some(alias), indexing)
            }
            None => (None, false),
        }
    }
}

/// Indexing-freshness handler: GET /indexing?path=<absolute path>[&wait=<s>]
///
/// Lets a caller distinguish "empty result because nothing matches" from
/// "stale result because the index is mid-rebuild" — the exact distinction
/// the grep-guard hook needs after a branch switch. See [`INDEXING_PATH`].
///
/// With `?wait=` the server holds the request until the repo settles (or the
/// wait expires) and answers with the state at that moment. That is the whole
/// point of the parameter: the grep guard blocks on one request instead of
/// re-probing every few seconds while the file watcher finishes a flush, so
/// there is no client-side poll loop and no "retry in a moment" hint to act
/// on. The wake-up is a [`tokio::sync::Notify`] fanned out by every marker
/// change (`indexing_changed`), not a timer.
async fn indexing_handler(
    axum::extract::State(state): axum::extract::State<Arc<ServeState>>,
    axum::extract::Query(q): axum::extract::Query<IndexingQuery>,
) -> AxumJson<IndexingResponse> {
    let started = Instant::now();
    let wait = q.wait_secs();
    loop {
        // Register before reading: a marker change between the read and the
        // await would otherwise be missed and the poll would sit out the full
        // deadline. `enable` makes the registration atomic with the read.
        let notified = state.indexing_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let (alias, indexing) = state.freshness_for_path(&q.path);
        let remaining = wait - started.elapsed().as_secs_f64();
        if !indexing || remaining <= 0.0 {
            return indexing_answer(alias, indexing, started);
        }
        tokio::select! {
            _ = &mut notified => continue,
            _ = tokio::time::sleep(Duration::from_secs_f64(remaining)) => {
                let (alias, indexing) = state.freshness_for_path(&q.path);
                return indexing_answer(alias, indexing, started);
            }
        }
    }
}

/// Build a `/indexing` answer, recording how long the request was held open.
fn indexing_answer(
    alias: Option<String>,
    indexing: bool,
    started: Instant,
) -> AxumJson<IndexingResponse> {
    AxumJson(IndexingResponse {
        covered: alias.is_some(),
        alias,
        indexing,
        waited_ms: started.elapsed().as_millis() as u64,
    })
}

/// The `indexing_progress` JSON object for a live pass, `None` when no pass
/// runs. The key is OMITTED rather than nulled so "absent = idle" holds for
/// presence-checking consumers; both wire surfaces share this builder so
/// their wire format cannot drift.
fn indexing_progress_json(
    state: &ServeState,
    config: &ReposConfig,
    alias: &str,
) -> Option<serde_json::Value> {
    state.indexing_progress_from(config, alias).map(|p| {
        json!({
            "phase": p.phase,
            "device": p.device,
            "files_done": p.files_done,
            "files_total": p.files_total,
            "files_percent": p.files_percent(),
            "chunks_done": p.chunks_done,
            "elapsed_secs": p.elapsed_secs,
        })
    })
}

/// Status handler: GET /status
///
/// Answers from the precomputed [`status_snapshot::StatusSnapshot`] — the
/// measuring runs on a background task, so this handler is O(1) no matter
/// how loaded the machine is (the old inline version took tens of seconds
/// across the fleet during a rebuild wave; clients timed out). First ticks
/// after startup get an immediate minimal answer with `"status": "starting"`.
/// Every answer carries `snapshot_age_secs`; the `load` object counts the
/// busy repos so calling agents can throttle themselves.
async fn status_handler(
    axum::extract::State(state): axum::extract::State<Arc<ServeState>>,
) -> AxumJson<serde_json::Value> {
    let uptime_secs = state.started_at().elapsed().as_secs();
    let version = env!("CARGO_PKG_VERSION");

    let Some(snap) = state.status_snapshot.get() else {
        return AxumJson(json!({
            "version": version,
            "status": "starting",
            "repos": [],
            "active_sessions": 0,
            "cpu_percent": "—",
            "snapshot_age_secs": serde_json::Value::Null,
            "uptime_secs": uptime_secs,
        }));
    };

    // Worktree-family provenance: flat `worktree_of` on the aliases that are
    // worktrees of a shorter-path registered main tree (main-tree aliases get
    // no key). Computed from the config snapshot, never from the live lock.
    // A reload failure ( poisoned lock) just serves the previous file state.
    let _ = state.reload_if_changed();
    let worktree_of = match state.config.read() {
        Ok(c) => c.worktree_family_map(),
        Err(_) => std::collections::HashMap::new(),
    };
    // One config snapshot for the whole answer: live indexing progress is
    // resolved per repo from it (a DashMap probe per entry, no store locks).
    let config = state.config_snapshot();
    let repo_json: Vec<serde_json::Value> = snap
        .repos
        .iter()
        .map(|(alias, info)| {
            let status_str = match info.status {
                RepoStateLabel::Open => "open",
                RepoStateLabel::Warm => "warm",
                RepoStateLabel::Readonly => "readonly",
                RepoStateLabel::Idle => "idle",
                RepoStateLabel::Wait => "wait",
                RepoStateLabel::Indexing => "indexing",
                RepoStateLabel::Error => "error",
                RepoStateLabel::NoIndex => "no_index",
            };
            let lock_mode = match info.status {
                RepoStateLabel::Open | RepoStateLabel::Indexing => "write",
                RepoStateLabel::Warm | RepoStateLabel::Readonly => "read",
                _ => "—",
            };
            let csharp_str = CSharpIndexStatus::as_str(&info.csharp_index);
            let ts_str = CSharpIndexStatus::as_str(&info.typescript_index);
            let rs_str = CSharpIndexStatus::as_str(&info.rust_index);
            let py_str = CSharpIndexStatus::as_str(&info.python_index);
            let mut entry = json!({
                "alias": alias,
                "status": status_str,
                "lock_mode": lock_mode,
                "changes": info.changes,
                "last_tool_call": info.last_tool_call,
                "tool_call_count": info.tool_call_count,
                "csharp_index": csharp_str,
                "csharp_error": info.csharp_error,
                "typescript_index": ts_str,
                "rust_index": rs_str,
                "python_index": py_str,
                "cold_opens": info.cold_opens,
            });
            // Tripwire fields (todo #317): omitted (not null) until there is
            // something to show — find_impact latency after the first call,
            // graph state after the first cold open.
            if let Some(fi) = &info.find_impact {
                entry["find_impact"] = json!({
                    "calls": fi.calls,
                    "slow_calls": fi.slow_calls,
                    "last_ms": fi.last_ms,
                    "max_ms": fi.max_ms,
                });
            }
            if let Some(dirty) = info.graph_needs_build {
                entry["graph_needs_build"] = json!(dirty);
            }
            // Flat annotation, inserted conditionally: `json!` would render a
            // missing main as an explicit `null`.
            if let Some(main) = worktree_of.get(alias.as_str()) {
                entry["worktree_of"] = json!(main);
            }
            // Live indexing counters, only while a pass is actually running —
            // the key is omitted (not null) when idle.
            if let Some(progress) = indexing_progress_json(&state, &config, alias) {
                entry["indexing_progress"] = progress;
            }
            entry
        })
        .collect();

    // Load summary for calling agents: how busy is this serve right now.
    // Symbol columns count separately from the text label — a pure SCIP
    // wave never lights "indexing" at the repo level (v1.5.31 semantics).
    let text_indexing = snap
        .repos
        .iter()
        .filter(|(_, i)| i.status == RepoStateLabel::Indexing)
        .count();
    let symbol_indexing = snap
        .repos
        .iter()
        .filter(|(_, i)| {
            matches!(i.csharp_index, CSharpIndexStatus::Indexing)
                || matches!(i.typescript_index, CSharpIndexStatus::Indexing)
                || matches!(i.rust_index, CSharpIndexStatus::Indexing)
                || matches!(i.python_index, CSharpIndexStatus::Indexing)
        })
        .count();
    let errored = snap
        .repos
        .iter()
        .filter(|(_, i)| i.status == RepoStateLabel::Error)
        .count();

    AxumJson(json!({
        "version": version,
        "repos": repo_json,
        "active_sessions": snap.active_sessions,
        "default_model": state.default_model().map(|m| m.short_name().to_owned()),
        "cpu_percent": snap.cpu_percent,
        "csharp_helper": snap.csharp_helper,
        "ts_helper": snap.ts_helper,
        "rust_helper": snap.rust_helper,
        "python_helper": snap.python_helper,
        "uptime_secs": uptime_secs,
        "snapshot_age_secs": snap.age_secs(),
        "load": {
            "text_indexing": text_indexing,
            "symbol_indexing": symbol_indexing,
            "errored": errored,
            "refresh_interval_secs": status_snapshot::refresh_interval().as_secs(),
        },
    }))
}

/// Projection of a federation peer that is safe to expose over `GET /remotes`.
///
/// This is a **dedicated, deliberately narrow type** rather than a reuse of
/// [`crate::db_discovery::repos::RemotePeer`]: `RemotePeer` carries the
/// `api_key` shared secret, which must NEVER leave the process via this
/// observability endpoint. By construction this struct has no `api_key` field,
/// so the secret cannot be serialized even by accident. Only the five
/// operator-relevant fields are projected here — `api_key_env` is the *name*
/// of an environment variable, never the secret itself.
#[derive(serde::Serialize)]
struct RemotePeerInfo {
    alias: String,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    api_key_env: Option<String>,
}

/// Remotes handler: GET /remotes
///
/// Observability companion to [`status_handler`]: lists the federation peers
/// this serve fans out to (the `remotes` map from `repos.json`), sorted by
/// alias for stable output. On a config read error the endpoint degrades
/// gracefully to `{"remotes": []}` rather than returning a 500, since the peer
/// list is purely informational.
///
/// Read-only and status-like: same auth policy as `/status` (no admin key on
/// localhost, protected by `require_auth_for_network` on network binds). Does
/// not touch in-memory [`ServeState`], so it takes no state extractor.
async fn remotes_handler() -> AxumJson<serde_json::Value> {
    // Load the on-disk peer config; a read failure is non-fatal for an
    // observability endpoint — report an empty peer list instead of a 500.
    let cfg = crate::db_discovery::load_repos_config().unwrap_or_default();

    // Project each peer into the api_key-less `RemotePeerInfo` view, then sort
    // by alias for deterministic output.
    let mut remotes: Vec<RemotePeerInfo> = cfg
        .remotes
        .iter()
        .map(|(alias, p)| RemotePeerInfo {
            alias: alias.clone(),
            url: p.url.clone(),
            group: p.group.clone(),
            timeout_secs: p.timeout_secs,
            api_key_env: p.api_key_env.clone(),
        })
        .collect();
    remotes.sort_by(|a, b| a.alias.cmp(&b.alias));

    AxumJson(json!({ "remotes": remotes }))
}

/// Info handler: GET /repos/{alias}/info
///
/// Returns live index stats for a single repo, mirroring the TUI info overlay
/// (`tui::build_info_overlay`). Used by the remote TUI's `i` key.
/// Request body for `POST /repos/{alias}/scip-coverage`.
#[derive(serde::Deserialize)]
struct ScipCoverageRequest {
    files: Vec<String>,
}

/// `POST /repos/{alias}/scip-coverage` — which registered SCIP languages
/// have each requested file in their coverage table. Read-only (LMDB reads
/// only), so like /info and /doctor it is NOT in require_admin_auth's
/// management set. A consumer grading impact uses this to tell "the index
/// never saw this file" apart from "the index saw it and found no callers" —
/// an uncovered file must grade unknown, never a proven zero.
async fn scip_coverage_handler(
    axum::extract::Path(alias): axum::extract::Path<String>,
    axum::extract::State(state): axum::extract::State<Arc<ServeState>>,
    axum::extract::Json(body): axum::extract::Json<ScipCoverageRequest>,
) -> axum::response::Response {
    use axum::http::StatusCode;

    let config = state.config_snapshot();
    let Some(project_path) = config.resolve(&alias) else {
        return (
            StatusCode::NOT_FOUND,
            AxumJson(json!({
                "error": format!("unknown repo alias: {}", alias),
                "status": "error",
            })),
        )
            .into_response();
    };
    let db_path = project_path.join(DB_DIR_NAME);
    let files = body.files;
    let files_for_rows = files.clone();
    match tokio::task::spawn_blocking(move || {
        codesearch_core::symbols::scip_coverage(&db_path, &files)
    })
    .await
    {
        Ok(Ok(coverage)) => {
            let rows: Vec<serde_json::Value> = files_for_rows
                .iter()
                .zip(&coverage)
                .map(|(file, covered_by)| json!({ "file": file, "covered_by": covered_by }))
                .collect();
            (
                StatusCode::OK,
                AxumJson(json!({ "status": "ok", "coverage": rows })),
            )
                .into_response()
        }
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            AxumJson(json!({
                "error": format!("coverage read failed: {e:#}"),
                "status": "error",
            })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            AxumJson(json!({
                "error": format!("coverage task failed: {e}"),
                "status": "error",
            })),
        )
            .into_response(),
    }
}

async fn info_handler(
    axum::extract::Path(alias): axum::extract::Path<String>,
    axum::extract::State(state): axum::extract::State<Arc<ServeState>>,
) -> axum::response::Response {
    use axum::http::StatusCode;

    let config = state.config_snapshot();
    let project_path = match config.resolve(&alias) {
        Some(p) => p,
        None => {
            return (
                StatusCode::NOT_FOUND,
                AxumJson(json!({
                    "error": format!("unknown repo alias: {}", alias),
                    "status": "error",
                })),
            )
                .into_response();
        }
    };
    let db_path = project_path.join(DB_DIR_NAME);

    // Defaults (overridden by metadata.json then live store stats).
    let mut chunks = 0usize;
    let mut files = 0usize;
    let mut max_chunk_id = 0u32;
    let mut dims = 0usize;
    let mut model = String::from("unknown");
    let mut lock = String::from("—");
    let mut index_age = String::from("—");
    let mut last_compact = String::from("never");

    // Read model + dims + counts from metadata.json.
    if let Ok(content) = std::fs::read_to_string(db_path.join("metadata.json")) {
        if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(ms) = meta.get("last_compact_unix_ms").and_then(|v| v.as_u64()) {
                last_compact = tui::ms_to_age_or_never(ms);
            }
            model = meta
                .get("model_short_name")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            dims = meta.get("dimensions").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            chunks = meta
                .get("total_chunks")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            files = meta
                .get("total_files")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            if let Some(indexed_at) = meta.get("indexed_at").and_then(|v| v.as_str()) {
                index_age = tui::format_age(indexed_at);
            }
        }
    }

    // Whether the HNSW graph is actually present. `None` when the repo is not
    // open (nothing live to ask), so a consumer can tell "no graph" apart from
    // "unknown" instead of reading a defaulted `false` as a hard failure.
    let mut indexed: Option<bool> = None;

    // If stores are open, live stats override metadata.
    if let Some(stores) = state.get_opened_stores(&alias) {
        if let Ok(vs) = stores.vector_store.try_read() {
            if let Ok(live_stats) = vs.stats() {
                chunks = live_stats.total_chunks;
                files = live_stats.total_files;
                max_chunk_id = live_stats.max_chunk_id;
                indexed = Some(live_stats.indexed);
                if dims == 0 {
                    dims = live_stats.dimensions;
                }
            }
        }
        lock = if stores.readonly {
            "read".to_string()
        } else {
            "write".to_string()
        };
    }

    let db_size_human = tui::dir_size_human(&db_path);

    // Durable symbol-index warnings, read fresh from the on-disk meta
    // (shared with the TUI info overlay so the two cannot drift).
    let symbol_warnings = state.collect_symbol_warnings(&db_path);
    // Per-language symbol-index status — the same shared collector the TUI
    // overlay and find_impact answers use, so a consumer can tell a working
    // symbol index from an absent/stale/degraded one before trusting it.
    let symbol_index = state.collect_symbol_index_status(&project_path, &db_path);

    let mut response = json!({
        "path": db_path.display().to_string(),
        "chunks": chunks,
        "files": files,
        "max_chunk_id": max_chunk_id,
        "db_size_human": db_size_human,
        "model": model,
        "dims": dims,
        "lock": lock,
        "index_age": index_age,
        // Human text of the last LMDB compact stamp (metadata's
        // last_compact_unix_ms): the per-repo compaction record.
        "last_compact": last_compact,
        // Durable record of a degraded symbol index (see the TUI's C#⚠):
        // build-environment failures the helper survived during rebuild.
        "symbol_warnings": symbol_warnings,
        // Per-language symbol-index status (ready/degraded/stale/
        // restore-pending/absent/not-applicable): is there a usable SCIP
        // index at all, and is it THIS build's? The chunk fields above say
        // nothing about it — that gap made agents trust "0 references"
        // from a repo with no symbol index.
        "symbol_index": symbol_index,
        // Is the HNSW graph built and committed? A non-zero `chunks` with
        // `indexed: false` is a searchable-looking but silently dead index:
        // `VectorStore::search` refuses to run without the graph. The cloud
        // index-job asserts this before publishing a snapshot, because a
        // read-only serve replica can never build the graph itself.
        // `null` = repo not currently open, so the graph state is unknown.
        "indexed": indexed,
    });
    // Live indexing counters from the in-process registry — the key is
    // omitted (not null) while no pass runs, matching /status.
    if let Some(progress) = indexing_progress_json(&state, &config, &alias) {
        response["indexing_progress"] = progress;
    }
    AxumJson(response).into_response()
}

/// Doctor handler: POST /repos/{alias}/doctor
///
/// Runs doctor diagnostics for a single repo and returns the rendered TUI lines.
/// Reuses the open LMDB handle via `diagnose_with_store` when stores are open,
/// to avoid double-opening the environment. Used by the remote TUI's `d` key.
async fn doctor_handler(
    axum::extract::Path(alias): axum::extract::Path<String>,
    axum::extract::State(state): axum::extract::State<Arc<ServeState>>,
) -> axum::response::Response {
    use axum::http::StatusCode;

    let config = state.config_snapshot();
    let project_path = match config.resolve(&alias) {
        Some(p) => p,
        None => {
            return (
                StatusCode::NOT_FOUND,
                AxumJson(json!({
                    "error": format!("unknown repo alias: {}", alias),
                    "status": "error",
                })),
            )
                .into_response();
        }
    };

    // diagnose() walks the repo tree and scans LMDB — synchronous, potentially
    // slow work. Run it on a blocking thread so it never occupies a tokio worker
    // (mirrors the reindex path). Reuse the open LMDB handle when available
    // (via blocking_read inside the blocking task) to avoid double-opening the
    // env; otherwise diagnose() opens its own read-only handle.
    let opened = state.get_opened_stores(&alias);
    let pp = project_path.clone();
    let report = tokio::task::spawn_blocking(move || match opened {
        Some(stores) => {
            let vs = stores.vector_store.blocking_read();
            crate::cli::doctor::diagnose_with_store(&pp, &vs)
        }
        None => crate::cli::doctor::diagnose(&pp),
    })
    .await
    .unwrap_or_else(|e| Err(anyhow::anyhow!("doctor task panicked: {}", e)));

    let results = match report {
        Ok(report) => report.render_tui(),
        Err(e) => vec![
            format!("✗ Doctor failed: {}", e),
            String::new(),
            "  [Esc] close".to_string(),
        ],
    };

    AxumJson(json!({ "results": results })).into_response()
}

/// Holds `owner`'s indexing marker for `alias` and keeps it fresh until
/// dropped, however the run exits (success, error, panic, cancelled future).
///
/// A flow with no per-batch progress hook (the SCIP rebuild is one opaque
/// blocking call) would otherwise age out at `MAX_INDEXING_SECS`, letting the
/// idle reaper evict the repo mid-build.
struct IndexingMarkerGuard {
    state: Arc<ServeState>,
    alias: String,
    owner: IndexingOwner,
    /// `Some` only when this guard acquired the marker; an inert guard (another
    /// owner already holds the alias) neither renews nor ends anything.
    heartbeat: Option<tokio::task::JoinHandle<()>>,
}

impl IndexingMarkerGuard {
    /// Must be called inside a tokio runtime (the heartbeat is a spawned task).
    fn begin(
        state: &Arc<ServeState>,
        alias: &str,
        owner: IndexingOwner,
        heartbeat_every: Duration,
    ) -> Self {
        let heartbeat = state.begin_indexing(alias, owner).then(|| {
            let state = Arc::clone(state);
            let alias = alias.to_string();
            tokio::spawn(async move {
                let start = tokio::time::Instant::now() + heartbeat_every;
                let mut tick = tokio::time::interval_at(start, heartbeat_every);
                loop {
                    tick.tick().await;
                    state.refresh_indexing_if_held(&alias, owner);
                }
            })
        });
        Self {
            state: Arc::clone(state),
            alias: alias.to_string(),
            owner,
            heartbeat,
        }
    }
}

impl Drop for IndexingMarkerGuard {
    fn drop(&mut self) {
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.abort();
            self.state.end_indexing(&self.alias, self.owner);
        }
    }
}

/// Trigger a symbol index rebuild for a repo in one language (C#, TypeScript).
///
/// Reuses the shared `SymbolIndexerRegistry` from `ServeState`, looks up the
/// indexer for `lang`, and runs `rebuild()` in a blocking task. C#-only
/// bookkeeping (TUI status/error maps, `last_scip` timestamp) stays gated on
/// the language; `IndexingOwner::Symbol` markers apply to every language.
///
/// A per-`(alias, language)` in-flight slot prevents two concurrent full
/// rebuilds from interleaving their LMDB clear/write passes (find_impact
/// self-heal racing phase-2/reindex/watcher). Languages for one alias run
/// sequentially at multi-language call sites (see `maybe_rebuild_symbols`) —
/// the `IndexingOwner::Symbol` marker is not language-scoped.
///
/// Returns `false` when the rebuild was SKIPPED (not applicable, or the
/// slot claim was refused — already in flight), `true` when a pass ran to
/// its outcome. Fire-and-forget callers ignore it; the blocking refresh
/// uses it to answer `busy` instead of misreading a skipped pass as a
/// failed one.
/// Bounded wait before spawning a multi-GiB symbol helper: proceed only once
/// free memory is above the `CODESEARCH_MIN_FREE_MB` floor (0 = no wait).
/// Never unbounded — after [`symbol_rebuild_admission_wait_secs`] it
/// proceeds with a warning, restoring the pre-floor behaviour.
async fn wait_for_symbol_admission(alias: &str) {
    let floor = codesearch_core::limits::min_free_mb();
    if floor == 0 {
        return;
    }
    let budget = std::time::Duration::from_secs(
        codesearch_core::constants::symbol_rebuild_admission_wait_secs(),
    );
    let deadline = tokio::time::Instant::now() + budget;
    while codesearch_core::limits::available_memory_mb() < floor {
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!(
                "🔬 symbol rebuild for '{}' proceeding below the {} MB free-memory \
                 floor — waited the full admission budget",
                alias,
                floor
            );
            return;
        }
        tracing::info!(
            "🔬 symbol rebuild for '{}' waiting: free memory below the {} MB floor \
             (CODESEARCH_MIN_FREE_MB) — retrying until the admission budget is spent",
            alias,
            floor
        );
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

/// Run one full symbol rebuild for `(alias, lang)`.
///
/// Returns `None` when nothing ran (not applicable, or the slot was already
/// claimed — the caller answers `busy`), `Some(Ok(_))` when the pass completed
/// and `Some(Err(_))` when it ran and failed. The pass result must reach the
/// caller: a failed pass whose previous index already sits at HEAD is NOT a
/// rebuild, and the sha-only verify cannot tell the two apart.
async fn trigger_symbol_rebuild(
    alias: &str,
    project_path: &Path,
    db_path: &Path,
    state: &Arc<ServeState>,
    lang: &str,
) -> Option<Result<RebuildSummary, anyhow::Error>> {
    let is_csharp = lang.eq_ignore_ascii_case(LANG_CSHARP);
    // Skip non-applicable repos BEFORE touching status — otherwise the TUI
    // would flip C#-indicator red on Rust/Python repos that simply have no
    // .sln. The phase-2 gate (`evaluate_symbol_rebuild`) already filters
    // these out, but other callers (POST /reindex?symbols=true,
    // .cs watcher debounce, find_impact self-heal) bypass that gate.
    let applies = state
        .symbol_registry
        .get(lang)
        .map(|i| i.applies_to(project_path))
        .unwrap_or(false);
    if !applies {
        tracing::info!(
            "🔬 symbol reindex skipped for '{}': not applicable (no .sln / tsconfig.json)",
            alias
        );
        // A queued pre-mark (phase-2) can outlive its applicability window
        // (e.g. the .sln vanished while the task waited for its slot): drop
        // it — no rebuild will start here to overwrite it.
        if is_csharp {
            state.csharp_index_status.remove(alias);
        }
        return None;
    }

    if !state.begin_symbol_rebuild(alias, lang) {
        tracing::info!(
            "🔬 symbol reindex skipped for '{}' ({}): already in flight",
            alias,
            lang
        );
        return None;
    }

    // Admission wait: a multi-GiB symbol helper (rust-analyzer) spawned while
    // free memory is below the CODESEARCH_MIN_FREE_MB floor dies on its
    // first sizeable allocation (fast-fail 0xC0000409, allocation failure —
    // observed at 2, 3 and 4 GiB caps while a concurrent embed wave's dirty
    // writeback squeezed the machine to ~550 MB free). Text jobs already
    // wait for the floor via the JobGate; this path bypassed it. Memory-only
    // by design: marker-based waiting would deadlock on the caller's own
    // Reindex marker (the reindex/add-repo tasks legitimately hold it while
    // triggering this).
    wait_for_symbol_admission(alias).await;

    tracing::info!("🔬 symbol reindex triggered for '{}' ({})", alias, lang);
    if is_csharp {
        state
            .csharp_index_status
            .insert(alias.to_string(), CSharpIndexStatus::Indexing);
    }
    // Mark as actively indexing so the TUI status column shows "Indexing"
    // (not just the C# indicator). This mirrors what reindex_handler does.
    //
    // Owner-scoped markers: if the FSW-SCIP rebuild path (indexing_cb) fires
    // for the same alias simultaneously, each path ends only its own marker,
    // so neither can flip the TUI back to Warm/Open while the other still
    // runs. (Stale entries from a crashed task self-heal via `is_indexing`.)
    // Nested callers (the reindex and add-repo background tasks) legitimately
    // hold the alias's Reindex marker while triggering this; the guard is then
    // inert and that marker covers the run.
    let marker = IndexingMarkerGuard::begin(
        state,
        alias,
        IndexingOwner::Symbol,
        Duration::from_secs(INDEXING_MARKER_HEARTBEAT_SECS),
    );
    let rp = project_path.to_path_buf();
    let dp = db_path.to_path_buf();
    let alias_owned = alias.to_string();
    let lang_owned = lang.to_string();
    let registry = state.symbol_registry.clone();
    let rebuilt = tokio::task::spawn_blocking(move || {
        let Some(indexer) = registry.get(&lang_owned) else {
            return Err(anyhow::anyhow!(
                "No symbol indexer registered for '{lang_owned}'"
            ));
        };
        if !indexer.is_available() {
            return Err(anyhow::anyhow!(
                "symbol helper for '{lang_owned}' not available"
            ));
        }
        indexer.rebuild(&rp, &dp, RebuildScope::Full)
    })
    .await;
    // Released before the outcome handling: format recovery enqueued below
    // reindexes through `begin_indexing`, which a live Symbol marker rejects.
    drop(marker);
    let outcome = match rebuilt {
        Ok(Ok(summary)) => {
            tracing::info!(
                "✅ Symbol rebuild complete for '{}': {} symbols, {} refs in {}ms",
                alias_owned,
                summary.symbols_indexed,
                summary.references_stored,
                summary.duration_ms
            );
            if is_csharp {
                let (status, detail) = csharp_success_outcome(&summary.index_warnings);
                state
                    .csharp_index_status
                    .insert(alias_owned.clone(), status);
                if let Some(detail) = detail {
                    state.csharp_index_error.insert(alias_owned.clone(), detail);
                } else {
                    state.csharp_index_error.remove(&alias_owned);
                }

                if let Ok(mut cfg) = state.config.write() {
                    cfg.touch_last_scip(&alias_owned, ServeState::now_unix_secs());
                }
                state.schedule_persist_repos_config();
            }
            Ok(summary)
        }
        Ok(Err(e)) => {
            // `{:#}` — the whole chain, not just the outermost context. The
            // SCIP puts wrap their errors (table + key size), and plain `{}`
            // would hide the `MDB_*` code the classifier below matches on.
            let msg = format!("{e:#}");
            if is_csharp {
                state
                    .csharp_index_error
                    .insert(alias_owned.clone(), msg.clone());
            }
            match classify_symbol_rebuild_failure(&msg, &e, is_csharp) {
                SymbolRebuildFailureKind::RestoreExhausted => {
                    // Restore never finished within the retry cap: the previous
                    // index stays live — warning (yellow C#⚠ + detail), not a red
                    // Error, and no touch_last_scip: the index is stale, the next
                    // rebuild attempt must not be gated as fresh.
                    tracing::warn!(
                        "⚠️ Symbol rebuild abandoned for '{}': dotnet restore did not finish \
                         within the retry cap — previous index stays live",
                        alias_owned
                    );
                    state
                        .csharp_index_status
                        .insert(alias_owned, CSharpIndexStatus::Partial);
                }
                SymbolRebuildFailureKind::LmdbCorruption => {
                    if state.enqueue_format_recovery(&alias_owned) {
                        tracing::warn!(
                            "⚠️ LMDB storage-format corruption for '{}' — queueing sequential wipe + \
                             full rebuild. Raw error: {}",
                            alias_owned,
                            msg
                        );
                        // Recovery owns the outcome from here: show in-progress rather
                        // than Error; it flips to Ready on success or Error on failure.
                        if is_csharp {
                            state
                                .csharp_index_status
                                .insert(alias_owned, CSharpIndexStatus::Indexing);
                        }
                    } else {
                        // A wipe already happened for this alias in this process, so the
                        // data was written by the running binary: the error is write-side
                        // (LMDB rejects an empty or >511-byte key), not an old format.
                        // Wiping again would only restart a multi-hour reindex loop.
                        tracing::error!(
                            "❌ Symbol rebuild for '{}' hit an LMDB key/value-size error AFTER a format \
                             wipe — refusing a second wipe, this is a bug in the writer: {}",
                            alias_owned,
                            msg
                        );
                        if is_csharp {
                            state
                                .csharp_index_status
                                .insert(alias_owned, CSharpIndexStatus::Error);
                        }
                    }
                }
                SymbolRebuildFailureKind::Generic => {
                    tracing::error!("❌ Symbol rebuild failed for '{}': {}", alias_owned, msg);
                    if is_csharp {
                        state
                            .csharp_index_status
                            .insert(alias_owned, CSharpIndexStatus::Error);
                    }
                }
            }
            Err(e)
        }
        Err(e) => {
            tracing::error!(
                "❌ Symbol rebuild task panicked for '{}': {}",
                alias_owned,
                e
            );
            if is_csharp {
                state
                    .csharp_index_error
                    .insert(alias_owned.clone(), format!("Task panicked: {}", e));
                state
                    .csharp_index_status
                    .insert(alias_owned, CSharpIndexStatus::Error);
            }
            Err(anyhow::anyhow!("symbol rebuild task panicked: {e}"))
        }
    };
    state.end_symbol_rebuild(alias, lang);
    Some(outcome)
}

/// Evaluate every installed symbol language for `alias` and rebuild the ones
/// whose gate says so. `force` (POST /reindex?symbols=true) bypasses the
/// gate, preserving the old unconditional-rebuild behaviour.
///
/// Sequential per language: `IndexingOwner::Symbol` is not language-scoped,
/// so parallel languages would collide on the marker. Called from the
/// reindex and add-repo background tasks, where the alias already holds a
/// Reindex owner marker — `trigger_symbol_rebuild`'s own marker insert is
/// additive, not a guard, so nesting is safe.
async fn maybe_rebuild_symbols(
    alias: &str,
    project_path: &Path,
    db_path: &Path,
    state: &Arc<ServeState>,
    force: bool,
) {
    let langs = state.symbol_registry.installed_languages();
    for lang in langs {
        // Non-force callers (add-repo registration, plain reindex without
        // `?symbols=true`) are side effects, not explicit demand. On-demand
        // backends never get an automatic full pass here, same rule the
        // phase-2 gate applies (todo #339); `force` (the explicit reindex
        // tail) stays ungated.
        if !force
            && state
                .symbol_registry
                .get(&lang)
                .is_some_and(|ix| !ix.auto_full_rebuild())
        {
            info!(
                "symbols: skip '{}' ({}) — on-demand index, explicit refresh only",
                alias, lang
            );
            continue;
        }
        let decision = if force {
            RebuildDecision::ChangedSinceLastBuild
        } else {
            // evaluate may spawn a git subprocess — offload like phase-2.
            let st = Arc::clone(state);
            let a = alias.to_string();
            let l = lang.clone();
            let p = project_path.to_path_buf();
            let d = db_path.to_path_buf();
            match tokio::task::spawn_blocking(move || st.evaluate_symbol_rebuild(&l, &a, &p, &d))
                .await
            {
                Ok(d) => d,
                Err(e) => {
                    warn!(
                        "symbol evaluate panicked for '{}' ({}): {:?}",
                        alias, lang, e
                    );
                    continue;
                }
            }
        };
        if decision.needs_rebuild() {
            let _ = trigger_symbol_rebuild(alias, project_path, db_path, state, &lang).await;
        } else {
            info!("symbols fresh for '{}' ({}) — {:?}", alias, lang, decision);
        }
    }
}

/// Fire-and-forget self-heal invoked by `find_impact` when the target index
/// does not exist: rebuild exactly that language's *missing* index — never on
/// drift (reindexing per query would thrash; see
/// `SymbolIndexer::index_head_sha`). The alias is re-resolved from the serve
/// config so remote-mounted projects (`peer/name`) are never healed locally.
pub(crate) async fn heal_missing_symbol_index(state: &Arc<ServeState>, alias: &str, lang: &str) {
    let Some(path) = state.config.read().ok().and_then(|c| c.resolve(alias)) else {
        return;
    };
    if !path.exists() {
        return;
    }
    let db_path = path.join(DB_DIR_NAME);
    // evaluate may spawn a git subprocess (C# last_changed bootstrap) —
    // offload so the heal task never blocks an async worker.
    let st = Arc::clone(state);
    let a = alias.to_string();
    let l = lang.to_string();
    let p = path.clone();
    let d = db_path.clone();
    let decision =
        match tokio::task::spawn_blocking(move || st.evaluate_symbol_rebuild(&l, &a, &p, &d)).await
        {
            Ok(decision) => decision,
            Err(e) => {
                warn!(
                    "self-heal evaluate panicked for '{}' ({}): {:?}",
                    alias, lang, e
                );
                return;
            }
        };
    if decision != RebuildDecision::NoIndex {
        return;
    }
    info!(
        "🔬 self-heal: '{}' has no {} symbol index — rebuilding in background (triggered by find_impact)",
        alias, lang
    );
    let _ = trigger_symbol_rebuild(alias, &path, &db_path, state, lang).await;
}

/// Reload repos config handler: POST /reload
///
/// Forces a reload of repos.json from disk, even if the mtime hasn't changed.
/// Used by the TUI [s] key to pick up external changes (e.g. `codesearch index add`).
async fn reload_handler(
    axum::extract::State(state): axum::extract::State<Arc<ServeState>>,
) -> (
    axum::http::StatusCode,
    axum::response::Json<serde_json::Value>,
) {
    use axum::http::StatusCode;

    // Clear the stored mtime so reload_if_changed will actually reload.
    if let Ok(mut mtime_guard) = state.config_mtime.write() {
        *mtime_guard = None;
    }

    match state.reload_if_changed() {
        Ok(_) => (
            StatusCode::OK,
            axum::response::Json(json!({"status": "reloaded"})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::response::Json(json!({"error": format!("reload failed: {}", e)})),
        ),
    }
}

/// Shutdown handler: POST /shutdown
///
/// Stops the serve gracefully — the exact TUI `q` / Ctrl+C path: cancels the
/// serve-wide token, so the axum server drains (bounded), helper children are
/// killed, access times persist and the `serve_url` file is removed. Returns
/// immediately; the drain continues in the background.
async fn shutdown_handler(
    axum::Extension(cancel_token): axum::Extension<CancellationToken>,
) -> (
    axum::http::StatusCode,
    axum::response::Json<serde_json::Value>,
) {
    use axum::http::StatusCode;

    info!("Shutdown requested via POST {SHUTDOWN_PATH} — cancelling the serve token");
    cancel_token.cancel();
    (
        StatusCode::OK,
        axum::response::Json(json!({"status": "stopping"})),
    )
}

/// Reindex handler: POST /repos/{alias}/reindex
///
/// Query params:
/// - `force=true` — close the repo, delete the DB, full reindex, reopen.
///   Required when the caller wants a clean rebuild (e.g. `codesearch index -f`).
///   Without force, performs an incremental refresh only.
/// - `symbols=true` — also rebuild the symbol index (C# SCIP) after text reindex.
///
/// Returns 202 Accepted immediately; the reindex runs in the background.
/// Shared tail of every FORCE reindex — the HTTP handler and the TUI `n`
/// task both end here, so the two paths cannot drift on whether (or in
/// which order) the symbol pass runs. The pass is FORCED, and the force
/// branch carries no flag: "rebuild everything this repo has" is not a
/// decision a caller (or a future refactor) can opt out of. The explicit
/// no-force symbol-only trigger is `?symbols=true` on the plain reindex.
/// POST /repos/{alias}/compact handler.
///
/// LMDB files never shrink — deletions only grow the freelist, and the file
/// keeps its all-time high-water size. This rewrites `data.mdb` live-pages
/// only (the "VACUUM") and swaps it in. Synchronous 200 with the freed
/// bytes; 409 while indexing/read-only, 404 for an unknown alias.
async fn compact_repo_handler(
    axum::extract::Path(alias): axum::extract::Path<String>,
    axum::extract::State(state): axum::extract::State<Arc<ServeState>>,
) -> (
    axum::http::StatusCode,
    axum::response::Json<serde_json::Value>,
) {
    use axum::http::StatusCode;

    tracing::info!(target: "audit", "AUDIT compact alias='{}'", alias);

    match state.compact_repo(&alias).await {
        Ok(outcome) => (
            StatusCode::OK,
            axum::response::Json(json!({
                "status": "compacted",
                "alias": alias,
                "old_bytes": outcome.old_bytes,
                "new_bytes": outcome.new_bytes,
                "freed_bytes": outcome.freed_bytes(),
            })),
        ),
        Err(e) => {
            let msg = format!("{e:#}");
            let (status, code) = if msg.contains("is currently indexing") {
                (StatusCode::CONFLICT, "conflict")
            } else if msg.contains("Unknown alias") {
                (StatusCode::NOT_FOUND, "not_found")
            } else {
                (StatusCode::INTERNAL_SERVER_ERROR, "error")
            };
            (
                status,
                axum::response::Json(json!({ "error": msg, "status": code })),
            )
        }
    }
}

pub(crate) async fn finish_force_reindex(
    state: &Arc<ServeState>,
    alias: &str,
    project_path: &Path,
    db_path: &Path,
    stores: Arc<SharedStores>,
) {
    state.restart_fsw(alias, stores).await;
    maybe_rebuild_symbols(alias, project_path, db_path, state, true).await;
}

async fn reindex_handler(
    axum::extract::Path(alias): axum::extract::Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
    axum::extract::State(state): axum::extract::State<Arc<ServeState>>,
) -> (
    axum::http::StatusCode,
    axum::response::Json<serde_json::Value>,
) {
    use axum::http::StatusCode;

    let force = params
        .get("force")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);

    // Boosted rebuild: the same force rebuild, but the CPU twin claims ALL
    // cores instead of keeping two free for the desktop — the operator's
    // explicit "the machine is mine right now" override (TUI info overlay,
    // key `b`). Ignored without `force`.
    let boost = params
        .get("boost")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);

    let symbols = params
        .get("symbols")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);

    // Audit: middleware logs caller+status, this records the flags — force
    // clears the index, boost claims all cores, symbols adds the SCIP
    // rebuild; all are worth a line.
    tracing::info!(
        target: "audit",
        "AUDIT reindex alias='{}' force={} boost={} symbols={}",
        alias,
        force,
        boost,
        symbols
    );

    // Resolve the project path for this alias
    let (project_path, read_only) = {
        let config = match state.config.read() {
            Ok(c) => c,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::response::Json(json!({
                        "error": format!("Config lock poisoned: {}", e),
                        "status": "error"
                    })),
                );
            }
        };
        let ro = config.repo_read_only.get(&alias) == Some(&true);
        match config.resolve(&alias) {
            Some(p) => (p, ro),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    axum::response::Json(json!({
                        "error": format!("Unknown alias '{}'", alias),
                        "status": "not_found"
                    })),
                );
            }
        }
    };

    // Honour `repo_read_only` HERE, not just on the open paths. Without this the
    // flag is advisory on the one route that can undo it: a reindex opens the
    // repo WRITE-mode (`try_open_stores(..., force_readonly = false)` below),
    // runs a full incremental refresh plus `build_index()`, and starts an FSW —
    // on a memory-constrained replica that is exactly the warmup blow-up the flag
    // exists to prevent, and the rebuilt index would also diverge from the one the
    // owning job publishes. 409 rather than 403: the repo is not permanently
    // forbidden, it is owned by another writer right now.
    if read_only {
        return (
            StatusCode::CONFLICT,
            axum::response::Json(json!({
                "error": format!(
                    "Repo '{}' is marked read-only (repo_read_only) — its index is owned by \
                     another writer (e.g. a separate indexing job). Reindex it there, or clear \
                     the flag in repos.json.",
                    alias
                ),
                "status": "read_only"
            })),
        );
    }

    let db_path = project_path.join(DB_DIR_NAME);
    let alias_bg = alias.clone();

    // Concurrent reindex guard. A plain reindex is rejected while another
    // pass owns the alias, but `force` is an explicit operator demand and
    // WINS: it preempts the in-flight work (warmup pass / tracked reindex
    // task — cancelled at their next batch boundary) and takes over, instead
    // of 409-ing for the remaining runtime of a possibly hours-long warmup.
    let acquired = if force {
        state
            .preempt_and_acquire(
                &alias_bg,
                Duration::from_secs(crate::constants::FORCE_PREEMPT_WAIT_SECS),
            )
            .await
    } else {
        state.begin_indexing(&alias_bg, IndexingOwner::Reindex)
    };
    if !acquired {
        return (
            StatusCode::CONFLICT,
            axum::response::Json(json!({
                "error": format!("Reindex already in progress for '{}'", alias),
                "status": "conflict"
            })),
        );
    }

    // Ensure the guard is removed when we return early or the background task finishes.
    let guard_alias = alias_bg.clone();
    let guard_state = state.clone();

    if force {
        // Force rebuild: stop FSW -> clear data in-place -> full reindex -> restart FSW.
        // The FSW must be stopped before clearing the FileMetaStore, otherwise it
        // sees all the file writes during reindex as "new changes" and triggers
        // endless incremental refresh cycles.

        // 1. Stop the FSW (cancel its token)
        let stores = match state.stop_fsw(&alias) {
            Some(s) => s,
            None => {
                // FSW not running -- open existing or create fresh DB.
                // allow_create=true so a force-reindex can recover a deleted DB.
                let cancel = CancellationToken::new();
                match state.try_open_stores(&alias, &db_path, true, false, None) {
                    Ok(OpenedStores::Write(s)) => {
                        // Register as Write to block double-open races while we reindex.
                        state.repos.insert(
                            alias.clone(),
                            RepoState::Write {
                                stores: s.clone(),
                                index_manager: None,
                                cancel_token: cancel,
                            },
                        );
                        state.touch_access(&alias);
                        s
                    }
                    Ok(OpenedStores::Readonly(_)) => {
                        // Cannot force-reindex against a readonly store.
                        state.end_indexing(&guard_alias, IndexingOwner::Reindex);
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            axum::response::Json(json!({
                                "error": format!(
                                    "Repo {} could only be opened read-only; cannot force-reindex",
                                    alias
                                ),
                                "status": "error"
                            })),
                        );
                    }
                    Err(e) => {
                        state.end_indexing(&guard_alias, IndexingOwner::Reindex);
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            axum::response::Json(json!({
                                "error": e,
                                "status": "error"
                            })),
                        );
                    }
                }
            }
        };

        // Fresh cancellation token for this reindex task, registered alongside
        // its handle in `index_tasks` so `remove_repo` can cancel + await it
        // (BUG1: this was a detached, uncancellable tokio::spawn — a remove
        // during a force reindex left the embed pass running on a dead alias).
        let reindex_token = CancellationToken::new();
        let reindex_token_task = reindex_token.clone();

        let g_alias = guard_alias.clone();
        let g_state = guard_state.clone();
        // The task closure moves `db_path`; keep a copy for the tracked entry
        // so a removed repo's DB dir can be cleaned up after the task exits.
        let task_db_path = db_path.clone();
        let handle = tokio::spawn(async move {
            tracing::info!(
                "Force reindex for '{}': clearing stores and reindexing",
                alias_bg
            );

            // 2. Clear data and reindex
            let pool = g_state.embedding_pool();
            match IndexManager::force_reindex_with_stores(
                &project_path,
                &db_path,
                &stores,
                None,
                &reindex_token_task,
                Some(&pool),
                boost,
            )
            .await
            {
                Ok(()) => {
                    tracing::info!("Force reindex complete for '{}'", alias_bg);
                }
                Err(e) => {
                    if reindex_token_task.is_cancelled() {
                        // Cancellation (e.g. remove_repo ran mid-reindex): the
                        // repo is already being torn down by remove_repo — do
                        // NOT restart the FSW or rebuild symbols, both of which
                        // would resurrect the removed alias with a fresh,
                        // uncancellable task.
                        tracing::info!("Reindex cancelled for '{}': {}", alias_bg, e);
                        g_state.end_indexing(&g_alias, IndexingOwner::Reindex);
                        return;
                    }
                    tracing::error!("Force reindex failed for '{}': {}", alias_bg, e);
                }
            }

            // Guard: even if force_reindex returned Ok, the repo may have been
            // removed (or the task cancelled) during the embed pass. Do NOT
            // restart the FSW or rebuild symbols — that would resurrect the
            // removed alias. restart_fsw's own config check is insufficient here
            // because remove_repo unregisters config AFTER awaiting this task.
            if !g_state.is_alias_live(&g_alias, &reindex_token_task) {
                // Alias removed during force_reindex (whose final build_index is
                // uninterruptible). `remove_repo` gave up awaiting this task and
                // reported its own outcome; drop our stores handle (closes the
                // LMDB env) and self-clean the orphaned DB dir.
                tracing::info!(
                    "Repo '{}' removed mid-reindex; dropping stores and self-cleaning DB dir",
                    g_alias
                );
                drop(stores);
                g_state.self_clean_if_unregistered(&g_alias, &db_path);
                g_state.end_indexing(&g_alias, IndexingOwner::Reindex);
                return;
            }

            // 3. Shared tail: fresh FSW + FORCED symbol pass.
            finish_force_reindex(&g_state, &g_alias, &project_path, &db_path, stores).await;

            g_state.end_indexing(&g_alias, IndexingOwner::Reindex);
        });
        state.index_tasks.insert(
            alias.to_string(),
            IndexTask {
                handle,
                token: reindex_token,
                db_path: task_db_path,
                started_at: Instant::now(),
            },
        );
    } else {
        // Incremental refresh: ensure the repo is opened, then refresh
        let stores = match state.get_or_open_stores(&alias, true).await {
            Ok(s) => s,
            Err(e) => {
                state.end_indexing(&guard_alias, IndexingOwner::Reindex);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::response::Json(json!({
                        "error": e,
                        "status": "error"
                    })),
                );
            }
        };

        // Fresh cancellation token for this incremental reindex task, registered
        // in `index_tasks` so `remove_repo` can cancel + await it (BUG1).
        let reindex_token = CancellationToken::new();
        let reindex_token_task = reindex_token.clone();

        let g_alias = guard_alias.clone();
        let g_state = guard_state.clone();
        // The task closure moves `db_path`; keep a copy for the tracked entry
        // so a removed repo's DB dir can be cleaned up after the task exits.
        let task_db_path = db_path.clone();
        let handle = tokio::spawn(async move {
            tracing::info!(
                "🔄 Incremental reindex triggered for '{}' via HTTP API",
                alias_bg
            );
            let pool = g_state.embedding_pool();
            match IndexManager::perform_incremental_refresh_with_stores(
                &project_path,
                &db_path,
                &stores,
                &reindex_token_task,
                Some(&pool),
                None,
            )
            .await
            {
                Ok(()) => {
                    tracing::info!("✅ Reindex complete for '{}'", alias_bg);
                }
                Err(e) => {
                    tracing::error!("❌ Reindex failed for '{}': {}", alias_bg, e);
                }
            }

            // Guard: the incremental refresh above may have finished a build that
            // `remove_repo` could not interrupt (build_index is uninterruptible).
            // If the alias was removed (or cancelled) during it, this detached
            // task is the last holder of the stores handle — drop it to close the
            // LMDB env, then self-clean the orphaned DB dir (matching the
            // add_repo/reindex post-build guards).
            if !g_state.is_alias_live(&g_alias, &reindex_token_task) {
                tracing::info!(
                    "Repo '{}' removed during incremental reindex; dropping stores and self-cleaning DB dir",
                    g_alias
                );
                drop(stores);
                g_state.self_clean_if_unregistered(&g_alias, &db_path);
                g_state.end_indexing(&g_alias, IndexingOwner::Reindex);
                return;
            }

            // Symbol index rebuild — gate-driven for every installed
            // language; the explicit `symbols=true` query param forces it
            // (the no-force, symbol-only trigger). The FORCE branch above
            // carries no flag at all: it ends in `finish_force_reindex`,
            // which is always forced — there is no decision left to revert.
            maybe_rebuild_symbols(&alias_bg, &project_path, &db_path, &g_state, symbols).await;

            g_state.end_indexing(&g_alias, IndexingOwner::Reindex);
        });
        state.index_tasks.insert(
            alias.to_string(),
            IndexTask {
                handle,
                token: reindex_token,
                db_path: task_db_path,
                started_at: Instant::now(),
            },
        );
    }

    (
        StatusCode::ACCEPTED,
        axum::response::Json(json!({
            "status": "accepted",
            "alias": alias,
            "message": "Reindex started in background"
        })),
    )
}

/// POST `/repos/{alias}/boost` — boost this repo's embedding to ALL cores.
/// Same semantics as the TUI info overlay's `b` key (see [`tui::boost_repo`]):
/// an idle repo starts a boosted force rebuild; a repo that is already
/// rebuilding hot-switches its remaining embed batches to the all-cores CPU
/// twin instead of refusing.
async fn boost_handler(
    axum::extract::Path(alias): axum::extract::Path<String>,
    axum::extract::State(state): axum::extract::State<Arc<ServeState>>,
) -> (
    axum::http::StatusCode,
    axum::response::Json<serde_json::Value>,
) {
    use axum::http::StatusCode;

    tracing::info!(
        target: "audit",
        "AUDIT boost alias='{}'", alias
    );

    // 404 mirror of reindex_handler for unknown aliases.
    {
        let known = state
            .config
            .read()
            .map(|c| c.resolve(&alias).is_some())
            .unwrap_or(false);
        if !known {
            return (
                StatusCode::NOT_FOUND,
                axum::response::Json(json!({
                    "error": format!("Unknown alias '{}'", alias),
                    "status": "not_found"
                })),
            );
        }
    }

    match tui::boost_repo(&alias, &state) {
        tui::BoostOutcome::Started => (
            StatusCode::ACCEPTED,
            axum::response::Json(json!({
                "status": "started",
                "alias": alias,
                "message": "Boosted force rebuild started in background"
            })),
        ),
        tui::BoostOutcome::Switched => (
            StatusCode::OK,
            axum::response::Json(json!({
                "status": "switched",
                "alias": alias,
                "message": "Rebuild already running — remaining embed batches switched to all-CPU"
            })),
        ),
        tui::BoostOutcome::Failed => (
            StatusCode::CONFLICT,
            axum::response::Json(json!({
                "error": format!("Cannot boost '{}' — see serve logs", alias),
                "status": "failed"
            })),
        ),
    }
}

/// Request body for POST /repos
#[derive(serde::Deserialize)]
struct AddRepoRequest {
    /// Absolute or relative path to the project directory (required).
    path: PathBuf,
    /// Optional alias to register under. If omitted, the directory name is used.
    alias: Option<String>,
    /// Optional embedding model override (e.g., "bge-small", "nomic-v1.5").
    model: Option<String>,
    /// Override a `--forget` tombstone for this alias (clears it on success).
    force: Option<bool>,
}

/// Decide the embedding model a `POST /repos` add should index with.
///
/// Precedence:
/// 1. an explicit `model` in the request always wins (it forces a rebuild at
///    that model's dimension, which is the documented `index add --model`
///    behavior);
/// 2. otherwise the serve-wide default (`codesearch serve --model`) applies
///    **only when no model is recorded on disk** — i.e. this call is creating a
///    brand-new index;
/// 3. an index that already records its own model keeps it, exactly as if
///    `--model` had not been passed.
fn resolve_add_repo_model(
    explicit: Option<crate::embed::EmbeddingModel>,
    recorded: Option<crate::embed::EmbeddingModel>,
    serve_default: Option<crate::embed::EmbeddingModel>,
) -> Option<crate::embed::EmbeddingModel> {
    explicit.or(if recorded.is_none() {
        serve_default
    } else {
        None
    })
}

/// Whether `POST /repos` may keep an index already on disk instead of
/// force-rebuilding it.
///
/// Adopt when the index recorded a model and no model change was requested;
/// `None` from `from_index_metadata` means there is no usable index (or a
/// pre-model legacy index), which the destructive force path rebuilds. An
/// explicit/override model that differs from the recorded one invalidates every
/// stored vector (dimensions and vector space change), so it must rebuild.
fn should_adopt_existing_index(
    recorded: Option<crate::embed::EmbeddingModel>,
    model_override: Option<crate::embed::EmbeddingModel>,
) -> bool {
    recorded.is_some() && model_override.is_none_or(|requested| recorded == Some(requested))
}

/// Add-repo handler: POST /repos
///
/// Registers a new repo in repos.json, opens the LMDB/Tantivy stores inline
/// (fast — prevents the double-open race from the old `index_quiet` path),
/// then spawns the indexing work in the background: an incremental refresh when
/// an index already exists (adopted), a full reindex otherwise. Returns 202
/// Accepted immediately.
/// If `path` is a git worktree of a repo registered under another alias,
/// return that parent's `(alias, main path)`.
///
/// A worktree's `.git` is a FILE: `gitdir: <main>/.git/worktrees/<name>` —
/// the main checkout is the common dir minus the final `.git` component.
/// Only cross-alias pairs count: adding the main itself never self-seeds.
fn registered_worktree_parent(
    path: &Path,
    config: &crate::db_discovery::repos::ReposConfig,
) -> Option<(String, PathBuf)> {
    let marker = path.join(".git");
    if !marker.is_file() {
        // A regular repo's .git is a directory; a non-repo has none.
        return None;
    }
    let content = std::fs::read_to_string(&marker).ok()?;
    let gitdir = content.lines().next()?.strip_prefix("gitdir:")?.trim();
    let gitdir = if std::path::Path::new(gitdir).is_absolute() {
        std::path::PathBuf::from(gitdir)
    } else {
        path.join(gitdir)
    };
    let worktrees = gitdir.parent()?;
    if worktrees.file_name()?.to_str()? != "worktrees" {
        return None;
    }
    let dot_git = worktrees.parent()?;
    if dot_git.file_name()?.to_str()? != ".git" {
        return None;
    }
    let main = dot_git.parent()?.to_path_buf();
    let main_norm = crate::cache::normalize_path(&main);
    for (alias, registered) in &config.repos {
        if crate::cache::normalize_path(registered) == main_norm {
            return Some((alias.clone(), main));
        }
    }
    None
}

async fn add_repo_handler(
    axum::extract::State(state): axum::extract::State<Arc<ServeState>>,
    axum::extract::Json(body): axum::extract::Json<AddRepoRequest>,
) -> (
    axum::http::StatusCode,
    axum::response::Json<serde_json::Value>,
) {
    use axum::http::StatusCode;

    // Canonicalize the path
    let canonical_path = match safe_canonicalize(&body.path) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::response::Json(json!({
                    "error": format!("Cannot canonicalize path '{}': {}", body.path.display(), e),
                    "status": "error"
                })),
            );
        }
    };

    // Audit line: the middleware logs caller+status, this adds WHAT — the
    // alias (body-supplied or the dir-name default the registration would use)
    // and the exact path being indexed.
    let audit_alias = body
        .alias
        .clone()
        .or_else(|| {
            canonical_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "-".to_string());
    tracing::info!(
        target: "audit",
        "AUDIT add alias='{}' path={} model={} force={:?}",
        audit_alias,
        canonical_path.display(),
        body.model.as_deref().unwrap_or("auto"),
        body.force
    );

    // Validate the path is within allowed roots (if configured)
    if let Err(e) = validate_path_within_allowed_roots(&canonical_path) {
        warn!("Rejected repo registration: {}", e);
        return (
            StatusCode::FORBIDDEN,
            axum::response::Json(json!({
                "error": e,
                "status": "forbidden"
            })),
        );
    }

    // db_path is resolved before the model decision: whether a serve-wide
    // default applies depends on whether the index already records a model.
    let db_path = canonical_path.join(DB_DIR_NAME);

    // Parse the optional model override BEFORE opening the store: a fresh index
    // must be created at the override's dimension, not the 384-dim default.
    // Previously the store was opened at the default (or the previous metadata's)
    // dimension and the override was only applied to metadata afterwards, so the
    // reindex embedded 768-dim vectors into a 384-dim store and indexed nothing.
    let explicit_model: Option<crate::embed::EmbeddingModel> = match body.model.as_deref() {
        Some(model_str) => match crate::embed::EmbeddingModel::parse(model_str) {
            Some(mt) => Some(mt),
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::response::Json(json!({
                        "error": format!("Unknown model: '{}'. Use one of: {}", model_str, crate::embed::EmbeddingModel::valid_short_names()),
                        "status": "error"
                    })),
                );
            }
        },
        None => None,
    };

    // `codesearch serve --model X` sets the default for indexes created here.
    // It applies only when no explicit `model` was given AND this POST is
    // creating a brand-new index: an existing index keeps the model recorded in
    // its `metadata.json`, exactly as if the flag had not been set. An explicit
    // `model` still wins and rebuilds at that model's dimension.
    if db_path.join("metadata.json").exists() {
        if let Err(error) = crate::embed::EmbeddingModel::resolve_index(&db_path) {
            return (
                StatusCode::CONFLICT,
                axum::response::Json(json!({
                    "error": format!("{error:#}"), "status": "embedding_strategy_mismatch"
                })),
            );
        }
    }
    let recorded_model = crate::embed::EmbeddingModel::from_index_metadata(&db_path);
    let model_override =
        resolve_add_repo_model(explicit_model, recorded_model, state.default_model());

    // A usable index already on disk is adopted (incremental refresh), never
    // thrown away: `POST /repos` is also the registration path behind
    // `codesearch index add`, whose local path explicitly reuses an existing
    // index. Force-rebuilding every registration meant adding N already-indexed
    // repos cleared all N indexes and re-embedded them, serialized behind the
    // heavy-job gate — minutes-to-hours of no visible progress for work that was
    // already on disk. Build fresh only when there is no index yet or the caller
    // asked for a different embedding model (the dimensions change).
    let adopt_existing = should_adopt_existing_index(recorded_model, model_override);

    // Tombstone guard: an alias removed with `index rm --forget` stays
    // removed. Whatever re-adds it (scripts, agents, an unnoticed CLI in
    // some hook) now fails loudly here instead of silently resurrecting
    // hours of index work. `force` bypasses the guard and clears the
    // tombstone as a side effect of the successful registration below.
    if !body.force.unwrap_or(false) {
        let candidate_alias = body.alias.clone().unwrap_or_else(|| {
            canonical_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        });
        if let Some(removed_at) = crate::db_discovery::repos::tombstone_date(&candidate_alias) {
            warn!(
                "Refused re-registration of tombstoned alias '{}' (removed {}) — pass force=true to override",
                candidate_alias, removed_at
            );
            return (
                StatusCode::CONFLICT,
                axum::response::Json(json!({
                    "error": format!(
                        "Alias '{}' was removed with --forget on {}; refusing re-registration. Pass force=true to override.",
                        candidate_alias, removed_at
                    ),
                    "status": "conflict",
                    "alias": candidate_alias,
                    "removed_at": removed_at,
                })),
            );
        }
    }

    // Throwaway-guard: a path under the OS temp dir is a test fixture or a
    // scratch worktree. The machine-global post-checkout hook POSTs every
    // `git worktree add` it sees — including temp fixtures created by
    // unrelated test suites — and each such registration pollutes repos.json
    // with an alias whose directory dies with the run. Refuse unless forced.
    // Ordered after the tombstone guard: an explicit --forget refusal is the
    // more informative answer when both apply.
    if !body.force.unwrap_or(false) && crate::db_discovery::repos::is_temp_dir_path(&canonical_path)
    {
        warn!(
            "Rejected repo registration under temp dir: {} (pass force=true to override)",
            canonical_path.display()
        );
        return (
            StatusCode::BAD_REQUEST,
            axum::response::Json(json!({
                "error": format!(
                    "Refusing to register '{}': it is under the OS temp directory \
                     (a test fixture or scratch worktree). Pass force=true to override.",
                    canonical_path.display()
                ),
                "status": "error"
            })),
        );
    }

    // Hidden-path guard: a path with a dot-prefixed component (a scratch
    // worktree like `Temp/.tmpXXXX/wt`, an agent's `.opencode/worktrees`
    // checkout) is throwaway. The post-checkout hook already skips these;
    // this closes the direct-registration path. Ordered after the temp guard
    // and before the duplicate check, so a hidden path refuses with its own
    // reason instead of the alias conflict.
    if !body.force.unwrap_or(false)
        && crate::db_discovery::repos::has_hidden_component(&canonical_path)
    {
        warn!(
            "Rejected repo registration with a hidden path component: {} (pass force=true to override)",
            canonical_path.display()
        );
        return (
            StatusCode::BAD_REQUEST,
            axum::response::Json(json!({
                "error": format!(
                    "Refusing to register '{}': its path contains a hidden (dot-prefixed) \
                     folder — a scratch/throwaway checkout. Pass force=true to override.",
                    canonical_path.display()
                ),
                "status": "error"
            })),
        );
    }

    // Register in repos.json
    let alias = {
        let mut config = match state.config.write() {
            Ok(c) => c,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::response::Json(json!({
                        "error": format!("Config lock poisoned: {}", e),
                        "status": "error"
                    })),
                );
            }
        };

        // Check if already registered
        if let Some(existing_alias) = config.alias_for_path(&canonical_path) {
            return (
                StatusCode::CONFLICT,
                axum::response::Json(json!({
                    "error": format!("Path already registered as '{}'", existing_alias),
                    "status": "conflict",
                    "alias": existing_alias,
                })),
            );
        }

        let alias = match config.register_with_alias(canonical_path.clone(), body.alias.clone()) {
            Ok(a) => a,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::response::Json(json!({
                        "error": format!("Registration failed: {}", e),
                        "status": "error"
                    })),
                );
            }
        };

        if let Err(e) = state.persist_config(&config) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::response::Json(json!({
                    "error": format!("Failed to save repos config: {}", e),
                    "status": "error"
                })),
            );
        }

        // An explicit force that survived the tombstone guard clears the
        // marker: the operator said "back for good".
        if body.force == Some(true) {
            if let Err(e) = crate::db_discovery::repos::untombstone_alias(&alias) {
                tracing::warn!("Failed to clear tombstone for '{}': {}", alias, e);
            }
        }

        alias
    };

    // Open stores INLINE (fast -- just creates dirs + opens LMDB/Tantivy handles).
    // This eliminates the LMDB double-open race that occurred when the old
    //  path opened its own LMDB handle, conflicting with
    //  calls from the serve's request handlers.
    let stores = match state.try_open_stores(
        &alias,
        &db_path,
        true,
        false,
        model_override.map(|m| m.dimensions()),
    ) {
        Ok(OpenedStores::Write(s)) => s,
        Ok(OpenedStores::Readonly(_)) => {
            unreachable!(
                "try_open_stores(allow_create=true, force_readonly=false) never returns Readonly"
            )
        }
        Err(e) => {
            // Clean up the config entry we just added
            if let Ok(mut config) = state.config.write() {
                config.unregister_alias(&alias);
                if let Err(e) = state.persist_config(&config) {
                    tracing::warn!(
                        "Failed to persist config after add-repo DB open failure for '{}': {}",
                        alias,
                        e
                    );
                }
            }
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::response::Json(json!({
                    "error": format!("Failed to open database for {}: {}", alias, e),
                    "status": "error"
                })),
            );
        }
    };

    // Store as Write immediately so get_or_open_stores() finds the repo in the
    // fast-path and does NOT try to open a second LMDB handle on the same path.
    let cancel_token = CancellationToken::new();
    state.repos.insert(
        alias.clone(),
        RepoState::Write {
            stores: stores.clone(),
            index_manager: None,
            cancel_token: cancel_token.clone(),
        },
    );
    state.touch_access(&alias);

    // Guard against concurrent reindex for the same alias.
    if !state.begin_indexing(&alias, IndexingOwner::Reindex) {
        // Another reindex for this alias is already in progress.
        // We must undo *all* side-effects created so far:
        //   1. Cancel the token and remove from repos (releases the LMDB handle).
        //   2. Unregister from config — the alias was persisted to repos.json a
        //      few lines above. Without this cleanup the alias would remain in
        //      repos.json with no open stores until the server is restarted.
        cancel_token.cancel();
        state.repos.remove(&alias);
        if let Ok(mut config) = state.config.write() {
            config.unregister_alias(&alias);
            if let Err(e) = state.persist_config(&config) {
                tracing::warn!(
                    "Failed to persist config after add-repo conflict for '{}': {}",
                    alias,
                    e
                );
            }
        }
        return (
            StatusCode::CONFLICT,
            axum::response::Json(json!({
                "error": format!("Reindex already in progress for '{}'", alias),
                "status": "conflict"
            })),
        );
    }

    // Watchers of open repos containing the new root hold a construction-time
    // nested-root snapshot: recreate them so the new child's subtree is
    // excluded again. After begin_indexing, so a failed add (the rollback
    // above) never leaves the parent excluding an unregistered child, and the
    // parent restart cannot race the child's own store setup.
    state
        .restart_fsw_of_containing_repos(&alias, &canonical_path)
        .await;

    // Spawn the heavy indexing work in the background.  Returns 202 immediately.
    let alias_bg = alias.clone();
    let state_bg = state.clone();
    let project_path = canonical_path.clone();
    // Clone the cancel token INTO the task so force_reindex_with_stores can
    // observe a remove_repo cancellation mid-embed. BUG1: previously the token
    // was created and stored in RepoState::Write but never threaded into the
    // indexing task, so cancelling it (stop_fsw) did nothing and the task ran
    // the full embed pass to completion on a removed alias.
    let token_for_task = cancel_token.clone();
    // The task closure moves `db_path`; keep a copy for the tracked entry so a
    // removed repo's DB dir can be cleaned up after the task exits.
    let task_db_path = db_path.clone();

    // Worktree seeding: when the added repo is a worktree of a REGISTERED
    // main checkout whose own index is not usable yet, build the parent
    // first. The embedding cache is global and content-hash keyed, so the
    // parent's embeddings turn the worktree's unchanged chunks into cache
    // hits instead of fresh ONNX runs (a fresh worktree build used to
    // re-embed the whole tree). Parent failures never block the child.
    let parent_seed = match state.config.read() {
        Ok(config) => registered_worktree_parent(&canonical_path, &config),
        Err(_) => None,
    };

    let index_handle = tokio::spawn(async move {
        if adopt_existing {
            tracing::info!(
                "Refreshing existing index for newly added repo '{}' ({}) in background",
                alias_bg,
                project_path.display()
            );
        } else {
            tracing::info!(
                "Indexing newly added repo '{}' ({}) in background",
                alias_bg,
                project_path.display()
            );
        }

        let pool = state_bg.embedding_pool();

        // ── Worktree seeding: parent index first (see parent_seed above). ──
        if let Some((parent_alias, parent_path)) = parent_seed {
            let parent_db = parent_path.join(DB_DIR_NAME);
            let parent_meta = parent_db.join("metadata.json");
            let parent_usable = parent_meta.exists()
                && parent_db.join(crate::constants::FILE_META_DB_NAME).exists();
            if parent_usable {
                tracing::info!(
                    "'{}' is a worktree of registered repo '{}' whose index is usable — \
                     unchanged chunks resolve from the shared content-hash embedding \
                     cache when present (per-pass hit/miss counts are logged)",
                    alias_bg,
                    parent_alias
                );
            } else {
                let adopt_parent = parent_meta.exists();
                tracing::info!(
                    "'{}' is a worktree of registered repo '{}' (index {}); building the \
                     parent first so the shared embedding cache serves the worktree's \
                     unchanged chunks as hits",
                    alias_bg,
                    parent_alias,
                    if adopt_parent { "stale" } else { "absent" }
                );
                match state_bg.try_open_stores(&parent_alias, &parent_db, true, false, None) {
                    Ok(OpenedStores::Write(parent_stores)) => {
                        let built = if adopt_parent {
                            IndexManager::perform_incremental_refresh_with_stores(
                                &parent_path,
                                &parent_db,
                                &parent_stores,
                                &token_for_task,
                                Some(&pool),
                                None,
                            )
                            .await
                        } else {
                            IndexManager::force_reindex_with_stores(
                                &parent_path,
                                &parent_db,
                                &parent_stores,
                                None,
                                &token_for_task,
                                Some(&pool),
                                false,
                            )
                            .await
                        };
                        // Register the parent as Warm so its stores are tracked
                        // by the repo table: without an entry the idle reaper
                        // can never evict them (the heed env stays cached for
                        // the process lifetime) and `index rm <parent>` hits
                        // the locked-DB class indefinitely. touch_access starts
                        // the reaper's idle clock; a later query lazily
                        // transitions Warm → Write.
                        state_bg.repos.insert(
                            parent_alias.clone(),
                            RepoState::Warm {
                                stores: parent_stores,
                            },
                        );
                        state_bg.touch_access(&parent_alias);
                        match built {
                            Ok(()) => tracing::info!(
                                "Parent index built for '{}' — seeding done for worktree '{}'",
                                parent_alias,
                                alias_bg
                            ),
                            Err(e) => tracing::warn!(
                                "Parent build for '{}' failed — continuing with the \
                                 worktree: {e:#}",
                                parent_alias
                            ),
                        }
                    }
                    Ok(OpenedStores::Readonly(_)) => {
                        tracing::warn!(
                            "Parent '{}' stores are read-only — skipping seeding",
                            parent_alias
                        );
                    }
                    Err(e) => tracing::warn!(
                        "Could not open stores for parent '{}' — skipping seeding: {e:#}",
                        parent_alias
                    ),
                }
            }
        }

        // Symbol indexes build ALONGSIDE the text embed, not after it: a
        // repo registered while serve runs never sees the startup symbol
        // pass, and serial ordering made a cold worktree wait out the full
        // embed before its C# symbols even started — minutes of avoidable
        // wall time. Safe to run concurrently: the SCIP store is a separate
        // LMDB env (scip/ subdirectory), the helper gate bounds the C# side
        // while the job gate bounds the embed, and the Symbol marker is
        // owner-scoped so it nests with this task's Reindex marker (the
        // FSW path already relies on exactly that).
        {
            let state_sym = state_bg.clone();
            let alias_sym = alias_bg.clone();
            let path_sym = project_path.clone();
            let db_sym = db_path.clone();
            tokio::spawn(async move {
                maybe_rebuild_symbols(&alias_sym, &path_sym, &db_sym, &state_sym, false).await;
            });
        }

        let indexed = if adopt_existing {
            // Incremental refresh: unchanged files stay in the index, only real
            // changes are re-chunked/re-embedded. Same heavy-job gate and
            // cancellation semantics as the force path (the public wrapper
            // acquires the permit).
            IndexManager::perform_incremental_refresh_with_stores(
                &project_path,
                &db_path,
                &stores,
                &token_for_task,
                Some(&pool),
                None,
            )
            .await
        } else {
            IndexManager::force_reindex_with_stores(
                &project_path,
                &db_path,
                &stores,
                model_override,
                &token_for_task,
                Some(&pool),
                false,
            )
            .await
        };
        match indexed {
            Ok(()) => {
                tracing::info!(
                    "{} for '{}' ({})",
                    if adopt_existing {
                        "Existing index refreshed"
                    } else {
                        "Index created"
                    },
                    alias_bg,
                    project_path.display()
                );
            }
            Err(e) => {
                if token_for_task.is_cancelled() {
                    // Cancellation (e.g. remove_repo ran mid-index): the repo is
                    // already being torn down by remove_repo — do NOT repeat the
                    // destructive cleanup (repos.remove/unregister) here, just
                    // release the indexing guard and let remove_repo finish.
                    tracing::info!("Indexing cancelled for '{}': {}", alias_bg, e);
                    state_bg.end_indexing(&alias_bg, IndexingOwner::Reindex);
                    return;
                }
                // KEEP the repo registered on a failed first build. The old
                // rollback (repos.remove + unregister + persist_config)
                // turned one build crash into a vanishing repo: the 202 was
                // the caller's last word, repos.json lost the entry, and
                // self-cleanup then deleted the DB dir. A half-built store
                // heals on the next reindex (it clears and rebuilds
                // in-place), so the failure must be loud, not destructive.
                state_bg.note_add_index_failure(&alias_bg, &project_path, &e);
                return;
            }
        }

        // Guard: if the repo was removed (or the task cancelled) during the
        // embed pass — even though force_reindex returned Ok (the cancellation
        // check raced past the last batch) — do NOT build the vector index or
        // restart the FSW. That would resurrect a removed alias.
        if !state_bg.is_alias_live(&alias_bg, &token_for_task) {
            tracing::info!(
                "Skipping build_index for '{}': repo removed or cancelled mid-index",
                alias_bg
            );
            state_bg.end_indexing(&alias_bg, IndexingOwner::Reindex);
            return;
        }

        // Build vector index from freshly indexed data — force path only.
        // On the adopt path `perform_incremental_refresh_with_stores` already
        // rebuilt the HNSW once after its last batch (or left the existing
        // valid graph untouched when nothing changed), so a second build here
        // would redo the whole graph per adopted registration for an
        // identical result.
        // build_index() is CPU-heavy — offload to the blocking pool, under the
        // same process-wide job permit as every other heavy pass. The wait is
        // cancellation-aware: a repo removed while queued behind another build
        // must not keep its stores (and a queue position) parked.
        if !adopt_existing {
            // Publish the queue wait (same helper as every manager path) so
            // the TUI/`index status` show "waiting", not an active indexer.
            let _job_permit = match IndexManager::acquire_job_permit_publishing_queue(
                &stores,
                &db_path,
                &token_for_task,
            )
            .await
            {
                Ok(permit) => permit,
                Err(_) => {
                    state_bg.end_indexing(&alias_bg, IndexingOwner::Reindex);
                    return;
                }
            };
            // Re-check liveness after the wait: a removal that landed while the
            // task was parked must not resurrect the alias's vector index.
            if !state_bg.is_alias_live(&alias_bg, &token_for_task) {
                state_bg.end_indexing(&alias_bg, IndexingOwner::Reindex);
                return;
            }
            {
                let vector_store = Arc::clone(&stores.vector_store);
                let alias_bi = alias_bg.clone();
                match tokio::task::spawn_blocking(move || {
                    let mut vstore = vector_store.blocking_write();
                    vstore.build_index()
                })
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        tracing::warn!("Failed to build vector index for '{}': {}", alias_bi, e)
                    }
                    Err(e) => {
                        tracing::warn!("build_index task panicked for '{}': {:?}", alias_bi, e)
                    }
                }
            }
        }

        // Re-check before restart_fsw: build_index (spawn_blocking) may have
        // taken long enough for a remove_repo to land in between.
        if !state_bg.is_alias_live(&alias_bg, &token_for_task) {
            // The alias was removed (or cancelled) during the just-finished
            // build_index. `remove_repo` already gave up awaiting this task
            // (build_index is uninterruptible) and reported its own delete
            // outcome, but the DB dir may still be locked by OUR stores
            // handle. Drop it — the spawn_blocking build already released its
            // Arc clone, so dropping this last Arc<SharedStores> closes the
            // LMDB env synchronously — then self-clean the directory. The task
            // that held the handle is the one best placed to delete it right
            // after releasing it.
            tracing::info!(
                "Repo '{}' removed during build_index; dropping stores and self-cleaning DB dir",
                alias_bg
            );
            drop(stores);
            state_bg.self_clean_if_unregistered(&alias_bg, &db_path);
            state_bg.end_indexing(&alias_bg, IndexingOwner::Reindex);
            return;
        }

        // Start FSW and transition to proper Write state with IndexManager
        state_bg.restart_fsw(&alias_bg, stores).await;

        state_bg.end_indexing(&alias_bg, IndexingOwner::Reindex);
        tracing::info!("Repo '{}' fully indexed and ready", alias_bg);
    });

    // Register the indexing task so remove_repo can cancel + await it (BUG1).
    // Storing the token alongside the handle means remove_repo can cancel
    // regardless of the repo's RepoState variant. The DB path travels with
    // the entry for deferred cleanup if the repo is removed mid-index.
    state.index_tasks.insert(
        alias.clone(),
        IndexTask {
            handle: index_handle,
            token: cancel_token,
            db_path: task_db_path,
            started_at: Instant::now(),
        },
    );

    (
        StatusCode::ACCEPTED,
        axum::response::Json(json!({
            "status": "accepted",
            "alias": alias,
            "path": canonical_path,
            "message": "Repo registered, indexing in background"
        })),
    )
}

/// Outcome of [`ServeState::remove_repo`]. Reports per-step success so the
/// HTTP/CLI layer can give an honest message instead of always claiming the DB
/// was deleted (BUG2: `remove_repo` used to swallow every `remove_dir_all`
/// failure and return `Ok(())`, and `remove_repo_handler` always printed
/// "DB deleted" — even when ~118 MB was still locked on disk).
#[derive(Debug, Clone)]
pub(crate) struct RepoRemovalOutcome {
    /// Canonical project path, resolved from config *before* the alias was
    /// unregistered. Carried here so the caller can report `path` without a
    /// (now-stale) post-removal config lookup that would always resolve to
    /// `None`.
    pub project_path: PathBuf,
    /// The `.codesearch.db` directory that was the deletion target.
    pub db_path: PathBuf,
    /// `true` iff the DB directory is gone after this call — either it never
    /// existed or `remove_dir_all` succeeded within the retry budget.
    pub db_deleted: bool,
    /// The last error from `remove_dir_all`. `Some` exactly when
    /// `db_deleted == false`; `None` once a delete succeeds.
    pub db_delete_error: Option<String>,
    /// When the DB dir survived the delete budget it was renamed out of the
    /// way (`<DB_DIR_NAME>.removed-<unix_ms>` sibling) so a fresh
    /// registration builds from scratch instead of adopting the stale index.
    /// `None` when the dir was deleted, never existed, or its cleanup is
    /// deferred to a live index task's post-build guard.
    pub db_quarantined: Option<PathBuf>,
}

/// Remove-repo handler: DELETE /repos/{alias}
///
/// Stops the FSW, evicts the repo from memory, unregisters from repos.json,
/// and deletes the database directory. Returns 200 on success (status is
/// `"removed"` when the DB was deleted, `"removed_db_locked"` when the LMDB
/// dir is still locked on disk — see BUG2).
///
/// `?keep_config=true` skips the unregister step (files deleted, handles
/// released, registration kept) — the CLI's `--keep-config` delegation.
#[derive(serde::Deserialize, Default)]
pub(crate) struct RemoveRepoParams {
    keep_config: Option<bool>,
}

/// Record a MANUAL removal in the tombstone registry: the alias plus the
/// directory name (discovery candidates are keyed by file_name, which
/// differs from the alias when the repo was registered under a custom one).
///
/// A manual removal must be sticky. Worktree discovery re-registers any
/// path a registered sibling still lists (`git worktree list` from the
/// main repo names every worktree), so without a tombstone the removed
/// repo comes back — fresh index — within one discovery interval. The
/// tombstone closes that: discovery skips it, and a later re-add refuses
/// until force=true, which clears the tombstone. Auto-prune never calls
/// this: a pruned stale entry whose path returns later must be
/// re-registrable without ceremony.
fn tombstone_manual_removal(alias: &str, project_path: &std::path::Path) {
    let dir_name = project_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string());
    for name in [Some(alias.to_string()), dir_name] {
        let Some(name) = name else { continue };
        if let Err(e) = crate::db_discovery::repos::tombstone_alias(&name) {
            tracing::warn!(
                "Failed to tombstone removed repo '{}': {} — worktree discovery may re-register it",
                name,
                e
            );
        }
    }
}

async fn remove_repo_handler(
    axum::extract::Path(alias): axum::extract::Path<String>,
    axum::extract::Query(params): axum::extract::Query<RemoveRepoParams>,
    axum::extract::State(state): axum::extract::State<Arc<ServeState>>,
) -> (
    axum::http::StatusCode,
    axum::response::Json<serde_json::Value>,
) {
    use axum::http::StatusCode;

    let keep_config = params.keep_config.unwrap_or(false);
    match state
        .remove_repo_with_budget(
            &alias,
            std::time::Duration::from_secs(crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS),
            keep_config,
        )
        .await
    {
        Ok(outcome) => {
            // BUG2: report the real DB-delete outcome instead of always
            // claiming "DB deleted". When the LMDB dir is still locked on disk
            // (transient search holder, 5-retry budget exhausted) the repo is
            // still functionally removed (config unregistered, evicted from
            // memory) but we say so honestly with a distinct status + reason.
            // Audit: middleware logs caller+status, this records the outcome.
            tracing::info!(target: "audit", "AUDIT remove alias='{}' db_deleted={} keep_config={}", alias, outcome.db_deleted, keep_config);
            // A manual removal must be sticky — see tombstone_manual_removal.
            if !keep_config {
                tombstone_manual_removal(&alias, &outcome.project_path);
            }
            // Mode-aware wording: keep_config deliberately keeps the
            // registration, so "unregistered" would be false in the body.
            let reg_state = if keep_config {
                "config entry preserved"
            } else {
                "unregistered"
            };
            let (status, message) = if outcome.db_deleted {
                (
                    "removed",
                    format!(
                        "Repo removed: FSW stopped, evicted from memory, {}, DB deleted",
                        reg_state
                    ),
                )
            } else if let Some(quarantine) = &outcome.db_quarantined {
                (
                    "removed_db_quarantined",
                    format!(
                        "Repo removed: FSW stopped, evicted from memory, {}; \
                         DB dir survived the delete budget and was quarantined to {} \
                         (a fresh registration builds from scratch; delete it manually \
                         when convenient)",
                        reg_state,
                        quarantine.display()
                    ),
                )
            } else {
                (
                    "removed_db_locked",
                    format!(
                        "Repo removed: FSW stopped, evicted from memory, {}; \
                         DB delete failed (still on disk at {}): {}",
                        reg_state,
                        outcome.db_path.display(),
                        outcome
                            .db_delete_error
                            .as_deref()
                            .unwrap_or("unknown error")
                    ),
                )
            };
            (
                StatusCode::OK,
                axum::response::Json(json!({
                    "status": status,
                    "alias": alias,
                    "path": outcome.project_path,
                    "db_deleted": outcome.db_deleted,
                    "db_delete_error": outcome.db_delete_error,
                    "db_quarantined": outcome.db_quarantined,
                    "keep_config": keep_config,
                    "message": message,
                })),
            )
        }
        Err(e) => {
            let msg = e.to_string();
            let status = if msg.contains("Unknown alias") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (
                status,
                axum::response::Json(json!({
                    "error": msg,
                    "status": if status == StatusCode::NOT_FOUND { "not_found" } else { "error" }
                })),
            )
        }
    }
}

/// Validate that a canonical path falls under one of the allowed root directories.
///
/// When `CODESEARCH_ALLOWED_ROOTS` is unset or empty, all paths are allowed (backward compatible).
/// When set, the path must start with at least one of the semicolon-separated roots.
/// All comparisons use canonicalized paths with consistent separators.
///
/// Returns `Ok(())` if the path is allowed, or an error message describing the rejection.
fn validate_path_within_allowed_roots(canonical_path: &Path) -> std::result::Result<(), String> {
    let allowed_roots = match std::env::var(ALLOWED_ROOTS_ENV) {
        Ok(v) if !v.is_empty() => v,
        _ => return Ok(()), // No restriction configured
    };

    let roots: Vec<PathBuf> = allowed_roots
        .split(';')
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();

    if roots.is_empty() {
        return Ok(());
    }

    // Canonicalize each root for reliable comparison (ignores roots that don't exist)
    let canonical_roots: Vec<PathBuf> = roots
        .into_iter()
        .filter_map(|r| safe_canonicalize(&r).ok())
        .collect();

    if canonical_roots.is_empty() {
        // All configured roots failed to canonicalize — reject for safety
        return Err(format!(
            "No valid roots found in {} — all configured paths failed to canonicalize",
            ALLOWED_ROOTS_ENV
        ));
    }

    // Path::starts_with returns true for exact match too (a path starts with itself),
    // so no separate equality check is needed.
    let allowed = canonical_roots
        .iter()
        .any(|root| canonical_path.starts_with(root));

    if allowed {
        Ok(())
    } else {
        let roots_display: Vec<String> = canonical_roots
            .iter()
            .map(|r| r.display().to_string())
            .collect();
        Err(format!(
            "Path '{}' is outside allowed roots: [{}]. Set {} to include this path or leave it empty to allow all paths.",
            canonical_path.display(),
            roots_display.join(", "),
            ALLOWED_ROOTS_ENV
        ))
    }
}

/// Constant-time API key comparison.
///
/// Hashes both the supplied candidate and the configured key with SHA-256 and
/// compares the fixed-length 32-byte digests byte-for-byte without early exit.
/// Because the digests are always the same length and SHA-256 is
/// preimage-resistant, the comparison time does not depend on how many leading
/// bytes of the candidate match the secret — closing the timing side-channel
/// that a raw `==` on the key strings would open on the network-exposed path.
fn api_key_matches(candidate: &str, configured: &str) -> bool {
    use sha2::{Digest, Sha256};
    let candidate_digest = Sha256::digest(candidate.as_bytes());
    let configured_digest = Sha256::digest(configured.as_bytes());
    let mut diff: u8 = 0;
    for (a, b) in candidate_digest.iter().zip(configured_digest.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Returns true if the request carries a valid API key in either the
/// `Authorization: Bearer <key>` or `X-API-Key: <key>` header, compared in
/// constant time against `configured`. Shared by both auth middlewares so the
/// constant-time guarantee lives in exactly one place.
fn request_has_valid_api_key(headers: &axum::http::HeaderMap, configured: &str) -> bool {
    if let Some(auth_val) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(bearer_key) = auth_val.strip_prefix("Bearer ") {
            if api_key_matches(bearer_key, configured) {
                return true;
            }
        }
    }
    if let Some(key_val) = headers.get("X-API-Key").and_then(|v| v.to_str().ok()) {
        if api_key_matches(key_val, configured) {
            return true;
        }
    }
    false
}

/// Axum middleware that requires API key authentication for management endpoints.
///
/// When `CODESEARCH_SERVE_API_KEY` is set, requests must include the key in either:
/// - `Authorization: Bearer <key>` header
/// - `X-API-Key: <key>` header
///
/// When the env var is unset or empty, all requests pass through (backward compatible).
///
/// Management endpoints are: `POST /repos`, `DELETE /repos/{alias}`,
/// `POST /repos/{alias}/reindex`, `POST /reload`, `POST /shutdown`.
/// All other routes (health, status, MCP) are always unauthenticated.
///
/// Key comparison is constant-time (see `api_key_matches`).
async fn require_admin_auth(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = req.uri().path();
    let method = req.method().clone();

    // Only management endpoints require auth.
    let is_management = matches!(path, "/repos" | "/reload")
        || path == SHUTDOWN_PATH
        || path.ends_with("/reindex")
        || path.ends_with("/compact")
        || path.ends_with("/boost")
        || (path.starts_with("/repos/") && method == axum::http::Method::DELETE);

    if !is_management {
        return next.run(req).await;
    }

    let configured_key = match std::env::var(SERVE_API_KEY_ENV) {
        Ok(k) if !k.is_empty() => k,
        _ => return next.run(req).await,
    };

    if request_has_valid_api_key(req.headers(), &configured_key) {
        return next.run(req).await;
    }

    warn!(
        "Rejected unauthenticated management request: {} {}",
        method, path
    );

    (
        axum::http::StatusCode::UNAUTHORIZED,
        axum::response::Json(json!({
            "error": "Unauthorized: valid API key required",
            "status": "unauthorized"
        })),
    )
        .into_response()
}

/// Axum middleware that requires API key authentication for ALL endpoints
/// when the server is bound to a non-localhost address.
///
/// This is the network-level auth layer — it runs before `require_admin_auth`
/// and protects MCP, health, status, and every other route.
/// Uses the same `CODESEARCH_SERVE_API_KEY` env var and the same
/// `Authorization: Bearer <key>` / `X-API-Key: <key>` header pattern.
///
/// Configuration is captured at startup via `NetworkAuthConfig` extension,
/// so env-var changes after startup have no effect (defense in depth).
///
/// When the server is bound to localhost (default), this middleware passes
/// all requests through (backward compatible).
async fn require_auth_for_network(
    axum::Extension(auth_config): axum::Extension<NetworkAuthConfig>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // Public liveness probe: always unauthenticated, even on a network bind.
    // Container orchestrators (e.g. Azure Container Apps) hit this without the
    // Bearer key. The handler returns no sensitive info.
    if req.uri().path() == HEALTHZ_PATH {
        return next.run(req).await;
    }

    // Localhost binding: no auth required.
    if !auth_config.is_network_bind {
        return next.run(req).await;
    }

    let configured_key = match &auth_config.api_key {
        Some(k) => k,
        None => {
            // Should never happen — startup check refuses non-localhost without key.
            // But defense in depth: reject if key somehow missing.
            warn!("Network bind without API key — rejecting request");
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                axum::response::Json(json!({
                    "error": "Server misconfiguration: API key required but not configured",
                    "status": "error"
                })),
            )
                .into_response();
        }
    };

    if request_has_valid_api_key(req.headers(), configured_key) {
        return next.run(req).await;
    }

    let path = req.uri().path();
    let method = req.method().clone();
    warn!(
        "Rejected unauthenticated request from network: {} {}",
        method, path
    );

    (
        axum::http::StatusCode::UNAUTHORIZED,
        axum::response::Json(json!({
            "error": "Unauthorized: API key required for network access",
            "status": "unauthorized"
        })),
    )
        .into_response()
}

/// Axum middleware: log MCP requests (method + path, skips /health spam).
/// Mutating requests (POST/DELETE/PUT/PATCH) get a caller suffix appended —
/// `X-Codesearch-Client`, User-Agent, peer socket — so the serve log doubles
/// as an audit trail of who registered, removed or reindexed what. The peer
/// socket is only present when serve was started with connect-info; tests and
/// direct handler calls render it as `unknown`.
async fn log_mcp_requests(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    let mutates = matches!(
        method,
        axum::http::Method::POST
            | axum::http::Method::DELETE
            | axum::http::Method::PUT
            | axum::http::Method::PATCH
    );
    let caller = if mutates {
        let peer = req
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|c| c.0);
        Some(caller_desc(req.headers(), peer))
    } else {
        None
    };

    let response = next.run(req).await;

    if path != crate::constants::HEALTH_PATH && path != crate::constants::HEALTHZ_PATH {
        let status = response.status().as_u16();
        match caller {
            Some(c) => tracing::info!(target: "audit", "{} {} → {} {}", method, path, status, c),
            None => tracing::info!("{} {} → {}", method, path, status),
        }
    }

    response
}

/// One-line caller identity for the audit trail: the `X-Codesearch-Client`
/// header (attached by codesearch CLI/federation clients), the User-Agent and
/// the peer socket. Absent pieces render as `-` / `unknown`.
fn caller_desc(headers: &axum::http::HeaderMap, peer: Option<std::net::SocketAddr>) -> String {
    let client = headers
        .get(crate::constants::CLIENT_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-");
    let ua = headers
        .get(reqwest::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-");
    let peer = peer
        .map(|p| p.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    format!("client=\"{}\" ua=\"{}\" peer={}", client, ua, peer)
}

/// Normalize a serve URL for comparison: trim trailing slashes and lowercase
/// the scheme+host+port portion so `https://Host:443/` and `https://host:443`
/// compare equal. Not a full URL parser — good enough for matching a CLI/env
/// `--url` against a `RemotePeer.url` from `repos.json`.
fn normalize_serve_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// Resolve the API key to use for `serve_url` by matching it against the
/// configured remote peers in `~/.codesearch/repos.json`. Returns `None` when
/// no peer matches (e.g. a plain local/no-auth serve) or the matching peer has
/// no key configured — in both cases the caller falls back to unauthenticated
/// requests, preserving today's behavior for local serves.
///
/// Never logs the resolved key.
fn resolve_api_key_for_url(serve_url: &str) -> Option<String> {
    let target = normalize_serve_url(serve_url);
    let config = ReposConfig::load().ok()?;
    config
        .remotes
        .values()
        .find(|peer| normalize_serve_url(&peer.url) == target)
        .map(|peer| peer.effective_api_key().trim().to_string())
        .filter(|k| !k.is_empty())
}

/// Run the standalone TUI that connects to a running serve instance via HTTP.
///
/// This is the entry point for `codesearch serve tui`.
///
/// `api_key_override` (from `--api-key`) takes precedence over any key
/// resolved from `~/.codesearch/repos.json` by matching `serve_url` against a
/// configured remote peer. When neither resolves a key, requests are sent
/// unauthenticated — identical to today's behavior for a local, no-auth
/// serve.
pub async fn run_tui_standalone(serve_url: String, api_key_override: Option<String>) -> Result<()> {
    if !tui::is_tty() {
        eprintln!("Error: No TTY detected. The standalone TUI requires an interactive terminal.");
        std::process::exit(1);
    }

    let api_key = api_key_override.or_else(|| resolve_api_key_for_url(&serve_url));

    let client = match crate::federation::build_serve_client_with_key(
        std::time::Duration::from_secs(10),
        api_key.as_deref(),
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: failed to build HTTP client: {}", e);
            std::process::exit(1);
        }
    };

    // Check if serve is reachable
    let health_url = format!("{}{}", serve_url, HEALTH_PATH);
    match client.get(&health_url).send().await {
        Ok(resp) if resp.status().is_success() => {}
        Ok(resp) if resp.status() == reqwest::StatusCode::UNAUTHORIZED => {
            if api_key.is_some() {
                eprintln!(
                    "Error: Serve at {} rejected the configured API key (401 Unauthorized).",
                    serve_url
                );
            } else {
                eprintln!(
                    "Error: Serve at {} requires an API key — none configured for this URL. \
                     Register it with `codesearch remote add` or pass `--api-key`.",
                    serve_url
                );
            }
            std::process::exit(1);
        }
        Ok(_) => {
            eprintln!(
                "Error: Serve at {} returned an error. Is it running?",
                serve_url
            );
            std::process::exit(1);
        }
        Err(_) => {
            eprintln!(
                "Error: No serve running at {}. Start with: codesearch serve",
                serve_url
            );
            std::process::exit(1);
        }
    }

    tui_remote::run_remote_tui(serve_url, client).await
}

/// Run the MCP serve mode.
///
/// This is the entry point called from CLI when `codesearch serve` is invoked.
/// Extra fds reserved for everything that is not a repo store:
/// listener + accepted sockets, SSE sessions, log files, embedding
/// model files, federation clients.
#[cfg(unix)]
const FD_HEADROOM: u64 = 256;

/// Rough per-repo fd demand: LMDB env + tantivy FTS segments +
/// file-watcher handles. Measured ~15-17 fds per warm repo on macOS;
/// 20 leaves margin for segment churn.
#[cfg(unix)]
const FDS_PER_REPO_ESTIMATE: u64 = 20;

/// Raise the soft `RLIMIT_NOFILE` to the hard limit before opening
/// repo stores or binding the listener.
///
/// serve's fd demand scales with registered repo count (LMDB +
/// tantivy + watcher handles per repo — ~1000 fds at 60 repos).
/// Under process supervisors the default soft limit is often 256
/// (macOS launchd agents, some systemd/docker configs). Once the
/// process saturates that limit, `accept(2)` fails with `EMFILE` and
/// the axum accept loop retries silently — the daemon looks alive to
/// its supervisor while every new connection is refused or reset.
/// Raising soft → hard at startup is standard daemon practice
/// (nginx, envoy, postgres all do it) and turns a silent wedge into
/// an explicit, logged operator decision.
///
/// Never fails the startup: on error we log and continue with the
/// inherited limit, then warn if it looks too small for the
/// registered repo count.
#[cfg(unix)]
fn raise_fd_limit(repo_count: usize) {
    // SAFETY: getrlimit/setrlimit with a locally owned rlimit struct.
    unsafe {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) != 0 {
            warn!(
                "Could not read RLIMIT_NOFILE ({}); continuing with inherited limit",
                std::io::Error::last_os_error()
            );
            return;
        }
        let before = lim.rlim_cur;
        if lim.rlim_cur < lim.rlim_max {
            // On macOS the kernel caps the effective per-process limit
            // at kern.maxfilesperproc even when rlim_max is RLIM_INFINITY;
            // clamp so setrlimit does not fail with EINVAL.
            #[cfg(target_os = "macos")]
            let target = {
                let mut maxfiles: libc::c_int = 0;
                let mut size = std::mem::size_of::<libc::c_int>();
                let name = std::ffi::CString::new("kern.maxfilesperproc").unwrap();
                if libc::sysctlbyname(
                    name.as_ptr(),
                    &mut maxfiles as *mut _ as *mut libc::c_void,
                    &mut size,
                    std::ptr::null_mut(),
                    0,
                ) == 0
                {
                    lim.rlim_max.min(maxfiles as libc::rlim_t)
                } else {
                    lim.rlim_max
                }
            };
            #[cfg(not(target_os = "macos"))]
            let target = lim.rlim_max;

            if target > lim.rlim_cur {
                lim.rlim_cur = target;
                if libc::setrlimit(libc::RLIMIT_NOFILE, &lim) != 0 {
                    warn!(
                        "Could not raise RLIMIT_NOFILE {} → {} ({}); continuing with inherited limit",
                        before,
                        target,
                        std::io::Error::last_os_error()
                    );
                    lim.rlim_cur = before;
                } else {
                    info!("Raised RLIMIT_NOFILE soft limit {} → {}", before, target);
                }
            }
        }

        let estimated = (repo_count as u64) * FDS_PER_REPO_ESTIMATE + FD_HEADROOM;
        // rlim_t width is platform-dependent (u64 on macOS/Linux glibc,
        // but not guaranteed everywhere) — keep the explicit widening.
        #[allow(clippy::unnecessary_cast)]
        let soft = lim.rlim_cur as u64;
        if soft < estimated {
            warn!(
                "⚠️  RLIMIT_NOFILE soft limit is {} but {} registered repos need an estimated {} fds \
                 (LMDB + FTS + watcher handles per repo). When the limit is exhausted, accept(2) fails \
                 with EMFILE and serve stops answering connections WITHOUT crashing. Raise the limit for \
                 this process (launchd: SoftResourceLimits.NumberOfFiles; systemd: LimitNOFILE; \
                 shell: ulimit -n) or reduce the number of registered repos.",
                soft, repo_count, estimated
            );
        }
    }
}

/// Build the rmcp `StreamableHttpServerConfig`, applying env-var overrides for
/// the DNS-rebinding `Host` header validation (GHSA-89vp-x53w-74fx, fixed
/// upstream in rmcp 1.4.0; default allowlist is loopback-only).
///
/// Resolution order (first match wins):
/// 1. `CODESEARCH_DISABLE_HOST_VALIDATION=1|true` → `disable_allowed_hosts()`
///    (only safe behind a reverse proxy that validates Host itself). Logged
///    at WARN.
/// 2. `CODESEARCH_ALLOWED_HOSTS=host[,host:port,...]` → `with_allowed_hosts(...)`
///    (comma-separated, whitespace-trimmed, empties dropped). Logged at INFO.
/// 3. Both unset (or `ALLOWED_HOSTS` empty after trim) → rmcp loopback-only
///    default (`["localhost", "127.0.0.1", "::1"]`).
///
/// See issue #149.
fn build_streamable_http_config() -> StreamableHttpServerConfig {
    let config = StreamableHttpServerConfig::default();

    if std::env::var(DISABLE_HOST_VALIDATION_ENV)
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        warn!(
            "DNS rebinding protection (rmcp allowed_hosts) DISABLED via {DISABLE_HOST_VALIDATION_ENV}. \
             Only safe behind a reverse proxy that validates the Host header."
        );
        return config.disable_allowed_hosts();
    }

    match std::env::var(ALLOWED_HOSTS_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        Some(raw) => {
            let hosts: Vec<String> = raw
                .split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            if hosts.is_empty() {
                warn!(
                    "{ALLOWED_HOSTS_ENV} was set but contained no valid host entries; \
                     using rmcp loopback-only default"
                );
                config
            } else {
                info!(
                    "Overriding rmcp allowed_hosts with {} entry/entries from {ALLOWED_HOSTS_ENV}: [{}]",
                    hosts.len(),
                    hosts.join(", ")
                );
                config.with_allowed_hosts(hosts)
            }
        }
        None => config,
    }
}

/// Extracts the host (no scheme, no port, no path) from a URL string, without
/// pulling in the `url` crate as a new direct dependency (it is only
/// transitive via reqwest today). Deliberately best-effort: used solely for
/// the keep-warm misconfiguration warning in `run_serve`, where a parse
/// failure just means the sanity check is skipped, not a hard error.
fn extract_host_from_url(url: &str) -> Option<String> {
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    let host_and_rest = after_scheme.split(['/', '?', '#']).next()?;
    // Strip a trailing `:port`, but not the `:` inside an IPv6 literal like
    // `[::1]:8080` — only split on the LAST colon when the host isn't
    // bracketed.
    let host = if host_and_rest.starts_with('[') {
        host_and_rest
            .split(']')
            .next()
            .map(|h| format!("{h}]"))
            .unwrap_or_else(|| host_and_rest.to_string())
    } else {
        host_and_rest
            .rsplit_once(':')
            .map(|(h, _)| h.to_string())
            .unwrap_or_else(|| host_and_rest.to_string())
    };
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// Decide whether the keep-warm target looks like it points at a host *other*
/// than this replica, returning the offending target host when it does.
///
/// `None` means "do not warn" — either the target does look like self, or we
/// cannot tell. Returning `None` for "cannot tell" is deliberate:
///
/// - A **wildcard bind** (`0.0.0.0`, `::`) means our externally-visible host is
///   genuinely unknown. This is the normal cloud case — on Azure Container Apps
///   the process binds `0.0.0.0` while `keep_warm_url` is correctly the ingress
///   FQDN — so comparing the two proves nothing. Warning here would fire on
///   every cold start of the one deployment where keep-warm is *supposed* to
///   run, and a check that cries wolf on the correct configuration trains
///   operators to ignore the case that actually matters.
/// - A URL with no extractable host cannot be compared at all.
fn keep_warm_foreign_target(ping_url: &str, self_host: &str) -> Option<String> {
    // Wildcard / unspecified binds: externally-visible host unknown.
    if matches!(
        self_host,
        "0.0.0.0" | "::" | "[::]" | "0:0:0:0:0:0:0:0" | "[0:0:0:0:0:0:0:0]" | ""
    ) {
        return None;
    }
    let target_host = extract_host_from_url(ping_url)?;
    let looks_like_self = target_host == self_host
        || target_host == "localhost"
        || target_host == "127.0.0.1"
        || target_host == "::1"
        || target_host == "[::1]";
    if looks_like_self {
        None
    } else {
        Some(target_host)
    }
}

// rmcp session manager bounded to reap idle MCP sessions. Extracted so the
// reap contract is pinned by a test instead of only by the CHANGELOG claim:
// `keep_alive = None` assumed TCP liveness would collect wedged sessions,
// but a stuck request keeps its socket and its FIFO-serialized worker alive
// indefinitely (observed active_sessions=4 with a single client).
pub(crate) fn session_manager_with_idle_reap() -> LocalSessionManager {
    let mut manager = LocalSessionManager::default();
    manager.session_config.keep_alive = Some(std::time::Duration::from_secs(MCP_IDLE_SESSION_SECS));
    manager
}

// Best-effort startup sweep of quarantined DB remnants. remove_repo's
// delete-budget fallback renames a surviving db dir aside as
// `<DB_DIR_NAME>.removed-<unix_ms>` "for manual cleanup" — and manual is
// exactly what never happened, so every budget-expired delete leaked a
// full stale index copy forever. By startup the external holders that
// forced the rename (AV scanner, another process) have exited with the
// previous session, so the tombstone has no readers left to protect:
// serve deletes the remnants on its way up. Failures warn and never
// block startup — a remnant that still cannot be removed just waits for
// the next restart.
pub(crate) fn sweep_quarantined_db_remnants(repo_paths: &[PathBuf]) {
    let prefix = format!("{DB_DIR_NAME}.removed-");
    for repo_path in repo_paths {
        let entries = match std::fs::read_dir(repo_path) {
            Ok(entries) => entries,
            Err(e) => {
                warn!(
                    "quarantine sweep: failed to list {}: {}",
                    repo_path.display(),
                    e
                );
                continue;
            }
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.starts_with(&prefix) {
                continue;
            }
            let remnant = entry.path();
            match std::fs::remove_dir_all(&remnant) {
                Ok(()) => info!(
                    "🧹 swept quarantined db remnant at startup: {}",
                    remnant.display()
                ),
                Err(e) => warn!(
                    "quarantine sweep: could not remove {} (will retry next startup): {}",
                    remnant.display(),
                    e
                ),
            }
        }
    }
}

// `run_serve` is the single startup entry point, so its parameter list is the
// serve CLI surface (bind host/port, registration, default model, TUI,
// keep-warm, shutdown). Bundling them into a struct would only move the
// plumbing; allow the wide signature instead.
#[allow(clippy::too_many_arguments)]
pub async fn run_serve(
    host: Option<String>,
    port: Option<u16>,
    register_paths: Vec<PathBuf>,
    default_model: Option<crate::embed::EmbeddingModel>,
    no_tui: bool,
    keep_warm_url: Option<String>,
    idle_suspend_secs: Option<u64>,
    cancel_token: CancellationToken,
) -> Result<()> {
    use crate::constants::{resolve_serve_host, SERVE_HOST_ENV};

    let effective_host = host.unwrap_or_else(resolve_serve_host);

    let effective_port = port.unwrap_or_else(|| {
        std::env::var(SERVE_PORT_ENV)
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_SERVE_PORT)
    });

    // ── Security check: non-localhost binding requires API key ──
    let is_localhost = is_localhost_host(&effective_host);

    if !is_localhost {
        let api_key = std::env::var(SERVE_API_KEY_ENV)
            .ok()
            .filter(|k| !k.is_empty());
        if api_key.is_none() {
            anyhow::bail!(
                "Refusing to bind to '{}' without authentication. \
                 Set the {} environment variable to an API key before binding to a non-localhost address. \
                 This protects MCP and all other endpoints from unauthorized network access.",
                effective_host,
                SERVE_API_KEY_ENV
            );
        }
    }

    // Capture auth config at startup for the middleware.
    let network_auth = NetworkAuthConfig {
        is_network_bind: !is_localhost,
        api_key: std::env::var(SERVE_API_KEY_ENV)
            .ok()
            .filter(|k| !k.is_empty()),
    };

    // Load repos config (register any --register paths first)
    let mut config = ReposConfig::load().unwrap_or_default();
    for path in &register_paths {
        // normalize_user_path on the fallback: a `--register /c/Users/...`
        // invocation must not register a polluted `C:\c\Users\...` path. The
        // validate_path_within_allowed_roots check below also needs the
        // canonical form, not the raw MSYS path.
        let canonical =
            safe_canonicalize(path).unwrap_or_else(|_| crate::cache::normalize_user_path(path));

        // Validate path against allowed roots (if configured)
        if let Err(e) = validate_path_within_allowed_roots(&canonical) {
            anyhow::bail!("Rejected --register path '{}': {}", path.display(), e);
        }

        let alias = config.register(canonical);
        eprintln!("Registered repo '{}' -> {}", alias, path.display());
        info!("Registered repo '{}' -> {}", alias, path.display());
    }
    if !register_paths.is_empty() {
        config.save().context("Failed to save repos config")?;
    }

    // Auto-discover: if config is empty, scan CWD for a database
    let discovered = config.auto_discover_from_cwd();
    if discovered > 0 {
        if let Err(e) = config.save() {
            warn!("Failed to save auto-discovered repos: {}", e);
        }
    }

    // Raise the fd soft limit BEFORE opening any repo store or binding
    // the listener — fd demand scales with repo count and a 256-fd
    // supervisor default wedges accept(2) silently (EMFILE).
    #[cfg(unix)]
    raise_fd_limit(config.repos.len());

    // Hook self-heal: upgrade codesearch-managed post-checkout blocks that
    // were written by an OLDER binary (the pilot's 515 hooks kept the pre-fix
    // `pwd`/serve_url bodies because nothing regenerated them — re-running
    // `hooks git install` per repo by hand does not scale). Background and
    // best-effort: only OUR block region is rewritten, a repo with no hook or
    // a foreign hook is never touched, and failures never block startup.
    let hook_repo_paths: Vec<PathBuf> = config.repos.values().cloned().collect();
    tokio::spawn(async move {
        let refreshed = tokio::task::spawn_blocking(move || {
            let mut upgraded = 0usize;
            let mut up_to_date = 0usize;
            for repo_path in &hook_repo_paths {
                match crate::cli::refresh_codesearch_post_checkout_hook(repo_path) {
                    crate::cli::HookRefreshOutcome::Upgraded => upgraded += 1,
                    crate::cli::HookRefreshOutcome::UpToDate => up_to_date += 1,
                    crate::cli::HookRefreshOutcome::NotInstalled
                    | crate::cli::HookRefreshOutcome::Foreign => {}
                    crate::cli::HookRefreshOutcome::Failed(e) => warn!(
                        "post-checkout hook refresh failed for {}: {}",
                        repo_path.display(),
                        e
                    ),
                }
            }
            (upgraded, up_to_date)
        })
        .await;
        if let Ok((upgraded, up_to_date)) = refreshed {
            if upgraded > 0 {
                info!(
                    "🪝 post-checkout hooks: {upgraded} upgraded to this binary, \
                     {up_to_date} already up to date"
                );
            }
        }
    });

    // Startup sweep of quarantined DB remnants — the `.removed-*` siblings
    // remove_repo's delete-budget fallback leaves "for manual cleanup". Run
    // on its own blocking task: never blocks the listener, and a leftover
    // holder just means the remnant waits for the next restart.
    let sweep_repo_paths: Vec<PathBuf> = config.repos.values().cloned().collect();
    tokio::task::spawn_blocking(move || sweep_quarantined_db_remnants(&sweep_repo_paths));

    // The explicit `--model` flag wins; otherwise adopt the choice persisted
    // by `codesearch setup`. Without this bridge the pilot operator had to
    // re-type `--model embeddinggemma-q4` on every serve launch: setup
    // downloaded the model and then silently forgot the choice, so a bare
    // `codesearch serve` built every NEW index with the built-in default.
    let default_model = match default_model {
        Some(flag) => Some(flag),
        None => {
            let persisted = crate::embed::load_default_model();
            if let Some(model) = persisted {
                let line = format!(
                    "🧠 Default model from `codesearch setup`: {} ({} dims)",
                    model.short_name(),
                    model.dimensions()
                );
                info!("{}", line);
                eprintln!("{}", line);
                Some(model)
            } else {
                None
            }
        }
    };

    // Pre-flight cache check for the effective default of new indexes. A
    // missing model previously surfaced only mid-warmup as N parallel index
    // jobs all hitting the network at once; warn up front with the fix hint
    // instead (the operator may be behind a proxy where HF is unreachable).
    let effective_default = default_model.unwrap_or_default();
    if !crate::embed::is_model_in_cache(effective_default) {
        let line = format!(
            "⚠️  Default embedding model '{}' is not in the models cache; the first \
             index/query will download it from the network. Run `codesearch setup --model {}` \
             to pre-download it.",
            effective_default.short_name(),
            effective_default.short_name(),
        );
        warn!("{}", line);
        eprintln!("{}", line);
    }

    // The idle-suspend window is resolved by the keep-warm task alone (flag >
    // env > default); nothing else consumes it, so `ServeState` does not carry
    // it. In particular the embedded TUI must NOT derive a poll cadence from it
    // — it never polls a federated peer on a timer at all.
    let serve_state = Arc::new(ServeState::new(config, None).with_default_model(default_model));

    // Interactive-job classifier (todo #317, defect E): a repo that served a
    // real tool call within the window classifies its heavy jobs as
    // interactive, admitting them on the gate's reserved slot instead of
    // behind a warmup storm. Weak on purpose — the gate is owned by the
    // state, so a strong reference would be a cycle.
    {
        let weak = std::sync::Arc::downgrade(&serve_state);
        serve_state
            .job_gate
            .set_interactive_oracle(std::sync::Arc::new(move |alias| {
                weak.upgrade().is_some_and(|state| {
                    state
                        .last_tool_call
                        .get(alias)
                        .is_some_and(|e| e.value().1.elapsed() < crate::limits::INTERACTIVE_WINDOW)
                })
            }));
    }

    // Backfill git identities for repos registered before identity capture
    // existed — awaited so the first status/TUI render already sees complete
    // worktree families (a few git spawns at most, only for missing entries).
    serve_state.backfill_all_missing_identities().await;

    // The status snapshot refresher: only this task measures. Read
    // endpoints (GET /status, MCP status) answer from its stored result,
    // so they respond in microseconds even while a rebuild wave starves
    // the machine — the failure mode that made /status itself time out.
    spawn_status_refresher(serve_state.clone());

    // One line that answers "why is it slower / less parallel than before?"
    // without grepping the code: the effective heavy-work budget.
    info!(
        "⚙️  Indexing limits: index_jobs={} (CODESEARCH_INDEX_JOBS), embed_threads={} \
         (CODESEARCH_EMBED_THREADS), embed_pause_ms={} (CODESEARCH_EMBED_PAUSE_MS), \
         min_free_mb={} (CODESEARCH_MIN_FREE_MB), max_chunks_per_batch={} \
         (CODESEARCH_MAX_CHUNKS_PER_BATCH)",
        serve_state.job_gate.index_jobs(),
        crate::limits::embed_threads()
            .map(|n| n.to_string())
            .unwrap_or_else(|| "default".to_string()),
        crate::limits::embed_pause().as_millis(),
        crate::limits::min_free_mb(),
        crate::limits::max_chunks_per_batch(),
    );

    // Construct the bind address from resolved host + port.
    // Using `format!` with `parse::<SocketAddr>()` handles both IPv4 and IPv6.
    // For IPv6 literals, users should pass e.g. `[::1]` (with brackets).
    let addr: SocketAddr = format!("{}:{}", effective_host, effective_port)
        .parse()
        .map_err(|e| {
            anyhow::anyhow!(
                "Invalid bind address '{}:{}': {}. \
                 For IPv6, use brackets: `[::1]:port`. \
                 Override with --host or {}.",
                effective_host,
                effective_port,
                e,
                SERVE_HOST_ENV
            )
        })?;

    // Log startup
    info!(
        "🚀 Starting codesearch serve v{} on {}",
        env!("CARGO_PKG_VERSION"),
        addr
    );
    eprintln!(
        "🚀 Starting codesearch serve v{} on {}",
        env!("CARGO_PKG_VERSION"),
        addr
    );
    let repo_list = format!("{:?}", serve_state.aliases());
    info!("📋 Registered repos: {}", repo_list);
    eprintln!("📋 Registered repos: {}", repo_list);

    // Report the serve-wide default model for newly created indexes, if set.
    // Without this, `serve --model X` is a silent setting: the TUI/status show
    // per-repo models, but nothing tells an operator what a new `POST /repos`
    // (or a delegated `codesearch index add`) will use.
    if let Some(model) = default_model {
        let line = format!(
            "🧠 Default model for new indexes: {} ({} dims)",
            model.short_name(),
            model.dimensions()
        );
        info!("{}", line);
        eprintln!("{}", line);
    }

    // ── Start HTTP server FIRST ──
    // Accept connections immediately so MCP clients don't time out.
    // Pre-warming runs in the background below.

    // Create the MCP service factory — each session gets a fresh CodesearchService
    // that uses serve_state for repo routing.
    let state_for_factory = serve_state.clone();
    let service_factory =
        move || -> std::result::Result<crate::mcp::CodesearchService, std::io::Error> {
            let session_id = state_for_factory.session_connected();
            info!("🔌 MCP client connected (session #{})", session_id);
            // We create a minimal service; actual repo routing is handled inside
            // the tool handlers via serve_state. Marking it session-tracked pairs
            // the session_connected() above with session_disconnected() in Drop —
            // per-request REST services (make_service) are NOT marked, so they
            // never decrement active_sessions (which would underflow it to MAX).
            let mut svc = crate::mcp::CodesearchService::new_for_serve(state_for_factory.clone())
                .map_err(std::io::Error::other)?;
            svc.mark_session_tracked();
            Ok(svc)
        };

    // Bound idle MCP session lifetime. The previous "no keep-alive" stance
    // assumed TCP liveness would reap dead clients, but a wedged session
    // (a request the client already gave up on) keeps its socket and its
    // session worker alive indefinitely — observed as active_sessions=4 with
    // a single client, each leaked session pinning an rmcp worker task.
    // 30 minutes is far beyond any human pause in local interactive use,
    // yet guarantees a stuck session — and its FIFO-serialized request
    // queue — eventually goes away without a serve restart.
    let session_manager = session_manager_with_idle_reap();
    let session_manager = Arc::new(session_manager);

    // Configure the rmcp Streamable HTTP server's DNS-rebinding defence
    // (GHSA-89vp-x53w-74fx, fixed upstream in rmcp 1.4.0). See issue #149.
    let config = build_streamable_http_config();

    let mcp_service = StreamableHttpService::new(service_factory, session_manager, config);

    // Build axum router with request logging and optional admin auth.
    // Stale-session recovery is handled client-side by the stdio proxy's retry
    // loop in `McpProxyService` (see src/mcp/mod.rs). Remote MCP clients that
    // are not spec-compliant must reconnect themselves — we do not attempt a
    // server-side transparent reconnect because that path opened a session leak
    // and could not actually reach OpenCode (TCP keep-alive failure happens
    // before the request hits this middleware).
    //
    // Layer order (outermost → innermost):
    //   Extension(inject NetworkAuthConfig) → require_auth_for_network → log_mcp_requests → require_admin_auth → handler.
    // - `Extension`: injects NetworkAuthConfig captured at startup into every request.
    // - `require_auth_for_network`: protects ALL routes when non-localhost (network mode).
    // - `log_mcp_requests`: logs method + path for every request.
    // - `require_admin_auth`: protects management endpoints only (when API key set).
    // Auth failures are logged because log_mcp_requests wraps the admin-auth layer.
    let app = axum::Router::new()
        .route(HEALTH_PATH, axum::routing::get(health_handler))
        .route(HEALTHZ_PATH, axum::routing::get(healthz_handler))
        .route(STATUS_PATH, axum::routing::get(status_handler))
        // Freshness probe for the grep-guard hook — same auth class as
        // /status (localhost: open, network bind: bearer key). NOT in the
        // always-unauthenticated set: /healthz stays the only one of those.
        .route(INDEXING_PATH, axum::routing::get(indexing_handler))
        // /remotes is a status-like read-only observability endpoint (lists the
        // configured federation peers). It is NOT in require_admin_auth's
        // `is_management` set, so it inherits exactly the same auth policy as
        // /status, /repos/{alias}/info and /repos/{alias}/doctor: reachable
        // without the admin key on localhost, protected by
        // require_auth_for_network on network binds. See REMOTES_PATH doc.
        .route(REMOTES_PATH, axum::routing::get(remotes_handler))
        .route("/repos", axum::routing::post(add_repo_handler))
        .route("/repos/{alias}", axum::routing::delete(remove_repo_handler))
        .route("/reload", axum::routing::post(reload_handler))
        // /shutdown is destructive (stops the serve) and therefore sits in
        // require_admin_auth's management set: the admin key is required when
        // CODESEARCH_SERVE_API_KEY is set, open on localhost without one.
        .route(SHUTDOWN_PATH, axum::routing::post(shutdown_handler))
        .route(
            "/repos/{alias}/reindex",
            axum::routing::post(reindex_handler),
        )
        .route("/repos/{alias}/boost", axum::routing::post(boost_handler))
        .route(
            "/repos/{alias}/compact",
            axum::routing::post(compact_repo_handler),
        )
        .route("/repos/{alias}/info", axum::routing::get(info_handler))
        // /scip-coverage is a POST but read-only (coverage-table lookups only),
        // so like /info and /doctor it is NOT in require_admin_auth's
        // management set — reachable without the admin key on localhost, and
        // still protected by require_auth_for_network on network binds.
        .route(
            "/repos/{alias}/scip-coverage",
            axum::routing::post(scip_coverage_handler),
        )
        // /doctor is a POST but is intentionally read-only (diagnostics only, no
        // --fix path), so like /info and /status it is NOT in require_admin_auth's
        // management set — reachable without the admin key on localhost, and still
        // protected by require_auth_for_network on network binds. If doctor ever
        // gains a mutating mode, add it to `is_management` in require_admin_auth.
        .route("/repos/{alias}/doctor", axum::routing::post(doctor_handler))
        // REST endpoints — federation-friendly HTTP+JSON mirror of the MCP
        // tools (search/find/explore/get_chunk/find-impact/refresh-symbols).
        // Lets a remote codesearch serve be queried WITHOUT an MCP session.
        // Same auth layers as /mcp & /status (require_auth_for_network on
        // network binds). All but refresh-symbols are read-only by
        // construction (the underlying tools never mutate the index);
        // refresh-symbols triggers the serve-orchestrated symbol rebuild.
        .route(
            SEARCH_PATH,
            axum::routing::post(rest_mirrors::rest_search_handler),
        )
        .route(
            FIND_PATH,
            axum::routing::post(rest_mirrors::rest_find_handler),
        )
        .route(
            EXPLORE_PATH,
            axum::routing::post(rest_mirrors::rest_explore_handler),
        )
        .route(
            CHUNK_PATH,
            axum::routing::get(rest_mirrors::rest_get_chunk_handler),
        )
        .route(
            FIND_IMPACT_PATH,
            axum::routing::post(rest_mirrors::rest_find_impact_handler),
        )
        .route(
            REFRESH_SYMBOLS_PATH,
            axum::routing::post(rest_mirrors::rest_refresh_symbols_handler),
        )
        .nest_service(MCP_ENDPOINT_PATH, mcp_service)
        .layer(axum::middleware::from_fn(require_admin_auth))
        .layer(axum::middleware::from_fn(log_mcp_requests))
        .layer(axum::middleware::from_fn(require_auth_for_network))
        .layer(axum::Extension(network_auth))
        // The serve-wide token, extracted by the /shutdown handler (the same
        // cancel the TUI `q` key and the Ctrl+C handler trigger).
        .layer(axum::Extension(cancel_token.clone()))
        .with_state(serve_state.clone());

    // Bind TCP listener BEFORE spawning background warmup, so we know the port is live.
    let listener = tokio::net::TcpListener::bind(addr).await?;

    info!("✅ codesearch serve ready at http://{}", addr);
    info!("   Health: http://{}{}", addr, HEALTH_PATH);
    info!("   MCP:    http://{}{}", addr, MCP_ENDPOINT_PATH);

    // ── Start TUI (if TTY available) ──
    // When a real terminal is attached, launch the fullscreen ratatui TUI.
    // When piped / no TTY, fall back to periodic eprintln dashboard.
    let serve_url = format!("http://{}", addr);

    // Write serve_url to ~/.codesearch/serve_url so git hooks can find us
    if let Ok(dir) = config_dir() {
        let url_file = dir.join(SERVE_URL_FILE);
        if let Err(e) = std::fs::write(&url_file, &serve_url) {
            warn!("Failed to write serve_url file: {}", e);
        }
    }

    let tui_cancel = cancel_token.clone();
    let tui_state = serve_state.clone();
    let tui_url = serve_url.clone();

    let tui_handle = if !no_tui {
        tui::maybe_spawn_tui(tui_state, tui_cancel, tui_url)
    } else {
        None
    };

    // ── Startup phase orchestration ──
    // Phase 1 warms all repos sequentially (text/vector ready).
    // Phase 2 runs gated per-language SCIP rebuilds ordered by last_changed.
    // Phase 3 loads resident C# workspaces for the most recently used repos.
    {
        let phase_state = serve_state.clone();
        let phase_cancel = cancel_token.clone();
        // Seed the persisted last-use map BEFORE the reaper's first tick can
        // persist the still-empty in-memory one over it (see
        // seed_access_times_from_disk).
        serve_state.seed_access_times_from_disk();
        tokio::spawn(async move {
            // reconcile_all_paths spawns git subprocesses and traverses the
            // filesystem while holding the config RwLock write-guard.  Running
            // it on a Tokio worker thread would starve the async runtime and
            // block all concurrent config.read() calls for the entire duration.
            // spawn_blocking offloads the synchronous work to the blocking
            // thread pool, then we await the handle before proceeding to Phase 1.
            let reconcile_state = phase_state.clone();
            if let Err(e) =
                tokio::task::spawn_blocking(move || reconcile_state.reconcile_all_paths()).await
            {
                warn!("reconcile: spawn_blocking panicked: {:?}", e);
            }
            phase_state.run_phase_1_warmup_all().await;
            phase_state.run_phase_2_symbols().await;
            phase_state.run_resident_prewarm(&phase_cancel).await;
        });
    }

    // ── Idle reaper ──
    // Periodically evicts repos that haven't been queried for REPO_IDLE_TIMEOUT_SECS.
    // Stops FSW, closes DB handles, releases memory. Re-opens on next query.
    {
        let reaper_state = serve_state.clone();
        let reaper_cancel = cancel_token.clone();
        tokio::spawn(async move {
            let interval = std::time::Duration::from_secs(REAPER_INTERVAL_SECS);
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {
                        reaper_state.reaper_sweep().await;
                        // Dashboard refresh handled by TUI auto-refresh (TTY) or not needed (non-TTY)
                    }
                    _ = reaper_cancel.cancelled() => {
                        break;
                    }
                }
            }
        });
    }

    // ── Cloud keep-warm (scale-to-zero suspend after idle) ──
    // On a scale-to-zero host (e.g. Azure Container Apps) no ingress traffic
    // means the platform suspends the replica. While the most recent real tool
    // call is younger than the idle window, self-ping our own ingress FQDN to
    // generate traffic and stay warm; once idle exceeds the window, stop and let
    // the host suspend. The next real request wakes us automatically.
    let keep_warm_url = keep_warm_url
        .filter(|u| !u.is_empty())
        .or_else(|| std::env::var(crate::constants::KEEP_WARM_URL_ENV).ok())
        .filter(|u| !u.is_empty());
    if let Some(base_url) = keep_warm_url {
        let idle_suspend = idle_suspend_secs
            .or_else(|| {
                std::env::var(crate::constants::IDLE_SUSPEND_SECS_ENV)
                    .ok()
                    .and_then(|s| s.parse().ok())
            })
            .unwrap_or(crate::constants::DEFAULT_IDLE_SUSPEND_SECS);
        let ping_url = format!("{}{}", base_url.trim_end_matches('/'), HEALTHZ_PATH);
        let kw_state = serve_state.clone();
        let kw_cancel = cancel_token.clone();
        info!(
            "🔥 keep-warm enabled: pinging {} every {}s while idle < {}s",
            ping_url,
            crate::constants::KEEP_WARM_INTERVAL_SECS,
            idle_suspend
        );
        // Sanity check: keep-warm exists to self-ping THIS replica's own
        // ingress so the platform sees traffic and doesn't suspend it — it
        // is not meant to point at any other host, and nothing upstream of
        // this function validates that. If CODESEARCH_KEEP_WARM_URL (or
        // --keep-warm-url) was ever set to a DIFFERENT host — e.g. copied
        // from a cloud deployment's env into a local shell profile — this
        // task would silently generate periodic outbound traffic to that
        // other host with zero per-request log line (only this one-time
        // "enabled" message), which is exactly the failure mode a user
        // reported: a local `serve --no-tui` process quietly keeping a
        // mounted federation peer's cloud replica warm every
        // KEEP_WARM_INTERVAL_SECS, defeating its scale-to-zero, discoverable
        // only by noticing outbound network traffic — not by anything in
        // the local server's own logs. This can't be fully auto-corrected
        // (we don't reliably know our own externally-visible host), but a
        // loud one-time warning when the target doesn't look like "self"
        // (differs from the bind host/port this process is actually
        // listening on) turns a silent misconfiguration into a visible one.
        //
        // A WILDCARD bind is the one case where this check must stay silent —
        // see [`keep_warm_foreign_target`], which owns that rule so it can be
        // unit-tested.
        let self_host = effective_host.as_str();
        if let Some(target_host) = keep_warm_foreign_target(&ping_url, self_host) {
            tracing::warn!(
                "⚠️  keep-warm target host '{target_host}' does not match this \
                 server's own bind host '{self_host}'. keep-warm exists to \
                 self-ping THIS replica, not another peer — verify \
                 CODESEARCH_KEEP_WARM_URL / --keep-warm-url is not \
                 accidentally pointing at a different (e.g. cloud/federated) \
                 server, which would silently keep that OTHER server warm \
                 every {}s.",
                crate::constants::KEEP_WARM_INTERVAL_SECS
            );
        }
        tokio::spawn(async move {
            let interval =
                std::time::Duration::from_secs(crate::constants::KEEP_WARM_INTERVAL_SECS);
            let client = reqwest::Client::new();
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {
                        // Keep-warm sustains warmth only AFTER real use. With no
                        // tool call recorded there is nothing to keep warm for,
                        // so we simply don't ping and let the host suspend us;
                        // the next real request wakes us.
                        //
                        // This previously fell back to the process start time
                        // ("a freshly deployed replica stays warm for the full
                        // idle window before first use"). That was actively
                        // harmful, and unreachable in the case it was written
                        // for: a genuine tool call always records itself, so the
                        // fallback could only ever fire when the wake was NOT
                        // real work. `/status` and `/healthz` have their own
                        // handlers and never call `record_tool_call`, so ANY
                        // spurious wake — a dashboard poll, a platform probe —
                        // made the replica self-ping for the whole idle window.
                        // Measured on the cloud peer: ~67 min warm instead of
                        // the ~6 min a bare wake costs, ≈11x amplification. Its
                        // entire practical effect was rewarding spurious wakes.
                        let Some(last) = kw_state.most_recent_tool_call() else {
                            continue;
                        };
                        if last.elapsed().as_secs() < idle_suspend {
                            // Previously this ping was completely silent — no log
                            // line at all, success or failure. That silence is
                            // exactly what made a misconfigured keep-warm target
                            // (see the sanity check above) undiagnosable from the
                            // logs alone. debug! on success keeps normal operation
                            // quiet by default while still being traceable with
                            // RUST_LOG=debug; failures are always worth a warn.
                            match client
                                .get(&ping_url)
                                .timeout(std::time::Duration::from_secs(10))
                                .send()
                                .await
                            {
                                Ok(resp) => {
                                    tracing::debug!(
                                        "keep-warm ping to {ping_url} -> {}",
                                        resp.status()
                                    );
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "keep-warm ping to {ping_url} failed: {e:#}"
                                    );
                                }
                            }
                        }
                    }
                    _ = kw_cancel.cancelled() => break,
                }
            }
        });
    }

    // Graceful shutdown
    //
    // axum::serve::with_graceful_shutdown stops accepting new connections when the
    // future resolves, then waits for all existing connections to close before
    // server.await returns. MCP SSE sessions are long-lived and never close on
    // their own, so without a deadline server.await hangs indefinitely after Ctrl-C.
    //
    // Fix: drive server.await in a tokio::select! against a deadline that fires
    // 3 seconds after the cancel_token is cancelled. This gives in-flight HTTP
    // requests time to complete while preventing a permanent hang on open sessions.
    let cancel_for_deadline = cancel_token.clone();
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        cancel_token.cancelled().await;
        info!("🛑 codesearch serve shutting down...");
    });

    tokio::select! {
        result = server => {
            result.context("Serve error")?;
            info!("✅ codesearch serve shut down cleanly");
        }
        _ = async {
            cancel_for_deadline.cancelled().await;
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        } => {
            // Connections did not drain within 3 s — force-complete shutdown.
            // This is expected when MCP clients hold open SSE sessions.
            info!("⚠️  Shutdown deadline reached — forcing exit (open sessions dropped)");
        }
    }

    // Kill in-flight helper children (one-shot rebuilds + resident
    // workspaces): an orphaned scip-csharp holds the helper exe locked for
    // minutes after 'q' — the deploy blocker — and keeps computing for a
    // dead host.
    csharp::kill_live_helper_children();
    crate::symbols::resident::WORKSPACE_POOL.kill_all();

    // Wait for the TUI task to finish cleanup (restore terminal).
    // The TUI's Drop guard restores the terminal, so we need to give it
    // a moment before the process exits.
    if let Some(handle) = tui_handle {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), handle).await;
    }

    // Persist last-use times so the next boot's phase-1 warmup orders
    // most-recently-used repos first (the reaper cadence bounds loss to 5 min).
    serve_state.persist_access_times();

    // Clean up serve_url file on shutdown
    if let Ok(dir) = config_dir() {
        let url_file = dir.join(SERVE_URL_FILE);
        let _ = std::fs::remove_file(&url_file);
    }

    Ok(())
}

/// Spawn the background status refresher (moved with the status types from
/// core's status_snapshot module; it drives `ServeState` internals). One
/// pass runs at a time: the sleep starts only after the previous pass
/// completed, so under heavy load the cadence stretches (visible as a
/// growing `snapshot_age_secs`) instead of piling measuring tasks onto a
/// starved machine. The computation runs on the blocking pool — it is
/// filesystem work, not async work.
fn spawn_status_refresher(state: Arc<ServeState>) {
    let handle = state.status_snapshot.clone();
    let interval = crate::mcp::status_snapshot::refresh_interval();
    // Wake-sweep state lives in this task: only it reads the baselines, and
    // a serve restart re-baselines by design (first pass never wakes). Option
    // so the blocking pass can take it and hand it back each cycle.
    let mut wake_sweep = Some(wake::WakeSweep::new());
    let mut wake_last = std::time::Instant::now();
    tokio::spawn(async move {
        loop {
            let snap = tokio::task::spawn_blocking({
                let state = state.clone();
                move || state.compute_status_snapshot()
            })
            .await;
            match snap {
                Ok(snapshot) => handle.store(snapshot),
                Err(err) => {
                    // Join failure means the runtime is shutting down; the
                    // next loop iteration would also fail, but sleeping
                    // keeps shutdown semantics simple.
                    tracing::debug!("status snapshot pass failed: {err}");
                }
            }
            // Worktree discovery rides the same cadence; the throttle inside
            // bounds it to one git-listing pass per interval.
            state.discover_worktrees().await;
            // Wake sweep rides the same loop, throttled to its own (slower)
            // interval: one spawn-free HEAD read per unwatched repo.
            if wake::wake_enabled() && wake_last.elapsed() >= wake::wake_poll_interval() {
                wake_last = std::time::Instant::now();
                let detected = tokio::task::spawn_blocking({
                    let state = state.clone();
                    let mut sweep = wake_sweep.take().unwrap_or_default();
                    move || {
                        sweep.detect(&state.config_snapshot(), &state);
                        let due = sweep.due_wakes(std::time::Instant::now());
                        (sweep, due)
                    }
                })
                .await
                .map(|(sweep, due)| {
                    wake_sweep = Some(sweep);
                    due
                })
                .unwrap_or_default();
                // Fire due wakes: the quiet window elapsed since the last
                // switch (or the staleness cap since the first), so repeated
                // switches coalesce into one reindex.
                for candidate in detected {
                    wake::fire_wake(&state, candidate);
                }
            }
            tokio::time::sleep(interval).await;
        }
    });
}

/// ServeState answers the core MCP surface through this impl; handlers keep
/// calling the same method names on `Option<Arc<dyn ServeHandle>>`. UFCS is
/// load-bearing: the inherent methods win method-resolution, the trait impl
/// must forward to them explicitly.
#[async_trait]
impl ServeHandle for ServeState {
    fn config_snapshot(&self) -> ReposConfig {
        ServeState::config_snapshot(self)
    }

    async fn get_or_open_stores(
        &self,
        alias: &str,
        touch: bool,
    ) -> Result<Arc<SharedStores>, String> {
        ServeState::get_or_open_stores(self, alias, touch).await
    }

    fn get_opened_stores(&self, alias: &str) -> Option<Arc<SharedStores>> {
        ServeState::get_opened_stores(self, alias)
    }

    fn is_held_in_process(&self, alias: &str, db_path: &Path) -> bool {
        ServeState::is_held_in_process(self, alias, db_path)
    }

    fn repo_lock_status(&self, alias: &str) -> Option<&'static str> {
        ServeState::repo_lock_status(self, alias)
    }

    fn is_indexing(&self, alias: &str) -> bool {
        ServeState::is_indexing(self, alias)
    }

    async fn wait_indexing_settled(&self, alias: &str, max_secs: u64) -> bool {
        let started = std::time::Instant::now();
        loop {
            // Register before reading (same ordering as indexing_handler):
            // a marker change between the read and the await must not be
            // missed, or the wait would sit out the full deadline.
            let notified = self.indexing_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if !ServeState::is_indexing(self, alias) {
                return true;
            }
            let remaining = max_secs.saturating_sub(started.elapsed().as_secs());
            if remaining == 0 {
                return false;
            }
            tokio::select! {
                _ = &mut notified => continue,
                _ = tokio::time::sleep(std::time::Duration::from_secs(remaining)) => {
                    return !ServeState::is_indexing(self, alias);
                }
            }
        }
    }

    fn touch_access(&self, alias: &str) {
        ServeState::touch_access(self, alias)
    }

    fn record_tool_call(&self, alias: &str, tool_name: &str) {
        ServeState::record_tool_call(self, alias, tool_name)
    }

    fn record_remote_peer_activity(&self, peer_name: &str) {
        ServeState::record_remote_peer_activity(self, peer_name)
    }

    fn session_disconnected(&self) {
        ServeState::session_disconnected(self)
    }

    fn resolve_group_aliases(&self, group: &str) -> Result<Vec<String>, String> {
        ServeState::resolve_group_aliases(self, group)
    }

    async fn backfill_group_identities(&self, group: &str) {
        ServeState::backfill_group_identities(self, group).await
    }

    fn symbol_registry(&self) -> Arc<SymbolIndexerRegistry> {
        ServeState::symbol_registry(self)
    }

    fn embedding_pool(&self) -> Arc<crate::embed::EmbeddingServicePool> {
        ServeState::embedding_pool(self)
    }

    fn default_model(&self) -> Option<crate::embed::EmbeddingModel> {
        ServeState::default_model(self)
    }

    fn model_for_alias(&self, alias: &str) -> Option<crate::embed::EmbeddingModel> {
        ServeState::model_for_alias(self, alias)
    }

    fn mark_legacy_model_warned(&self, alias: &str) -> bool {
        ServeState::mark_legacy_model_warned(self, alias)
    }

    fn latest_status_snapshot(&self) -> Option<Arc<status_snapshot::StatusSnapshot>> {
        ServeState::latest_status_snapshot(self)
    }

    async fn heal_missing_symbol_index(self: Arc<Self>, alias: &str, lang: &str) {
        heal_missing_symbol_index(&self, alias, lang).await
    }

    async fn refresh_symbol_index(
        self: Arc<Self>,
        alias: &str,
        lang: &str,
        timeout_secs: u64,
    ) -> SymbolRefreshOutcome {
        ServeState::refresh_symbol_index(&self, alias, lang, timeout_secs).await
    }
}

#[cfg(test)]
#[path = "tests.rs"]
pub(crate) mod tests;
