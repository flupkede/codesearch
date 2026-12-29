//! Index management module with auto-refresh and file watching support.
//!
//! This module provides a unified interface for both MCP and HTTP server
//! to manage index lifecycle: initial load/refresh and background file watching.
//!
//! # Multi-instance Support
//!
//! When multiple processes need to access the same database (e.g., two terminal windows
//! in the same directory), this module supports:
//!
//! - **Writer mode**: First instance gets write access with file watching enabled
//! - **Readonly mode**: Subsequent instances open in readonly mode (no writes, no watcher)
//!
//! A lock file (`.writer.lock`) in the database directory indicates an active writer.
//!
#![allow(dead_code)]

use crate::cache::normalize_path_str;
use crate::constants::{
    CSHARP_MAX_INCREMENTAL_GROUPS, DB_DIR_NAME, DEFAULT_FSW_DEBOUNCE_MS, FILE_META_DB_NAME,
    LANG_CSHARP, LANG_TYPESCRIPT, SCIP_BRANCH_DEBOUNCE_MAX_MS, SCIP_CSHARP_DEBOUNCE_MS,
    SCIP_RUST_DEBOUNCE_MS, SCIP_TYPESCRIPT_DEBOUNCE_MS,
};
use crate::embed::{EmbeddingModel, EmbeddingServicePool};
use crate::symbols::{RebuildScope, SymbolIndexer, SymbolIndexerRegistry};
use crate::watch::{FileEvent, FileWatcher, GitHeadWatcher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

// Lifecycle + watching stay CLI; the lock/store half lives in
// codesearch_core::index (SharedStores re-exported by the parent module).
use anyhow::{anyhow, Result};
use codesearch_core::index::SharedStores;

/// Signal sent to the serve layer about a watcher-triggered symbol rebuild.
///
/// Unlike the old two-argument `(success, error)` callback, this carries a
/// `Started` variant so the serve layer can flip the C# indicator to
/// `Indexing` for the *duration* of the rebuild — matching what the
/// serve-side `trigger_symbol_rebuild` already does for the phase-2 /
/// POST-/reindex paths. Without `Started`, a watcher-triggered rebuild only
/// ever reported its terminal state, so the C#-specific indicator never showed
/// "Indexing" while the (35–84s) rebuild was actually running.
#[derive(Debug, PartialEq)]
pub enum SymbolRebuildSignal {
    /// A rebuild is about to run (helper available and project applies).
    Started,
    /// Rebuild finished successfully. Carries the index-level warnings the
    /// rebuild survived (empty = clean) so the serve layer can render a
    /// degraded index red instead of green — the watcher path is the common
    /// path during active development, and a green indicator on an index
    /// with missing cross-project references reads as "safe".
    Succeeded { index_warnings: Vec<String> },
    /// Rebuild failed with the given message.
    Failed(String),
    /// Rebuild was abandoned because `dotnet restore` never finished within
    /// the retry cap: LMDB untouched, the previous index stays live. NOT a
    /// failure — the serve layer renders a warning (yellow C#⚠), not a red
    /// error.
    Abandoned(String),
}

/// Terminal signal for a grouped incremental rebuild: a real failure
/// (`last_error`) wins over an abandonment (`last_abandon`), which wins over
/// success. Pure so the ordering is table-testable — the watcher-path
/// counterpart of the serve layer's `classify_symbol_rebuild_failure`.
pub(crate) fn grouped_rebuild_signal(
    last_error: Option<String>,
    last_abandon: Option<String>,
    index_warnings: Vec<String>,
) -> SymbolRebuildSignal {
    if let Some(msg) = last_error {
        SymbolRebuildSignal::Failed(msg)
    } else if let Some(msg) = last_abandon {
        SymbolRebuildSignal::Abandoned(msg)
    } else {
        SymbolRebuildSignal::Succeeded { index_warnings }
    }
}

/// Callback invoked around each watcher-triggered C# symbol rebuild.
///
/// Called with [`SymbolRebuildSignal::Started`] just before the rebuild runs,
/// then exactly once more with [`SymbolRebuildSignal::Succeeded`],
/// [`SymbolRebuildSignal::Failed`] or [`SymbolRebuildSignal::Abandoned`] when
/// it finishes.
///
/// The serve layer uses this to update `csharp_index_status` / `csharp_index_error`
/// without coupling `IndexManager` to `ServeState`.
pub type CSharpRebuildNotifier = Arc<dyn Fn(SymbolRebuildSignal) + Send + Sync>;

/// Callback to notify the serve layer that text/vector indexing is active or idle.
///
/// Arguments: `(active: bool)` — `true` when indexing starts, `false` when it completes.
///
/// The serve layer uses this to update `active_reindexes` so the TUI shows "Indexing"
/// during file-watcher-triggered refreshes (branch changes, batch flushes).
pub type IndexingStatusCallback = Arc<dyn Fn(bool) + Send + Sync>;

/// Heartbeat fired by long indexing loops (once per batch, plus before each
/// slow phase) so the caller can renew its indexing marker before
/// `MAX_INDEXING_SECS` expires. Large repos' warmups run well past 30 minutes;
/// without renewal the stale-marker eviction drops the marker mid-refresh and
/// the reaper/FSW can then race the live refresh (todo #131 shape).
pub type IndexingHeartbeat = Arc<dyn Fn() + Send + Sync>;

/// Text-batch quiet gate in milliseconds: events are batched and flushed only
/// after this much silence (default 5 s, overridable via
/// [`crate::constants::FSW_TEXT_QUIET_MS_ENV`]).
///
/// Under continuous editing every brief editor pause closes the gate, and
/// each flush costs chunking + embedding + an FTS/vector commit — at the old
/// 2 s gate that meant a CPU burst every few seconds (the "recompile per
/// edit" wave on the serve hub). Symbol rebuilds keep their own, much longer
/// quiet gates (`SCIP_CSHARP_DEBOUNCE_MS` / `SCIP_TYPESCRIPT_DEBOUNCE_MS`).
const DEFAULT_FSW_TEXT_QUIET_MS: u64 = 5000;
/// Floor for the quiet gate: 0 would flush on every loop tick.
const MIN_FSW_TEXT_QUIET_MS: u64 = 250;

/// Resolve the text-batch quiet gate from the env value (absent or invalid →
/// default). Pure over its input so the parse contract is table-testable.
fn resolve_fsw_text_quiet_ms(env_val: Option<&str>) -> u64 {
    env_val
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|ms| ms.max(MIN_FSW_TEXT_QUIET_MS))
        .unwrap_or(DEFAULT_FSW_TEXT_QUIET_MS)
}

/// Index manager that handles index lifecycle and file watching.
///
/// Provides two-phase initialization:
/// 1. `new()` - Load or refresh index at startup
/// 2. `start_file_watcher()` - Start background file watching
pub struct IndexManager {
    /// Path to the codebase to index
    codebase_path: PathBuf,
    /// Path to the database
    db_path: PathBuf,
    /// File watcher instance
    watcher: Arc<Mutex<FileWatcher>>,
    /// Git HEAD watcher for branch change detection
    git_head_watcher: Option<GitHeadWatcher>,
    /// Shared stores for concurrent access
    stores: Arc<SharedStores>,
    /// Serve-wide embedding-service pool (`None` outside serve — CLI/standalone
    /// MCP run in their own process where direct construction is correct).
    embedding_pool: Option<Arc<EmbeddingServicePool>>,
    /// Per-language symbol indexer registry (C# etc.)
    symbol_registry: Arc<SymbolIndexerRegistry>,
}

/// Returns true if `path` has one of the TypeScript extensions tracked by the
/// file-watcher's symbol-rebuild debounce (`.ts`, `.tsx`, `.mts`, `.cts`).
/// Mirrors the inline `.cs` extension check used for the C# adapter.
fn is_ts_extension(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ts") | Some("tsx") | Some("mts") | Some("cts")
    )
}

/// Returns true when `path` is a C# restore input (file NAME match,
/// case-insensitive): its change invalidates NuGet restore state and drives
/// a FULL C# symbol rebuild rather than the per-project incremental.
fn is_csharp_restore_input(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            crate::constants::CSHARP_RESTORE_INPUT_FILES
                .iter()
                .any(|f| name.eq_ignore_ascii_case(f))
        })
}

/// Which symbol-rebuild debounce one watched file event feeds. Pure path
/// decision shared by the modify/delete/rename FSW arms so the
/// classification is table-testable without driving the async loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymbolRebuildTrigger {
    /// Per-project incremental (.cs) rebuild.
    CSharpIncremental,
    /// FULL solution rebuild: a restore-input change invalidates restore
    /// state for every project at once (issue #225).
    CSharpRestoreInput,
    /// Full TypeScript rebuild (single tsconfig).
    TypeScript,
    /// Forward-to-resident flush for `.rs` changes (todo #339): no batch
    /// rebuild exists for Rust — the flush updates a resident rust-analyzer
    /// or records index staleness.
    RustIncremental,
    /// A Cargo.toml/Cargo.lock change: the workspace graph itself changed.
    /// Evicts a resident server and records staleness, like the restore
    /// input invalidates C# restore state.
    RustReloadInput,
    /// Text-index only.
    None,
}

fn classify_symbol_rebuild_event(path: &Path) -> SymbolRebuildTrigger {
    if path.extension().and_then(|e| e.to_str()) == Some("cs") {
        SymbolRebuildTrigger::CSharpIncremental
    } else if is_csharp_restore_input(path) {
        SymbolRebuildTrigger::CSharpRestoreInput
    } else if is_ts_extension(path) {
        SymbolRebuildTrigger::TypeScript
    } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
        SymbolRebuildTrigger::RustIncremental
    } else if is_rust_reload_input(path) {
        SymbolRebuildTrigger::RustReloadInput
    } else {
        SymbolRebuildTrigger::None
    }
}

/// Cargo.toml and Cargo.lock define the workspace graph a resident
/// rust-analyzer loads; a change to either invalidates every live answer
/// the way a restore input invalidates C# restore state.
fn is_rust_reload_input(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("Cargo.toml") | Some("Cargo.lock")
    )
}

/// A git replacement (delete+create of one path) can split across two raw
/// debounce batches, and the recreate event itself may never reach the
/// watcher — the removal then lands while the file is back on disk and no
/// later flush carries it, leaving a permanent hole in the index (todo
/// #277). Called after each flush: removed paths that still exist are
/// re-queued so the next flush re-indexes them, and the symbol debounces
/// get the same promotion the Modified arm would have given them —
/// debounce timers included: a gate reading `{non-empty set, None timer}`
/// would strand the requeued path forever once its debounce already ran.
///
/// A re-queued path is a recreate and must pass the same `is_watchable`
/// gate a Create event passes. Without it, delete+recreate churn over
/// build output (bin/Debug artifacts, scratch dirs) re-enters the text
/// batch ungated — every read of a binary fails UTF-8 and warns (the
/// 2k-warn flush storms), and gitignored content re-pollutes the index.
#[allow(clippy::too_many_arguments)]
fn requeue_recreated_removals(
    watcher: &FileWatcher,
    removed: &[PathBuf],
    now: std::time::Instant,
    files_to_index: &mut HashSet<PathBuf>,
    files_to_remove: &mut HashSet<PathBuf>,
    cs_files_modified: &mut HashSet<PathBuf>,
    cs_files_deleted: &mut HashSet<PathBuf>,
    cs_last_event_time: &mut Option<std::time::Instant>,
    ts_files_modified: &mut HashSet<PathBuf>,
    ts_files_deleted: &mut HashSet<PathBuf>,
    ts_last_event_time: &mut Option<std::time::Instant>,
    restore_inputs_changed: &mut bool,
    restore_input_last_event_time: &mut Option<std::time::Instant>,
    rs_files_modified: &mut HashSet<PathBuf>,
    rs_files_deleted: &mut HashSet<PathBuf>,
    rs_last_event_time: &mut Option<std::time::Instant>,
    rust_reload_inputs_changed: &mut bool,
    rust_reload_last_event_time: &mut Option<std::time::Instant>,
) -> usize {
    let mut requeued = 0;
    for path in removed {
        if !path.exists() {
            continue;
        }
        if !watcher.is_watchable(path) {
            // The removal stands: stale chunks are already deleted and a
            // gate-rejected path must not resurrect through this side door.
            continue;
        }
        files_to_remove.remove(path);
        files_to_index.insert(path.clone());
        match classify_symbol_rebuild_event(path) {
            SymbolRebuildTrigger::CSharpIncremental => {
                cs_files_deleted.remove(path);
                cs_files_modified.insert(path.clone());
                *cs_last_event_time = Some(now);
            }
            SymbolRebuildTrigger::CSharpRestoreInput => {
                *restore_inputs_changed = true;
                *restore_input_last_event_time = Some(now);
            }
            SymbolRebuildTrigger::TypeScript => {
                ts_files_deleted.remove(path);
                ts_files_modified.insert(path.clone());
                *ts_last_event_time = Some(now);
            }
            SymbolRebuildTrigger::RustIncremental => {
                rs_files_deleted.remove(path);
                rs_files_modified.insert(path.clone());
                *rs_last_event_time = Some(now);
            }
            SymbolRebuildTrigger::RustReloadInput => {
                *rust_reload_inputs_changed = true;
                *rust_reload_last_event_time = Some(now);
            }
            SymbolRebuildTrigger::None => {}
        }
        requeued += 1;
    }
    requeued
}

/// Debounced Git HEAD-move flush decision: true when the quiet window
/// (`SCIP_CSHARP_DEBOUNCE_MS`) has elapsed since the last move, or the
/// staleness cap (`SCIP_BRANCH_DEBOUNCE_MAX_MS`) since the first — a
/// continuous move storm must not keep the index endlessly stale. Shared
/// with the wake sweep's debounce (todo #329): same shape, same constants.
pub(crate) fn branch_flush_due(
    pending: bool,
    first: Option<std::time::Instant>,
    last: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    if !pending {
        return false;
    }
    match (first, last) {
        (Some(first), Some(last)) => {
            let quiet_hit = now.duration_since(last)
                >= std::time::Duration::from_millis(SCIP_CSHARP_DEBOUNCE_MS);
            let cap_hit = now.duration_since(first)
                >= std::time::Duration::from_millis(SCIP_BRANCH_DEBOUNCE_MAX_MS);
            quiet_hit || cap_hit
        }
        _ => false,
    }
}

/// Above this many .csproj groups a pass of cold incremental scip-csharp
/// runs costs more than one Full rebuild (each run pays workspace_open) —
/// the Incremental arm falls back to Full instead.
fn incremental_group_cap_hit(group_count: usize) -> bool {
    group_count > CSHARP_MAX_INCREMENTAL_GROUPS
}

/// Split drifted languages into (auto-rebuildable, on-demand). The watcher
/// queues a Branch full only when a watcher-wired language drifted —
/// on-demand drift is left stale (surfaced by find_impact), never healed.
fn partition_drifted(
    drifted: Vec<String>,
    registry: &SymbolIndexerRegistry,
) -> (Vec<String>, Vec<String>) {
    drifted
        .into_iter()
        .partition(|lang| registry.get(lang).is_some_and(|ix| ix.auto_full_rebuild()))
}

/// The FULL kind a pending full rebuild carries. `Branch` is the superset
/// (rebuilds C# and TypeScript, the watcher-wired languages); a
/// restore-input change only invalidates C# restore state. Upgrades are
/// monotone: a pending `Branch` absorbs a later restore-input full, never
/// the reverse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingFullKind {
    CSharpRestore,
    Branch,
}

/// What one runner pass executes. A pending FULL absorbs the pending C#
/// incrementals; only a `Branch` full also absorbs the TypeScript sets —
/// the branch rebuild re-derives everything for both languages from the
/// working tree, while a restore full rebuilds C# only and leaves the TS
/// sets pending for the next pass.
#[derive(Debug, PartialEq, Eq)]
enum RebuildPass {
    Full {
        branch: bool,
    },
    Incremental {
        cs_modified: Vec<PathBuf>,
        cs_deleted: Vec<PathBuf>,
        ts_modified: Vec<PathBuf>,
        ts_deleted: Vec<PathBuf>,
        rs_modified: Vec<PathBuf>,
        rs_deleted: Vec<PathBuf>,
        rs_reload: bool,
    },
}

/// Per-repo accumulator of pending symbol-rebuild work plus the runner
/// slot. The watcher merges every drained debounce set here instead of
/// spawning a rebuild task per flush; at most one runner task per repo
/// loops take_pass under the rebuild guard, so a flush landing mid-rebuild
/// coalesces into exactly one extra pass with the merged sets instead of
/// queueing duplicate rebuild work behind the guard.
///
/// Pure over its fields so the coalescing + FULL-precedence contracts are
/// table-testable without driving the async loop.
#[derive(Debug, Default)]
struct SymbolRebuildQueue {
    cs_modified: HashSet<PathBuf>,
    cs_deleted: HashSet<PathBuf>,
    ts_modified: HashSet<PathBuf>,
    ts_deleted: HashSet<PathBuf>,
    rs_modified: HashSet<PathBuf>,
    rs_deleted: HashSet<PathBuf>,
    /// A Cargo.toml/Cargo.lock event: evict the resident rust-analyzer and
    /// record staleness (no batch rebuild — see the Incremental arm).
    rs_reload: bool,
    full: Option<PendingFullKind>,
    /// At most one runner task per repo. Mutated only under the queue lock
    /// (by [`Self::ensure_runner`] and the empty branch of
    /// [`Self::take_pass`]) so a flush racing a runner exit either sees
    /// pending work or a free slot — never both missed.
    runner_alive: bool,
}

impl SymbolRebuildQueue {
    fn enqueue_csharp(&mut self, modified: Vec<PathBuf>, deleted: Vec<PathBuf>) {
        self.cs_modified.extend(modified);
        self.cs_deleted.extend(deleted);
    }

    fn enqueue_typescript(&mut self, modified: Vec<PathBuf>, deleted: Vec<PathBuf>) {
        self.ts_modified.extend(modified);
        self.ts_deleted.extend(deleted);
    }

    fn enqueue_rust(&mut self, modified: Vec<PathBuf>, deleted: Vec<PathBuf>) {
        self.rs_modified.extend(modified);
        self.rs_deleted.extend(deleted);
    }

    fn enqueue_rust_reload(&mut self) {
        self.rs_reload = true;
    }

    fn enqueue_full(&mut self, kind: PendingFullKind) {
        self.full = Some(match self.full {
            Some(PendingFullKind::Branch) => PendingFullKind::Branch,
            _ => kind,
        });
    }

    /// Claim the runner slot; `true` means the caller must spawn it.
    fn ensure_runner(&mut self) -> bool {
        if self.runner_alive {
            return false;
        }
        self.runner_alive = true;
        true
    }

    /// Snapshot-and-clear the next pass. `None` releases the runner slot
    /// under the same lock — the runner exits; any flush after that sees a
    /// free slot and spawns a fresh runner.
    fn take_pass(&mut self) -> Option<RebuildPass> {
        if let Some(kind) = self.full.take() {
            // FULL absorbs pending C# incrementals. Only the branch full
            // re-derives TypeScript too; a restore full rebuilds C# only, so
            // clearing the TS sets here would silently drop them — they stay
            // pending and the loop's next take_pass rebuilds them. The Rust
            // sets are flush-to-resident work, not batch-rebuild work: a
            // batch FULL does not carry them (the resident update they
            // describe is orthogonal to the on-disk index), so they stay
            // pending like the restore-full's TS sets.
            self.cs_modified.clear();
            self.cs_deleted.clear();
            if kind == PendingFullKind::Branch {
                self.ts_modified.clear();
                self.ts_deleted.clear();
            }
            return Some(RebuildPass::Full {
                branch: kind == PendingFullKind::Branch,
            });
        }
        if self.cs_modified.is_empty()
            && self.cs_deleted.is_empty()
            && self.ts_modified.is_empty()
            && self.ts_deleted.is_empty()
            && self.rs_modified.is_empty()
            && self.rs_deleted.is_empty()
            && !self.rs_reload
        {
            self.runner_alive = false;
            return None;
        }
        Some(RebuildPass::Incremental {
            cs_modified: self.cs_modified.drain().collect(),
            cs_deleted: self.cs_deleted.drain().collect(),
            ts_modified: self.ts_modified.drain().collect(),
            ts_deleted: self.ts_deleted.drain().collect(),
            rs_modified: self.rs_modified.drain().collect(),
            rs_deleted: self.rs_deleted.drain().collect(),
            rs_reload: std::mem::take(&mut self.rs_reload),
        })
    }

    fn is_empty(&self) -> bool {
        self.full.is_none()
            && self.cs_modified.is_empty()
            && self.cs_deleted.is_empty()
            && self.ts_modified.is_empty()
            && self.ts_deleted.is_empty()
            && self.rs_modified.is_empty()
            && self.rs_deleted.is_empty()
            && !self.rs_reload
    }
}

/// How an embed pass treats the CPU-pinned full-index twin. Incremental
/// passes stay on the pool's duty-capped embedder; full-index passes (every
/// file embeds) run their misses on the twin. `Twin` is the default
/// full-index budget — all cores minus two, kept free for the desktop;
/// `TwinBoosted` is the explicit operator override ("the machine is mine
/// right now"): ALL cores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FullIndexPass {
    /// Incremental pass — the pool's embedder (GPU when present, duty-capped).
    Off,
    /// Full-index pass on the CPU twin: force rebuilds, brand-new repos,
    /// branch switches. Two cores reserved for the desktop — unless
    /// `CODESEARCH_FULL_INDEX_BOOST=1` promotes it to
    /// [`FullIndexPass::TwinBoosted`]; see [`resolve_pass_budget`].
    Twin,
    /// Boosted full-index pass on the CPU twin: all cores, no reserve.
    TwinBoosted,
}

/// Hot-switch boost requests: db paths whose RUNNING embed pass should
/// upgrade its remaining batches to the all-cores CPU twin. Written when the
/// operator presses 'b' on a repo that is already rebuilding — a fresh
/// boosted rebuild would be refused (AlreadyRunning) and restarting would
/// throw away the progress — read per batch by [`effective_pass`], and
/// consumed by the pass that observed the request.
static BOOST_REQUESTED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Record a hot-switch request for the repo indexed at `db_path`.
pub(crate) fn boost_request(db_path: &Path) {
    if let Ok(mut set) = BOOST_REQUESTED.lock() {
        set.insert(db_path.to_path_buf());
    }
}

/// Consume the pending request — called by the pass that observed it, so a
/// request never outlives the pass it upgraded.
pub(crate) fn boost_clear(db_path: &Path) {
    if let Ok(mut set) = BOOST_REQUESTED.lock() {
        set.remove(db_path);
    }
}

/// Whether a hot-switch request is pending for `db_path`.
pub(crate) fn boost_requested(db_path: &Path) -> bool {
    BOOST_REQUESTED
        .lock()
        .map(|set| set.contains(db_path))
        .unwrap_or(false)
}

/// The pass a batch actually runs as: a pending hot-switch request upgrades
/// the batch to the all-cores twin, whatever the pass started as — an
/// incremental GPU pass switches mid-flight, a cores-2 twin pass upgrades.
fn effective_pass(pass: FullIndexPass, db_path: &Path) -> FullIndexPass {
    if boost_requested(db_path) {
        FullIndexPass::TwinBoosted
    } else {
        pass
    }
}

/// Apply the `CODESEARCH_FULL_INDEX_BOOST` default to a pass: a default
/// full-index pass (`Twin`) keeps the two-core desktop reserve unless the
/// env says boost (`1` — all cores for unattended rebuilds). An explicit
/// `TwinBoosted` (the `b` key, the branch-switch pass) is never demoted,
/// and `Off` is untouched. Pure seam: the env is read once at the call
/// site so a typo fails the pass before any work, not mid-batch.
fn resolve_pass_budget(pass: FullIndexPass, env_boost: bool) -> FullIndexPass {
    match pass {
        FullIndexPass::Twin if env_boost => FullIndexPass::TwinBoosted,
        other => other,
    }
}

/// Where an embed pass gets its `EmbeddingService`: the serve-wide pool
/// (which already holds the persistent cache's LMDB env open), the pool's
/// CPU-pinned full-index twin (force / new-repo builds — full power, no GPU
/// duty), or a fresh service (CLI / standalone MCP, own process).
enum EmbeddingSource {
    Pool(Arc<EmbeddingServicePool>),
    CpuFull {
        pool: Arc<EmbeddingServicePool>,
        boost: bool,
    },
    Fresh,
}

/// Decide the embed source from the optional pool and the pass mode (see
/// [`FullIndexPass`]). Pure seam so the arm choice shared by both embed
/// call sites is unit-testable without loading a model.
fn embed_service_choice(
    pool: Option<&Arc<EmbeddingServicePool>>,
    pass: FullIndexPass,
) -> EmbeddingSource {
    match (pool, pass) {
        (Some(p), FullIndexPass::Twin) => EmbeddingSource::CpuFull {
            pool: Arc::clone(p),
            boost: false,
        },
        (Some(p), FullIndexPass::TwinBoosted) => EmbeddingSource::CpuFull {
            pool: Arc::clone(p),
            boost: true,
        },
        (Some(p), FullIndexPass::Off) => EmbeddingSource::Pool(Arc::clone(p)),
        (None, _) => EmbeddingSource::Fresh,
    }
}

/// True when the current refresh batch should stop accumulating files before
/// reading the next one.
///
/// `consumed > 0` guarantees at least one file per batch, so a single file
/// larger than `max_chunks` still makes progress; `max_chunks == 0` disables
/// the cap entirely (the file-count batch size remains the only bound).
/// Extracted as a pure predicate so its edges are unit-testable without
/// loading ONNX.
fn chunk_cap_reached(consumed: usize, accumulated_chunks: usize, max_chunks: usize) -> bool {
    consumed > 0 && max_chunks > 0 && accumulated_chunks >= max_chunks
}

impl IndexManager {
    /// Cancellation guard shared by every cancellable indexing function.
    ///
    /// Indexing passes (`force_reindex_with_stores`,
    /// `perform_incremental_refresh_with_stores`, `refresh_index_with_stores`,
    /// `process_batch_with_stores`) receive a `CancellationToken` and call this
    /// at every safe boundary (loop tops, between phases) so a `remove_repo`
    /// mid-flight aborts promptly instead of running the full embed pass to
    /// completion on an alias that is already gone.
    ///
    /// Returns a distinct [`anyhow`] error so the caller can tell a clean
    /// cancellation apart from a genuine failure — the add-repo task checks
    /// `cancel_token.is_cancelled()` in its error branch (see
    /// `add_repo_handler`), and the FSW loop simply logs and continues.
    fn ensure_indexing_active(cancel_token: &CancellationToken) -> Result<()> {
        if cancel_token.is_cancelled() {
            return Err(anyhow::anyhow!("indexing cancelled"));
        }
        Ok(())
    }

    /// Create a new index manager with shared stores.
    ///
    /// This is the **first method call** - should be called at server startup.
    ///
    /// # Arguments
    /// * `codebase_path` - Path to the codebase to index
    /// * `stores` - Shared stores for concurrent access (created by caller)
    ///
    /// # Returns
    /// * `Result<Self>` - Index manager instance or error
    ///
    /// # Behavior
    /// - Checks if index exists and is up-to-date
    /// - **ERROR if index doesn't exist** - user must run `codesearch index add` first
    /// - If index exists, performs incremental refresh
    /// - Logs all operations with detailed info
    ///
    /// # Errors
    /// - Returns error if index doesn't exist (user must create index first)
    pub async fn new<P: AsRef<Path>>(codebase_path: P, stores: Arc<SharedStores>) -> Result<Self> {
        let path_buf = codebase_path.as_ref().to_path_buf();
        let db_path = path_buf.join(DB_DIR_NAME);

        info!("🔍 Initializing index manager for: {}", path_buf.display());

        // Check if index exists
        let needs_initial = Self::needs_initial_indexing(&path_buf).await?;

        if needs_initial {
            // Index doesn't exist - ERROR, don't auto-create
            let error_msg = format!(
                "❌ No index found for: {}\n\n\
                 💡 To create an index, run one of these commands:\n\
                 • For local index:  codesearch index add\n\
                 • For global index: codesearch index add -g\n\n\
                 Then start the server again.",
                path_buf.display()
            );
            return Err(anyhow::anyhow!(error_msg));
        }

        // Index exists, perform incremental refresh
        info!("🔄 Index exists, performing incremental refresh...");
        Self::perform_incremental_refresh(&path_buf).await?;

        // Create file watcher (but don't start it yet)
        debug!("👀 Creating file watcher...");
        let watcher = FileWatcher::new(path_buf.clone())
            .with_nested_roots(super::nested_registered_roots_for(&path_buf));
        let watcher = Arc::new(Mutex::new(watcher));

        // Create Git HEAD watcher for branch change detection
        debug!("🔀 Creating Git HEAD watcher...");
        let git_head_watcher = Self::find_and_create_git_head_watcher(&path_buf)?;

        info!("✅ Index manager initialized successfully");

        Ok(Self {
            codebase_path: path_buf,
            db_path,
            watcher,
            git_head_watcher: Some(git_head_watcher),
            stores,
            embedding_pool: None,
            symbol_registry: Arc::new(SymbolIndexerRegistry::new()),
        })
    }

    /// Get a reference to the shared stores (for CodesearchService)
    pub fn stores(&self) -> Arc<SharedStores> {
        self.stores.clone()
    }

    /// Test-only readback of the constructed watcher's nested-root set, so
    /// wiring tests outside this module can assert what the registry
    /// produced (the gate itself is pinned in watch/mod.rs).
    #[cfg(test)]
    pub(crate) async fn watcher_nested_roots_for_tests(&self) -> Vec<PathBuf> {
        self.watcher.lock().await.nested_roots_for_tests().to_vec()
    }

    /// Find and create Git HEAD watcher for branch change detection.
    ///
    /// This method attempts to find the git repository root and creates
    /// a GitHeadWatcher to monitor for branch changes. If not in a git
    /// repository, returns a disabled watcher.
    ///
    /// # Arguments
    ///
    /// * `codebase_path` - Path to the codebase
    ///
    /// # Returns
    ///
    /// * `Result<GitHeadWatcher>` - Git HEAD watcher or error
    fn find_and_create_git_head_watcher(codebase_path: &Path) -> Result<GitHeadWatcher> {
        // Try to find git root using the index module's find_git_root function
        let git_root = match crate::index::find_git_root(codebase_path) {
            Ok(Some(root)) => root,
            Ok(None) => {
                // Not in a git repository, return a disabled watcher
                debug!("Not in a git repository, Git HEAD watcher disabled");
                return Ok(GitHeadWatcher::new(codebase_path.to_path_buf()));
            }
            Err(e) => {
                // Error finding git root, but continue with current directory
                debug!("Error finding git root ({}), Git HEAD watcher disabled", e);
                return Ok(GitHeadWatcher::new(codebase_path.to_path_buf()));
            }
        };

        debug!("Git repository root: {}", git_root.display());
        Ok(GitHeadWatcher::new(git_root))
    }

    /// Create a new index manager WITHOUT performing incremental refresh.
    ///
    /// Use this when the caller has already performed the refresh (e.g., MCP server).
    /// This avoids FTS lock conflicts by allowing the caller to control when the
    /// refresh happens relative to SharedStores creation.
    ///
    /// # Arguments
    /// * `codebase_path` - Path to the codebase to index
    /// * `stores` - Shared stores for concurrent access (created by caller)
    /// * `embedding_pool` - Serve-wide embedding-service pool; `Some` in serve
    ///   (reuses the process-shared persistent cache), `None` in standalone
    ///   processes (direct construction — no pool to conflict with).
    pub async fn new_without_refresh<P: AsRef<Path>>(
        codebase_path: P,
        stores: Arc<SharedStores>,
        embedding_pool: Option<Arc<EmbeddingServicePool>>,
    ) -> Result<Self> {
        let path_buf = codebase_path.as_ref().to_path_buf();
        let db_path = path_buf.join(DB_DIR_NAME);

        info!(
            "🔍 Initializing index manager (no refresh) for: {}",
            path_buf.display()
        );

        // Check if index exists
        let needs_initial = Self::needs_initial_indexing(&path_buf).await?;

        if needs_initial {
            // Index doesn't exist - ERROR, don't auto-create
            let error_msg = format!(
                "❌ No index found for: {}\n\n\
                 💡 To create an index, run one of these commands:\n\
                 • For local index:  codesearch index add\n\
                 • For global index: codesearch index add -g\n\n\
                 Then start the server again.",
                path_buf.display()
            );
            return Err(anyhow::anyhow!(error_msg));
        }

        // Create file watcher (but don't start it yet)
        debug!("👀 Creating file watcher...");
        let watcher = FileWatcher::new(path_buf.clone())
            .with_nested_roots(super::nested_registered_roots_for(&path_buf));
        let watcher = Arc::new(Mutex::new(watcher));

        // Create Git HEAD watcher for branch change detection
        debug!("🔀 Creating Git HEAD watcher...");
        let git_head_watcher = Self::find_and_create_git_head_watcher(&path_buf)?;

        info!("✅ Index manager initialized successfully (refresh skipped)");

        Ok(Self {
            codebase_path: path_buf,
            db_path,
            watcher,
            git_head_watcher: Some(git_head_watcher),
            stores,
            embedding_pool,
            symbol_registry: Arc::new(SymbolIndexerRegistry::new()),
        })
    }

    /// Resolve the embedding model recorded in `metadata.json` for an index.
    ///
    /// Returns the parsed [`EmbeddingModel`] and its dimension count. Vectors written
    /// to an index MUST be produced by this exact model — embedding with any
    /// other model (including the hardcoded default) silently corrupts the index
    /// and, for non-384d models, yields a dimension mismatch. Every embedding
    /// path resolves the model through this helper instead of `EmbeddingModel::default()`.
    ///
    /// Fails fast if metadata is missing, names an unknown model, or records a
    /// dimension count that disagrees with the resolved model.
    pub(crate) fn resolve_embed_model(db_path: &Path) -> Result<(EmbeddingModel, usize)> {
        let model = EmbeddingModel::resolve_index(db_path)?;
        Ok((model, model.try_dimensions()?))
    }

    /// Perform incremental refresh using shared stores.
    ///
    /// This checks for changed/deleted files since last index and updates
    /// the index accordingly. Uses the shared stores to avoid lock conflicts.
    ///
    /// `embedding_pool` — when `Some`, embeddings are produced by the serve
    /// pool's service so the process-shared persistent cache is reused; a
    /// fresh `EmbeddingService` in the serve process would be refused by the
    /// process-global LMDB registry (the pool already holds the cache open)
    /// and silently degrade to cache-less re-embedding.
    ///
    /// `heartbeat` — when `Some`, fired once at start, before each slow phase,
    /// and once per batch. Callers tracking an `active_reindexes` marker pass
    /// a closure that renews it; without renewal a refresh running past
    /// `MAX_INDEXING_SECS` loses the marker and races the reaper/FSW.
    /// Acquire the heavy-job permit, publishing a `queued`-phase progress
    /// entry for the wait: the TUI and `index status` then show "waiting"
    /// instead of an active-looking indexer. Dropping the guard right after
    /// the grant unregisters the entry; the running pass's own `begin()`
    /// publishes the live one. Cancellation unregisters via the guard.
    /// `pub(crate)`: the serve's force-reindex build_index wait uses it too.
    pub(crate) async fn acquire_job_permit_publishing_queue(
        stores: &SharedStores,
        db_path: &Path,
        cancel_token: &CancellationToken,
    ) -> Result<Option<crate::limits::JobPermit>> {
        // Only label the wait when no live pass holds the entry: a same-repo
        // pass already embedding must not be relabeled as waiting by a second
        // pass queuing behind the gate (begin() would replace its entry).
        // `begin_if_absent` is the atomic check-and-insert — the lookup-then-
        // begin pair this replaced left a window where a concurrent publisher
        // could land between the two statements and leave the live pass
        // without visible progress for the rest of its run.
        let queued = crate::index::progress::begin_if_absent(db_path)
            .inspect(|guard| guard.set_phase(crate::index::progress::PHASE_QUEUED));
        let permit = match stores.acquire_job_permit_or_cancel(cancel_token).await {
            crate::limits::JobAcquire::Ready(permit) => permit,
            crate::limits::JobAcquire::Cancelled => {
                return Err(anyhow::anyhow!("indexing cancelled"));
            }
        };
        drop(queued);
        Ok(permit)
    }

    pub async fn perform_incremental_refresh_with_stores(
        codebase_path: &Path,
        db_path: &Path,
        stores: &SharedStores,
        cancel_token: &CancellationToken,
        embedding_pool: Option<&Arc<EmbeddingServicePool>>,
        heartbeat: Option<&IndexingHeartbeat>,
    ) -> Result<()> {
        // Serialise this whole refresh behind the process-wide heavy-job gate
        // (when one is attached): the permit is held across the file walk, the
        // chunk/embed batches and the final HNSW build, so at most
        // `CODESEARCH_INDEX_JOBS` repos do this at once. Queries never take it.
        // Cancellation-aware: a queued job that was cancelled aborts here and
        // drops its stores instead of parking for the holder's whole run.
        let _job_permit =
            Self::acquire_job_permit_publishing_queue(stores, db_path, cancel_token).await?;
        Self::perform_incremental_refresh_inner(
            codebase_path,
            db_path,
            stores,
            cancel_token,
            embedding_pool,
            heartbeat,
            FullIndexPass::Off,
        )
        .await
    }

    /// Gate-free body of [`Self::perform_incremental_refresh_with_stores`].
    ///
    /// Split out for `force_reindex_with_stores`, which holds the gate permit
    /// across the destructive clear phase as well and must call this directly:
    /// re-entering the public wrapper would re-acquire the gate and deadlock
    /// under `CODESEARCH_INDEX_JOBS=1`.
    async fn perform_incremental_refresh_inner(
        codebase_path: &Path,
        db_path: &Path,
        stores: &SharedStores,
        cancel_token: &CancellationToken,
        embedding_pool: Option<&Arc<EmbeddingServicePool>>,
        heartbeat: Option<&IndexingHeartbeat>,
        pass: FullIndexPass,
    ) -> Result<()> {
        use crate::cache::FileMetaStore;
        use crate::file::FileWalker;

        info!("🔄 Performing incremental refresh with shared stores...");
        let start = std::time::Instant::now();

        // Publish live progress for `index status` / the TUI info overlay.
        // The guard unregisters on every exit path (return, error, unwind).
        let progress = crate::index::progress::begin(db_path);

        // Bail out before reading/deriving anything if a cancellation already
        // arrived (e.g. remove_repo ran while this task was scheduled).
        Self::ensure_indexing_active(cancel_token)?;
        if let Some(hb) = heartbeat {
            hb();
        }

        // Read model name + dims (lenient) for the FileMetaStore. The strict,
        // fail-fast embedding-model resolution happens lazily below, only when
        // there are actually changed files to embed — a no-op refresh must not
        // require a resolvable model.
        let metadata_path = db_path.join("metadata.json");
        let (model_name, dimensions) = if metadata_path.exists() {
            let content = std::fs::read_to_string(&metadata_path)?;
            let json: serde_json::Value = serde_json::from_str(&content)?;
            let model = json
                .get("model_short_name")
                .and_then(|v| v.as_str())
                .unwrap_or("minilm-l6-q")
                .to_string();
            let dims = json
                .get("dimensions")
                .and_then(|v| v.as_u64())
                .unwrap_or(384) as usize;
            (model, dims)
        } else {
            return Err(anyhow::anyhow!("No metadata.json found in database"));
        };

        EmbeddingModel::validate_strategy(db_path)?;

        // Load FileMetaStore
        let mut file_meta_store = FileMetaStore::load_or_create(db_path, &model_name, dimensions)?;

        // B1 safety guard: if FileMetaStore is empty but VectorStore has chunks,
        // the metadata was lost/reset (model change, corrupt file, etc.).
        // Re-indexing without clearing would create duplicate chunks.
        if file_meta_store.is_empty() {
            let vs_chunks = {
                let vs = stores.vector_store.read().await;
                vs.stats().map(|s| s.total_chunks).unwrap_or(0)
            };
            if vs_chunks > 0 {
                warn!(
                    "⚠️  FileMetaStore is empty but VectorStore has {} chunks — \
                     clearing stores to prevent duplicates (metadata was likely lost/reset)",
                    vs_chunks
                );
                {
                    let mut vstore = stores.vector_store.write().await;
                    vstore.clear()?;
                }
                {
                    let mut fts = stores.fts_store.write().await;
                    fts.clear()?;
                }
            }
        }

        if super::key_migration::repair_legacy_index_shared(
            codebase_path,
            &mut file_meta_store,
            stores,
        )
        .await?
        {
            file_meta_store.save(db_path)?;
        }

        // An empty FileMetaStore means every file must embed: a brand-new or
        // wiped repo's first build is a full-index pass in everything but
        // name, so it takes the CPU twin like force rebuilds do. An existing
        // index keeps the duty-capped GPU embedder. First builds take the
        // default budget — the two-core desktop reserve, unless
        // CODESEARCH_FULL_INDEX_BOOST=1 promotes it; branch switches (the
        // other full-index moment) run all-cores at their own call site.
        let pass = if pass == FullIndexPass::Off && file_meta_store.is_empty() {
            FullIndexPass::Twin
        } else {
            pass
        };

        // Walk files.
        //
        // `FileWalker::walk()` is synchronous and I/O-heavy (recursive directory
        // traversal). Offload it to `spawn_blocking` so it does not block tokio
        // worker threads during warmup.
        let codebase = codebase_path.to_path_buf();
        let nested_roots = super::nested_registered_roots_for(codebase_path);
        let (files, _stats) = tokio::task::spawn_blocking(move || {
            FileWalker::new(codebase)
                .with_nested_roots(nested_roots)
                .walk()
        })
        .await
        .map_err(|e| anyhow::anyhow!("file walk task panicked: {}", e))??;

        // Find changed and deleted files
        let mut changed_files = Vec::new();
        let mut unchanged_count = 0;

        for file in &files {
            let key = crate::cache::storage_key(&file.path, codebase_path);
            let (needs_reindex, _old_chunk_ids) = file_meta_store.check_file(&file.path, &key)?;
            if needs_reindex {
                changed_files.push(file.clone());
                debug!("📝 File changed: {}", file.path.display());
            } else {
                unchanged_count += 1;
            }
        }

        // Find deleted files
        let deleted_files = file_meta_store.find_deleted_files(codebase_path);

        info!(
            "   Unchanged: {}, Changed: {}, Deleted: {}",
            unchanged_count,
            changed_files.len(),
            deleted_files.len()
        );
        progress.set_files_total(changed_files.len());

        // If no changes, we're done
        if changed_files.is_empty() && deleted_files.is_empty() {
            info!("✅ Index is up to date!");
            return Ok(());
        }

        // A cancellation that arrived during the file walk must abort BEFORE any
        // destructive store mutation below (stale-chunk deletion), so a
        // half-cleaned index is never left behind by a removed repo.
        Self::ensure_indexing_active(cancel_token)?;
        if let Some(hb) = heartbeat {
            hb();
        }

        // There is work to do. Resolve the embedding model NOW — before any
        // destructive store mutation below — so that a corrupt index (unknown
        // model / model-vs-dimension mismatch) fails fast with the index still
        // intact, rather than deleting stale chunks and then erroring before
        // re-embedding them. Fail-fast guarantees vectors are always produced
        // by the model the index was created with (never the hardcoded default).
        let (embed_model, _dims) = Self::resolve_embed_model(db_path)?;

        // Delete chunks for deleted files
        for (file_path, chunk_ids) in &deleted_files {
            if !chunk_ids.is_empty() {
                debug!("🗑️  Deleting {} chunks for: {}", chunk_ids.len(), file_path);

                // Delete from vector store
                {
                    let mut store = stores.vector_store.write().await;
                    store.delete_chunks(chunk_ids)?;
                }

                // Delete from FTS
                {
                    let mut fts_store = stores.fts_store.write().await;
                    for chunk_id in chunk_ids {
                        fts_store.delete_chunk(*chunk_id)?;
                    }
                }
            }
            file_meta_store.remove_file(file_path);
        }

        // Commit FTS deletions
        {
            let mut fts_store = stores.fts_store.write().await;
            fts_store.commit()?;
        }

        // Chunk changed files — in bounded batches, not one unbounded pass.
        //
        // A single incremental refresh may need to absorb a corpus delta of
        // any size (a normal edit touches a handful of files; a vendor sync
        // can drop thousands of new files at once). Reading+chunking+embedding
        // the ENTIRE delta into one in-memory Vec before writing anything out
        // is what OOM'd a 1 vCPU/2 GiB `codesearch-serve` container when a
        // vendor `docs` corpus roughly doubled (2509 -> 5666 files) in one
        // sync. Batching bounds peak memory to O(batch), not O(total delta),
        // so a delta of any size is now safe — it just takes longer, spread
        // across sequential batches. See `INCREMENTAL_REFRESH_BATCH_SIZE`.
        //
        // A batch is additionally cut short once its accumulated chunks reach
        // `CODESEARCH_MAX_CHUNKS_PER_BATCH` (when set): file count alone is a
        // poor memory proxy when a few files can produce tens of thousands of
        // chunks.
        if !changed_files.is_empty() {
            Self::index_files_in_batches(
                codebase_path,
                db_path,
                stores,
                &changed_files,
                &mut file_meta_store,
                embed_model,
                cancel_token,
                embedding_pool,
                heartbeat,
                pass,
            )
            .await?;
        }

        // Save file metadata
        file_meta_store.save(db_path)?;

        // Track changes for dashboard/TUI
        let total_changes = (changed_files.len() + deleted_files.len()) as u64;
        if total_changes > 0 {
            stores
                .changes_count
                .fetch_add(total_changes, std::sync::atomic::Ordering::Relaxed);
        }

        let elapsed = start.elapsed();
        info!(
            "✅ Incremental refresh completed in {:.2}s",
            elapsed.as_secs_f64()
        );

        {
            if let Err(e) = crate::vectordb::merge_metadata_atomic(db_path, |obj| {
                embed_model.write_metadata_fields(obj);
            }) {
                warn!("metadata.json model write warning: {}", e);
            }

            let vs = stores.vector_store.read().await;
            if let Ok(stats) = vs.stats() {
                super::update_metadata_stats(db_path, stats.total_chunks, stats.total_files);
            }
        }

        Ok(())
    }

    /// Chunk + embed + publish `changed_files` in bounded batches — the ONE
    /// indexing mechanism, shared by the serve refresh pass, the FSW event
    /// batch and the branch refresh. The former per-file path
    /// (`index_single_file`: embed + meta load/save + vector insert + HNSW
    /// build + FTS commit per FILE) did all O(repo-size) work per file.
    ///
    /// Per batch: one spawn_blocking chunk+embed pass (bounded by file count
    /// and the chunk cap), stale-chunk deletion for the batch's files, one
    /// vector insert, one FTS commit, one `FileMetaStore` update + save.
    /// `build_index` runs once after the last batch (per batch for remote
    /// models — a remote failure can end the pass between batches).
    ///
    /// Caller holds the job permit and has already resolved `embed_model`.
    /// A file whose read fails is warned and skipped (its meta entry stays —
    /// the next pass reprocesses it). A publish failure rolls the batch's
    /// fresh vector ids back; `file_meta` still names the previous
    /// generation, so the next pass heals cleanly. Returns chunks indexed.
    #[allow(clippy::too_many_arguments)]
    async fn index_files_in_batches(
        codebase_path: &Path,
        db_path: &Path,
        stores: &SharedStores,
        changed_files: &[crate::file::FileInfo],
        file_meta_store: &mut crate::cache::FileMetaStore,
        embed_model: EmbeddingModel,
        cancel_token: &CancellationToken,
        embedding_pool: Option<&Arc<EmbeddingServicePool>>,
        heartbeat: Option<&IndexingHeartbeat>,
        pass: FullIndexPass,
    ) -> Result<usize> {
        use crate::chunker::SemanticChunker;
        use crate::embed::EmbeddingService;

        if changed_files.is_empty() {
            return Ok(0);
        }

        // Resolve the full-index core budget before any work: the env parse
        // is fallible (fail-fast on a typo), and a pass must not discover
        // that halfway through its first batch.
        let pass = resolve_pass_budget(pass, crate::limits::full_index_boost()?);

        // Attach to the live progress registry. The refresh pass registered
        // the entry (and owns its lifecycle); the FSW-batch and branch-refresh
        // paths call this directly, so fall back to an owned entry spanning
        // this call. Chunk totals are unknown until each batch has chunked.
        // The loop is panic-free and clobber-free: attach to a live entry,
        // else claim one atomically (`begin_if_absent`), and when a
        // concurrent publisher's entry vanishes between those two steps
        // (its pass ended), simply retry — never an unconditional begin,
        // which would clobber a pass that just published.
        let _owned_guard: Option<crate::index::progress::IndexProgressGuard>;
        let progress = loop {
            if let Some(p) = crate::index::progress::lookup(db_path) {
                _owned_guard = None;
                break p;
            }
            if let Some(g) = crate::index::progress::begin_if_absent(db_path) {
                let handle = g.handle();
                _owned_guard = Some(g);
                break handle;
            }
        };
        progress.set_phase(crate::index::progress::PHASE_EMBEDDING);
        progress.set_files_total(changed_files.len());

        let batch_size = std::env::var(crate::constants::INCREMENTAL_REFRESH_BATCH_SIZE_ENV)
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(crate::constants::INCREMENTAL_REFRESH_BATCH_SIZE);
        let max_chunks = crate::limits::max_chunks_per_batch();
        let embed_pause = crate::limits::embed_pause();
        // Upper-bound estimate for the log line; the chunk cap can split
        // this into more batches than the file count alone implies.
        let estimated_batches = changed_files.len().div_ceil(batch_size);
        info!(
            "🔄 Processing {} changed files in ~{} batch(es) of up to {} file(s) each \
                 (chunk cap per batch: {})...",
            changed_files.len(),
            estimated_batches,
            batch_size,
            if max_chunks == 0 {
                "none".to_string()
            } else {
                max_chunks.to_string()
            }
        );

        let cache_dir = crate::constants::get_global_models_cache_dir()?;
        let mut total_indexed = 0usize;
        let mut cursor = 0usize;
        let mut batch_idx = 0usize;
        // Set once any batch of THIS pass ran boosted (a consumed hot-switch
        // request); drives the end-of-pass `boost_clear` below.
        let mut observed_boost = false;

        while cursor < changed_files.len() {
            let take = (changed_files.len() - cursor).min(batch_size);
            let files_for_embed = changed_files[cursor..cursor + take].to_vec();
            // Abort between batches if the repo was removed mid-index.
            Self::ensure_indexing_active(cancel_token)?;
            // A batch of a large delta can run for minutes — renew the
            // caller's indexing marker so it survives past the stale
            // threshold while real progress is being made.
            if let Some(hb) = heartbeat {
                hb();
            }

            // Read + chunk + embed is synchronous, CPU/I/O-heavy work
            // (file reads, tree-sitter parsing, fastembed/ONNX inference that
            // saturates all cores). Offload the whole block to `spawn_blocking`
            // so it never runs on a tokio worker thread. The `EmbeddingService`
            // and `SemanticChunker` are built inside the closure because they
            // are not needed on the async side and may not be `Send`.
            //
            // The closure consumes as many of the offered files as fit the
            // chunk cap (always at least one, so every iteration makes
            // progress) and reports how many it took, so the outer loop's
            // bookkeeping covers exactly the files that were processed.
            let cache_dir_for_batch = cache_dir.clone();
            let root_for_batch = codebase_path.to_path_buf();
            // Clone the token into the blocking closure so a cancel arriving
            // DURING the (long, core-saturating) embed pass is observed
            // per-file, not only once the whole batch returns.
            let batch_cancel = cancel_token.clone();
            // Hot-switch seam: checked per batch, so a boost request pressed
            // mid-rebuild lands within one batch — the remaining embed work
            // moves to the all-cores CPU twin instead of restarting the pass.
            let pass_now = effective_pass(pass, db_path);
            if pass_now == FullIndexPass::TwinBoosted {
                observed_boost = true;
            }
            let embed_source = embed_service_choice(embedding_pool, pass_now);
            // Device tag for the live progress line ([GPU]/[CPU]/[CPU·boost]):
            // decided per batch from the same arm that embeds, so a
            // hot-switch flips the tag together with the placement.
            let device = match &embed_source {
                EmbeddingSource::Pool(_) => {
                    if crate::embed::embedder_on_gpu() {
                        crate::index::progress::DEVICE_GPU
                    } else {
                        crate::index::progress::DEVICE_CPU
                    }
                }
                EmbeddingSource::CpuFull { boost, .. } => {
                    if *boost {
                        crate::index::progress::DEVICE_CPU_BOOSTED
                    } else {
                        crate::index::progress::DEVICE_CPU
                    }
                }
                // A fresh service's placement is decided at its own init —
                // not cheaply knowable here; the line renders without a tag.
                EmbeddingSource::Fresh => crate::index::progress::DEVICE_UNKNOWN,
            };
            progress.set_device(device);
            let (embedded_chunks, consumed, skipped_keys) = tokio::task::spawn_blocking(
                move || -> Result<(Vec<crate::embed::EmbeddedChunk>, usize, Vec<String>)> {
                    let mut chunker = SemanticChunker::new(100, 2000, 10);
                    let mut all_chunks = Vec::new();
                    let mut consumed = 0usize;
                    let mut skipped_keys = Vec::new();

                    for file in &files_for_embed {
                        // Stop once this batch has reached its chunk budget.
                        // `consumed > 0` guarantees at least one file per
                        // iteration even if that one file alone exceeds the
                        // cap, so the outer loop always advances.
                        if chunk_cap_reached(consumed, all_chunks.len(), max_chunks) {
                            break;
                        }
                        // Mid-embed cancellation point: abort inside the
                        // spawn_blocking task so we stop reading/chunking/
                        // embedding further files in this batch promptly.
                        if batch_cancel.is_cancelled() {
                            return Err(anyhow::anyhow!("indexing cancelled"));
                        }
                        // Count the file before the read: a read failure
                        // still advances the outer cursor, so the loop can
                        // never stall on an unreadable file.
                        consumed += 1;
                        let content = match std::fs::read_to_string(&file.path) {
                            Ok(c) => c,
                            // One unreadable file must not fail the whole
                            // batch: warn + skip, its meta entry stays so
                            // the next pass reprocesses it.
                            Err(error) => {
                                skipped_keys
                                    .push(crate::cache::storage_key(&file.path, &root_for_batch));
                                warn!("⚠️  Failed to read {}: {error}", file.path.display());
                                continue;
                            }
                        };
                        // Chunk under the project-relative storage key so
                        // chunk metadata stays machine-portable.
                        let rel = std::path::PathBuf::from(crate::cache::storage_key(
                            &file.path,
                            &root_for_batch,
                        ));
                        let chunks = chunker.chunk_semantic(file.language, &rel, &content)?;
                        all_chunks.extend(chunks);
                    }

                    if all_chunks.is_empty() {
                        return Ok((Vec::new(), consumed, skipped_keys));
                    }

                    // Serve process: the pool already holds the persistent
                    // cache's LMDB env open — a fresh `EmbeddingService`
                    // here is refused by the process-global registry and
                    // would re-embed everything without cache.
                    //
                    // `embed_chunks_yielding` holds the per-model lock for
                    // one ONNX mini-batch at a time (plus the configured
                    // pause), so an interactive query embedding is not stuck
                    // behind this whole file batch.
                    let embedded = match embed_source {
                        EmbeddingSource::Pool(pool) => {
                            pool.embed_chunks_yielding(embed_model, all_chunks, embed_pause)?
                        }
                        EmbeddingSource::CpuFull { pool, boost } => {
                            // Full-power CPU rebuild: no pause, no GPU duty —
                            // the twin exists to use the whole machine. A
                            // boosted pass skips the two-core reserve too.
                            pool.embed_chunks_full_index(embed_model, all_chunks, boost)?
                        }
                        EmbeddingSource::Fresh => {
                            let mut embedding_service = EmbeddingService::with_cache_dir(
                                embed_model,
                                Some(cache_dir_for_batch.as_path()),
                            )?;
                            embedding_service.embed_chunks(all_chunks)?
                        }
                    };
                    Ok((embedded, consumed, skipped_keys))
                },
            )
            .await
            .map_err(|e| {
                anyhow::anyhow!("chunk+embed task panicked (batch {}): {}", batch_idx + 1, e)
            })??;

            // The closure always consumes at least one file; guard the
            // cursor arithmetic against a future regression that would
            // otherwise spin forever.
            debug_assert!(consumed > 0, "refresh batch made no progress");
            let file_batch = &changed_files[cursor..cursor + consumed];
            cursor += consumed;
            batch_idx += 1;
            // Both counters advance only after the batch's embed returned:
            // counting files at read time showed 100% while the last (slowest)
            // batch was still embedding, so the clock kept ticking on a
            // "finished" pass for minutes.
            progress.add_chunks(embedded_chunks.len());
            progress.advance_files(consumed);

            // A cancel arriving after embed completed but before we commit
            // the batch to the stores must skip the insert + the final
            // build_index, so a removed repo never receives fresh data.
            Self::ensure_indexing_active(cancel_token)?;

            // Delete old chunks for changed files. Files the read step
            // skipped (unreadable) are left alone entirely: their meta must
            // stay untouched, and stats on them can fail (a directory
            // read EISDIRs on Linux, where get_mtime's second granularity
            // hid this flake before).
            let skipped: std::collections::HashSet<&str> =
                skipped_keys.iter().map(|s| s.as_str()).collect();
            for file in file_batch {
                let key = crate::cache::storage_key(&file.path, codebase_path);
                if skipped.contains(key.as_str()) {
                    continue;
                }
                let (_, old_chunk_ids) = file_meta_store.check_file(&file.path, &key)?;
                if !old_chunk_ids.is_empty() {
                    debug!(
                        "🔄 Deleting {} old chunks for: {}",
                        old_chunk_ids.len(),
                        file.path.display()
                    );

                    // Delete from vector store
                    {
                        let mut store = stores.vector_store.write().await;
                        store.delete_chunks(&old_chunk_ids)?;
                    }

                    // Delete from FTS
                    {
                        let mut fts_store = stores.fts_store.write().await;
                        for chunk_id in &old_chunk_ids {
                            fts_store.delete_chunk(*chunk_id)?;
                        }
                    }
                }
            }

            if !embedded_chunks.is_empty() {
                info!(
                    "📦 Batch {}: embedding {} chunks with model {}...",
                    batch_idx,
                    embedded_chunks.len(),
                    embed_model.short_name()
                );

                // Insert into vector store + FTS add + commit — ONE commit
                // per batch. `build_index()` (HNSW graph construction) is
                // deliberately deferred until ALL batches are inserted —
                // it rebuilds the whole graph from current storage, so
                // doing it once at the end avoids O(batches) redundant
                // rebuilds. Any publish failure rolls the batch's fresh
                // vector ids back: file_meta never named them, so the
                // orphans cannot outlive this call.
                let chunk_ids = Self::publish_embedded_batch(stores, &embedded_chunks).await?;

                // Update file metadata for this batch's files.
                // Group chunks by file path (normalize for consistent lookup)
                let mut chunks_by_file: std::collections::HashMap<String, Vec<u32>> =
                    std::collections::HashMap::new();
                for (chunk, chunk_id) in embedded_chunks.iter().zip(chunk_ids.iter()) {
                    chunks_by_file
                        .entry(normalize_path_str(&chunk.chunk.path))
                        .or_default()
                        .push(*chunk_id);
                }

                for file in file_batch {
                    let path_str = crate::cache::storage_key(&file.path, codebase_path);
                    if skipped_keys.contains(&path_str) {
                        continue;
                    }
                    if let Some(ids) = chunks_by_file.get(&path_str) {
                        file_meta_store.update_file(&file.path, &path_str, ids.clone())?;
                    } else {
                        // File was processed but produced 0 chunks (e.g. minified JS,
                        // empty file). Track it with empty chunk list so it is not
                        // re-processed on every run and doctor doesn't flag it.
                        file_meta_store.update_file(&file.path, &path_str, vec![])?;
                    }
                }

                total_indexed += embedded_chunks.len();
            } else {
                // ALL files in this batch produced 0 chunks — still track
                // them so they are not flagged as unindexed on every
                // subsequent run.
                for file in file_batch {
                    let key = crate::cache::storage_key(&file.path, codebase_path);
                    if skipped_keys.contains(&key) {
                        continue;
                    }
                    file_meta_store.update_file(&file.path, &key, vec![])?;
                }
            }

            // Persist per batch: vector and FTS already commit per batch,
            // so the meta must follow or a crash/restart mid-pass leaves
            // meta empty while chunks exist — the next open then wipes
            // the whole store (the B1 guard) and re-embeds everything.
            file_meta_store.save(db_path)?;
            // Remote failures can end the pass at any batch; completed files
            // must remain searchable even when the next request fails.
            if embed_model == EmbeddingModel::ActiveRemote {
                stores.vector_store.write().await.build_index()?;
            }
        }

        // The pass that observed a boost request consumes it: the request
        // never outlives the pass it upgraded. An error-exit skips this
        // clear — the next pass would then consume it, at worst one small
        // batch at full power, never a surprise restart.
        if observed_boost {
            boost_clear(db_path);
        }

        // Build the HNSW index once, after every batch has been inserted.
        if total_indexed > 0 {
            progress.set_phase(crate::index::progress::PHASE_FINALIZING);
            // Don't rebuild the graph for a repo that was removed mid-index.
            Self::ensure_indexing_active(cancel_token)?;
            let vector_store = Arc::clone(&stores.vector_store);
            tokio::task::spawn_blocking(move || {
                let mut store = vector_store.blocking_write();
                store.build_index()
            })
            .await
            .map_err(|e| anyhow::anyhow!("build_index task panicked: {}", e))??;
        }

        info!(
            "✅ Indexed {} chunks across {} batch(es)",
            total_indexed, batch_idx
        );

        Ok(total_indexed)
    }

    /// One batch's store publish: vector insert, FTS add + commit. On any
    /// failure the batch's fresh vector ids are rolled back (they were never
    /// recorded in `file_meta`, so no later pass could find them); the caller
    /// redrives the whole pass or the next pass heals cleanly.
    async fn publish_embedded_batch(
        stores: &SharedStores,
        embedded_chunks: &[crate::embed::EmbeddedChunk],
    ) -> Result<Vec<u32>> {
        let chunk_ids = {
            let mut store = stores.vector_store.write().await;
            store.insert_chunks_with_ids(embedded_chunks.to_vec())?
        };

        let fts_result: Result<()> = {
            let mut fts_store = stores.fts_store.write().await;
            for (chunk, chunk_id) in embedded_chunks.iter().zip(chunk_ids.iter()) {
                let path_str = chunk.chunk.path.to_string();
                let signature = chunk.chunk.signature.as_deref();
                let kind = format!("{:?}", chunk.chunk.kind);
                fts_store.add_chunk(
                    *chunk_id,
                    &chunk.chunk.content,
                    &path_str,
                    signature,
                    &kind,
                )?;
            }
            fts_store.commit()?;
            Ok(())
        };

        if let Err(e) = fts_result {
            Self::rollback_vector_insert(stores, &chunk_ids).await;
            return Err(e);
        }

        Ok(chunk_ids)
    }

    /// Force a full reindex using the already-open stores.
    ///
    /// Instead of closing and deleting the LMDB database (which fails on Windows
    /// when another process holds the memory-mapped file), this:
    /// 1. Clears all data from VectorStore, FtsStore, and FileMetaStore in-place
    /// 2. Reindexes every file from scratch using the existing store handles
    ///
    /// No files are deleted, so there is no OS error 32 (file in use).
    ///
    /// A failure of the transient Windows FTS commit race (an indexer holds
    /// a freshly created Tantivy segment file while the commit opens it —
    /// os error 5/32/33) redrives the WHOLE pass, backing off 5s then 20s:
    /// a full pass is idempotent (clear + rebuild), while a commit retry on
    /// the same writer is never safe (a half-joined pipeline must not be
    /// recommitted — see `FtsStore::commit_once`). Field incidents died on
    /// a single 5s redrive while the AV still held the file; the second,
    /// longer backoff covers that window.
    /// `boost` picks the rebuild's core budget: `true` claims all cores (the
    /// `b` key's explicit override, never demoted); `false` takes the default
    /// full-index budget — the two-core desktop reserve, unless
    /// `CODESEARCH_FULL_INDEX_BOOST=1` promotes it to all cores. See
    /// [`FullIndexPass`] and [`resolve_pass_budget`].
    pub async fn force_reindex_with_stores(
        codebase_path: &Path,
        db_path: &Path,
        stores: &SharedStores,
        model_override: Option<EmbeddingModel>,
        cancel_token: &CancellationToken,
        embedding_pool: Option<&Arc<EmbeddingServicePool>>,
        boost: bool,
    ) -> Result<()> {
        Self::retry_on_transient_fts(&Self::FTS_TRANSIENT_BACKOFFS, || async {
            Self::force_reindex_with_stores_once(
                codebase_path,
                db_path,
                stores,
                model_override,
                cancel_token,
                embedding_pool,
                boost,
            )
            .await
        })
        .await
    }

    /// Redrive `attempt` on the transient Windows FTS commit race, one extra
    /// pass per entry in `backoffs`. Any other error (and a transient failure
    /// that outlives the last backoff) is returned untouched — bounded, never
    /// a loop.
    pub(crate) async fn retry_on_transient_fts<T, Fut, F>(
        backoffs: &[std::time::Duration],
        mut attempt: F,
    ) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        for backoff in backoffs {
            match attempt().await {
                Ok(v) => return Ok(v),
                Err(e)
                    if crate::fts::FtsStore::is_transient_fts_commit_error(&format!("{e:#}")) =>
                {
                    warn!(
                        "Transient FTS commit failure ({e:#}) — redriving the full pass in {}s",
                        backoff.as_secs().max(1)
                    );
                    tokio::time::sleep(*backoff).await;
                }
                Err(e) => return Err(e),
            }
        }
        attempt().await
    }

    /// Backoffs for the transient Windows FTS commit race redrive: one extra
    /// full pass per entry, then a final attempt. Shared by force reindex and
    /// the per-file incremental paths so they cannot drift apart.
    const FTS_TRANSIENT_BACKOFFS: [std::time::Duration; 2] = [
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(20),
    ];

    async fn force_reindex_with_stores_once(
        codebase_path: &Path,
        db_path: &Path,
        stores: &SharedStores,
        model_override: Option<EmbeddingModel>,
        cancel_token: &CancellationToken,
        embedding_pool: Option<&Arc<EmbeddingServicePool>>,
        boost: bool,
    ) -> Result<()> {
        use crate::cache::FileMetaStore;
        use anyhow::Context;

        info!("🔄 Force reindex: clearing all store data in-place...");

        // Bail before clearing any store data if the repo was already removed.
        Self::ensure_indexing_active(cancel_token)?;

        // Hold the process-wide heavy-job gate across the destructive clear AND
        // the full reindex. The nested call goes to the gate-free inner body so
        // the permit is not re-acquired (which would deadlock under
        // `CODESEARCH_INDEX_JOBS=1`). The wait is cancellation-aware so a repo
        // removed while queued aborts before the destructive clear.
        let _job_permit =
            Self::acquire_job_permit_publishing_queue(stores, db_path, cancel_token).await?;
        // Re-check after the (possibly long) wait: a cancellation that landed
        // while queued must not start the clear, and the stores are still
        // intact at this point.
        Self::ensure_indexing_active(cancel_token)?;

        // ── Step 0: Read and preserve metadata BEFORE clearing anything ──
        // This is defensive: the DB may be incomplete (no metadata.json at all),
        // or clear() may indirectly remove it. We preserve model info so we can
        // write it back before the reindex starts.
        let metadata_path = db_path.join("metadata.json");
        let mut preserved_metadata: serde_json::Value = if metadata_path.exists() {
            let content = std::fs::read_to_string(&metadata_path)
                .with_context(|| format!("Failed to read {}", metadata_path.display()))?;
            serde_json::from_str(&content)
                .with_context(|| format!("Failed to parse {}", metadata_path.display()))?
        } else {
            warn!(
                "⚠️  No metadata.json found in {} — using defaults for force reindex",
                db_path.display()
            );
            serde_json::json!({
                "model_short_name": "minilm-l6-q",
                "model_name": "all-MiniLM-L6-v2-q",
                "dimensions": 384,
            })
        };

        let recorded_provider = preserved_metadata
            .get("embedding_provider")
            .and_then(|value| value.as_str())
            .unwrap_or("fastembed");
        let strategy_changed =
            (recorded_provider == "openai") != crate::embed::active_config().remote();
        let model_override = model_override.or_else(|| {
            (strategy_changed || crate::embed::active_config().remote())
                .then(EmbeddingModel::default)
        });
        if let Some(model) = model_override {
            model.try_dimensions()?;
        }
        // Apply model override if provided (e.g. from `index add --model`)
        if let Some(ref mt) = model_override {
            if let Some(obj) = preserved_metadata.as_object_mut() {
                mt.write_metadata_fields(obj);
            }
            info!(
                "📝 Model override applied: {} ({} dims)",
                mt.short_name(),
                mt.dimensions()
            );
        }

        // If the metadata.json that already exists lacks model fields, stamp the
        // default model. This is the fix for the "model: unknown" worktree bug:
        // when a repo is registered via `POST /repos` (the git-hook path), the
        // store is opened first and `ensure_schema_version` pre-creates a
        // metadata.json containing only `schema_version`. That defeats the
        // `else` branch above (which only stamps a default when the whole file is
        // absent), so without this guard the index is left with no
        // `model_short_name` — every reader then shows `model: unknown`.
        // Only runs when no explicit
        // override was given (the override block above already populated these).
        if preserved_metadata.get("model_short_name").is_none() {
            let default_model = EmbeddingModel::default();
            if let Some(obj) = preserved_metadata.as_object_mut() {
                default_model.write_metadata_fields(obj);
            }
            info!(
                "📝 metadata.json had no model_short_name (pre-created by schema-version bootstrap) — stamping default model {} ({} dims)",
                default_model.short_name(),
                default_model.dimensions()
            );
        }
        let model_name = preserved_metadata
            .get("model_short_name")
            .and_then(|v| v.as_str())
            .unwrap_or("minilm-l6-q")
            .to_string();
        let dimensions = preserved_metadata
            .get("dimensions")
            .and_then(|v| v.as_u64())
            .unwrap_or(384) as usize;

        // ── Step 1: Clear vector store (LMDB databases) ──
        {
            let mut vstore = stores.vector_store.write().await;
            vstore.clear()?;
        }

        // ── Step 2: Clear full-text search store (Tantivy index) ──
        {
            let mut fts = stores.fts_store.write().await;
            fts.clear()?;
        }

        // ── Step 3: Clear file metadata so every file is treated as new ──
        {
            let mut file_meta = FileMetaStore::load_or_create(db_path, &model_name, dimensions)?;
            file_meta.clear();
            file_meta.save(db_path)?;
        }

        // ── Step 4: Ensure metadata.json exists before reindex ──
        // perform_incremental_refresh_with_stores() hard-fails without it.
        // Write back the preserved metadata (with updated timestamp) via the
        // atomic read-modify-write helper so a crash here can never leave a
        // truncated/partial metadata.json (the failure mode the atomic writer
        // exists to prevent).
        {
            let indexed_at = serde_json::Value::String(chrono::Utc::now().to_rfc3339());
            let preserved = preserved_metadata.clone();
            crate::vectordb::merge_metadata_atomic(db_path, move |obj| {
                if let Some(src) = preserved.as_object() {
                    for (k, v) in src {
                        obj.insert(k.clone(), v.clone());
                    }
                }
                obj.insert("indexed_at".to_string(), indexed_at);
            })
            .with_context(|| format!("Failed to write {}", metadata_path.display()))?;
        }

        info!("✅ Stores cleared, metadata preserved. Starting full reindex...");

        // ── Step 5: Reindex — all files treated as "changed" since metadata is empty ──
        // Full-index pass: every file embeds, so the pass runs on the CPU
        // twin at full power instead of the duty-capped GPU embedder.
        // `boost` decides whether the twin keeps its two-core desktop
        // reserve or claims all cores.
        Self::perform_incremental_refresh_inner(
            codebase_path,
            db_path,
            stores,
            cancel_token,
            embedding_pool,
            None,
            if boost {
                FullIndexPass::TwinBoosted
            } else {
                FullIndexPass::Twin
            },
        )
        .await
    }

    /// Start the file system watcher (begin collecting events) without starting the processing loop.
    ///
    /// Call this BEFORE a long-running operation (like incremental refresh) to capture
    /// file changes that happen during that operation. Then call `start_file_watcher()`
    /// afterwards to begin processing the buffered events.
    /// Pre-start the watcher so events during the initial refresh are not
    /// lost. Routes through the same cancellable off-worker helper the FSW
    /// task uses, so a stuck start cannot pin the caller — this is the
    /// primary start site for all three FSW spawn paths (todo #330).
    pub async fn start_watching(&self, cancel_token: &CancellationToken) -> Result<()> {
        // Diagnostic so a slow watcher start is visible before it wedges
        // anything downstream (todo #330).
        let label = self.codebase_path.display().to_string();
        info!(
            "👀 Pre-starting file watcher for '{}' ({})",
            self.codebase_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| label.clone()),
            label
        );
        let res = Self::start_watcher_cancellable(
            self.watcher.clone(),
            DEFAULT_FSW_DEBOUNCE_MS,
            cancel_token,
            &label,
        )
        .await;
        if res.is_ok() {
            info!("👀 File watcher pre-started (collecting events)");
        }
        res
    }

    /// Spawn the per-repo symbol-rebuild runner (at most one alive — the
    /// queue's runner slot gates spawning). Loop body: take the rebuild
    /// guard, snapshot+clear the pending queue, execute the pass, re-check —
    /// so a flush landing mid-rebuild coalesces into exactly one extra pass
    /// with the merged sets instead of queueing duplicate rebuild work
    /// behind the guard (todo #272).
    #[allow(clippy::too_many_arguments)]
    fn spawn_symbol_rebuild_runner(
        symbol_registry: Arc<SymbolIndexerRegistry>,
        repo_path: PathBuf,
        db_path: PathBuf,
        repo_label: String,
        csharp_notifier: Option<CSharpRebuildNotifier>,
        indexing_cb: Option<IndexingStatusCallback>,
        cancel_token: CancellationToken,
        rebuild_guard: Arc<std::sync::Mutex<()>>,
        queue: Arc<std::sync::Mutex<SymbolRebuildQueue>>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::task::spawn_blocking(move || loop {
            // Two rebuilds on one LMDB db must not overlap: the guard is held
            // across snapshot + execution so a queued pass never interleaves.
            let _rebuild_guard = rebuild_guard.lock().unwrap_or_else(|p| p.into_inner());
            let pass = {
                let mut q = queue.lock().unwrap_or_else(|p| p.into_inner());
                q.take_pass()
            };
            let Some(pass) = pass else {
                // take_pass released the runner slot under the queue lock; a
                // flush after this point sees the free slot and spawns a
                // fresh runner.
                debug!(
                    "🔬 [{}] symbol rebuild runner exiting: queue empty",
                    repo_label
                );
                return;
            };
            Self::execute_symbol_rebuild_pass(
                &pass,
                &symbol_registry,
                &repo_path,
                &db_path,
                &repo_label,
                csharp_notifier.as_ref(),
                &indexing_cb,
                &cancel_token,
            );
            // The guard drops with the iteration; the loop re-checks the
            // queue so work merged mid-pass runs as exactly one more pass.
        })
    }

    /// Execute one [`RebuildPass`] — the per-language bodies moved verbatim
    /// from the former per-flush tasks (same skip checks, log wording and
    /// notifier windows). An incremental pass runs the C# per-`.csproj`
    /// groups and the TypeScript full rebuild for whichever language the
    /// queue held sets for; a FULL pass is either the branch-change shape
    /// (both languages under one "Indexing" window, bounded by cancellation
    /// checks) or the restore shape (C# only — restore state is C#-specific).
    #[allow(clippy::too_many_arguments)]
    fn execute_symbol_rebuild_pass(
        pass: &RebuildPass,
        symbol_registry: &SymbolIndexerRegistry,
        repo_path: &Path,
        db_path: &Path,
        repo_label: &str,
        csharp_notifier: Option<&CSharpRebuildNotifier>,
        indexing_cb: &Option<IndexingStatusCallback>,
        cancel_token: &CancellationToken,
    ) {
        match pass {
            RebuildPass::Full { branch: true } => {
                // Resolve applicable + available indexers up front so we only
                // toggle the "Indexing" label when there is real work to do.
                let csharp = symbol_registry
                    .get(LANG_CSHARP)
                    .filter(|i| i.applies_to(repo_path) && i.is_available());
                let typescript = symbol_registry
                    .get(LANG_TYPESCRIPT)
                    .filter(|i| i.applies_to(repo_path) && i.is_available());

                if csharp.is_none() && typescript.is_none() {
                    // Nothing to rebuild — don't flash the TUI or touch status.
                    return;
                }

                if let Some(ref cb) = indexing_cb {
                    cb(true);
                }

                // Check-before-start bounds each language's rebuild: a single
                // `indexer.rebuild()` call can't be interrupted mid-run (the
                // 35–84s scip-csharp invocation), but we skip languages whose
                // rebuild hadn't begun yet once cancellation lands.
                if let Some(indexer) = csharp {
                    if cancel_token.is_cancelled() {
                        info!(
                            "🛑 [{}] symbol rebuild cancelled before C# rebuild",
                            repo_label
                        );
                    } else {
                        // C# drives the serve-side status indicator: Started
                        // now, terminal signal inside run_full_rebuild_logged.
                        if let Some(n) = csharp_notifier {
                            n(SymbolRebuildSignal::Started);
                        }
                        Self::run_full_rebuild_logged(
                            indexer,
                            repo_path,
                            db_path,
                            repo_label,
                            "C#",
                            csharp_notifier,
                        );
                    }
                }

                if let Some(indexer) = typescript {
                    if cancel_token.is_cancelled() {
                        info!(
                            "🛑 [{}] symbol rebuild cancelled before TypeScript rebuild",
                            repo_label
                        );
                    } else {
                        // The TypeScript path has no serve-side status notifier
                        // yet, so only the general "Indexing" label reflects it.
                        Self::run_full_rebuild_logged(
                            indexer,
                            repo_path,
                            db_path,
                            repo_label,
                            "TypeScript",
                            None,
                        );
                    }
                }

                if let Some(ref cb) = indexing_cb {
                    cb(false);
                }
            }
            RebuildPass::Full { branch: false } => {
                // Restore-input FULL: a changed/deleted restore input
                // invalidates restore state for EVERY C# project at once, so
                // the flush is a FULL solution rebuild — a per-project
                // incremental would index mid-restore against stale assets
                // (issue #225). The helper's own gate refuses to index while
                // the triggered restore is still running; rebuild()'s retry
                // loop waits it out. TypeScript is not touched: restore state
                // is C#-specific.
                if let Some(indexer) = symbol_registry.get(LANG_CSHARP) {
                    if !indexer.applies_to(repo_path) {
                        info!(
                            "🔬 [{}] symbol rebuild skipped: not applicable (no .sln)",
                            repo_label
                        );
                    } else if !indexer.is_available() {
                        info!(
                            "🔬 [{}] symbol rebuild skipped: helper not available",
                            repo_label
                        );
                    } else {
                        if let Some(ref cb) = indexing_cb {
                            cb(true);
                        }
                        if let Some(n) = csharp_notifier {
                            n(SymbolRebuildSignal::Started);
                        }
                        Self::run_full_rebuild_logged(
                            indexer,
                            repo_path,
                            db_path,
                            repo_label,
                            "C#",
                            csharp_notifier,
                        );
                        // Clear "Indexing" regardless of outcome
                        if let Some(ref cb) = indexing_cb {
                            cb(false);
                        }
                    }
                }
            }
            RebuildPass::Incremental {
                cs_modified,
                cs_deleted,
                ts_modified,
                ts_deleted,
                rs_modified,
                rs_deleted,
                rs_reload,
            } => {
                // C# per-.csproj incremental (moved verbatim from the former
                // per-flush task).
                if !cs_modified.is_empty() || !cs_deleted.is_empty() {
                    if let Some(indexer) = symbol_registry.get(LANG_CSHARP) {
                        if !indexer.applies_to(repo_path) {
                            info!(
                                "🔬 [{}] symbol rebuild skipped: not applicable (no .sln)",
                                repo_label
                            );
                        } else if !indexer.is_available() {
                            info!(
                                "🔬 [{}] symbol rebuild skipped: helper not available",
                                repo_label
                            );
                        } else {
                            // Signal "Indexing" to the TUI now that we know a
                            // real SCIP rebuild will actually run. This toggles
                            // both the general repo-state label (indexing_cb →
                            // active_reindexes) and the C#-specific indicator
                            // (notifier → Indexing).
                            if let Some(ref cb) = indexing_cb {
                                cb(true);
                            }
                            if let Some(n) = csharp_notifier {
                                n(SymbolRebuildSignal::Started);
                            }

                            // Group modified files by their containing .csproj
                            // so we can index per project. Each group triggers a
                            // separate incremental rebuild with --filter-project,
                            // which is much faster than rebuilding the entire
                            // solution.
                            //
                            // Deleted files are passed to every group as `deleted`
                            // so that their stale LMDB entries are purged
                            // regardless of which project they belonged to (we
                            // can't discover their csproj — they're gone).
                            let mut groups: std::collections::HashMap<PathBuf, Vec<PathBuf>> =
                                std::collections::HashMap::new();
                            let mut ungrouped: Vec<PathBuf> = Vec::new();

                            for file in cs_modified {
                                if let Some(csproj) = crate::symbols::csharp::
                                    CSharpSymbolIndexer::find_csproj_for_file(repo_path, file)
                                {
                                    groups.entry(csproj).or_default().push(file.clone());
                                } else {
                                    ungrouped.push(file.clone());
                                }
                            }

                            // If any modified files couldn't be mapped to a .csproj,
                            // fall back to a full solution rebuild (previously this
                            // incorrectly used RebuildScope::Files which only used
                            // files.first() and silently ignored the rest).
                            if !ungrouped.is_empty() {
                                info!(
                                    "🔬 [{}] {} modified file(s) could not be mapped to a .csproj, falling back to full solution rebuild",
                                    repo_label,
                                    ungrouped.len()
                                );
                                Self::run_full_rebuild_logged(
                                    indexer,
                                    repo_path,
                                    db_path,
                                    repo_label,
                                    "C#",
                                    csharp_notifier,
                                );
                                // Clear "Indexing" regardless of outcome
                                if let Some(ref cb) = indexing_cb {
                                    cb(false);
                                }
                            } else if incremental_group_cap_hit(groups.len()) {
                                info!(
                                    "🔬 [{}] {} .csproj group(s) exceed the incremental cap of {}, falling back to full solution rebuild — cold per-group runs cost more than one Full",
                                    repo_label,
                                    groups.len(),
                                    CSHARP_MAX_INCREMENTAL_GROUPS
                                );
                                Self::run_full_rebuild_logged(
                                    indexer,
                                    repo_path,
                                    db_path,
                                    repo_label,
                                    "C#",
                                    csharp_notifier,
                                );
                                // Clear "Indexing" regardless of outcome
                                if let Some(ref cb) = indexing_cb {
                                    cb(false);
                                }
                            } else {
                                // Rebuild each project group separately.
                                // Deleted files are forwarded to every group so they're
                                // cleaned up from LMDB regardless of origin project.
                                let total_groups = groups.len();
                                let mut last_error: Option<String> = None;
                                // Restore-exhausted groups land here instead:
                                // LMDB untouched, previous index stays live.
                                let mut last_abandon: Option<String> = None;
                                // Index-level warnings survived by any
                                // group's rebuild — deduped across groups
                                // (MSBuild repeats per project).
                                let mut index_warnings: Vec<String> = Vec::new();
                                let mut seen_warnings = std::collections::HashSet::new();
                                for (i, (csproj, files)) in groups.into_iter().enumerate() {
                                    let csproj_name = csproj
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_default();
                                    info!(
                                        "🔬 [{}] incremental rebuild [{}/{}]: {} ({} modified, {} deleted)",
                                        repo_label,
                                        i + 1,
                                        total_groups,
                                        csproj_name,
                                        files.len(),
                                        cs_deleted.len(),
                                    );
                                    let scope = RebuildScope::Files {
                                        changed: files,
                                        deleted: cs_deleted.clone(),
                                    };
                                    match indexer.rebuild(repo_path, db_path, scope) {
                                        Ok(summary) => {
                                            for w in &summary.index_warnings {
                                                if seen_warnings.insert(w.clone()) {
                                                    index_warnings.push(w.clone());
                                                }
                                            }
                                            if summary.symbols_indexed == 0 {
                                                warn!(
                                                    "⚠️ [{}/{}] Symbol rebuild returned 0 symbols for '{}' — \
                                                     project may have failed to load. Check scip-csharp logs above.",
                                                    i + 1,
                                                    total_groups,
                                                    csproj_name
                                                );
                                            } else {
                                                info!(
                                                    "✅ [{}/{}] Symbol rebuild complete ({}): {} symbols, {} refs in {}ms",
                                                    i + 1,
                                                    total_groups,
                                                    csproj_name,
                                                    summary.symbols_indexed,
                                                    summary.references_stored,
                                                    summary.duration_ms
                                                );
                                            }
                                        }
                                        Err(e) => {
                                            // `{:#}` for the same reason as the
                                            // full-rebuild path: the put context
                                            // would otherwise hide the MDB_* code.
                                            // A restore-exhausted group is an
                                            // abandonment (previous index stays
                                            // live), not a failure.
                                            if crate::symbols::csharp::is_restore_exhausted(&e) {
                                                warn!(
                                                    "⚠️ [{}/{}] Symbol rebuild abandoned ({}): dotnet \
                                                     restore did not finish — previous index stays live: {:#}",
                                                    i + 1,
                                                    total_groups,
                                                    csproj_name,
                                                    e
                                                );
                                                if last_abandon.is_none() {
                                                    last_abandon = Some(format!("{e:#}"));
                                                }
                                            } else {
                                                warn!(
                                                    "⚠️ [{}/{}] Symbol rebuild failed ({}): {:#}",
                                                    i + 1,
                                                    total_groups,
                                                    csproj_name,
                                                    e
                                                );
                                                last_error = Some(format!("{e:#}"));
                                            }
                                        }
                                    }
                                }
                                // Notify serve layer about overall outcome.
                                // A real failure wins over an abandonment:
                                // exhausted groups leave the previous index
                                // live (warning), but a genuine failure must
                                // still render red.
                                if let Some(n) = csharp_notifier {
                                    n(grouped_rebuild_signal(
                                        last_error,
                                        last_abandon,
                                        index_warnings,
                                    ));
                                }
                                // Clear "Indexing" now that all groups are done
                                if let Some(ref cb) = indexing_cb {
                                    cb(false);
                                }
                            }
                        }
                    }
                }

                // TypeScript full rebuild (no per-project grouping in the MVP:
                // a single root tsconfig.json, so any tracked change triggers
                // one full rebuild; RebuildScope::Files would fall back to Full
                // internally anyway).
                if !ts_modified.is_empty() || !ts_deleted.is_empty() {
                    if let Some(indexer) = symbol_registry.get(LANG_TYPESCRIPT) {
                        if !indexer.applies_to(repo_path) {
                            info!(
                                "🔬 [{}] TypeScript symbol rebuild skipped: not applicable (no tsconfig.json)",
                                repo_label
                            );
                        } else if !indexer.is_available() {
                            info!(
                                "🔬 [{}] TypeScript symbol rebuild skipped: scip-typescript not available",
                                repo_label
                            );
                        } else {
                            // Signal "Indexing" to the TUI now that we know a
                            // real SCIP rebuild will actually run.
                            if let Some(ref cb) = indexing_cb {
                                cb(true);
                            }

                            // The TypeScript path has no serve-side status
                            // notifier yet, so only the general "Indexing" label
                            // reflects it (via indexing_cb).
                            Self::run_full_rebuild_logged(
                                indexer,
                                repo_path,
                                db_path,
                                repo_label,
                                "TypeScript",
                                None,
                            );

                            // Clear "Indexing" regardless of outcome
                            if let Some(ref cb) = indexing_cb {
                                cb(false);
                            }
                        }
                    }
                }

                // Rust flush-to-resident (todo #339): NO batch rebuild —
                // Rust has no incremental batch and the on-demand policy
                // keeps automatic batch work out of the watcher. Forward
                // the buffered changes to a resident rust-analyzer
                // (didChangeWatchedFiles) or record index staleness.
                if !rs_modified.is_empty() || !rs_deleted.is_empty() || *rs_reload {
                    crate::symbols::rust_lsp::watcher_flush(
                        repo_path,
                        db_path,
                        rs_modified,
                        rs_deleted,
                        *rs_reload,
                    );
                }
            }
        }
    }

    /// Run a `RebuildScope::Full` rebuild for one language's indexer, log the
    /// outcome with the repo + language label, and (when `notifier` is `Some`,
    /// i.e. C#) emit the terminal [`SymbolRebuildSignal`] (`Succeeded`/`Failed`).
    ///
    /// This is the shared body behind every full-scope rebuild in the watcher
    /// (branch-change C#/TS and the `.cs` debounce full-solution fallback), so
    /// the log wording and notifier semantics stay in one place. The caller
    /// owns the *in-progress* signalling (`indexing_cb(true/false)` and the C#
    /// `Started` signal), because a single caller may batch several rebuilds
    /// under one "Indexing" window.
    fn run_full_rebuild_logged(
        indexer: &dyn SymbolIndexer,
        repo_path: &Path,
        db_path: &Path,
        repo_label: &str,
        lang_label: &str,
        notifier: Option<&CSharpRebuildNotifier>,
    ) {
        match indexer.rebuild(repo_path, db_path, RebuildScope::Full) {
            Ok(summary) => {
                info!(
                    "✅ [{}] {} symbol rebuild complete: {} symbols, {} refs in {}ms",
                    repo_label,
                    lang_label,
                    summary.symbols_indexed,
                    summary.references_stored,
                    summary.duration_ms
                );
                if let Some(n) = notifier {
                    n(SymbolRebuildSignal::Succeeded {
                        index_warnings: summary.index_warnings.clone(),
                    });
                }
            }
            Err(e) if crate::symbols::csharp::is_restore_exhausted(&e) => {
                // Restore never finished within the retry cap: the previous
                // index stays live, so this is a warning, never a red error.
                warn!(
                    "⚠️ [{}] {} symbol rebuild abandoned — dotnet restore did not finish, \
                     previous index stays live: {:#}",
                    repo_label, lang_label, e
                );
                if let Some(n) = notifier {
                    n(SymbolRebuildSignal::Abandoned(format!("{e:#}")));
                }
            }
            Err(e) => {
                // `{:#}` — the whole chain. Plain `{}` prints only the outermost
                // context, which hides the LMDB error under its put context.
                warn!(
                    "⚠️ [{}] {} symbol rebuild failed: {:#}",
                    repo_label, lang_label, e
                );
                if let Some(n) = notifier {
                    n(SymbolRebuildSignal::Failed(format!("{e:#}")));
                }
            }
        }
    }

    /// Start the watcher off the async worker and cancellably (todo #330): the
    /// blocking start owns only the watcher Arc, so when the cancel token
    /// fires this returns at once and the task's store Arcs drop with it —
    /// the eviction join then lands inside the cooperative window even while
    /// the start itself is stuck.
    pub(crate) async fn start_watcher_cancellable(
        watcher: Arc<Mutex<FileWatcher>>,
        debounce_ms: u64,
        cancel_token: &CancellationToken,
        repo_label: &str,
    ) -> Result<()> {
        let started = tokio::task::spawn_blocking(move || {
            let mut w = watcher.blocking_lock();
            if w.is_started() {
                return Ok(());
            }
            w.start(debounce_ms)
        });
        tokio::select! {
            res = started => {
                res.unwrap_or_else(|e| Err(anyhow!("watcher start task panicked: {e}")))
            }
            _ = cancel_token.cancelled() => {
                info!(
                    "👀 FSW start for '{}' cancelled; blocking start detached (owns only the watcher)",
                    repo_label
                );
                Ok(())
            }
        }
    }

    /// Start the background file watcher.
    ///
    /// This is the **second method call** - should be called after `new()`.
    /// Spawns a background task that watches for file changes and refreshes the index.
    ///
    /// # Arguments
    /// * `cancel_token` — Cancellation token for graceful shutdown.
    /// * `csharp_notifier` — Optional callback invoked after each watcher-triggered C# symbol
    ///   rebuild. Pass `Some(notifier)` from the serve layer to propagate rebuild outcomes to the
    ///   TUI (`csharp_index_status` / `csharp_index_error`). `None` is valid for standalone /
    ///   test use where no TUI status tracking is needed.
    /// * `indexing_status_cb` — Optional callback invoked with `true` when text/vector indexing
    ///   starts and `false` when it completes. The serve layer uses this to update
    ///   `active_reindexes` so the TUI shows "Indexing" during watcher-triggered refreshes.
    ///   `None` is valid for standalone/test use.
    ///
    /// # Returns
    /// * `Result<()>` - Success or error
    ///
    /// # Behavior
    /// - Spawns a detached background task
    /// - Watches for file modifications, deletions, and renames
    /// - **Batches events** to avoid overhead with rapid changes
    /// - Flushes batch when no new events for the text quiet gate
    ///   (5 s default, `CODESEARCH_FSW_TEXT_QUIET_MS`)
    /// - Logs all file system events and refresh operations
    /// - Continues running even if individual refresh operations fail
    /// - Stops gracefully when the cancellation token is cancelled
    pub async fn start_file_watcher(
        &self,
        cancel_token: CancellationToken,
        csharp_notifier: Option<CSharpRebuildNotifier>,
        indexing_status_cb: Option<IndexingStatusCallback>,
    ) -> Result<()> {
        let path = self.codebase_path.clone();
        let db_path = self.db_path.clone();
        let watcher = self.watcher.clone();
        let stores = self.stores.clone();
        let git_head_watcher = self.git_head_watcher.clone();
        let symbol_registry = self.symbol_registry.clone();
        let embedding_pool = self.embedding_pool.clone();
        let indexing_cb = indexing_status_cb.clone();

        info!("🚀 Starting background file watcher...");

        // Spawn background task
        tokio::spawn(async move {
            // Short human-readable repo label for log attribution in a
            // multi-repo hub. In serve mode the alias == directory name, so the
            // last path component is the alias for the common case; fall back to
            // the full path when there is no file name (e.g. a root path).
            let repo_label = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            info!(
                "👀 File watcher task started for '{}': {}",
                repo_label,
                path.display()
            );

            // Start the watcher inside the task (if not already started by
            // start_watching) — off the async worker and cancellable, so a
            // stuck start cannot pin this task past the eviction join window
            // (todo #330).
            if let Err(e) = Self::start_watcher_cancellable(
                watcher.clone(),
                DEFAULT_FSW_DEBOUNCE_MS,
                &cancel_token,
                &repo_label,
            )
            .await
            {
                error!("❌ Failed to start file watcher: {}", e);
                return;
            }

            // Event buffers - use HashSet to deduplicate
            let mut files_to_index: HashSet<PathBuf> = HashSet::new();
            let mut files_to_remove: HashSet<PathBuf> = HashSet::new();
            let mut last_event_time = std::time::Instant::now();
            let flush_duration = std::time::Duration::from_millis(resolve_fsw_text_quiet_ms(
                std::env::var(crate::constants::FSW_TEXT_QUIET_MS_ENV)
                    .ok()
                    .as_deref(),
            ));

            // Symbol indexer debounce: .cs files are buffered separately and
            // flushed after SCIP_CSHARP_DEBOUNCE_MS of quiet time.
            // `cs_files_modified` — files that were added or changed (included in changed).
            // `cs_files_deleted` — files that were deleted; must be passed explicitly to the
            // incremental rebuild so their LMDB entries are purged even though they're absent
            // from the new scip-csharp output.
            let mut cs_files_modified: HashSet<PathBuf> = HashSet::new();
            let mut cs_files_deleted: HashSet<PathBuf> = HashSet::new();
            let mut cs_last_event_time: Option<std::time::Instant> = None;
            let cs_debounce = std::time::Duration::from_millis(SCIP_CSHARP_DEBOUNCE_MS);
            // C# restore inputs (Directory.Packages.props, NuGet.config, ...)
            // use the same debounce length but their OWN timer: a CPM bump
            // invalidates the whole solution's restore state, so the flush is
            // a FULL rebuild, not the per-project incremental (issue #225).
            let mut restore_inputs_changed = false;
            let mut restore_input_last_event_time: Option<std::time::Instant> = None;
            // Serializes the detached symbol rebuild tasks (incremental, restore-input full, branch-change full).
            let symbol_rebuild_guard = Arc::new(std::sync::Mutex::new(()));
            // Pending symbol-rebuild work shared with the single runner task:
            // debounce flushes merge their drained sets here and spawn the
            // runner only when none is alive — a flush landing mid-rebuild
            // coalesces into one extra pass instead of queueing duplicates
            // behind the guard (todo #272).
            let symbol_rebuild_queue =
                Arc::new(std::sync::Mutex::new(SymbolRebuildQueue::default()));

            // Symbol indexer debounce: .ts/.tsx/.mts/.cts files are buffered separately
            // and flushed after SCIP_TYPESCRIPT_DEBOUNCE_MS of quiet time. Unlike C#'s
            // per-.csproj grouping, the TypeScript MVP only supports a single root
            // tsconfig.json (no monorepo multi-project resolution), so any tracked
            // change simply triggers one full rebuild — there is no per-file grouping
            // to compute, and `ts_files_modified`/`ts_files_deleted` only exist to
            // decide *whether* to flush and to log counts.
            let mut ts_files_modified: HashSet<PathBuf> = HashSet::new();
            let mut ts_files_deleted: HashSet<PathBuf> = HashSet::new();
            let mut ts_last_event_time: Option<std::time::Instant> = None;
            let ts_debounce = std::time::Duration::from_millis(SCIP_TYPESCRIPT_DEBOUNCE_MS);

            // Symbol watcher leg for Rust (todo #339): .rs files and the
            // workspace inputs (Cargo.toml/Cargo.lock) are buffered
            // separately and flushed after SCIP_RUST_DEBOUNCE_MS of quiet
            // time. The flush NEVER runs a batch rebuild — Rust has no
            // incremental batch — it forwards to a resident rust-analyzer
            // or records index staleness (see watcher_flush).
            let mut rs_files_modified: HashSet<PathBuf> = HashSet::new();
            let mut rs_files_deleted: HashSet<PathBuf> = HashSet::new();
            let mut rs_last_event_time: Option<std::time::Instant> = None;
            let rs_debounce = std::time::Duration::from_millis(SCIP_RUST_DEBOUNCE_MS);
            let mut rust_reload_inputs_changed = false;
            let mut rust_reload_last_event_time: Option<std::time::Instant> = None;

            // Git HEAD-move debounce: a detected move only records pending
            // state — the text refresh is NOT run inline (it once blocked
            // this loop for 10 minutes). `branch_first_move` feeds the
            // SCIP_BRANCH_DEBOUNCE_MAX_MS staleness cap so a continuous
            // move storm still flushes eventually.
            let mut branch_pending = false;
            let mut branch_first_move: Option<std::time::Instant> = None;
            let mut branch_last_move: Option<std::time::Instant> = None;

            // Open-time symbol drift check: the GitHeadWatcher baseline starts
            // now, so a branch switch that happened while the repo was closed
            // or warm is invisible to the loop below. Compare each stored SCIP
            // head against the current HEAD once; a mismatch queues the same
            // FULL rebuild a branch flush would have run (todo #329).
            {
                let drift_registry = symbol_registry.clone();
                let drift_path = path.clone();
                let drift_db = db_path.clone();
                let drifted: Vec<String> = tokio::task::spawn_blocking(move || {
                    let current = crate::symbols::current_git_head(&drift_path);
                    crate::symbols::drifted_symbol_languages(
                        &drift_registry,
                        &drift_path,
                        &drift_db,
                        current.as_deref(),
                    )
                })
                .await
                .unwrap_or_else(|e| {
                    warn!("symbol drift check panicked: {:?}", e);
                    Vec::new()
                });
                if !drifted.is_empty() {
                    // On-demand backends never get an automatic full pass;
                    // their drift is surfaced (find_impact labels it stale),
                    // not healed. And when ONLY they drifted, a Branch full
                    // has nothing to do — don't spend a C#/TS rebuild on it.
                    let (auto_drifted, on_demand_drifted) =
                        partition_drifted(drifted, &symbol_registry);
                    if !on_demand_drifted.is_empty() {
                        info!(
                            "🔀 [{}] {} symbol index built on another HEAD — left stale (on-demand refresh only)",
                            repo_label,
                            on_demand_drifted.join(", ")
                        );
                    }
                    if !auto_drifted.is_empty() {
                        info!(
                            "🔀 [{}] symbol index built on another HEAD ({}), queueing full rebuild",
                            repo_label,
                            auto_drifted.join(", ")
                        );
                        let mut queue = symbol_rebuild_queue
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        queue.enqueue_full(PendingFullKind::Branch);
                        if queue.ensure_runner() {
                            drop(Self::spawn_symbol_rebuild_runner(
                                symbol_registry.clone(),
                                path.clone(),
                                db_path.clone(),
                                repo_label.clone(),
                                csharp_notifier.clone(),
                                indexing_cb.clone(),
                                cancel_token.clone(),
                                symbol_rebuild_guard.clone(),
                                symbol_rebuild_queue.clone(),
                            ));
                        }
                        drop(queue);
                    }
                }
            }

            loop {
                // Check if shutdown was requested
                if cancel_token.is_cancelled() {
                    info!("🛑 File watcher received shutdown signal, stopping...");
                    break;
                }

                // Check for branch changes using GitHeadWatcher: record the
                // move only — the debounced flush below performs the refresh
                // so this loop keeps polling during merge-script storms.
                if let Some(watcher) = &git_head_watcher {
                    if let Ok(branch_changed) = watcher.check().await {
                        if branch_changed.is_some() {
                            let move_time = std::time::Instant::now();
                            debug!(
                                "🔀 [{}] Git HEAD moved, buffering debounced branch refresh",
                                repo_label
                            );
                            branch_pending = true;
                            branch_first_move.get_or_insert(move_time);
                            branch_last_move = Some(move_time);
                        }
                    }
                }

                // Poll for new events
                let events = watcher.lock().await.poll_events();
                let now = std::time::Instant::now();

                if !events.is_empty() {
                    // Log which files are being buffered
                    for event in &events {
                        match event {
                            FileEvent::Modified(p) => debug!("  📄 Buffered: {}", p.display()),
                            FileEvent::Deleted(p) => {
                                debug!("  🗑️  Buffered delete: {}", p.display())
                            }
                            FileEvent::Renamed(old, new) => debug!(
                                "  📝 Buffered rename: {} -> {}",
                                old.display(),
                                new.display()
                            ),
                        }
                    }
                    debug!("📥 Buffered {} file event(s)", events.len());
                    last_event_time = now;

                    // Add events to buffers
                    for event in events {
                        match event {
                            FileEvent::Modified(p) => {
                                // If file was marked for removal, cancel that
                                files_to_remove.remove(&p);
                                files_to_index.insert(p.clone());
                                // Track modifications for the symbol rebuild debounces
                                match classify_symbol_rebuild_event(&p) {
                                    SymbolRebuildTrigger::CSharpIncremental => {
                                        // If previously queued as deleted, promote to modified
                                        cs_files_deleted.remove(&p);
                                        cs_files_modified.insert(p);
                                        cs_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::CSharpRestoreInput => {
                                        restore_inputs_changed = true;
                                        restore_input_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::TypeScript => {
                                        ts_files_deleted.remove(&p);
                                        ts_files_modified.insert(p);
                                        ts_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::RustIncremental => {
                                        rs_files_deleted.remove(&p);
                                        rs_files_modified.insert(p);
                                        rs_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::RustReloadInput => {
                                        rust_reload_inputs_changed = true;
                                        rust_reload_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::None => {}
                                }
                            }
                            FileEvent::Deleted(p) => {
                                // If file was marked for indexing, cancel that
                                files_to_index.remove(&p);
                                files_to_remove.insert(p.clone());
                                // Track deletions per debounce — .cs deletions must
                                // be passed explicitly to the incremental rebuild so
                                // their LMDB entries are purged even though they're
                                // absent from the new scip-csharp output.
                                match classify_symbol_rebuild_event(&p) {
                                    SymbolRebuildTrigger::CSharpIncremental => {
                                        cs_files_modified.remove(&p);
                                        cs_files_deleted.insert(p);
                                        cs_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::CSharpRestoreInput => {
                                        // A deleted restore input changes restore
                                        // semantics just as much as an edited one.
                                        restore_inputs_changed = true;
                                        restore_input_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::TypeScript => {
                                        ts_files_modified.remove(&p);
                                        ts_files_deleted.insert(p);
                                        ts_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::RustIncremental => {
                                        rs_files_modified.remove(&p);
                                        rs_files_deleted.insert(p);
                                        rs_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::RustReloadInput => {
                                        rust_reload_inputs_changed = true;
                                        rust_reload_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::None => {}
                                }
                            }
                            FileEvent::Renamed(old_p, new_p) => {
                                // Remove old path, index new path
                                files_to_index.remove(&old_p);
                                files_to_remove.insert(old_p.clone());
                                files_to_remove.remove(&new_p);
                                files_to_index.insert(new_p.clone());
                                // A rename is a deletion of the old path and a
                                // modification of the new one; each side feeds its
                                // own debounce independently (a .cs → restore-input
                                // rename must trip both).
                                match classify_symbol_rebuild_event(&old_p) {
                                    SymbolRebuildTrigger::CSharpIncremental => {
                                        cs_files_modified.remove(&old_p);
                                        cs_files_deleted.insert(old_p);
                                        cs_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::CSharpRestoreInput => {
                                        restore_inputs_changed = true;
                                        restore_input_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::TypeScript => {
                                        ts_files_modified.remove(&old_p);
                                        ts_files_deleted.insert(old_p);
                                        ts_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::RustIncremental => {
                                        rs_files_modified.remove(&old_p);
                                        rs_files_deleted.insert(old_p);
                                        rs_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::RustReloadInput => {
                                        rust_reload_inputs_changed = true;
                                        rust_reload_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::None => {}
                                }
                                match classify_symbol_rebuild_event(&new_p) {
                                    SymbolRebuildTrigger::CSharpIncremental => {
                                        cs_files_deleted.remove(&new_p);
                                        cs_files_modified.insert(new_p);
                                        cs_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::CSharpRestoreInput => {
                                        restore_inputs_changed = true;
                                        restore_input_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::TypeScript => {
                                        ts_files_deleted.remove(&new_p);
                                        ts_files_modified.insert(new_p);
                                        ts_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::RustIncremental => {
                                        rs_files_deleted.remove(&new_p);
                                        rs_files_modified.insert(new_p);
                                        rs_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::RustReloadInput => {
                                        rust_reload_inputs_changed = true;
                                        rust_reload_last_event_time = Some(now);
                                    }
                                    SymbolRebuildTrigger::None => {}
                                }
                            }
                        }
                    }
                }

                // Check if we should flush the buffer
                let has_buffered_events = !files_to_index.is_empty() || !files_to_remove.is_empty();
                let time_since_last_event = now.duration_since(last_event_time);

                if has_buffered_events && time_since_last_event >= flush_duration {
                    // Flush the buffer
                    let to_index: Vec<PathBuf> = files_to_index.drain().collect();
                    let to_remove: Vec<PathBuf> = files_to_remove.drain().collect();
                    // The batch consumes the removals; the snapshot feeds the
                    // recreated-path reconciliation afterwards (todo #277).
                    let removed_snapshot = to_remove.clone();

                    info!(
                        "📦 [{}] Flushing batch: {} to index, {} to remove",
                        repo_label,
                        to_index.len(),
                        to_remove.len()
                    );

                    // Signal "Indexing" to the TUI for the duration of the text
                    // batch refresh. Without this, ordinary file edits (the most
                    // common watcher activity) never surface in the TUI status
                    // column — only branch changes and symbol rebuilds did.
                    if let Some(ref cb) = indexing_cb {
                        cb(true);
                    }
                    // Process batch using shared stores
                    if let Err(e) = Self::process_batch_with_stores(
                        &path,
                        &db_path,
                        &stores,
                        to_index,
                        to_remove,
                        &cancel_token,
                        embedding_pool.as_ref(),
                    )
                    .await
                    {
                        error!("❌ [{}] Batch processing failed: {}", repo_label, e);
                    }
                    // Clear "Indexing" regardless of outcome.
                    if let Some(ref cb) = indexing_cb {
                        cb(false);
                    }

                    // A removal that raced a recreation must not drop the
                    // file permanently (todo #277): re-queue what is back
                    // on disk so the next flush re-indexes it.
                    let requeued = {
                        let w = watcher.lock().await;
                        requeue_recreated_removals(
                            &w,
                            &removed_snapshot,
                            now,
                            &mut files_to_index,
                            &mut files_to_remove,
                            &mut cs_files_modified,
                            &mut cs_files_deleted,
                            &mut cs_last_event_time,
                            &mut ts_files_modified,
                            &mut ts_files_deleted,
                            &mut ts_last_event_time,
                            &mut restore_inputs_changed,
                            &mut restore_input_last_event_time,
                            &mut rs_files_modified,
                            &mut rs_files_deleted,
                            &mut rs_last_event_time,
                            &mut rust_reload_inputs_changed,
                            &mut rust_reload_last_event_time,
                        )
                    };
                    if requeued > 0 {
                        debug!(
                            "♻️ [{}] {} removed path(s) recreated mid-flush, re-queued",
                            repo_label, requeued
                        );
                    }

                    // Reset timer
                    last_event_time = now;
                }

                // Check if we should flush the .cs symbol rebuild debounce
                let has_cs_changes = !cs_files_modified.is_empty() || !cs_files_deleted.is_empty();
                if has_cs_changes {
                    if let Some(cs_last) = cs_last_event_time {
                        let elapsed = now.duration_since(cs_last);
                        if elapsed >= cs_debounce {
                            let modified_count = cs_files_modified.len();
                            let deleted_count = cs_files_deleted.len();
                            let cs_modified: Vec<PathBuf> = cs_files_modified.drain().collect();
                            let cs_deleted: Vec<PathBuf> = cs_files_deleted.drain().collect();
                            cs_last_event_time = None;

                            info!(
                                "🔬 [{}] {} modified + {} deleted .cs file(s), triggering incremental symbol rebuild (after {}s debounce)",
                                repo_label, modified_count, deleted_count,
                                cs_debounce.as_secs()
                            );

                            // Merge into the pending queue; the single runner
                            // task does the grouping when it actually executes
                            // the pass — a flush landing mid-rebuild coalesces
                            // into one extra pass with the merged sets instead
                            // of queueing duplicate rebuild work.
                            let mut queue = symbol_rebuild_queue
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            queue.enqueue_csharp(cs_modified, cs_deleted);
                            if queue.ensure_runner() {
                                drop(Self::spawn_symbol_rebuild_runner(
                                    symbol_registry.clone(),
                                    path.clone(),
                                    db_path.clone(),
                                    repo_label.clone(),
                                    csharp_notifier.clone(),
                                    indexing_cb.clone(),
                                    cancel_token.clone(),
                                    symbol_rebuild_guard.clone(),
                                    symbol_rebuild_queue.clone(),
                                ));
                            }
                            drop(queue);
                        }
                    }
                }

                // Flush the restore-input debounce: a changed/deleted
                // Directory.Packages.props (or sibling) invalidates restore
                // state for EVERY project at once, so the flush is a FULL
                // solution rebuild — a per-project incremental would index
                // mid-restore against stale assets (issue #225). The helper's
                // own gate refuses to index while the triggered restore is
                // still running; rebuild()'s retry loop waits it out.
                if restore_inputs_changed {
                    if let Some(restore_last) = restore_input_last_event_time {
                        let elapsed = now.duration_since(restore_last);
                        if elapsed >= cs_debounce {
                            restore_inputs_changed = false;
                            restore_input_last_event_time = None;

                            info!(
                                "🔬 [{}] C# restore input changed, triggering full symbol rebuild (after {}s debounce)",
                                repo_label,
                                cs_debounce.as_secs()
                            );

                            // FULL rides the same pending queue: it absorbs
                            // the pending C# incrementals (restore state is
                            // C#-specific; pending TS sets stay queued for
                            // the next pass).
                            let mut queue = symbol_rebuild_queue
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            queue.enqueue_full(PendingFullKind::CSharpRestore);
                            if queue.ensure_runner() {
                                drop(Self::spawn_symbol_rebuild_runner(
                                    symbol_registry.clone(),
                                    path.clone(),
                                    db_path.clone(),
                                    repo_label.clone(),
                                    csharp_notifier.clone(),
                                    indexing_cb.clone(),
                                    cancel_token.clone(),
                                    symbol_rebuild_guard.clone(),
                                    symbol_rebuild_queue.clone(),
                                ));
                            }
                            drop(queue);
                        }
                    }
                }

                // Check if we should flush the .ts/.tsx/.mts/.cts symbol rebuild debounce.
                // Unlike the C# path there is no per-.csproj grouping: TypeScript MVP
                // only supports a single root tsconfig.json, so any tracked change
                // simply triggers one full rebuild via the registry's TypeScript
                // indexer (RebuildScope::Files would fall back to Full internally
                // anyway — passing Full directly here is more honest about what
                // actually happens).
                let has_ts_changes = !ts_files_modified.is_empty() || !ts_files_deleted.is_empty();
                if has_ts_changes {
                    if let Some(ts_last) = ts_last_event_time {
                        let elapsed = now.duration_since(ts_last);
                        if elapsed >= ts_debounce {
                            let modified_count = ts_files_modified.len();
                            let deleted_count = ts_files_deleted.len();
                            let ts_modified: Vec<PathBuf> = ts_files_modified.drain().collect();
                            let ts_deleted: Vec<PathBuf> = ts_files_deleted.drain().collect();
                            ts_last_event_time = None;

                            info!(
                                "🔬 [{}] {} modified + {} deleted .ts/.tsx/.mts/.cts file(s), triggering full symbol rebuild (after {}s debounce)",
                                repo_label, modified_count, deleted_count,
                                ts_debounce.as_secs()
                            );

                            // Same pending queue as the C# paths — and unlike
                            // the old per-flush task, the TS rebuild now runs
                            // under the shared rebuild guard instead of racing
                            // a concurrent C# rebuild on the same LMDB env.
                            let mut queue = symbol_rebuild_queue
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            queue.enqueue_typescript(ts_modified, ts_deleted);
                            if queue.ensure_runner() {
                                drop(Self::spawn_symbol_rebuild_runner(
                                    symbol_registry.clone(),
                                    path.clone(),
                                    db_path.clone(),
                                    repo_label.clone(),
                                    csharp_notifier.clone(),
                                    indexing_cb.clone(),
                                    cancel_token.clone(),
                                    symbol_rebuild_guard.clone(),
                                    symbol_rebuild_queue.clone(),
                                ));
                            }
                            drop(queue);
                        }
                    }
                }

                // Flush the Rust watcher debounce (todo #339): .rs changes
                // and Cargo.toml/Cargo.lock reload inputs. Same quiet-gate
                // shape as the C#/TS debounces; the flush forwards to a
                // resident rust-analyzer or records staleness — never a
                // batch rebuild (Rust has no incremental batch).
                let has_rs_changes = !rs_files_modified.is_empty()
                    || !rs_files_deleted.is_empty()
                    || rust_reload_inputs_changed;
                if has_rs_changes {
                    if let Some(rs_last) = rs_last_event_time.or(rust_reload_last_event_time) {
                        let elapsed = now.duration_since(rs_last);
                        if elapsed >= rs_debounce {
                            let modified_count = rs_files_modified.len();
                            let deleted_count = rs_files_deleted.len();
                            let rs_modified: Vec<PathBuf> = rs_files_modified.drain().collect();
                            let rs_deleted: Vec<PathBuf> = rs_files_deleted.drain().collect();
                            let rs_reload = rust_reload_inputs_changed;
                            rust_reload_inputs_changed = false;
                            rs_last_event_time = None;
                            rust_reload_last_event_time = None;

                            info!(
                                "🔬 [{}] {} modified + {} deleted .rs file(s) (reload inputs: {}), \
                                 forwarding to the resident rust-analyzer after {}s quiet",
                                repo_label,
                                modified_count,
                                deleted_count,
                                rs_reload,
                                rs_debounce.as_secs()
                            );

                            // Same pending queue as the C#/TS paths — the
                            // flush serializes with batch rebuilds on the
                            // same LMDB env through the shared runner.
                            let mut queue = symbol_rebuild_queue
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            queue.enqueue_rust(rs_modified, rs_deleted);
                            if rs_reload {
                                queue.enqueue_rust_reload();
                            }
                            if queue.ensure_runner() {
                                drop(Self::spawn_symbol_rebuild_runner(
                                    symbol_registry.clone(),
                                    path.clone(),
                                    db_path.clone(),
                                    repo_label.clone(),
                                    csharp_notifier.clone(),
                                    indexing_cb.clone(),
                                    cancel_token.clone(),
                                    symbol_rebuild_guard.clone(),
                                    symbol_rebuild_queue.clone(),
                                ));
                            }
                            drop(queue);
                        }
                    }
                }

                // Flush the Git HEAD-move debounce: refresh the text index
                // DETACHED so this loop keeps polling (a big diff can run
                // for many minutes), then queue the full symbol rebuild
                // exactly like the old inline path did.
                if branch_flush_due(branch_pending, branch_first_move, branch_last_move, now) {
                    let first = branch_first_move.expect("branch_flush_due implies a first move");
                    let elapsed = now.duration_since(first);
                    let cap_hit =
                        elapsed >= std::time::Duration::from_millis(SCIP_BRANCH_DEBOUNCE_MAX_MS);
                    branch_pending = false;
                    branch_first_move = None;
                    branch_last_move = None;

                    info!(
                        "🔀 [{}] Git HEAD-move debounce flushed ({} after {}s), triggering text refresh + full symbol rebuild",
                        repo_label,
                        if cap_hit { "staleness cap" } else { "quiet window" },
                        elapsed.as_secs()
                    );

                    // Detached text refresh: the watcher loop must never
                    // await it.
                    let task_path = path.clone();
                    let task_db_path = db_path.clone();
                    let task_stores = stores.clone();
                    let task_cancel = cancel_token.clone();
                    let task_pool = embedding_pool.clone();
                    let task_cb = indexing_cb.clone();
                    let task_label = repo_label.clone();
                    tokio::spawn(async move {
                        // Notify serve layer: indexing active
                        if let Some(ref cb) = task_cb {
                            cb(true);
                        }
                        // Perform a real incremental refresh: walk filesystem,
                        // detect changed/deleted files, clean stale chunks, re-index
                        if let Err(e) = Self::refresh_index_with_stores(
                            &task_path,
                            &task_db_path,
                            &task_stores,
                            &task_cancel,
                            task_pool.as_ref(),
                        )
                        .await
                        {
                            error!("❌ [{}] Branch change refresh failed: {}", task_label, e);
                        }
                        // Notify serve layer: indexing idle
                        if let Some(ref cb) = task_cb {
                            cb(false);
                        }
                    });

                    // Clear any buffered file events that arrived during the
                    // branch switch — the detached refresh will handle everything
                    files_to_index.clear();
                    files_to_remove.clear();
                    cs_files_modified.clear();
                    cs_files_deleted.clear();
                    cs_last_event_time = None;
                    ts_files_modified.clear();
                    ts_files_deleted.clear();
                    ts_last_event_time = None;
                    // Buffered .rs events are subsumed by the branch switch,
                    // but a resident rust-analyzer must be TOLD the workspace
                    // graph changed: enqueue a reload through the same queue
                    // (the C# Branch full evicts its resident the same way).
                    // The reload rides the next runner pass — a batch FULL
                    // never absorbs the Rust sets — and watcher_flush's
                    // reload arm evicts + records staleness. Silently
                    // dropping the events here instead would let a loaded
                    // server keep answering from the previous branch's tree
                    // even after refresh_symbol_index.
                    rs_files_modified.clear();
                    rs_files_deleted.clear();
                    rs_last_event_time = None;
                    rust_reload_inputs_changed = false;
                    rust_reload_last_event_time = None;

                    // A branch switch can change arbitrary source files, so
                    // the symbol index is now stale — but no incremental
                    // scope can be computed (the working tree changed wholesale
                    // and the buffered .cs/.ts events were just discarded above).
                    // The FULL rebuild funnels through the shared pending
                    // queue: it absorbs any pending incrementals, and a
                    // flush landing mid-rebuild coalesces into one extra
                    // pass instead of queueing duplicate work.
                    let mut queue = symbol_rebuild_queue
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    queue.enqueue_full(PendingFullKind::Branch);
                    queue.enqueue_rust_reload();
                    if queue.ensure_runner() {
                        drop(Self::spawn_symbol_rebuild_runner(
                            symbol_registry.clone(),
                            path.clone(),
                            db_path.clone(),
                            repo_label.clone(),
                            csharp_notifier.clone(),
                            indexing_cb.clone(),
                            cancel_token.clone(),
                            symbol_rebuild_guard.clone(),
                            symbol_rebuild_queue.clone(),
                        ));
                    }
                    drop(queue);
                }

                // Sleep to avoid busy-waiting, but wake up immediately on shutdown
                tokio::select! {
                    _ = tokio::time::sleep(tokio::time::Duration::from_millis(100)) => {}
                    _ = cancel_token.cancelled() => {
                        info!("🛑 File watcher received shutdown signal during sleep, stopping...");
                        break;
                    }
                }
            }

            info!("✅ File watcher stopped cleanly");
        });

        info!("✅ File watcher background task spawned");

        Ok(())
    }

    /// Process a batch of file events using shared stores.
    /// This is more efficient than processing files one by one.
    async fn process_batch_with_stores(
        codebase_path: &Path,
        db_path: &Path,
        stores: &SharedStores,
        files_to_index: Vec<PathBuf>,
        files_to_remove: Vec<PathBuf>,
        cancel_token: &CancellationToken,
        embedding_pool: Option<&Arc<EmbeddingServicePool>>,
    ) -> Result<()> {
        use crate::output::set_quiet;

        let start = std::time::Instant::now();

        // Bail before touching any store if the repo was removed.
        Self::ensure_indexing_active(cancel_token)?;

        // One permit for the whole watcher batch: a batch can hold hundreds of
        // files, each re-embedded and followed by an HNSW rebuild, and every
        // repo's watcher would otherwise run one at the same time.
        let _job_permit =
            Self::acquire_job_permit_publishing_queue(stores, db_path, cancel_token).await?;

        // Enable quiet mode during FSW batch processing to suppress verbose embedding output
        set_quiet(true);

        // First, remove deleted files — batched: one FileMetaStore load, one
        // vector delete, one FTS commit and one save for the whole wave. The
        // old per-file loop paid that metadata I/O and one LMDB transaction
        // PER CHUNK on every file (35-87s per removal batch under load).
        // Failures warn + continue; the next pass re-removes whatever stayed.
        let mut removed_from_index = 0usize;
        if !files_to_remove.is_empty() {
            removed_from_index = match Self::remove_files_from_index_batched(
                codebase_path,
                db_path,
                stores,
                &files_to_remove,
            )
            .await
            {
                Ok(n) => n,
                Err(e) => {
                    warn!(
                        "⚠️  Batched removal of {} path(s) failed: {e:#}",
                        files_to_remove.len()
                    );
                    0
                }
            };
        }

        // Rebuild vector index after removals so deleted chunks are excluded from search results.
        // The batched index pass below builds the index once at its end — after the
        // deletions are already applied to storage — so a build here is only needed
        // when the batch contains ONLY removals (no additions) AND the removal
        // actually removed something. Watcher removals arrive ungated (a Windows
        // directory delete reports only the directory path, so a watchable gate
        // there could drop tracked-file cleanup), which lets ignored-path churn
        // reach this point with zero tracked targets — each such flush used to
        // pay a full O(repo) HNSW rebuild for no change (observed as a
        // permanent ~1 core on a repo whose sibling session churned scratch).
        if removed_from_index > 0 && files_to_index.is_empty() {
            let mut store = stores.vector_store.write().await;
            store.build_index()?;
        }

        // Then, index modified/new files — the SAME batched mechanism as the
        // serve refresh pass: one embed/insert/FTS-commit/file_meta save per
        // batch and a single HNSW build at the end, instead of one of each
        // per file (the old per-file path did O(repo-size) work per file).
        // Abort before the index pass if cancellation landed during the
        // removal phase above.
        Self::ensure_indexing_active(cancel_token)?;
        if !files_to_index.is_empty() {
            // Warn + continue, never `?`: a model-resolution or embed failure
            // must not abort the batch (the old per-file loop degraded the
            // same way), and an early return here would leave quiet mode on.
            let batch = async {
                let (embed_model, dims) = Self::resolve_embed_model(db_path)?;
                let mut file_meta_store = crate::cache::FileMetaStore::load_or_create(
                    db_path,
                    embed_model.short_name(),
                    dims,
                )?;
                let file_infos: Vec<crate::file::FileInfo> = files_to_index
                    .iter()
                    .map(|p| crate::file::FileInfo {
                        path: p.clone(),
                        language: crate::file::Language::from_path(p),
                        size: 0,
                    })
                    .collect();
                Self::index_files_in_batches(
                    codebase_path,
                    db_path,
                    stores,
                    &file_infos,
                    &mut file_meta_store,
                    embed_model,
                    cancel_token,
                    embedding_pool,
                    None,
                    FullIndexPass::Off,
                )
                .await
            };
            if let Err(e) = batch.await {
                warn!(
                    "⚠️  Failed to index {} file(s): {e:#}",
                    files_to_index.len()
                );
            }
        }

        // Disable quiet mode after batch processing is complete
        set_quiet(false);

        // Track changes for dashboard/TUI
        let batch_changes = (files_to_index.len() + files_to_remove.len()) as u64;
        if batch_changes > 0 {
            stores
                .changes_count
                .fetch_add(batch_changes, std::sync::atomic::Ordering::Relaxed);
        }

        let elapsed = start.elapsed();
        info!(
            "✅ Batch complete: {} indexed, {} removed in {:.2}s",
            files_to_index.len(),
            files_to_remove.len(),
            elapsed.as_secs_f64()
        );

        // Persist chunk/file counts in metadata.json for status(projects)
        {
            let vs = stores.vector_store.read().await;
            if let Ok(stats) = vs.stats() {
                super::update_metadata_stats(db_path, stats.total_chunks, stats.total_files);
            }
        }

        Ok(())
    }

    /// Perform a full incremental refresh using shared stores.
    ///
    /// This is called on git branch changes to ensure the index reflects the
    /// current state of the working tree. Unlike `process_batch_with_stores`
    /// which operates on a known list of changed files, this function:
    ///
    /// 1. Walks the filesystem to discover all current files
    /// 2. Compares each against FileMetaStore to find changed/new files
    /// 3. Uses find_deleted_files() to detect stale entries (ghost files)
    /// 4. Deletes stale chunks from VectorStore + FtsStore
    /// 5. Rebuilds the vector index
    /// 6. Re-indexes changed/new files
    async fn refresh_index_with_stores(
        codebase_path: &Path,
        db_path: &Path,
        stores: &SharedStores,
        cancel_token: &CancellationToken,
        embedding_pool: Option<&Arc<EmbeddingServicePool>>,
    ) -> Result<()> {
        use crate::cache::FileMetaStore;
        use crate::file::FileWalker;
        use crate::output::set_quiet;

        let start = std::time::Instant::now();
        set_quiet(true);

        // Abort before the filesystem walk if the repo was already removed.
        Self::ensure_indexing_active(cancel_token)?;

        // One permit for the whole branch-refresh pass (walk, delete, re-index).
        let _job_permit =
            Self::acquire_job_permit_publishing_queue(stores, db_path, cancel_token).await?;

        let result: Result<()> = async {
            // Phase 1: Discover current files on disk.
            // `walk()` is synchronous + I/O-heavy — offload off the async executor.
            let codebase = codebase_path.to_path_buf();
            let nested_roots = super::nested_registered_roots_for(codebase_path);
            let (files, stats) = tokio::task::spawn_blocking(move || {
                FileWalker::new(codebase)
                    .with_nested_roots(nested_roots)
                    .walk()
            })
            .await
            .map_err(|e| anyhow::anyhow!("file walk task panicked: {}", e))??;
            info!(
                "🔍 Branch refresh: discovered {} indexable files ({} skipped)",
                files.len(),
                stats.total_files - stats.indexable_files
            );

            // Phase 2: Load file metadata and analyze changes
            let metadata_path = db_path.join("metadata.json");
            if !metadata_path.exists() {
                info!("⚠️ No metadata.json found, skipping branch refresh");
                return Ok(());
            }
            let metadata_str = std::fs::read_to_string(&metadata_path)?;
            let metadata: serde_json::Value = serde_json::from_str(&metadata_str)?;
            let dimensions = metadata["dimensions"].as_u64().unwrap_or(384) as usize;
            let model_name = metadata["model_short_name"]
                .as_str()
                .unwrap_or("minilm-l6-q");

            let mut file_meta_store =
                FileMetaStore::load_or_create(db_path, model_name, dimensions)?;
            if super::key_migration::repair_legacy_index_shared(
                codebase_path,
                &mut file_meta_store,
                stores,
            )
            .await?
            {
                file_meta_store.save(db_path)?;
            }

            // Find files that need re-indexing (new or content changed)
            let mut files_to_reindex: Vec<PathBuf> = Vec::new();
            let mut chunks_to_delete: Vec<u32> = Vec::new();

            for file_info in &files {
                let key = crate::cache::storage_key(&file_info.path, codebase_path);
                let (needs_reindex, old_chunk_ids) =
                    file_meta_store.check_file(&file_info.path, &key)?;
                if needs_reindex {
                    chunks_to_delete.extend(old_chunk_ids);
                    files_to_reindex.push(file_info.path.clone());
                }
            }

            // Find files that were deleted (tracked in metadata but not on disk)
            let deleted_files = file_meta_store.find_deleted_files(codebase_path);

            // Phase 3.6: heal mixed generations on LIVE files. A failed FTS
            // commit used to leave the failed attempt's vector chunks
            // untracked (never in file_meta) while the tracked generation's
            // ids were already deleted from the vector store — search (FTS)
            // and get_chunk (vector) then disagreed (the field-reported stale-index
            // symptom). Delete untracked vector ids; queue tracked files
            // whose ids are missing from the vector store for Phase 4.
            {
                let vs_file_chunks = {
                    let vstore = stores.vector_store.read().await;
                    vstore.get_chunks_by_file()?
                };
            let tracked: std::collections::HashSet<u32> =
                file_meta_store.tracked_chunk_ids();
            let mut untracked_ids: Vec<u32> = Vec::new();
            for (vs_path, chunk_ids) in &vs_file_chunks {
                if !codebase_path.join(vs_path).exists() {
                    continue; // ghost files: Phase 3.5 owns them
                }
                untracked_ids.extend(chunk_ids.iter().filter(|id| !tracked.contains(id)));
            }
            let mut heal_files: Vec<PathBuf> = Vec::new();
            for key in file_meta_store.tracked_files() {
                let Some(meta_ids) = file_meta_store.file_chunk_ids(key) else {
                    continue;
                };
                if !codebase_path.join(key).exists() {
                    continue;
                }
                let missing = meta_ids
                    .iter()
                    .filter(|id| {
                        !vs_file_chunks
                            .get(key)
                            .is_some_and(|v| v.contains(id))
                    })
                    .count();
                if missing > 0 {
                    let p = codebase_path.join(key);
                    if !files_to_reindex.contains(&p) {
                        heal_files.push(p);
                    }
                }
            }
            if !untracked_ids.is_empty() || !heal_files.is_empty() {
                info!(
                    "🧹 Healing mixed generations: {} untracked vector chunks, {} live files missing tracked chunks",
                    untracked_ids.len(),
                    heal_files.len()
                );
                if !untracked_ids.is_empty() {
                    {
                        let mut vstore = stores.vector_store.write().await;
                        vstore.delete_chunks(&untracked_ids)?;
                    }
                    {
                        let vector_store = Arc::clone(&stores.vector_store);
                        tokio::task::spawn_blocking(move || {
                            let mut vstore = vector_store.blocking_write();
                            vstore.build_index()
                        })
                        .await
                        .map_err(|e| anyhow::anyhow!("build_index task panicked: {}", e))??;
                    }
                    {
                        let mut fstore = stores.fts_store.write().await;
                        for &cid in &untracked_ids {
                            let _ = fstore.delete_chunk(cid);
                        }
                        fstore.commit()?;
                    }
                }
                files_to_reindex.extend(heal_files);
            }
        }

            if files_to_reindex.is_empty() && deleted_files.is_empty() {
                info!("✅ Branch refresh: index is up to date, no changes needed");
                return Ok(());
            }

            info!(
                "🔍 Branch refresh analysis: {} to re-index, {} stale to remove, {} old chunks to clean",
                files_to_reindex.len(),
                deleted_files.len(),
                chunks_to_delete.len()
            );

            // Phase 3: Collect ALL chunk IDs to delete (changed + deleted files)
            for (_file_path, chunk_ids) in &deleted_files {
                chunks_to_delete.extend(chunk_ids);
            }

            // Batch-delete all stale chunks from both stores
            if !chunks_to_delete.is_empty() {
                {
                    let mut vstore = stores.vector_store.write().await;
                    vstore.delete_chunks(&chunks_to_delete)?;
                }
                {
                    let mut fstore = stores.fts_store.write().await;
                    for &chunk_id in &chunks_to_delete {
                        fstore.delete_chunk(chunk_id)?;
                    }
                    fstore.commit()?;
                }
            }

            // Remove deleted files from FileMetaStore
            let mut deleted_count = deleted_files.len();
            for (file_path, _chunk_ids) in &deleted_files {
                file_meta_store.remove_file(file_path);
            }

            // Persist deletions before re-indexing: a crash mid-pass must not
            // lose them. The batched pass then updates + saves this same
            // in-memory store once per batch.
            file_meta_store.save(db_path)?;

            // Rebuild vector index after FileMetaStore-based deletions.
            // `build_index()` is CPU-heavy — run it on `spawn_blocking`.
            {
                let vector_store = Arc::clone(&stores.vector_store);
                tokio::task::spawn_blocking(move || {
                    let mut vstore = vector_store.blocking_write();
                    vstore.build_index()
                })
                .await
                .map_err(|e| anyhow::anyhow!("build_index task panicked: {}", e))??;
            }

            // Phase 3.5: VectorStore-direct orphan cleanup
            // FileMetaStore may not track all ghost chunks (from pre-fix indexing runs).
            // Directly scan the VectorStore for chunks referencing files not on disk.
            {
                let vstore = stores.vector_store.read().await;
                let vs_file_chunks = vstore.get_chunks_by_file()?;
                drop(vstore); // Release read lock before potential write

                let mut orphan_chunk_ids: Vec<u32> = Vec::new();
                let mut orphan_file_count = 0usize;

                for (vs_path, chunk_ids) in &vs_file_chunks {
                    // Stored chunk paths are project-relative; resolve against
                    // the codebase root for the on-disk existence check.
                    if !codebase_path.join(vs_path).exists() {
                        orphan_chunk_ids.extend(chunk_ids);
                        orphan_file_count += 1;
                    }
                }

                if !orphan_chunk_ids.is_empty() {
                    info!(
                        "🧹 Found {} orphan chunks across {} ghost files in VectorStore (not tracked by FileMetaStore)",
                        orphan_chunk_ids.len(),
                        orphan_file_count
                    );

                    // Delete orphan chunks from VectorStore, then rebuild the
                    // HNSW index off the async executor (CPU-heavy).
                    {
                        let mut vstore = stores.vector_store.write().await;
                        vstore.delete_chunks(&orphan_chunk_ids)?;
                    }
                    {
                        let vector_store = Arc::clone(&stores.vector_store);
                        tokio::task::spawn_blocking(move || {
                            let mut vstore = vector_store.blocking_write();
                            vstore.build_index()
                        })
                        .await
                        .map_err(|e| anyhow::anyhow!("build_index task panicked: {}", e))??;
                    }

                    // Delete orphan chunks from FtsStore
                    {
                        let mut fstore = stores.fts_store.write().await;
                        for &cid in &orphan_chunk_ids {
                            let _ = fstore.delete_chunk(cid);
                        }
                        fstore.commit()?;
                    }

                    info!(
                        "✅ Cleaned {} orphan chunks from {} ghost files in VectorStore",
                        orphan_chunk_ids.len(),
                        orphan_file_count
                    );

                    deleted_count += orphan_file_count;
                }
            }

            // Phase 4: Re-index changed/new files — the same batched
            // mechanism as the serve refresh pass (one embed/insert/FTS
            // commit/file_meta save per batch, one HNSW build at the end).
            // Abort before the re-index pass if cancellation arrived during
            // the deletion/orphan-cleanup phases above.
            Self::ensure_indexing_active(cancel_token)?;
            let reindex_count = files_to_reindex.len();
            if !files_to_reindex.is_empty() {
                // Warn + continue (not `?`): the old per-file loop degraded
                // gracefully when the model was unavailable or unresolvable,
                // and a failed batch must not turn the whole refresh into an
                // error — the healed deletions above are already durable.
                let batch = async {
                    let (refresh_model, _refresh_dims) = Self::resolve_embed_model(db_path)?;
                    let reindex_infos: Vec<crate::file::FileInfo> = files_to_reindex
                        .iter()
                        .map(|p| crate::file::FileInfo {
                            path: p.clone(),
                            language: crate::file::Language::from_path(p),
                            size: 0,
                        })
                        .collect();
                    Self::index_files_in_batches(
                        codebase_path,
                        db_path,
                        stores,
                        &reindex_infos,
                        &mut file_meta_store,
                        refresh_model,
                        cancel_token,
                        embedding_pool,
                        None,
                        // A branch switch can flip most of the tree at once;
                        // it is a full-index pass in everything but name, so
                        // it embeds on the CPU twin (with the pool absent —
                        // CLI/standalone — the Fresh arm keeps the old
                        // behavior). ALL cores, no reserve: the operator just
                        // switched branches and is blocked until search
                        // answers — the one full-index moment where speed
                        // beats the desktop reserve.
                        FullIndexPass::TwinBoosted,
                    )
                    .await
                };
                if let Err(e) = batch.await {
                    warn!(
                        "⚠️  Batched re-index of {} file(s) failed: {e:#}",
                        reindex_count
                    );
                }
            }

            let elapsed = start.elapsed();
            info!(
                "✅ Branch refresh complete: {} re-indexed, {} stale removed in {:.2}s",
                reindex_count,
                deleted_count,
                elapsed.as_secs_f64()
            );

            Ok(())
        }
        .await;
        set_quiet(false);
        result
    }

    /// Check if initial indexing is needed.
    async fn needs_initial_indexing(path: &Path) -> Result<bool> {
        // Check for DB_DIR_NAME directory (the only correct path)
        let db_path = path.join(DB_DIR_NAME);
        let meta_db_path = db_path.join(FILE_META_DB_NAME);

        if !meta_db_path.exists() {
            debug!(
                "📂 File metadata database not found at: {}",
                meta_db_path.display()
            );
            return Ok(true);
        }

        // Check if database is empty or corrupted
        // This is a simplified check - in production you might want more sophisticated checks
        Ok(false)
    }

    /// Perform initial full indexing.
    #[allow(dead_code)]
    async fn perform_initial_indexing(path: &Path) -> Result<()> {
        info!("🔨 Performing full indexing (this may take a while)...");
        let start = std::time::Instant::now();

        // Call the index function from the parent module
        // Parameters: path, dry_run, force, global, model
        super::index(
            Some(path.to_path_buf()),
            false,
            false,
            false,
            None,
            false,
            None,
            CancellationToken::new(),
        )
        .await?;

        let elapsed = start.elapsed();
        info!(
            "✅ Full indexing completed in {:.2}s",
            elapsed.as_secs_f64()
        );

        Ok(())
    }

    /// Perform incremental index refresh.
    async fn perform_incremental_refresh(path: &Path) -> Result<()> {
        info!("🔄 Performing incremental index refresh...");
        let start = std::time::Instant::now();

        // Call the quiet index function from the parent module (no CLI output)
        // For incremental refresh, we use force=false which enables incremental mode
        super::index_quiet(
            Some(path.to_path_buf()),
            false,
            false,
            CancellationToken::new(),
        )
        .await?;

        let elapsed = start.elapsed();
        info!(
            "✅ Incremental refresh completed in {:.2}s",
            elapsed.as_secs_f64()
        );

        Ok(())
    }

    /// Best-effort removal of a failed attempt's fresh chunk_ids from both
    /// stores. Called when a batch publish failed after the vector insert:
    /// without this the ids are orphaned (never in file_meta, so no later
    /// pass can find them). file_meta is deliberately untouched — it still
    /// names the previous generation, so the next pass heals clean.
    async fn rollback_vector_insert(stores: &SharedStores, chunk_ids: &[u32]) {
        {
            let mut store = stores.vector_store.write().await;
            let _ = store.delete_chunks(chunk_ids);
        }
        {
            let mut fts_store = stores.fts_store.write().await;
            for id in chunk_ids {
                let _ = fts_store.delete_chunk(*id);
            }
            let _ = fts_store.commit();
        }
    }

    /// Batched removal for the FSW delete wave: ONE `FileMetaStore` load,
    /// ONE vector delete, ONE FTS delete+commit and ONE save for the whole
    /// wave. The old per-file path paid ~2 MB of metadata I/O plus one LMDB
    /// transaction PER CHUNK on every file (35-87s per removal batch under
    /// load, serve log 10/11).
    ///
    /// A removed path may be a directory: tracked files under its normalized
    /// prefix are removed with it (the Windows `rm -rf` shape, which emits a
    /// single Remove event for the directory itself). Not-tracked paths are
    /// skipped; an entry whose ids were already gone still gets cleared and
    /// persisted. Returns the number of tracked entries removed.
    async fn remove_files_from_index_batched(
        codebase_path: &Path,
        db_path: &Path,
        stores: &SharedStores,
        files_to_remove: &[PathBuf],
    ) -> Result<usize> {
        use crate::cache::FileMetaStore;
        use std::collections::HashSet;

        // Model identity from metadata.json, read ONCE for the whole wave.
        let metadata_path = db_path.join("metadata.json");
        if !metadata_path.exists() {
            debug!("No metadata found, skipping removal");
            return Ok(0);
        }
        let metadata: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&metadata_path)?)?;
        let dimensions = metadata["dimensions"].as_u64().unwrap_or(384) as usize;
        let model_name = metadata["model_short_name"]
            .as_str()
            .unwrap_or("minilm-l6-q");

        let mut file_meta_store = FileMetaStore::load_or_create(db_path, model_name, dimensions)?;

        // Collect every removal target: the given paths, plus tracked files
        // under any of them that acts as a directory prefix.
        let mut keys: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for file_path in files_to_remove {
            let key = crate::cache::storage_key(file_path, codebase_path);
            if seen.insert(key.clone()) {
                keys.push(key);
            }
            // The prefix must be PROJECT-RELATIVE: tracked keys are relative
            // keys, and the FSW hands us absolute paths — the old loop
            // prefixed with the absolute path, so directory removals never
            // found their children (the rm -rf wave left them indexed).
            let dir_prefix = format!("{}/", crate::cache::storage_key(file_path, codebase_path));
            for tracked in file_meta_store.tracked_files() {
                if tracked.starts_with(&dir_prefix) && seen.insert(tracked.clone()) {
                    keys.push(tracked.clone());
                }
            }
        }

        // remove_file returns the previous chunk ids per key and clears the
        // entry in memory; the store is persisted once below.
        let mut stale_ids: Vec<u32> = Vec::new();
        let mut mutated = false;
        let mut removed = 0usize;
        for key in &keys {
            if let Some(meta) = file_meta_store.remove_file(key) {
                mutated = true;
                stale_ids.extend(meta.chunk_ids);
                removed += 1;
            }
        }

        if mutated {
            if !stale_ids.is_empty() {
                debug!(
                    "Removing {} stale chunk(s) for {} file(s)",
                    stale_ids.len(),
                    removed
                );
                {
                    let mut store = stores.vector_store.write().await;
                    store.delete_chunks(&stale_ids)?;
                }
                {
                    let mut fts_store = stores.fts_store.write().await;
                    for id in &stale_ids {
                        fts_store.delete_chunk(*id)?;
                    }
                    fts_store.commit()?;
                }
            }
            file_meta_store.save(db_path)?;
            info!("🗑️  Removed {} file(s) from the index", removed);
        }

        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::FileMetaStore;
    use crate::constants::WRITER_LOCK_FILE;
    use crate::watch::watcher_with_isolated_home;
    use codesearch_core::index::acquire_writer_lock;
    use serial_test::serial;
    use tempfile::tempdir;
    use tokio::sync::RwLock;

    /// The watcher a constructor builds must carry the registry-derived
    /// nested-root exclusion. Mutation guard: dropping the
    /// `with_nested_roots` wiring here (or emptying the helper) must fail
    /// here — the gate itself is pinned by the injected-roots tests in
    /// watch/mod.rs.
    #[tokio::test]
    #[serial]
    async fn constructor_wires_registry_nested_roots_into_the_watcher() {
        let temp = tempdir().unwrap();
        let parent = temp.path().join("umbrella");
        let child = parent.join("tools/audit");
        std::fs::create_dir_all(&child).unwrap();
        let repos_path = temp.path().join("repos.json");
        crate::db_discovery::repos::ReposConfig {
            repos: std::collections::HashMap::from([
                ("umbrella".to_string(), parent.clone()),
                ("audit".to_string(), child.clone()),
            ]),
            ..Default::default()
        }
        .save_to(&repos_path)
        .unwrap();
        let _env = crate::testing::EnvRestore::set(&[(
            crate::constants::REPOS_CONFIG_ENV,
            repos_path.to_str().unwrap(),
        )]);

        let db_path = parent.join(DB_DIR_NAME);
        std::fs::create_dir_all(&db_path).unwrap();
        crate::cache::FileMetaStore::new("test-model".to_string(), 4)
            .save(&db_path)
            .unwrap();
        let stores = create_test_stores(&db_path, 4).await;

        let im = IndexManager::new_without_refresh(&parent, stores.into(), None)
            .await
            .expect("manager with an existing index");
        assert_eq!(
            im.watcher.lock().await.nested_roots_for_tests().to_vec(),
            vec![PathBuf::from(crate::cache::normalize_path(&child))],
            "the constructor must pass the registry-derived nested roots"
        );
    }

    /// The watcher must classify every restore input by file NAME,
    /// case-insensitively (NuGet honours lowercase nuget.config on
    /// case-sensitive filesystems), and must not classify lookalikes.
    #[test]
    fn restore_input_classification_table() {
        let cases = [
            ("Directory.Packages.props", true),
            ("directory.packages.props", true),
            ("Directory.Build.props", true),
            ("Directory.Build.targets", true),
            ("nuget.config", true),
            ("NuGet.CONFIG", true),
            ("global.json", true),
            // Lookalikes that must NOT trigger a full rebuild.
            ("Global.json.bak", false),
            ("MyNuGet.config", false),
            ("Program.cs", false),
            ("Directory.Packages.props.bak", false),
            ("packages.props", false),
        ];
        for (name, expected) in cases {
            assert_eq!(
                is_csharp_restore_input(Path::new(name)),
                expected,
                "file name: {name}"
            );
            // Same answer through a directory-bearing path.
            let nested = Path::new("src").join(name);
            assert_eq!(
                is_csharp_restore_input(&nested),
                expected,
                "nested path: {nested:?}"
            );
        }
    }

    /// The per-event decision the FSW arms rely on: .cs feeds the
    /// per-project incremental, a restore input the FULL-rebuild debounce,
    /// .ts/.tsx the TypeScript one — this is the wiring the deliverable
    /// behaviour depends on, pinned without driving the async loop.
    #[test]
    fn symbol_rebuild_event_classification_table() {
        use SymbolRebuildTrigger::*;
        let cases = [
            ("src/Acme.Core.cs", CSharpIncremental),
            ("Acme.cs", CSharpIncremental),
            ("Directory.Packages.props", CSharpRestoreInput),
            ("nuget.config", CSharpRestoreInput),
            ("Directory.Build.targets", CSharpRestoreInput),
            ("global.json", CSharpRestoreInput),
            ("src/app.ts", TypeScript),
            ("src/app.tsx", TypeScript),
            ("src/app.mts", TypeScript),
            ("src/main.rs", RustIncremental),
            ("Cargo.toml", RustReloadInput),
            ("Cargo.lock", RustReloadInput),
            ("README.md", None),
            ("Directory.Packages.props.bak", None),
        ];
        for (path, expected) in cases {
            assert_eq!(
                classify_symbol_rebuild_event(Path::new(path)),
                expected,
                "path: {path}"
            );
        }
    }

    /// Matrix for the debounced Git HEAD-move flush decision: not-pending
    /// never flushes, a quiet window elapsed flushes, and a continuous move
    /// storm (each move resets quiet, cap not yet reached) stays pending
    /// until the staleness cap fires.
    #[test]
    fn branch_flush_due_decision_matrix() {
        let quiet = std::time::Duration::from_millis(SCIP_CSHARP_DEBOUNCE_MS);
        let cap = std::time::Duration::from_millis(SCIP_BRANCH_DEBOUNCE_MAX_MS);

        // Not pending → never flushes, even past the cap.
        let t = std::time::Instant::now();
        assert!(!branch_flush_due(false, Some(t), Some(t), t + cap * 2));

        // Pending, quiet window elapsed since the last move → flushes.
        let first = std::time::Instant::now();
        assert!(branch_flush_due(
            true,
            Some(first),
            Some(first),
            first + quiet
        ));

        // THE STORM: moves keep coming (30s since the last one, < quiet)
        // but the cap since the first move is exceeded → flushes anyway.
        let first = std::time::Instant::now();
        let last = first + cap - std::time::Duration::from_secs(30);
        assert!(branch_flush_due(true, Some(first), Some(last), first + cap));

        // Pending, within both windows → stays pending.
        let first = std::time::Instant::now();
        assert!(!branch_flush_due(
            true,
            Some(first),
            Some(first),
            first + quiet - std::time::Duration::from_secs(1)
        ));
    }

    /// Incremental→Full threshold: at or below the cap incrementals stay,
    /// one group past it a Full replaces N cold incremental runs.
    #[test]
    fn incremental_group_cap_hit_threshold() {
        assert!(!incremental_group_cap_hit(0));
        assert!(!incremental_group_cap_hit(1));
        assert!(!incremental_group_cap_hit(CSHARP_MAX_INCREMENTAL_GROUPS));
        assert!(incremental_group_cap_hit(CSHARP_MAX_INCREMENTAL_GROUPS + 1));
    }

    /// #277: a removal that raced a recreation re-queues only what is
    /// back on disk — the recreated path flips to to-index with its .cs
    /// deletion cancelled, a genuinely deleted path stays queued for
    /// removal and must not resurrect.
    #[test]
    #[serial]
    fn requeue_recreated_removals_promotes_existing_and_cancels_deletion() {
        let temp = tempdir().unwrap();
        let watcher = watcher_with_isolated_home(temp.path().to_path_buf());
        let alive = temp.path().join("Alive.cs");
        let gone = temp.path().join("Gone.rs");
        std::fs::write(&alive, "class Alive {}").unwrap();

        let mut files_to_index = HashSet::new();
        let mut files_to_remove: HashSet<PathBuf> =
            [alive.clone(), gone.clone()].into_iter().collect();
        let mut cs_modified = HashSet::new();
        let mut cs_deleted: HashSet<PathBuf> = [alive.clone()].into_iter().collect();
        let mut cs_last_event_time = None;
        let mut ts_modified = HashSet::new();
        let mut ts_deleted = HashSet::new();
        let mut ts_last_event_time = None;
        let mut restore_inputs_changed = false;
        let mut restore_input_last_event_time = None;
        let mut rs_modified = HashSet::new();
        let mut rs_deleted = HashSet::new();
        let mut rs_last_event_time = None;
        let mut rust_reload_inputs_changed = false;
        let mut rust_reload_last_event_time = None;

        let now = std::time::Instant::now();
        let requeued = requeue_recreated_removals(
            &watcher,
            &[alive.clone(), gone.clone()],
            now,
            &mut files_to_index,
            &mut files_to_remove,
            &mut cs_modified,
            &mut cs_deleted,
            &mut cs_last_event_time,
            &mut ts_modified,
            &mut ts_deleted,
            &mut ts_last_event_time,
            &mut restore_inputs_changed,
            &mut restore_input_last_event_time,
            &mut rs_modified,
            &mut rs_deleted,
            &mut rs_last_event_time,
            &mut rust_reload_inputs_changed,
            &mut rust_reload_last_event_time,
        );

        assert_eq!(requeued, 1);
        assert!(files_to_index.contains(&alive));
        assert!(!files_to_remove.contains(&alive));
        assert!(cs_modified.contains(&alive));
        assert!(!cs_deleted.contains(&alive));
        // Timer reset like the Modified arm, else the debounce gate reads
        // {non-empty set, None timer} and strands the path forever.
        assert_eq!(cs_last_event_time, Some(now));
        assert!(!restore_inputs_changed);
        // Genuinely deleted: stays queued, never resurrected.
        assert!(files_to_remove.contains(&gone));
        assert!(!files_to_index.contains(&gone));
    }

    /// The recreated-path promotion classifies like the Modified arm:
    /// a .ts file feeds the TypeScript debounce, a restore input raises
    /// the FULL-rebuild flag.
    #[test]
    #[serial]
    fn requeue_recreated_removals_classifies_ts_and_restore_inputs() {
        let temp = tempdir().unwrap();
        let watcher = watcher_with_isolated_home(temp.path().to_path_buf());
        let ts_file = temp.path().join("app.ts");
        let restore_file = temp.path().join("Directory.Packages.props");
        std::fs::write(&ts_file, "export const x = 1;").unwrap();
        std::fs::write(&restore_file, "<Project />").unwrap();

        let mut files_to_index = HashSet::new();
        let mut files_to_remove: HashSet<PathBuf> = [ts_file.clone(), restore_file.clone()]
            .into_iter()
            .collect();
        let mut cs_modified = HashSet::new();
        let mut cs_deleted = HashSet::new();
        let mut cs_last_event_time = None;
        let mut ts_modified = HashSet::new();
        let mut ts_deleted: HashSet<PathBuf> = [ts_file.clone()].into_iter().collect();
        let mut ts_last_event_time = None;
        let mut restore_inputs_changed = false;
        let mut restore_input_last_event_time = None;
        let mut rs_modified = HashSet::new();
        let mut rs_deleted = HashSet::new();
        let mut rs_last_event_time = None;
        let mut rust_reload_inputs_changed = false;
        let mut rust_reload_last_event_time = None;

        let now = std::time::Instant::now();
        let requeued = requeue_recreated_removals(
            &watcher,
            &[ts_file.clone(), restore_file.clone()],
            now,
            &mut files_to_index,
            &mut files_to_remove,
            &mut cs_modified,
            &mut cs_deleted,
            &mut cs_last_event_time,
            &mut ts_modified,
            &mut ts_deleted,
            &mut ts_last_event_time,
            &mut restore_inputs_changed,
            &mut restore_input_last_event_time,
            &mut rs_modified,
            &mut rs_deleted,
            &mut rs_last_event_time,
            &mut rust_reload_inputs_changed,
            &mut rust_reload_last_event_time,
        );

        assert_eq!(requeued, 2);
        assert!(ts_modified.contains(&ts_file));
        assert!(!ts_deleted.contains(&ts_file));
        assert_eq!(ts_last_event_time, Some(now));
        assert_eq!(restore_input_last_event_time, Some(now));
        assert!(restore_inputs_changed);
        assert!(cs_modified.is_empty());
        assert_eq!(cs_last_event_time, None);
    }

    /// A recreated path re-queues only when a Create event would carry
    /// it: gitignored build output (bin/Debug — both a binary artifact
    /// and a text file copied there by the build) stays out of the text
    /// batch and keeps its removal, so delete+recreate churn over build
    /// output cannot re-enter the index through the requeue side door.
    #[test]
    #[serial]
    fn requeue_recreated_removals_respects_the_watchable_gate() {
        let temp = tempdir().unwrap();
        std::fs::write(temp.path().join(".gitignore"), "[Bb]in/\n").unwrap();
        let watcher = watcher_with_isolated_home(temp.path().to_path_buf());

        let src = temp.path().join("src/main.rs");
        let bin_artifact = temp.path().join("src/app/bin/Debug/net8.0/App.pdb");
        let bin_text = temp.path().join("src/app/bin/Debug/net8.0/copied.xml");
        std::fs::create_dir_all(bin_artifact.parent().unwrap()).unwrap();
        std::fs::write(&src, "fn main() {}").unwrap();
        std::fs::write(&bin_artifact, [0x00u8, 0xff, 0xfe, 0x00]).unwrap();
        std::fs::write(&bin_text, "<x/>").unwrap();

        let mut files_to_index = HashSet::new();
        let mut files_to_remove: HashSet<PathBuf> =
            [src.clone(), bin_artifact.clone(), bin_text.clone()]
                .into_iter()
                .collect();
        let mut cs_modified = HashSet::new();
        let mut cs_deleted = HashSet::new();
        let mut cs_last_event_time = None;
        let mut ts_modified = HashSet::new();
        let mut ts_deleted = HashSet::new();
        let mut ts_last_event_time = None;
        let mut restore_inputs_changed = false;
        let mut restore_input_last_event_time = None;
        let mut rs_modified = HashSet::new();
        let mut rs_deleted = HashSet::new();
        let mut rs_last_event_time = None;
        let mut rust_reload_inputs_changed = false;
        let mut rust_reload_last_event_time = None;

        let now = std::time::Instant::now();
        let requeued = requeue_recreated_removals(
            &watcher,
            &[src.clone(), bin_artifact.clone(), bin_text.clone()],
            now,
            &mut files_to_index,
            &mut files_to_remove,
            &mut cs_modified,
            &mut cs_deleted,
            &mut cs_last_event_time,
            &mut ts_modified,
            &mut ts_deleted,
            &mut ts_last_event_time,
            &mut restore_inputs_changed,
            &mut restore_input_last_event_time,
            &mut rs_modified,
            &mut rs_deleted,
            &mut rs_last_event_time,
            &mut rust_reload_inputs_changed,
            &mut rust_reload_last_event_time,
        );

        assert_eq!(requeued, 1);
        assert!(files_to_index.contains(&src));
        assert!(!files_to_remove.contains(&src));
        // Gate-rejected: not re-indexed, the removal stands.
        assert!(!files_to_index.contains(&bin_artifact));
        assert!(files_to_remove.contains(&bin_artifact));
        assert!(!files_to_index.contains(&bin_text));
        assert!(files_to_remove.contains(&bin_text));
    }

    /// The text quiet gate: default 5 s, a valid env override wins, an
    /// absent or unparseable value falls back to the default, and anything
    /// below the floor clamps up — the flush loop must never spin per tick.
    #[test]
    fn fsw_text_quiet_resolution_table() {
        assert_eq!(DEFAULT_FSW_TEXT_QUIET_MS, 5000);
        assert_eq!(MIN_FSW_TEXT_QUIET_MS, 250);
        let cases = [
            (None, DEFAULT_FSW_TEXT_QUIET_MS),
            (Some("3000"), 3000),
            (Some(" 1500 "), 1500),
            (Some("0"), MIN_FSW_TEXT_QUIET_MS),
            (Some("249"), MIN_FSW_TEXT_QUIET_MS),
            (Some("250"), 250),
            (Some(""), DEFAULT_FSW_TEXT_QUIET_MS),
            (Some("abc"), DEFAULT_FSW_TEXT_QUIET_MS),
            (Some("-1"), DEFAULT_FSW_TEXT_QUIET_MS),
        ];
        for (env_val, expected) in cases {
            assert_eq!(
                resolve_fsw_text_quiet_ms(env_val),
                expected,
                "env value: {env_val:?}"
            );
        }
    }

    /// The grouped incremental rebuild's terminal-signal ordering: a real
    /// failure beats an abandonment (exhausted groups leave the previous
    /// index live — warning — but a genuine failure must render red), and
    /// an abandonment beats success. Pins the decision the watcher path
    /// relies on, without driving the async loop — the same
    /// extract-and-table-test shape as the serve layer's classifier.
    #[test]
    fn grouped_rebuild_signal_priority_table() {
        use SymbolRebuildSignal::*;
        let real = "MDB_BAD_VALSIZE: put failed".to_string();
        let exhausted = "dotnet restore did not finish within 3 attempts".to_string();
        let warnings = vec!["MSBuild advisory".to_string()];
        let cases = [
            (
                "real failure beats abandonment",
                Some(real.clone()),
                Some(exhausted.clone()),
                Failed(real.clone()),
            ),
            (
                "abandonment beats success",
                None,
                Some(exhausted.clone()),
                Abandoned(exhausted.clone()),
            ),
            (
                "clean run keeps the surviving warnings",
                None,
                None,
                Succeeded {
                    index_warnings: warnings.clone(),
                },
            ),
        ];
        for (label, last_error, last_abandon, expected) in cases {
            assert_eq!(
                grouped_rebuild_signal(last_error, last_abandon, warnings.clone()),
                expected,
                "case: {label}"
            );
        }
    }

    /// Dropping the last `Arc<SharedStores>` must release every handle inside
    /// the DB directory — the precondition `index rm`'s delete path depends on.
    ///
    /// Pins the Windows manifestation of a heed 0.20 leak fixed in
    /// `TrackedEnv::drop`: the `OPENED_ENV` cache entry held a strong `Env`
    /// clone, so `mdb_env_close` never ran after a plain drop and
    /// `data.mdb`/`lock.mdb` stayed locked for the life of the process —
    /// `serve::tests::index_rm_deletes_db_while_serve_holds_real_lmdb_env`
    /// failed deterministically on os error 32 through the whole 60 s retry
    /// budget with an EMPTY LMDB registry (the holder was invisible to it).
    /// This is the serve-free, instant version of that acceptance test.
    #[test]
    fn sharedstores_drop_releases_db_dir_for_deletion() {
        let tmp = tempdir().unwrap();
        let db = tmp.path().join(".codesearch.db");
        let stores = SharedStores::new(&db, 384).expect("open SharedStores");
        assert!(
            !crate::lmdb_registry::open_holders_under(&db).is_empty(),
            "holder must be visible while SharedStores lives"
        );
        drop(stores);
        assert!(
            crate::lmdb_registry::open_holders_under(&db).is_empty(),
            "registry must drain after the last Arc<SharedStores> drops"
        );
        std::fs::remove_dir_all(&db)
            .expect("db dir must be deletable after SharedStores drops (no leaked LMDB handles)");
    }

    /// The pool arm must be taken exactly when a pool is present, carrying
    /// that same pool; `None` must select a fresh service; a full-index
    /// pass (force / new-repo) must select the CPU twin arm — boosted or
    /// not — and the boost flag must ride along to the twin. Pins the arm
    /// selection both embed call sites share — no model is loaded here
    /// (`EmbeddingServicePool::new` is a plain constructor).
    #[test]
    fn embed_service_choice_selects_pool_when_present_and_fresh_when_none() {
        let pool = Arc::new(EmbeddingServicePool::new(None));
        match embed_service_choice(Some(&pool), FullIndexPass::Off) {
            EmbeddingSource::Pool(p) => assert!(Arc::ptr_eq(&p, &pool)),
            EmbeddingSource::CpuFull { .. } => {
                panic!("Some(pool) with an incremental pass must not select CpuFull")
            }
            EmbeddingSource::Fresh => panic!("Some(pool) must select Pool, got Fresh"),
        }
        match embed_service_choice(Some(&pool), FullIndexPass::Twin) {
            EmbeddingSource::CpuFull { pool: p, boost } => {
                assert!(Arc::ptr_eq(&p, &pool));
                assert!(!boost, "the default twin keeps the two-core reserve");
            }
            EmbeddingSource::Pool(_) => panic!("full-index must select CpuFull, got Pool"),
            EmbeddingSource::Fresh => {
                panic!("full-index with a pool must select CpuFull, got Fresh")
            }
        }
        match embed_service_choice(Some(&pool), FullIndexPass::TwinBoosted) {
            EmbeddingSource::CpuFull { pool: p, boost } => {
                assert!(Arc::ptr_eq(&p, &pool));
                assert!(boost, "a boosted pass must carry boost=true to the twin");
            }
            EmbeddingSource::Pool(_) => panic!("boosted must select CpuFull, got Pool"),
            EmbeddingSource::Fresh => {
                panic!("boosted with a pool must select CpuFull, got Fresh")
            }
        }
        assert!(matches!(
            embed_service_choice(None, FullIndexPass::Off),
            EmbeddingSource::Fresh
        ));
        assert!(matches!(
            embed_service_choice(None, FullIndexPass::TwinBoosted),
            EmbeddingSource::Fresh
        ));
    }

    /// The hot-switch registry round-trips request → requested → clear, and
    /// one repo's request never leaks into another's path. Unique temp paths
    /// + explicit cleanup because the registry is process-global.
    #[test]
    #[serial_test::serial]
    fn boost_registry_round_trips_and_stays_scoped_per_db() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.codesearch.db");
        let b = tmp.path().join("b.codesearch.db");
        boost_clear(&a); // isolate from any earlier failed run
        boost_request(&a);
        assert!(boost_requested(&a), "request must be visible");
        assert!(!boost_requested(&b), "no cross-repo leak");
        boost_clear(&a);
        assert!(!boost_requested(&a), "clear must consume the request");
        boost_clear(&a); // double clear is a no-op
    }

    /// `effective_pass` is the hot-switch seam: a pending request upgrades
    /// ANY pass to the all-cores twin (incremental GPU passes switch
    /// mid-flight too); without one, the pass runs as it started.
    #[test]
    #[serial_test::serial]
    fn effective_pass_upgrades_only_while_a_request_is_pending() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("db.codesearch.db");
        boost_clear(&db);
        assert_eq!(effective_pass(FullIndexPass::Off, &db), FullIndexPass::Off);
        assert_eq!(
            effective_pass(FullIndexPass::Twin, &db),
            FullIndexPass::Twin
        );
        boost_request(&db);
        assert_eq!(
            effective_pass(FullIndexPass::Off, &db),
            FullIndexPass::TwinBoosted,
            "a running incremental pass must switch to the all-cores twin"
        );
        assert_eq!(
            effective_pass(FullIndexPass::Twin, &db),
            FullIndexPass::TwinBoosted
        );
        boost_clear(&db);
        assert_eq!(
            effective_pass(FullIndexPass::Off, &db),
            FullIndexPass::Off,
            "after the pass consumes the request, later passes run normal"
        );
    }

    /// `resolve_pass_budget` applies the env default to DEFAULT full-index
    /// passes only: `Twin` promotes when the env says boost, `Off` never
    /// changes, and an explicit `TwinBoosted` (the `b` key) is never
    /// demoted — even with the env set to `0`.
    #[test]
    fn resolve_pass_budget_promotes_only_the_default_twin() {
        assert_eq!(
            resolve_pass_budget(FullIndexPass::Twin, true),
            FullIndexPass::TwinBoosted,
            "env default on: a plain full-index pass claims all cores"
        );
        assert_eq!(
            resolve_pass_budget(FullIndexPass::Twin, false),
            FullIndexPass::Twin,
            "env 0: the twin keeps its two-core desktop reserve"
        );
        assert_eq!(
            resolve_pass_budget(FullIndexPass::TwinBoosted, false),
            FullIndexPass::TwinBoosted,
            "the explicit 'b' override is never demoted by the env"
        );
        assert_eq!(
            resolve_pass_budget(FullIndexPass::Off, true),
            FullIndexPass::Off,
            "an incremental pass is never promoted by the env"
        );
    }

    /// Helper: create metadata.json in db_path with given dimensions
    fn create_metadata_json(db_path: &Path, dimensions: usize) {
        let metadata = serde_json::json!({
            "dimensions": dimensions,
            "model_short_name": "test-model"
        });
        std::fs::write(
            db_path.join("metadata.json"),
            serde_json::to_string_pretty(&metadata).unwrap(),
        )
        .unwrap();
    }

    /// Helper: create writable SharedStores for testing (no writer lock)
    async fn create_test_stores(db_path: &Path, dimensions: usize) -> SharedStores {
        use crate::fts::FtsStore;
        use crate::vectordb::VectorStore;

        SharedStores {
            vector_store: Arc::new(RwLock::new(VectorStore::new(db_path, dimensions).unwrap())),
            fts_store: Arc::new(RwLock::new(FtsStore::new_with_writer(db_path).unwrap())),
            writer_lock: None,
            readonly: false,
            changes_count: std::sync::atomic::AtomicU64::new(0),
            job_gate: None,
            alias: None,
        }
    }

    #[test]
    fn shared_stores_new_creates_missing_db_directory() {
        // Regression: a brand-new repo's `.codesearch.db` directory does not exist
        // yet when the serve auto-register path (POST /repos) opens the stores.
        // SharedStores::new() must create it and acquire the writer lock, NOT fail
        // with "Database is locked by another process".
        let temp = tempdir().unwrap();
        // Intentionally do NOT create this directory — it must not exist.
        let db_path = temp.path().join("brand_new").join(DB_DIR_NAME);
        assert!(!db_path.exists(), "precondition: db dir must not exist yet");

        let stores = SharedStores::new(&db_path, 384)
            .expect("SharedStores::new must succeed on a non-existent db_path");

        assert!(db_path.exists(), "db directory should have been created");
        assert!(!stores.readonly, "should be opened in read-write mode");
        assert!(
            db_path.join(WRITER_LOCK_FILE).exists(),
            "writer lock file should have been created"
        );
    }

    /// `SharedStores::new` must keep the FTS writer lazy: an eager tantivy
    /// writer parked its pipeline threads (workers + segment updater + merge
    /// pool) for every warm repo for as long as serve held the store — a
    /// 500-repo pool was observed with ~4 500 resident OS threads. The
    /// writer must materialize only on the first actual write, and the
    /// Manual-policy reader must see our own commit without any watcher.
    #[tokio::test]
    async fn shared_stores_new_keeps_fts_writer_lazy_until_first_write() {
        let temp = tempdir().unwrap();
        let db_path = temp.path().join(DB_DIR_NAME);
        let stores = SharedStores::new(&db_path, 384).unwrap();
        let tantivy_lock = db_path.join("fts").join(".tantivy-writer.lock");
        assert!(
            !tantivy_lock.exists(),
            "SharedStores::new must not materialize the tantivy writer"
        );

        {
            let mut fts = stores.fts_store.write().await;
            fts.add_chunk(7, "shared lazy writer probe", "probe.rs", None, "block")
                .unwrap();
            fts.commit().unwrap();
        }

        assert!(
            tantivy_lock.exists(),
            "first FTS write must materialize the writer and its lockfile"
        );
        let fts = stores.fts_store.read().await;
        let hits = fts.search("shared lazy", 10, None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].chunk_id, 7);
    }

    #[test]
    fn acquire_writer_lock_succeeds_for_missing_directory() {
        // acquire_writer_lock must create the db directory before placing the lock
        // file, so a fresh repo path yields a real lock rather than None.
        let temp = tempdir().unwrap();
        let db_path = temp.path().join("nested").join(DB_DIR_NAME);
        assert!(!db_path.exists());

        let lock = acquire_writer_lock(&db_path);
        assert!(
            lock.is_some(),
            "acquire_writer_lock should create the dir and acquire the lock"
        );
        assert!(db_path.join(WRITER_LOCK_FILE).exists());
    }

    /// The chunk-cap predicate is the batch-splitting decision; pin its edges
    /// here because the loop that uses it runs inside `spawn_blocking` and
    /// would otherwise need the ONNX embedding model.
    #[test]
    fn chunk_cap_predicate_table() {
        let cases = [
            // (consumed, accumulated_chunks, cap, expected)
            (0, 10_000, 5_000, false), // first file of a batch always proceeds
            (1, 4_999, 5_000, false),  // below the cap
            (1, 5_000, 5_000, true),   // exactly at the cap
            (1, 5_001, 5_000, true),   // one file overshot the cap
            (7, 10_000, 0, false),     // cap disabled
            (1, 0, 0, false),          // cap disabled, nothing accumulated
        ];
        for (consumed, accumulated, cap, expected) in cases {
            assert_eq!(
                chunk_cap_reached(consumed, accumulated, cap),
                expected,
                "chunk_cap_reached(consumed={consumed}, accumulated={accumulated}, cap={cap})"
            );
        }
    }

    /// Standalone CLI / `codesearch mcp` stores carry no gate and must keep
    /// their previous (unbounded) behaviour.
    #[tokio::test]
    async fn acquire_job_permit_is_none_for_ungated_stores() {
        let temp = tempdir().unwrap();
        let stores = create_test_stores(&temp.path().join("db"), 4).await;
        assert!(stores.acquire_job_permit().await.is_none());
    }

    /// Cancellation-aware acquisition: ungated stores must distinguish
    /// "proceed without a gate" from "cancelled", and a waiter cancelled while
    /// the only slot is held must abort promptly instead of parking.
    #[tokio::test]
    async fn acquire_job_permit_or_cancel_distinguishes_cancel_from_ungated() {
        let temp = tempdir().unwrap();
        let stores = create_test_stores(&temp.path().join("db"), 4).await;

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            stores.acquire_job_permit_or_cancel(&cancelled).await,
            crate::limits::JobAcquire::Cancelled
        ));
        assert!(matches!(
            stores
                .acquire_job_permit_or_cancel(&CancellationToken::new())
                .await,
            crate::limits::JobAcquire::Ready(None)
        ));

        // Gated: a waiter cancelled while the only slot is held aborts.
        let gate = crate::limits::JobGate::with_config(1, 0);
        let gated = Arc::new(
            create_test_stores(&temp.path().join("db2"), 4)
                .await
                .with_job_gate(Arc::clone(&gate)),
        );
        let held = gate.acquire().await;
        let waiter = CancellationToken::new();
        let canceller = waiter.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            canceller.cancel();
        });
        assert!(matches!(
            gated.acquire_job_permit_or_cancel(&waiter).await,
            crate::limits::JobAcquire::Cancelled
        ));
        drop(held);
    }

    /// The queued-phase publication: with the only heavy-job slot held, the
    /// wait registers a `queued` entry that is gone once the grant lands; a
    /// free slot publishes nothing; and a live pass's entry is never
    /// relabeled by a same-repo pass queuing behind the gate.
    #[tokio::test]
    async fn acquire_job_permit_publishing_queue_labels_only_a_real_wait() {
        let temp = tempdir().unwrap();
        let db = temp.path().join("db");
        let gate = crate::limits::JobGate::with_config(1, 0);
        let gated = Arc::new(
            create_test_stores(&db, 4)
                .await
                .with_job_gate(Arc::clone(&gate)),
        );
        let held = gate.acquire().await;

        // Slot held: the wait publishes the queued phase.
        let waiter = CancellationToken::new();
        let (gated2, db2, waiter2) = (gated.clone(), db.clone(), waiter.clone());
        let task = tokio::spawn(async move {
            IndexManager::acquire_job_permit_publishing_queue(&gated2, &db2, &waiter2).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            crate::index::progress::snapshot(&db)
                .expect("queued entry live")
                .phase,
            "queued"
        );

        // Grant: the queued entry is unregistered, the permit delivered.
        drop(held);
        let permit = task.await.unwrap().expect("granted");
        assert!(permit.is_some());
        assert!(crate::index::progress::snapshot(&db).is_none());
        drop(permit);

        // Free slot: nothing is published at all.
        IndexManager::acquire_job_permit_publishing_queue(&gated, &db, &CancellationToken::new())
            .await
            .unwrap();
        assert!(crate::index::progress::snapshot(&db).is_none());

        // A live pass's entry is never relabeled: with an embedding entry
        // present, a queued wait publishes nothing and leaves it intact.
        let live = crate::index::progress::begin(&db);
        live.set_phase(crate::index::progress::PHASE_EMBEDDING);
        let held2 = gate.acquire().await;
        let (gated3, db3) = (gated.clone(), db.clone());
        let task = tokio::spawn(async move {
            IndexManager::acquire_job_permit_publishing_queue(
                &gated3,
                &db3,
                &CancellationToken::new(),
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            crate::index::progress::snapshot(&db)
                .expect("live entry")
                .phase,
            "embedding",
            "a live pass must not be relabeled as queued"
        );
        drop(held2);
        task.await.unwrap().unwrap();
        assert_eq!(
            crate::index::progress::snapshot(&db)
                .expect("still live")
                .phase,
            "embedding"
        );
    }

    /// A gated refresh must (a) wait while the only slot is held and (b)
    /// release the slot when it finishes. The repo has NO changed files, so the
    /// refresh completes without loading the ONNX model.
    #[tokio::test]
    async fn gated_refresh_waits_for_a_free_slot_and_releases_it() {
        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        create_metadata_json(&db_path, 4);

        let gate = crate::limits::JobGate::with_config(1, 0);
        let held = gate.acquire().await;
        let stores = Arc::new(
            create_test_stores(&db_path, 4)
                .await
                .with_job_gate(Arc::clone(&gate)),
        );

        let mut refresh = tokio::spawn({
            let stores = Arc::clone(&stores);
            let codebase_path = codebase_path.clone();
            let db_path = db_path.clone();
            async move {
                IndexManager::perform_incremental_refresh_with_stores(
                    &codebase_path,
                    &db_path,
                    &stores,
                    &CancellationToken::new(),
                    None,
                    None,
                )
                .await
            }
        });

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(150), &mut refresh)
                .await
                .is_err(),
            "the refresh must wait while the only job slot is held"
        );

        drop(held);
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), refresh)
            .await
            .expect("refresh must complete once the slot is free")
            .expect("refresh task must not panic");
        assert!(result.is_ok(), "refresh failed: {:?}", result.err());

        // The permit was released: the gate can be acquired again immediately.
        let _again = tokio::time::timeout(std::time::Duration::from_secs(1), gate.acquire())
            .await
            .expect("the refresh must release its job permit");
    }

    /// The transient-FTS retry redrives the WHOLE pass, one extra pass per
    /// backoff entry: a transient-shaped error is retried (the field case —
    /// the first pass fails on the AV holding a new segment file, the retry
    /// lands), a non-transient error is returned without a second attempt,
    /// and a transient failure that outlives the last backoff gives up —
    /// bounded, never a loop.
    #[tokio::test]
    async fn retry_on_transient_fts_redrives_per_backoff_then_gives_up() {
        let ms = [
            std::time::Duration::from_millis(1),
            std::time::Duration::from_millis(1),
        ];

        // Transient once → retried, succeeds, exactly two attempts.
        let mut attempts = 0u32;
        let out: Result<u32> = IndexManager::retry_on_transient_fts(&ms, || {
            let done = attempts >= 1;
            attempts += 1;
            async move {
                if done {
                    Ok(1)
                } else {
                    Err(anyhow::anyhow!(
                        "FTS commit failed: Access is denied. (os error 5)"
                    ))
                }
            }
        })
        .await;
        assert_eq!(out.unwrap(), 1);
        assert_eq!(attempts, 2);

        // Non-transient → returned immediately, one attempt.
        let mut attempts = 0u32;
        let out: Result<()> = IndexManager::retry_on_transient_fts(&ms, || {
            attempts += 1;
            async { Err(anyhow::anyhow!("schema mismatch")) }
        })
        .await;
        assert!(out.is_err());
        assert_eq!(attempts, 1);

        // Transient three times (initial + two backoffs) → gives up after
        // the third attempt; a lock outliving both backoffs stays loud.
        let mut attempts = 0u32;
        let out: Result<()> = IndexManager::retry_on_transient_fts(&ms, || {
            attempts += 1;
            async { Err(anyhow::anyhow!("FTS commit failed: os error 32")) }
        })
        .await;
        assert!(out.is_err());
        assert_eq!(attempts, 3);

        // Transient twice then clean → the second backoff saves the pass.
        let mut attempts = 0u32;
        let out: Result<u32> = IndexManager::retry_on_transient_fts(&ms, || {
            let done = attempts >= 2;
            attempts += 1;
            async move {
                if done {
                    Ok(7)
                } else {
                    Err(anyhow::anyhow!("FTS commit failed: os error 5"))
                }
            }
        })
        .await;
        assert_eq!(out.unwrap(), 7);
        assert_eq!(attempts, 3);
    }

    /// The db directory must carry FILE_ATTRIBUTE_HIDDEN after a read-write
    /// create: the Search indexer skips hidden directories, which is the
    /// structural fix for the scanner race on fresh Tantivy segment files.
    #[cfg(windows)]
    #[test]
    fn shared_stores_marks_the_db_dir_hidden() {
        let dir = tempdir().unwrap();
        let db = dir.path().join(".codesearch.db");
        let _stores = SharedStores::new(&db, 2).unwrap();
        use std::os::windows::fs::MetadataExt;
        let attrs = std::fs::metadata(&db).unwrap().file_attributes();
        assert_ne!(
            attrs & 0x2,
            0,
            "the db dir must carry FILE_ATTRIBUTE_HIDDEN"
        );
    }

    /// Regression for the wrapper/inner split: `force_reindex_with_stores`
    /// holds the gate permit across the destructive clear and then calls the
    /// gate-free inner body. Calling the public wrapper again would re-acquire
    /// the only permit and hang forever under `CODESEARCH_INDEX_JOBS=1` (this
    /// test times out instead of hanging only because of the explicit
    /// `timeout`).
    #[tokio::test]
    async fn force_reindex_under_gate_does_not_reacquire_the_permit() {
        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        create_metadata_json(&db_path, 4);

        let gate = crate::limits::JobGate::with_config(1, 0);
        let stores = create_test_stores(&db_path, 4)
            .await
            .with_job_gate(Arc::clone(&gate));

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            IndexManager::force_reindex_with_stores(
                &codebase_path,
                &db_path,
                &stores,
                None,
                &CancellationToken::new(),
                None,
                false,
            ),
        )
        .await
        .expect("force reindex must not deadlock on its own job permit");

        assert!(result.is_ok(), "force reindex failed: {:?}", result.err());
    }

    #[tokio::test]
    async fn test_refresh_no_metadata_early_return() {
        // When metadata.json doesn't exist, refresh should return Ok early
        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();

        // Don't create metadata.json
        let stores = create_test_stores(&db_path, 4).await;

        let result = IndexManager::refresh_index_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            &CancellationToken::new(),
            None,
        )
        .await;

        assert!(
            result.is_ok(),
            "Should return Ok when no metadata.json exists"
        );
    }

    #[tokio::test]
    async fn cancellation_aborts_incremental_refresh_before_embedding() {
        // FINDINGS #3: an indexing pass must observe its cancellation token, not
        // run to completion on an alias that `remove_repo` is tearing down.
        //
        // A pre-cancelled token makes `perform_incremental_refresh_with_stores`
        // bail at its entry checkpoint — BEFORE the file walk, embedding-model
        // load, or any store mutation — even though the codebase HAS a changed
        // file that would otherwise trigger a full embed pass. This locks the
        // contract the in-flight cancel path (`remove_repo` -> `await_index_task`)
        // depends on.
        //
        // Finer mid-pass checkpoints (per-file inside the `spawn_blocking` embed
        // loop, between batches, before `build_index`) also exist, but reaching
        // them requires loading the ONNX embedding model, so a true mid-embed
        // interrupt is an `#[ignore]` integration test, omitted here.
        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        create_metadata_json(&db_path, 4);
        // A real source file so the change-detector WOULD find work to do.
        std::fs::write(codebase_path.join("a.txt"), "hello world").unwrap();

        let stores = create_test_stores(&db_path, 4).await;

        let token = CancellationToken::new();
        token.cancel(); // already cancelled -> must abort immediately

        let result = IndexManager::perform_incremental_refresh_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            &token,
            None,
            None,
        )
        .await;

        let err = result.expect_err("pre-cancelled token must abort indexing");
        assert!(
            err.to_string().contains("cancelled"),
            "expected a cancellation error, got: {err}"
        );
    }

    #[tokio::test]
    #[ignore = "loads the ONNX embedding model (~90MB download on first run); \
                run with `cargo test -- --ignored mid_pass_cancellation`"]
    async fn mid_pass_cancellation_aborts_a_running_embed() {
        // FINDINGS #3 (mid-pass, not just entry): the entry-level test above only
        // proves a pre-cancelled token bails before work begins. This test lets a
        // REAL embed pass START (past the entry checkpoint, into ONNX inference),
        // confirms it is still running, and THEN cancels — proving the per-batch /
        // per-file / pre-build_index checkpoints abort a RUNNING long pass, not
        // merely one that never began. Uses `force_reindex_with_stores` so the
        // default model metadata is stamped correctly (a hand-written "test-model"
        // short name would fail model resolution before reaching the embed loop).
        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        let dims = EmbeddingModel::default().dimensions();
        let stores = create_test_stores(&db_path, dims).await;

        // A large corpus so the full pass spans multiple embed batches and takes
        // long enough to reliably still be running when we cancel. If this flakes
        // because the pass finishes first, bump the file count.
        for i in 0..600 {
            std::fs::write(
                codebase_path.join(format!("file_{i:03}.txt")),
                format!("document body number {i} with enough prose to be chunked\n"),
            )
            .unwrap();
        }

        let token = CancellationToken::new();
        let task_token = token.clone();
        let handle = tokio::spawn(async move {
            IndexManager::force_reindex_with_stores(
                &codebase_path,
                &db_path,
                &stores,
                None,
                &task_token,
                None,
                false,
            )
            .await
        });

        // Give the pass a head start so it is past the entry checkpoint and into
        // model load / embedding. 200ms is comfortably past the (microsecond)
        // entry check while leaving the bulk of a 600-file pass ahead.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !handle.is_finished(),
            "corpus too small: the pass completed before we could cancel — \
             increase the file count so the embed run outlasts the head start"
        );

        let cancel_start = std::time::Instant::now();
        token.cancel();

        let result = handle.await.expect("indexing task panicked");
        let cancel_latency = cancel_start.elapsed();

        // The pass must abort to a cancellation error, NOT complete Ok — this is
        // the assertion that fails if the post-entry checkpoints were missing.
        let err = result.expect_err("a running embed pass must abort to a cancellation error");
        assert!(
            err.to_string().contains("cancelled"),
            "expected a cancellation error, got: {err}"
        );
        // The checkpoint fires at the next batch/phase boundary, well before a
        // full uncancelled pass over 600 files would finish.
        assert!(
            cancel_latency < std::time::Duration::from_secs(30),
            "cancellation took too long to take effect: {cancel_latency:?}"
        );
    }

    #[tokio::test]
    async fn force_reindex_stamps_model_when_metadata_has_only_schema_version() {
        // Regression for the "model: unknown" worktree bug.
        //
        // When a repo is registered via `POST /repos` (the git-hook path), the
        // store is opened FIRST and `ensure_schema_version` pre-creates a
        // metadata.json containing ONLY `schema_version` — no model fields.
        // Before the fix, force_reindex's Step 0 saw the file already exists and
        // skipped the default-model stamp, so the index was left with no
        // `model_short_name`: every reader then showed `model: unknown` AND the
        // live-chunk-count fallback bailed on that string, making the index look
        // empty (agent falls back to grep). This test reproduces that exact
        // bootstrap state and asserts force_reindex now stamps the default model.
        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();

        // create_test_stores → VectorStore::new → ensure_schema_version, which
        // writes the real "schema_version only" metadata.json — the exact bug state.
        let dims = EmbeddingModel::default().dimensions();
        let stores = create_test_stores(&db_path, dims).await;

        // Precondition: the bootstrap wrote NO model field.
        let before = std::fs::read_to_string(db_path.join("metadata.json")).unwrap();
        let before_json: serde_json::Value = serde_json::from_str(&before).unwrap();
        assert!(
            before_json.get("model_short_name").is_none(),
            "precondition: schema-version bootstrap must not write a model, got: {before}"
        );

        // Empty codebase → perform_incremental_refresh returns before any
        // embedding, so this exercises Fix A (the Step-0 stamp) without loading
        // an ONNX model.
        IndexManager::force_reindex_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            None,
            &CancellationToken::new(),
            None,
            false,
        )
        .await
        .expect("force reindex on empty codebase should succeed");

        let after = std::fs::read_to_string(db_path.join("metadata.json")).unwrap();
        let after_json: serde_json::Value = serde_json::from_str(&after).unwrap();
        assert_eq!(
            after_json.get("model_short_name").and_then(|v| v.as_str()),
            Some(EmbeddingModel::default().short_name()),
            "metadata.json must have the default model_short_name stamped, got: {after}"
        );
        assert_eq!(
            after_json.get("dimensions").and_then(|v| v.as_u64()),
            Some(dims as u64),
            "metadata.json must record the default model's dimensions, got: {after}"
        );
    }

    #[tokio::test]
    async fn test_refresh_removes_ghost_file_entries() {
        // Ghost files (tracked in FileMetaStore but not on disk) should be cleaned up
        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();

        create_metadata_json(&db_path, 4);

        // Create a ghost file temporarily so update_file can read its metadata
        let ghost_file = codebase_path.join("ghost.rs");
        std::fs::write(&ghost_file, "fn ghost() {}").unwrap();

        // Track the ghost file in FileMetaStore
        let mut file_meta = FileMetaStore::new("test-model".to_string(), 4);
        file_meta
            .update_file(&ghost_file, "ghost.rs", vec![100, 101])
            .unwrap();
        file_meta.save(&db_path).unwrap();

        // Now delete the ghost file from disk — simulates branch switch
        std::fs::remove_file(&ghost_file).unwrap();

        // Verify precondition: ghost file IS tracked but NOT on disk
        let deleted_before = file_meta.find_deleted_files(&codebase_path);
        assert_eq!(
            deleted_before.len(),
            1,
            "Should find one ghost file before refresh"
        );
        assert_eq!(
            deleted_before[0].1,
            vec![100, 101],
            "Ghost file should have chunk_ids [100, 101]"
        );

        // Create SharedStores (empty — ghost chunk IDs won't exist in store,
        // but delete_chunks handles missing IDs gracefully)
        let stores = create_test_stores(&db_path, 4).await;

        // Run the refresh
        let result = IndexManager::refresh_index_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            &CancellationToken::new(),
            None,
        )
        .await;

        assert!(result.is_ok(), "Refresh should succeed: {:?}", result);

        // Verify: reload FileMetaStore and confirm ghost entry is gone
        let reloaded = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();
        let deleted_after = reloaded.find_deleted_files(&codebase_path);
        assert!(
            deleted_after.is_empty(),
            "Ghost file should have been removed from FileMetaStore after refresh, found: {:?}",
            deleted_after
        );
    }

    #[tokio::test]
    async fn test_refresh_removes_multiple_ghost_files() {
        // Multiple ghost files should all be cleaned up in one refresh
        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();

        create_metadata_json(&db_path, 4);

        // Create ghost files temporarily
        let ghost1 = codebase_path.join("ghost1.rs");
        let ghost2 = codebase_path.join("ghost2.rs");
        let ghost3 = codebase_path.join("ghost3.rs");
        std::fs::write(&ghost1, "fn g1() {}").unwrap();
        std::fs::write(&ghost2, "fn g2() {}").unwrap();
        std::fs::write(&ghost3, "fn g3() {}").unwrap();

        // Track all ghost files
        let mut file_meta = FileMetaStore::new("test-model".to_string(), 4);
        file_meta
            .update_file(&ghost1, "ghost1.rs", vec![10, 11])
            .unwrap();
        file_meta
            .update_file(&ghost2, "ghost2.rs", vec![20, 21, 22])
            .unwrap();
        file_meta
            .update_file(&ghost3, "ghost3.rs", vec![30])
            .unwrap();
        file_meta.save(&db_path).unwrap();

        // Delete all ghost files
        std::fs::remove_file(&ghost1).unwrap();
        std::fs::remove_file(&ghost2).unwrap();
        std::fs::remove_file(&ghost3).unwrap();

        // Verify precondition
        let deleted_before = file_meta.find_deleted_files(&codebase_path);
        assert_eq!(
            deleted_before.len(),
            3,
            "Should find 3 ghost files before refresh"
        );

        let stores = create_test_stores(&db_path, 4).await;

        let result = IndexManager::refresh_index_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            &CancellationToken::new(),
            None,
        )
        .await;

        assert!(result.is_ok(), "Refresh should succeed: {:?}", result);

        // All ghost entries should be removed
        let reloaded = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();
        let deleted_after = reloaded.find_deleted_files(&codebase_path);
        assert!(
            deleted_after.is_empty(),
            "All 3 ghost files should be removed, found: {:?}",
            deleted_after
        );
    }

    #[tokio::test]
    async fn test_refresh_preserves_valid_entries() {
        // Files that exist on disk and match metadata should NOT be touched
        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();

        create_metadata_json(&db_path, 4);

        // Create a real file on disk
        let real_file = codebase_path.join("main.rs");
        std::fs::write(&real_file, "fn main() { println!(\"hello\"); }").unwrap();

        // Track it in FileMetaStore (update_file reads mtime/size/hash)
        let mut file_meta = FileMetaStore::new("test-model".to_string(), 4);
        file_meta
            .update_file(&real_file, "main.rs", vec![1, 2])
            .unwrap();
        file_meta.save(&db_path).unwrap();

        let stores = create_test_stores(&db_path, 4).await;

        let result = IndexManager::refresh_index_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            &CancellationToken::new(),
            None,
        )
        .await;

        assert!(result.is_ok(), "Refresh should succeed: {:?}", result);

        // Verify: real file entry should still be in FileMetaStore
        let reloaded = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();
        let deleted = reloaded.find_deleted_files(&codebase_path);
        assert!(
            deleted.is_empty(),
            "Real file should NOT be removed from FileMetaStore"
        );
    }

    #[tokio::test]
    async fn test_refresh_mixed_ghost_and_real_files() {
        // Ghost files should be removed while real files are preserved
        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();

        create_metadata_json(&db_path, 4);

        // Create both real and ghost files
        let real_file = codebase_path.join("real.rs");
        let ghost_file = codebase_path.join("ghost.rs");
        std::fs::write(&real_file, "fn real() { 42 }").unwrap();
        std::fs::write(&ghost_file, "fn ghost() { 99 }").unwrap();

        // Track both files
        let mut file_meta = FileMetaStore::new("test-model".to_string(), 4);
        file_meta
            .update_file(&real_file, "real.rs", vec![1, 2])
            .unwrap();
        file_meta
            .update_file(&ghost_file, "ghost.rs", vec![3, 4, 5])
            .unwrap();
        file_meta.save(&db_path).unwrap();

        // Delete ghost file — simulates branch switch removing it
        std::fs::remove_file(&ghost_file).unwrap();

        let stores = create_test_stores(&db_path, 4).await;

        let result = IndexManager::refresh_index_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            &CancellationToken::new(),
            None,
        )
        .await;

        assert!(result.is_ok(), "Refresh should succeed: {:?}", result);

        // Verify: ghost is removed, real is preserved
        let reloaded = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();
        let deleted = reloaded.find_deleted_files(&codebase_path);
        assert!(
            deleted.is_empty(),
            "Ghost entry should be removed, real should remain. Found deleted: {:?}",
            deleted
        );

        // Verify the real file is still tracked by checking it doesn't need reindex
        let (needs_reindex, _chunk_ids) = reloaded.check_file(&real_file, "real.rs").unwrap();
        assert!(
            !needs_reindex,
            "Real file should still be tracked and up-to-date in FileMetaStore"
        );
    }

    #[tokio::test]
    async fn test_refresh_empty_codebase_cleans_all_stale() {
        // If codebase is empty (all files deleted), ALL tracked entries become ghosts
        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();

        create_metadata_json(&db_path, 4);

        // Create files temporarily to get them tracked
        let file1 = codebase_path.join("lib.rs");
        let file2 = codebase_path.join("util.rs");
        std::fs::write(&file1, "pub fn lib_fn() {}").unwrap();
        std::fs::write(&file2, "pub fn util_fn() {}").unwrap();

        let mut file_meta = FileMetaStore::new("test-model".to_string(), 4);
        file_meta
            .update_file(&file1, "lib.rs", vec![1, 2, 3])
            .unwrap();
        file_meta
            .update_file(&file2, "util.rs", vec![4, 5])
            .unwrap();
        file_meta.save(&db_path).unwrap();

        // Delete ALL files — simulates switching to a branch with no source
        std::fs::remove_file(&file1).unwrap();
        std::fs::remove_file(&file2).unwrap();

        let stores = create_test_stores(&db_path, 4).await;

        let result = IndexManager::refresh_index_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            &CancellationToken::new(),
            None,
        )
        .await;

        assert!(result.is_ok(), "Refresh should succeed: {:?}", result);

        // All entries should be cleaned
        let reloaded = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();
        let deleted = reloaded.find_deleted_files(&codebase_path);
        assert!(deleted.is_empty(), "All stale entries should be removed");
    }

    #[tokio::test]
    async fn test_incremental_refresh_up_to_date_is_noop() {
        // End-to-end smoke test for perform_incremental_refresh_with_stores after
        // the file walk was moved onto spawn_blocking. When every on-disk file is
        // already tracked in FileMetaStore (no changes, no deletions), the refresh
        // must walk the codebase off the async executor and return Ok early without
        // touching the embedder.
        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();

        create_metadata_json(&db_path, 4);

        // Write a real source file and record its metadata so check_file reports
        // "unchanged" — this drives the no-changes branch (no embedding required).
        let file = codebase_path.join("lib.rs");
        std::fs::write(&file, "pub fn lib_fn() {}").unwrap();

        let mut file_meta = FileMetaStore::new("test-model".to_string(), 4);
        // update_file hashes current on-disk content, so a subsequent check_file
        // on the unmodified file returns needs_reindex = false.
        file_meta.update_file(&file, "lib.rs", vec![1]).unwrap();
        file_meta.save(&db_path).unwrap();

        let stores = create_test_stores(&db_path, 4).await;

        // The heartbeat must be threaded through and invoked. Only the
        // start-of-refresh beat is reachable here: a batch with changed files
        // needs a real embedder, which no unit test spins up.
        let beats = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let heartbeat: IndexingHeartbeat = {
            let beats = Arc::clone(&beats);
            Arc::new(move || {
                beats.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        };

        let result = IndexManager::perform_incremental_refresh_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            &CancellationToken::new(),
            None,
            Some(&heartbeat),
        )
        .await;

        assert!(
            result.is_ok(),
            "Up-to-date incremental refresh should succeed: {:?}",
            result
        );
        assert!(
            beats.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "heartbeat must fire at least once per refresh"
        );

        // The tracked file must still be tracked and not flagged as deleted.
        let reloaded = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();
        assert!(
            reloaded.find_deleted_files(&codebase_path).is_empty(),
            "No files should be flagged deleted on an up-to-date refresh"
        );
    }

    #[tokio::test]
    async fn test_incremental_refresh_round_trips_relative_keys() {
        // Chunk/file-meta paths are stored RELATIVE to the project root so the
        // built DB is portable across machines. A file tracked under its
        // relative storage key must be seen as UNCHANGED (not re-indexed, not
        // deleted) by a refresh pass that re-walks the same codebase.
        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();

        create_metadata_json(&db_path, 4);

        let file = codebase_path.join("lib.rs");
        std::fs::write(&file, "pub fn lib_fn() {}").unwrap();

        let mut file_meta = FileMetaStore::new("test-model".to_string(), 4);
        let key = crate::cache::storage_key(&file, &codebase_path);
        assert_eq!(key, "lib.rs", "storage key must be project-relative");
        file_meta.update_file(&file, &key, vec![1]).unwrap();
        file_meta.save(&db_path).unwrap();

        let stores = create_test_stores(&db_path, 4).await;

        let result = IndexManager::perform_incremental_refresh_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            &CancellationToken::new(),
            None,
            None,
        )
        .await;

        assert!(
            result.is_ok(),
            "Second pass over unchanged files must succeed: {:?}",
            result
        );

        let reloaded = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();
        assert!(
            reloaded.is_tracked("lib.rs"),
            "Relative key must survive the refresh round-trip, keys: {:?}",
            reloaded.tracked_files().collect::<Vec<_>>()
        );
        assert!(
            !reloaded
                .tracked_files()
                .any(|k| std::path::Path::new(k).is_absolute()),
            "No stored key may be absolute, keys: {:?}",
            reloaded.tracked_files().collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn legacy_repair_never_sweeps_without_a_migration() {
        use crate::chunker::{Chunk, ChunkKind};
        use crate::embed::EmbeddedChunk;

        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        create_metadata_json(&db_path, 4);
        let file = codebase_path.join("lib.rs");
        std::fs::write(&file, "pub fn lib_fn() {}").unwrap();

        let stores = create_test_stores(&db_path, 4).await;
        let ids = {
            let mut vs = stores.vector_store.write().await;
            let chunk = |path: &str| {
                EmbeddedChunk::new(
                    Chunk::new(
                        "fn f() {}".to_string(),
                        0,
                        1,
                        ChunkKind::Function,
                        path.to_string(),
                    ),
                    vec![1.0, 0.0, 0.0, 0.0],
                )
            };
            vs.insert_chunks_with_ids(vec![chunk("lib.rs"), chunk("new.rs")])
                .unwrap()
        };
        // ids[1] stands for a chunk a concurrent refresh inserted but whose
        // file meta it has not saved yet.
        let mut file_meta = FileMetaStore::new("test-model".to_string(), 4);
        file_meta
            .update_file(&file, "lib.rs", vec![ids[0]])
            .unwrap();

        let changed = super::super::key_migration::repair_legacy_index_shared(
            &codebase_path,
            &mut file_meta,
            &stores,
        )
        .await
        .unwrap();

        assert!(!changed);
        assert!(
            stores
                .vector_store
                .read()
                .await
                .get_chunk(ids[1])
                .unwrap()
                .is_some(),
            "an untracked chunk must survive when no legacy key was migrated"
        );
    }

    #[tokio::test]
    async fn test_incremental_refresh_migrates_legacy_absolute_keys() {
        use crate::chunker::{Chunk, ChunkKind};
        use crate::embed::EmbeddedChunk;

        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        create_metadata_json(&db_path, 4);

        let file = codebase_path.join("lib.rs");
        std::fs::write(&file, "pub fn lib_fn() {}").unwrap();
        let absolute = file.to_string_lossy().to_string();

        let stores = create_test_stores(&db_path, 4).await;
        let chunk = |path: &str| {
            EmbeddedChunk::new(
                Chunk::new(
                    "pub fn lib_fn() {}".to_string(),
                    0,
                    1,
                    ChunkKind::Function,
                    path.to_string(),
                ),
                vec![1.0, 0.0, 0.0, 0.0],
            )
        };
        let (legacy_id, duplicate_id) = {
            let mut vs = stores.vector_store.write().await;
            let ids = vs
                .insert_chunks_with_ids(vec![chunk(&absolute), chunk("lib.rs")])
                .unwrap();
            vs.build_index().unwrap();
            (ids[0], ids[1])
        };

        // Pre-2c13826 layout: the file is tracked under its absolute path.
        let mut file_meta = FileMetaStore::new("test-model".to_string(), 4);
        file_meta
            .update_file(&file, &absolute, vec![legacy_id])
            .unwrap();
        file_meta.save(&db_path).unwrap();

        IndexManager::perform_incremental_refresh_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            &CancellationToken::new(),
            None,
            None,
        )
        .await
        .expect("refresh over a legacy index must succeed");

        let reloaded = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();
        assert!(reloaded.is_tracked("lib.rs"));
        assert!(!reloaded.is_tracked(&absolute));
        assert_eq!(
            reloaded.tracked_chunk_ids(),
            std::collections::HashSet::from([legacy_id]),
            "an unchanged file must keep its chunks, not be re-embedded"
        );

        let vs = stores.vector_store.read().await;
        assert_eq!(vs.get_chunk(legacy_id).unwrap().unwrap().path, "lib.rs");
        assert!(
            vs.get_chunk(duplicate_id).unwrap().is_none(),
            "the untracked duplicate chunk must be swept"
        );
    }

    /// The runner's passes queue behind the shared guard so they cannot
    /// overlap each other (or a legacy concurrent rebuild) on one LMDB db.
    #[tokio::test]
    async fn symbol_rebuild_runner_waits_for_shared_guard() {
        let temp = tempdir().unwrap();
        let guard = Arc::new(std::sync::Mutex::new(()));
        let held = guard.lock().unwrap();
        let queue = Arc::new(std::sync::Mutex::new(SymbolRebuildQueue::default()));
        queue.lock().unwrap().enqueue_full(PendingFullKind::Branch);

        let handle = IndexManager::spawn_symbol_rebuild_runner(
            Arc::new(SymbolIndexerRegistry::new()),
            temp.path().to_path_buf(),
            temp.path().join("db"),
            "test".to_string(),
            None,
            None,
            CancellationToken::new(),
            guard.clone(),
            queue.clone(),
        );

        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            !handle.is_finished(),
            "rebuild must block while the shared guard is held"
        );

        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(10), handle)
            .await
            .expect("rebuild must finish once the guard is released")
            .expect("rebuild task must not panic");

        assert!(
            guard.try_lock().is_ok(),
            "guard must be released after the rebuild"
        );
        let q = queue.lock().unwrap();
        assert!(
            !q.runner_alive,
            "the runner must release the slot once the queue is empty"
        );
        assert!(q.is_empty(), "the executed pass must have been drained");
    }

    /// Coalescing: flushes merged while a runner is busy produce exactly ONE
    /// extra pass with the merged sets — never one pass per flush — and the
    /// runner slot is released only by the empty re-check, never by a flush.
    #[test]
    fn pending_symbol_rebuilds_coalesce_into_one_extra_pass() {
        let mut q = SymbolRebuildQueue::default();
        assert!(q.ensure_runner(), "first flush spawns the runner");

        q.enqueue_csharp(vec![PathBuf::from("a.cs")], vec![]);
        // Flush lands while the runner is busy: it must merge, not spawn.
        assert!(!q.ensure_runner(), "a live runner suppresses the spawn");
        q.enqueue_csharp(vec![PathBuf::from("b.cs")], vec![PathBuf::from("c.cs")]);
        q.enqueue_typescript(vec![PathBuf::from("d.ts")], vec![]);

        let Some(RebuildPass::Incremental {
            cs_modified,
            cs_deleted,
            ts_modified,
            ts_deleted,
            ..
        }) = q.take_pass()
        else {
            panic!("a queued pass must be waiting");
        };
        assert_eq!(
            cs_modified.into_iter().collect::<HashSet<_>>(),
            HashSet::from([PathBuf::from("a.cs"), PathBuf::from("b.cs")]),
            "flushes during a pass must merge into one set"
        );
        assert_eq!(
            cs_deleted.into_iter().collect::<HashSet<_>>(),
            HashSet::from([PathBuf::from("c.cs")])
        );
        assert_eq!(
            ts_modified.into_iter().collect::<HashSet<_>>(),
            HashSet::from([PathBuf::from("d.ts")])
        );
        assert!(ts_deleted.is_empty());

        // The re-check after the pass finds nothing and releases the slot.
        assert_eq!(q.take_pass(), None);
        assert!(!q.runner_alive);
        assert!(q.ensure_runner(), "released slot → next flush spawns again");
    }

    /// The drift partition: watcher-wired languages queue a Branch full,
    /// on-demand ones are left stale — inverting the partition re-spends
    /// C#/TS rebuild passes on Rust-only drift (todo #339 part 1).
    #[test]
    fn partition_drifted_splits_watcher_wired_from_on_demand() {
        let registry = SymbolIndexerRegistry::new();
        let (auto, on_demand) = partition_drifted(
            vec![
                "csharp".to_string(),
                "rust".to_string(),
                "python".to_string(),
            ],
            &registry,
        );
        assert_eq!(auto, vec!["csharp".to_string()]);
        assert_eq!(on_demand, vec!["rust".to_string(), "python".to_string()]);

        // ONLY on-demand drift: nothing queues — a Branch full would have
        // nothing to rebuild.
        let (auto, on_demand) = partition_drifted(vec!["rust".to_string()], &registry);
        assert!(auto.is_empty());
        assert_eq!(on_demand, vec!["rust".to_string()]);
    }

    /// FULL precedence: a pending full absorbs the pending C# incrementals;
    /// a restore full leaves TS sets pending (its pass rebuilds C# only),
    /// a branch full absorbs TS sets too; full kinds upgrade monotonically
    /// toward Branch, never downgrade.
    #[test]
    fn pending_full_absorbs_pending_incrementals() {
        let mut q = SymbolRebuildQueue::default();
        assert!(q.ensure_runner(), "the flush spawns the runner");
        q.enqueue_csharp(vec![PathBuf::from("a.cs")], vec![PathBuf::from("b.cs")]);
        q.enqueue_full(PendingFullKind::CSharpRestore);

        assert_eq!(
            q.take_pass(),
            Some(RebuildPass::Full { branch: false }),
            "the pending full must win over the queued incrementals"
        );
        assert!(
            q.is_empty(),
            "the absorbed incrementals must be dropped, not deferred"
        );
        assert!(
            q.runner_alive,
            "a full pass must not release the runner slot"
        );
        assert_eq!(q.take_pass(), None, "the next re-check must find nothing");

        // A restore full rebuilds C# only, so it must NOT absorb pending TS
        // incrementals — clearing them would leave the TS index stale until
        // the next .ts event.
        let mut q = SymbolRebuildQueue::default();
        q.enqueue_typescript(vec![PathBuf::from("a.ts")], vec![PathBuf::from("b.ts")]);
        q.enqueue_full(PendingFullKind::CSharpRestore);
        assert_eq!(
            q.take_pass(),
            Some(RebuildPass::Full { branch: false }),
            "the restore full still runs before the queued TS work"
        );
        assert!(
            !q.is_empty(),
            "the restore full must leave the TS sets pending"
        );
        assert_eq!(
            q.take_pass(),
            Some(RebuildPass::Incremental {
                cs_modified: vec![],
                cs_deleted: vec![],
                ts_modified: vec![PathBuf::from("a.ts")],
                ts_deleted: vec![PathBuf::from("b.ts")],
                rs_modified: vec![],
                rs_deleted: vec![],
                rs_reload: false,
            }),
            "the next pass must rebuild the still-pending TS sets"
        );
        assert_eq!(q.take_pass(), None, "queue drained after the TS pass");

        // A batch FULL must not absorb the Rust sets either — they are
        // flush-to-resident work, orthogonal to the on-disk index the full
        // rebuild rewrites. Clearing them here would silently drop buffered
        // .rs changes (the divergence from the cs clears above, which ARE
        // correct for a batch rebuild).
        let mut q = SymbolRebuildQueue::default();
        q.enqueue_rust(vec![PathBuf::from("a.rs")], vec![PathBuf::from("b.rs")]);
        q.enqueue_rust_reload();
        q.enqueue_full(PendingFullKind::CSharpRestore);
        assert_eq!(
            q.take_pass(),
            Some(RebuildPass::Full { branch: false }),
            "the restore full still runs before the queued Rust flush"
        );
        assert!(
            !q.is_empty(),
            "the restore full must leave the Rust sets pending"
        );
        assert_eq!(
            q.take_pass(),
            Some(RebuildPass::Incremental {
                cs_modified: vec![],
                cs_deleted: vec![],
                ts_modified: vec![],
                ts_deleted: vec![],
                rs_modified: vec![PathBuf::from("a.rs")],
                rs_deleted: vec![PathBuf::from("b.rs")],
                rs_reload: true,
            }),
            "the next pass must carry the still-pending Rust flush"
        );
        assert_eq!(q.take_pass(), None, "queue drained after the Rust pass");

        // A branch full re-derives both languages, so it absorbs TS sets too.
        let mut q = SymbolRebuildQueue::default();
        q.enqueue_typescript(vec![PathBuf::from("a.ts")], vec![PathBuf::from("b.ts")]);
        q.enqueue_full(PendingFullKind::Branch);
        assert_eq!(
            q.take_pass(),
            Some(RebuildPass::Full { branch: true }),
            "the branch full wins over the queued TS work"
        );
        assert!(q.is_empty(), "the branch full absorbs the TS sets too");

        let mut q = SymbolRebuildQueue::default();
        q.enqueue_full(PendingFullKind::CSharpRestore);
        q.enqueue_full(PendingFullKind::Branch);
        assert_eq!(
            q.take_pass(),
            Some(RebuildPass::Full { branch: true }),
            "a branch full must upgrade a pending restore full"
        );

        let mut q = SymbolRebuildQueue::default();
        q.enqueue_full(PendingFullKind::Branch);
        q.enqueue_full(PendingFullKind::CSharpRestore);
        assert_eq!(
            q.take_pass(),
            Some(RebuildPass::Full { branch: true }),
            "a branch full is never downgraded by a later restore full"
        );
    }

    /// The crash-safe rollback: a failed publish must remove the fresh ids
    /// from BOTH stores so no later pass inherits orphans it cannot find
    /// (they never reach file_meta).
    #[tokio::test]
    async fn rollback_vector_insert_removes_fresh_ids_from_both_stores() {
        use crate::chunker::{Chunk, ChunkKind};
        use crate::embed::EmbeddedChunk;

        let temp = tempdir().unwrap();
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&db_path).unwrap();
        let stores = create_test_stores(&db_path, 4).await;

        let chunk = |path: &str| {
            EmbeddedChunk::new(
                Chunk::new(
                    "fn f() {}".to_string(),
                    0,
                    1,
                    ChunkKind::Function,
                    path.to_string(),
                ),
                vec![1.0, 0.0, 0.0, 0.0],
            )
        };
        let ids = {
            let mut vs = stores.vector_store.write().await;
            vs.insert_chunks_with_ids(vec![chunk("lib.rs"), chunk("util.rs")])
                .unwrap()
        };

        IndexManager::rollback_vector_insert(&stores, &ids).await;

        let remaining = {
            let vs = stores.vector_store.read().await;
            vs.get_chunks_by_file().unwrap()
        };
        assert!(
            remaining.is_empty(),
            "rolled-back ids must be gone from the vector store, got: {remaining:?}"
        );
    }

    /// The batched publish path writes fresh chunks into BOTH stores and
    /// returns the ids it consumed — the per-batch commit point shared by the
    /// serve refresh pass, the FSW event batch and the branch refresh.
    #[tokio::test]
    async fn publish_embedded_batch_round_trips_into_both_stores() {
        use crate::chunker::{Chunk, ChunkKind};
        use crate::embed::EmbeddedChunk;

        let temp = tempdir().unwrap();
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&db_path).unwrap();
        let stores = create_test_stores(&db_path, 4).await;

        let chunk = |path: &str| {
            EmbeddedChunk::new(
                Chunk::new(
                    "fn f() {}".to_string(),
                    0,
                    1,
                    ChunkKind::Function,
                    path.to_string(),
                ),
                vec![1.0, 0.0, 0.0, 0.0],
            )
        };
        let chunks = vec![chunk("a.rs"), chunk("b.rs")];

        let ids = IndexManager::publish_embedded_batch(&stores, &chunks)
            .await
            .unwrap();

        assert_eq!(ids.len(), 2);
        let by_file = {
            stores
                .vector_store
                .read()
                .await
                .get_chunks_by_file()
                .unwrap()
        };
        assert_eq!(by_file.get("a.rs").map(Vec::len), Some(1));
        assert_eq!(by_file.get("b.rs").map(Vec::len), Some(1));
        // The FTS side must be COMMITTED — a reader (fresh txn) sees the docs.
        let hits = {
            stores
                .fts_store
                .read()
                .await
                .search_relaxed("fn f", 10)
                .unwrap()
        };
        assert!(
            hits.len() >= 2,
            "FTS must contain the published chunks, got {hits:?}"
        );
    }

    /// A batch whose files all fail (one unreadable, one yielding no chunks)
    /// must end Ok(0): the unreadable file is skipped WITHOUT stamping its
    /// meta entry — a vec![] stamp after its stale chunks were already
    /// deleted would silently drop it from the index — while the 0-chunk
    /// file is recorded as processed. CI-safe: the embed list stays empty,
    /// so the pool never loads a model (embed_chunks_yielding returns early).
    #[tokio::test]
    async fn index_files_in_batches_skips_unreadable_and_records_zero_chunk_files() {
        use crate::embed::EmbeddingServicePool;

        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        create_metadata_json(&db_path, 4);

        let readable_empty = codebase_path.join("empty.rs");
        std::fs::write(&readable_empty, "").unwrap();
        // A directory: read_to_string on it always fails.
        let unreadable = codebase_path.join("blocked.rs");
        std::fs::create_dir_all(&unreadable).unwrap();

        let stores = create_test_stores(&db_path, 4).await;
        let mut seeded = FileMetaStore::new("test-model".to_string(), 4);
        // The hash anchor is only read for mtime/size/hash; the stored key is
        // blocked.rs (update_file would fail hashing the directory itself).
        seeded
            .update_file(&readable_empty, "blocked.rs", vec![7, 8])
            .unwrap();
        seeded.save(&db_path).unwrap();

        let files = vec![
            crate::file::FileInfo {
                path: unreadable.clone(),
                language: crate::file::Language::from_path(&unreadable),
                size: 0,
            },
            crate::file::FileInfo {
                path: readable_empty.clone(),
                language: crate::file::Language::from_path(&readable_empty),
                size: 0,
            },
        ];
        let pool = Arc::new(EmbeddingServicePool::new(Some(temp.path().join("models"))));
        let mut file_meta = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();
        let result = IndexManager::index_files_in_batches(
            &codebase_path,
            &db_path,
            &stores,
            &files,
            &mut file_meta,
            crate::embed::EmbeddingModel::Local(crate::embed::ModelType::AllMiniLML6V2Q),
            &CancellationToken::new(),
            Some(&pool),
            None,
            FullIndexPass::Off,
        )
        .await;

        let result = match result {
            Ok(n) => n,
            Err(e) => panic!("batch must not fail: {e:#}"),
        };
        assert_eq!(result, 0, "no embeddable chunks: nothing indexed");
        let reloaded = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();
        assert_eq!(
            reloaded.file_chunk_ids("blocked.rs"),
            Some(vec![7, 8]),
            "skipped file's meta must stay untouched, not stamped empty"
        );
        assert_eq!(
            reloaded.file_chunk_ids("empty.rs"),
            Some(vec![]),
            "0-chunk file must be recorded as processed"
        );
    }

    /// The manager publishes live progress for a batch it owns (FSW shape:
    /// no entry registered beforehand) and leaves a caller-owned entry
    /// (refresh-pass shape) intact, advancing its counters. Both shapes run
    /// on 0-chunk files, so no model is loaded — same CI-safety as the test
    /// above.
    #[tokio::test]
    async fn index_files_in_batches_publishes_and_unregisters_progress() {
        use crate::embed::EmbeddingServicePool;

        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        create_metadata_json(&db_path, 4);

        let unreadable = codebase_path.join("blocked.rs");
        std::fs::create_dir_all(&unreadable).unwrap();
        let empty = codebase_path.join("empty.rs");
        std::fs::write(&empty, "").unwrap();
        let files = vec![
            crate::file::FileInfo {
                path: unreadable.clone(),
                language: crate::file::Language::from_path(&unreadable),
                size: 0,
            },
            crate::file::FileInfo {
                path: empty.clone(),
                language: crate::file::Language::from_path(&empty),
                size: 0,
            },
        ];
        let stores = create_test_stores(&db_path, 4).await;
        let pool = Arc::new(EmbeddingServicePool::new(Some(temp.path().join("models"))));
        let mut file_meta = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();

        // FSW-batch shape: no entry beforehand — the call registers its own
        // and unregisters it on completion.
        assert!(
            crate::index::progress::snapshot(&db_path).is_none(),
            "precondition: no live entry"
        );
        IndexManager::index_files_in_batches(
            &codebase_path,
            &db_path,
            &stores,
            &files,
            &mut file_meta,
            crate::embed::EmbeddingModel::Local(crate::embed::ModelType::AllMiniLML6V2Q),
            &CancellationToken::new(),
            Some(&pool),
            None,
            FullIndexPass::Off,
        )
        .await
        .unwrap();
        assert!(
            crate::index::progress::snapshot(&db_path).is_none(),
            "owned entry must be unregistered once the batch ends"
        );

        // Refresh-pass shape: the caller registered and owns the entry; the
        // batch advances it instead of replacing it, and it survives.
        let guard = crate::index::progress::begin(&db_path);
        IndexManager::index_files_in_batches(
            &codebase_path,
            &db_path,
            &stores,
            &files,
            &mut file_meta,
            crate::embed::EmbeddingModel::Local(crate::embed::ModelType::AllMiniLML6V2Q),
            &CancellationToken::new(),
            Some(&pool),
            None,
            FullIndexPass::Off,
        )
        .await
        .unwrap();
        let snap = crate::index::progress::snapshot(&db_path)
            .expect("caller-owned entry must survive the batch");
        assert_eq!(snap.files_total, 2, "files_total set from the batch size");
        assert_eq!(
            snap.files_done, 2,
            "every file advances with its completed batch, unreadable ones included"
        );
        assert_eq!(snap.chunks_done, 0, "no embeddable chunks in this fixture");
        assert_eq!(snap.phase, "embedding");
        drop(guard);
        assert!(crate::index::progress::snapshot(&db_path).is_none());
    }

    /// The device tag on the live progress line is wired from the SAME arm
    /// that embeds (requirement: the tag can never claim a placement the
    /// batch does not run on). A caller-owned entry survives the batch, so
    /// each run's tag is readable after the call — no mid-flight polling.
    /// All three arms are pinned: the boosted twin, the pool (whose
    /// placement is whatever the process's primary embedder selected), and
    /// the Fresh CLI-side service (no tag — its placement is decided at its
    /// own init, not knowable here). Same CI-safety as the tests above:
    /// 0-chunk files, no model load.
    #[tokio::test]
    async fn index_files_in_batches_tags_device_from_the_embedding_arm() {
        use crate::embed::EmbeddingServicePool;

        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        create_metadata_json(&db_path, 4);

        let empty = codebase_path.join("empty.rs");
        std::fs::write(&empty, "").unwrap();
        let files = vec![crate::file::FileInfo {
            path: empty.clone(),
            language: crate::file::Language::from_path(&empty),
            size: 0,
        }];
        let stores = create_test_stores(&db_path, 4).await;
        let pool = Arc::new(EmbeddingServicePool::new(Some(temp.path().join("models"))));

        // Caller-owned entry per run: begin → run → read tag → drop. A plain
        // nested async fn (no captures) — the future owns its args.
        async fn run_one(
            codebase_path: &Path,
            db_path: &Path,
            stores: &crate::index::SharedStores,
            files: &[crate::file::FileInfo],
            pass: FullIndexPass,
            pool: Option<&Arc<EmbeddingServicePool>>,
        ) -> String {
            let guard = crate::index::progress::begin(db_path);
            let mut file_meta = FileMetaStore::load_or_create(db_path, "test-model", 4).unwrap();
            IndexManager::index_files_in_batches(
                codebase_path,
                db_path,
                stores,
                files,
                &mut file_meta,
                crate::embed::EmbeddingModel::Local(crate::embed::ModelType::AllMiniLML6V2Q),
                &CancellationToken::new(),
                pool,
                None,
                pass,
            )
            .await
            .unwrap();
            let device = crate::index::progress::snapshot(db_path)
                .expect("caller-owned entry survives")
                .device;
            drop(guard);
            device
        }

        // Boosted twin: all-cores CPU — the tag the 'b' hot-switch must show.
        assert_eq!(
            run_one(
                &codebase_path,
                &db_path,
                &stores,
                &files,
                FullIndexPass::TwinBoosted,
                Some(&pool)
            )
            .await,
            "CPU·boost"
        );
        // Pool arm: whatever the process's primary embedder placement is —
        // pinned as the consult itself, so a hardwired GPU/CPU claim fails.
        let expected_pool = if crate::embed::embedder_on_gpu() {
            "GPU"
        } else {
            "CPU"
        };
        assert_eq!(
            run_one(
                &codebase_path,
                &db_path,
                &stores,
                &files,
                FullIndexPass::Off,
                Some(&pool)
            )
            .await,
            expected_pool
        );
        // Fresh CLI-side service: no tag — its placement is not knowable
        // from here, and the line must not claim one.
        assert_eq!(
            run_one(
                &codebase_path,
                &db_path,
                &stores,
                &files,
                FullIndexPass::TwinBoosted,
                None
            )
            .await,
            ""
        );
    }

    /// The branch-switch re-index pass runs ALL-cores: the operator just
    /// switched and is blocked until search answers — the one full-index
    /// moment where speed beats the desktop reserve (the call site passes
    /// TwinBoosted; a revert to Twin would silently re-impose the two-core
    /// reserve). The refresh owns and drops its progress entry, so the tag
    /// is observed mid-flight by a poller task on the same current-thread
    /// runtime: the pass sets the device before its first per-batch
    /// spawn_blocking park, so the poller reads it there. CI-safe fixture:
    /// one minified-guard-sized single-line file → 0 chunks → no model load.
    #[tokio::test]
    async fn branch_refresh_reindex_pass_runs_all_cores() {
        use crate::embed::EmbeddingServicePool;

        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        // The refresh resolves the embed model from index metadata — a real
        // model name/dims pair, resolved for identity only (no load).
        let metadata = serde_json::json!({
            "dimensions": 384,
            "model_short_name": "minilm-l6-q"
        });
        std::fs::write(
            db_path.join("metadata.json"),
            serde_json::to_string_pretty(&metadata).unwrap(),
        )
        .unwrap();

        // >20 KB single line: the minified guard skips the whole file (0
        // chunks), but the walker still admits it — a new file drives the
        // re-index phase without any embedding work.
        let big = codebase_path.join("blob.rs");
        std::fs::write(&big, "x".repeat(25_000)).unwrap();

        let stores = create_test_stores(&db_path, 384).await;
        let pool = Arc::new(EmbeddingServicePool::new(Some(temp.path().join("models"))));

        let db_for_observer = db_path.clone();
        let observer = tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            let mut seen = String::new();
            while tokio::time::Instant::now() < deadline {
                if let Some(s) = crate::index::progress::snapshot(&db_for_observer) {
                    if !s.device.is_empty() {
                        seen = s.device;
                        break;
                    }
                }
                // yield_now (not a timed sleep): the observer samples at
                // EVERY refresh yield, so it cannot sleep through the window
                // between set_device and the entry's drop — a timed poll
                // could, on a fast machine, and would flake this pin.
                tokio::task::yield_now().await;
            }
            seen
        });

        IndexManager::refresh_index_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            &CancellationToken::new(),
            Some(&pool),
        )
        .await
        .expect("refresh over the 0-chunk fixture must succeed");

        let seen = observer.await.expect("observer task must not panic");
        assert_eq!(
            seen, "CPU·boost",
            "the branch-switch re-index pass must embed on the all-cores twin"
        );
    }

    /// A removals-only FSW batch clears the tracked entries AND their chunks
    /// from the vector store, without any embedding (no additions in the
    /// batch) — the batched removal path's happy shape.
    #[tokio::test]
    async fn process_batch_removals_only_clears_meta_and_chunks() {
        use crate::chunker::{Chunk, ChunkKind};
        use crate::embed::EmbeddedChunk;

        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = codebase_path.join(DB_DIR_NAME);
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        create_metadata_json(&db_path, 4);

        let files: Vec<PathBuf> = ["a.rs", "b.rs"]
            .iter()
            .map(|n| {
                let p = codebase_path.join(n);
                std::fs::write(&p, "fn x() {}").unwrap();
                p
            })
            .collect();
        let stores = create_test_stores(&db_path, 4).await;
        let chunk = |path: &str| {
            EmbeddedChunk::new(
                Chunk::new(
                    "fn f() {}".to_string(),
                    0,
                    1,
                    ChunkKind::Function,
                    path.to_string(),
                ),
                vec![1.0, 0.0, 0.0, 0.0],
            )
        };
        let mut meta = FileMetaStore::new("test-model".to_string(), 4);
        for f in &files {
            let key = crate::cache::storage_key(f, &codebase_path);
            let ids = {
                let mut vs = stores.vector_store.write().await;
                vs.insert_chunks_with_ids(vec![chunk(&key)]).unwrap()
            };
            meta.update_file(f, &key, ids).unwrap();
        }
        meta.save(&db_path).unwrap();

        IndexManager::process_batch_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            Vec::new(),
            files.clone(),
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

        let remaining = {
            stores
                .vector_store
                .read()
                .await
                .get_chunks_by_file()
                .unwrap()
        };
        assert!(
            remaining.is_empty(),
            "chunks must be gone, got {remaining:?}"
        );
        let reloaded = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();
        for f in &files {
            let key = crate::cache::storage_key(f, &codebase_path);
            assert!(
                reloaded.file_chunk_ids(&key).is_none(),
                "{key} must be untracked after the removal batch"
            );
        }
    }

    /// Removing a DIRECTORY path must take every tracked file under its
    /// prefix with it (the Windows `rm -rf` shape: one Remove event for the
    /// directory itself).
    #[tokio::test]
    async fn process_batch_directory_removal_takes_tracked_children() {
        use crate::chunker::{Chunk, ChunkKind};
        use crate::embed::EmbeddedChunk;

        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = codebase_path.join(DB_DIR_NAME);
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        create_metadata_json(&db_path, 4);

        let anchor = codebase_path.join("anchor.rs");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::write(&anchor, "fn a() {}").unwrap();
        let dir = codebase_path.join("dir");

        let stores = create_test_stores(&db_path, 4).await;
        let chunk = |path: &str| {
            EmbeddedChunk::new(
                Chunk::new(
                    "fn f() {}".to_string(),
                    0,
                    1,
                    ChunkKind::Function,
                    path.to_string(),
                ),
                vec![0.0, 1.0, 0.0, 0.0],
            )
        };
        let mut meta = FileMetaStore::new("test-model".to_string(), 4);
        // Child files need not exist on disk — the removal is metadata-driven
        // (update_file hashes the anchor; the stored keys are the children).
        for child in ["dir/sub.rs", "dir/deep/leaf.rs"] {
            let ids = {
                let mut vs = stores.vector_store.write().await;
                vs.insert_chunks_with_ids(vec![chunk(child)]).unwrap()
            };
            meta.update_file(&anchor, child, ids).unwrap();
        }
        meta.save(&db_path).unwrap();

        IndexManager::process_batch_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            Vec::new(),
            vec![dir],
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

        let remaining = {
            stores
                .vector_store
                .read()
                .await
                .get_chunks_by_file()
                .unwrap()
        };
        assert!(
            remaining.is_empty(),
            "child chunks must be gone, got {remaining:?}"
        );
        let reloaded = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();
        for child in ["dir/sub.rs", "dir/deep/leaf.rs"] {
            assert!(
                reloaded.file_chunk_ids(child).is_none(),
                "{child} must be untracked after the directory removal"
            );
        }
    }

    /// An all-untracked removal batch must NOT pay the O(repo) HNSW
    /// rebuild: watcher removals arrive ungated (a Windows directory
    /// delete reports only the directory path, so a watchable gate there
    /// would drop tracked-file cleanup), and ignored-path churn therefore
    /// reaches the flush with zero tracked targets. The old gate
    /// (`!files_to_remove.is_empty()`) rebuilt the graph on every such
    /// flush — a permanent ~1 core on a repo whose sibling session churned
    /// build scratch. Observable: chunks are inserted WITHOUT building the
    /// graph, and `is_indexed` only flips when `build_index` runs.
    #[tokio::test]
    async fn removal_only_batch_of_untracked_paths_skips_the_graph_rebuild() {
        use crate::chunker::{Chunk, ChunkKind};
        use crate::embed::EmbeddedChunk;

        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = codebase_path.join(DB_DIR_NAME);
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        create_metadata_json(&db_path, 4);

        let tracked = codebase_path.join("tracked.rs");
        std::fs::write(&tracked, "fn a() {}").unwrap();

        let stores = create_test_stores(&db_path, 4).await;
        let chunk = EmbeddedChunk::new(
            Chunk::new(
                "fn f() {}".to_string(),
                0,
                1,
                ChunkKind::Function,
                "tracked.rs".to_string(),
            ),
            vec![0.0, 1.0, 0.0, 0.0],
        );
        let mut meta = FileMetaStore::new("test-model".to_string(), 4);
        let ids = {
            let mut vs = stores.vector_store.write().await;
            vs.insert_chunks_with_ids(vec![chunk]).unwrap()
        };
        meta.update_file(&tracked, "tracked.rs", ids).unwrap();
        meta.save(&db_path).unwrap();
        assert!(
            !stores.vector_store.read().await.is_indexed(),
            "fixture: chunks present, graph deliberately not built"
        );

        // A scratch path the watcher reported but the index never tracked.
        let scratch = codebase_path.join(".tmp").join("cargo-stdout.log");
        IndexManager::process_batch_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            Vec::new(),
            vec![scratch],
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

        assert!(
            !stores.vector_store.read().await.is_indexed(),
            "an all-untracked removal batch must not rebuild the HNSW graph"
        );
        let reloaded = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();
        assert!(
            reloaded.file_chunk_ids("tracked.rs").is_some(),
            "the tracked file must survive an untracked-path removal batch"
        );
    }

    /// Positive control for the gate above: a removal batch that actually
    /// removes a tracked file still rebuilds the graph (deleted chunks
    /// must leave the search space).
    #[tokio::test]
    async fn removal_only_batch_of_tracked_paths_still_rebuilds_the_graph() {
        use crate::chunker::{Chunk, ChunkKind};
        use crate::embed::EmbeddedChunk;

        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = codebase_path.join(DB_DIR_NAME);
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        create_metadata_json(&db_path, 4);

        let tracked = codebase_path.join("tracked.rs");
        std::fs::write(&tracked, "fn a() {}").unwrap();

        let stores = create_test_stores(&db_path, 4).await;
        let chunk = EmbeddedChunk::new(
            Chunk::new(
                "fn f() {}".to_string(),
                0,
                1,
                ChunkKind::Function,
                "tracked.rs".to_string(),
            ),
            vec![0.0, 1.0, 0.0, 0.0],
        );
        let mut meta = FileMetaStore::new("test-model".to_string(), 4);
        let ids = {
            let mut vs = stores.vector_store.write().await;
            vs.insert_chunks_with_ids(vec![chunk]).unwrap()
        };
        meta.update_file(&tracked, "tracked.rs", ids).unwrap();
        meta.save(&db_path).unwrap();
        assert!(
            !stores.vector_store.read().await.is_indexed(),
            "fixture: chunks present, graph deliberately not built"
        );

        IndexManager::process_batch_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            Vec::new(),
            vec![tracked.clone()],
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

        assert!(
            stores.vector_store.read().await.is_indexed(),
            "a batch that removed a tracked file must rebuild the graph"
        );
        let reloaded = FileMetaStore::load_or_create(&db_path, "test-model", 4).unwrap();
        assert!(
            reloaded.file_chunk_ids("tracked.rs").is_none(),
            "the removed file must be untracked"
        );
    }

    /// Phase 3.6: vector chunks not tracked by file_meta are deleted on the
    /// next refresh, and a tracked live file whose ids are missing from the
    /// vector store is queued for re-index (heals mixed generations without
    /// a force reindex).
    #[tokio::test]
    async fn refresh_heals_mixed_generations_on_live_files() {
        use crate::chunker::{Chunk, ChunkKind};
        use crate::embed::EmbeddedChunk;

        let temp = tempdir().unwrap();
        let codebase_path = temp.path().join("codebase");
        let db_path = temp.path().join("db");
        std::fs::create_dir_all(&codebase_path).unwrap();
        std::fs::create_dir_all(&db_path).unwrap();
        create_metadata_json(&db_path, 4);

        let file = codebase_path.join("lib.rs");
        std::fs::write(&file, "pub fn lib_fn() {}").unwrap();

        let stores = create_test_stores(&db_path, 4).await;
        let chunk = |path: &str| {
            EmbeddedChunk::new(
                Chunk::new(
                    "fn f() {}".to_string(),
                    0,
                    1,
                    ChunkKind::Function,
                    path.to_string(),
                ),
                vec![1.0, 0.0, 0.0, 0.0],
            )
        };
        // ids[0] = the tracked generation; ids[1] = an orphan a failed FTS
        // commit left behind (its file exists, so Phase 3.5's ghost sweep
        // must NOT claim it — Phase 3.6's id-level check owns it).
        let ids = {
            let mut vs = stores.vector_store.write().await;
            vs.insert_chunks_with_ids(vec![chunk("lib.rs"), chunk("lib.rs")])
                .unwrap()
        };
        let mut file_meta = FileMetaStore::new("test-model".to_string(), 4);
        file_meta
            .update_file(&file, "lib.rs", vec![ids[0]])
            .unwrap();
        file_meta.save(&db_path).unwrap();

        // Simulate the failed commit's delete-phase: the tracked generation
        // is gone from the vector store, the orphan remains.
        {
            let mut vs = stores.vector_store.write().await;
            vs.delete_chunks(&[ids[0]]).unwrap();
        }

        let result = IndexManager::refresh_index_with_stores(
            &codebase_path,
            &db_path,
            &stores,
            &CancellationToken::new(),
            None,
        )
        .await;
        assert!(result.is_ok(), "refresh must succeed: {result:?}");

        let remaining = {
            let vs = stores.vector_store.read().await;
            vs.get_chunks_by_file().unwrap()
        };
        let lib_ids = remaining.get("lib.rs").cloned().unwrap_or_default();
        assert!(
            !lib_ids.contains(&ids[1]),
            "the untracked orphan must be deleted by the sweep, got: {lib_ids:?}"
        );
        // The tracked file was queued for re-index; without a real embedding
        // model the re-index attempt fails gracefully (warn + continue), so
        // the meta ids stay missing — the assertion pins the graceful path,
        // the real heal is covered by the remediation reindex after deploy.
        assert!(
            !lib_ids.contains(&ids[0]),
            "no embedding model in tests: the re-index attempt must fail gracefully, got: {lib_ids:?}"
        );
    }
}
