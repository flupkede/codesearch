//! Resident SCIP helper (serve mode) + `WorkspacePool` — todo #115.
//!
//! The `scip-csharp serve` subcommand loads a solution's Roslyn workspace
//! ONCE and then answers find-refs requests as JSON lines over stdin/stdout.
//! The pool below owns helper lifecycle: admission (max N resident, LRU
//! eviction), per-workspace heap caps, and idle teardown. Eviction is safe —
//! resolved references persist in the LMDB ref cache, so only latency is
//! lost, never data.
//!
//! Memory model (the governor): `MAX_RESIDENT × heap cap` bounds total
//! helper memory. A runaway workspace fails fast at its cap and the typed
//! `failed` path turns that into an agent-actionable answer.

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, TryLockError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use super::helper_gate::{self, HelperGate, HelperPurpose};
use super::SymbolReference;

/// References plus the completeness warnings from one resident find-refs
/// call. The warnings must travel WITH the references, not alongside them
/// in a log line: a partial answer that gets cached must stay partial
/// forever after unless the warnings are persisted with it.
#[derive(Debug, Default)]
pub(crate) struct ResidentRefs {
    pub references: Vec<SymbolReference>,
    /// Non-empty means `references` may be incomplete (a project failed to
    /// compile, FindReferencesAsync threw). Empty = complete.
    pub warnings: Vec<String>,
}

/// Result of applying edited files to a resident workspace in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpdateOutcome {
    Applied(usize),
    NotResident,
    NeedsReload(String),
}

/// One entry of a `textDocument/documentSymbol` answer, flattened with
/// its ancestor names (innermost last) — the shape anchor relocation
/// narrows by. `line`/`col` is `selectionRange.start` (0-based); the
/// `range_*` lines bound the symbol's full extent (0-based, inclusive),
/// the containment test the key-less position path uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DocSymbol {
    pub name: String,
    /// Enclosing symbol names, outermost first (e.g. `["S"]` for a method
    /// of `impl S`).
    pub containers: Vec<String>,
    pub line: u32,
    pub col: u32,
    pub range_start_line: u32,
    pub range_end_line: u32,
}

/// Key-less position answer from a resident: the references for whatever
/// symbol sits at the queried line, without a canonical SCIP key.
#[derive(Debug, Clone)]
pub enum PositionLookup {
    /// Live answer; `warnings` carries the resident's own completeness
    /// notes.
    Live {
        references: Vec<SymbolReference>,
        warnings: Vec<String>,
    },
    /// The resident is loaded but still indexing after the wait budget —
    /// the caller answers busy, never empty.
    Busy,
}

/// Key-less name path result: the narrowed hits, or `Busy` while the
/// resident is still on its initial load — never a silent empty list
/// that would read as "no such symbol" (the position path's rule).
#[derive(Debug, Clone)]
pub enum NameLookup {
    Live(Vec<WsSymbolHit>),
    Busy,
}

/// One `workspace/symbol` hit for a name the batch index does not know:
/// display name, repo-relative file, 1-based line. Container narrowing
/// (splitting `Type.method`) happens in the pure filter, not here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsSymbolHit {
    pub name: String,
    pub file: PathBuf,
    pub line: u32,
}

/// Behaviour seam so the pool can be unit-tested without real processes.
pub(crate) trait ClientLike: Send + Sync {
    fn find_refs(&self, symbol: &str) -> Result<ResidentRefs>;
    /// Position-based reference lookup for servers that cannot resolve a
    /// canonical symbol string (standard LSP, e.g. rust-analyzer): the
    /// caller resolves the key to its definition anchor first. Default:
    /// unsupported — string-resolving clients (scip-csharp) never need it.
    fn find_refs_at(&self, _file: &Path, _line: u32, _col: u32) -> Result<ResidentRefs> {
        let _ = (_file, _line, _col);
        bail!("this resident client resolves references by symbol string, not position")
    }
    /// Hierarchical document symbols of one file — the anchor-relocation
    /// source when the stored anchor no longer holds. Default:
    /// unsupported.
    fn document_symbols(&self, _file: &Path) -> Result<Vec<DocSymbol>> {
        let _ = _file;
        bail!("this resident client cannot list document symbols")
    }
    /// Apply on-disk text of `changed` and drop `deleted` documents; never
    /// answers `NotResident`.
    fn update(&self, changed: &[PathBuf], deleted: &[PathBuf]) -> Result<UpdateOutcome>;
    /// References for whatever symbol sits at `line` (1-based, editor
    /// convention) of `file` — the key-less position path. `Busy` when the
    /// server is still indexing after the wait budget. Default:
    /// unsupported.
    fn refs_for_line(&self, _file: &Path, _line: u32) -> Result<PositionLookup> {
        let _ = (_file, _line);
        bail!("this resident client cannot answer key-less position queries")
    }
    /// `workspace/symbol` hits for a name query — the key-less name path
    /// when the batch index never saw the symbol. `Busy` while the
    /// resident is still indexing. Default: unsupported.
    fn workspace_symbols(&self, _query: &str) -> Result<NameLookup> {
        let _ = _query;
        bail!("this resident client cannot answer workspace symbol queries")
    }
    /// Kill the helper process. Must be idempotent and return only once the
    /// process has exited, also when another thread's kill is in progress.
    fn kill(&self);
}

pub(crate) type SpawnFn =
    Box<dyn Fn(&Path, &Path, u64) -> Result<Arc<dyn ClientLike>> + Send + Sync>;
/// The in-flight reservation taken under the pool lock and released by the
/// caller-owned parts — eviction may remove the map entry while the request
/// runs, so release must not depend on the map.
type Reservation = (Arc<dyn ClientLike>, Arc<AtomicUsize>, Arc<AtomicBool>);

/// A live `scip-csharp serve` child: spawned in a kill-on-close Job Object
/// (heap governed via the `DOTNET_GCHeapHardLimit` env), handshaken on the
/// ready line, then strictly request-response. Kill-on-drop is the backstop;
/// the pool kills explicitly on eviction — both sweep the helper's MSBuild
/// worker-node tree via the job handle.
pub(crate) struct ServeClient {
    /// Mutexes over the two pipe halves; request-response is strictly
    /// sequential so no condition variable is needed.
    stdin: Mutex<ChildStdin>,
    stdout: Mutex<BufReader<ChildStdout>>,
    child: Mutex<Child>,
    /// Raw Job Object handle; 0 after the one-shot close in
    /// [`ServeClient::kill_and_sweep`].
    job: AtomicUsize,
}

impl ServeClient {
    /// Spawn `scip-csharp serve --solution <sln>` and wait for the ready
    /// handshake. The workspace load takes MINUTES on large solutions — this
    /// call blocks until the helper reports ready, which is why callers run
    /// it on the blocking pool and why the find_impact budget exists.
    pub(crate) fn spawn(helper: &Path, solution: &Path, heap_cap_bytes: u64) -> Result<Self> {
        // DOTNET_GCHeapHardLimit is interpreted by the .NET runtime as hex.
        let heap_cap_hex = format!("{heap_cap_bytes:X}");
        let mut cmd = Command::new(helper);
        cmd.arg("serve")
            .arg("--solution")
            .arg(solution)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Helper stderr is diagnostics (load progress + workspace-load
            // warnings). Pipe it and drain via tracing: an inherited stderr
            // bypasses the file-only serve logger entirely and sprays raw
            // MSBuild output straight onto the TUI, scrambling it.
            .stderr(Stdio::piped())
            .env("DOTNET_GCHeapHardLimit", heap_cap_hex);
        // Job Object without a memory cap (the GC env var governs the
        // heap): kill-on-close sweeps the resident's MSBuild worker nodes
        // on evict and drop, like the one-shot paths.
        let (mut child, job) = super::proc_cap::spawn_capped(&mut cmd, 0).with_context(|| {
            format!(
                "Failed to spawn resident scip-csharp serve at {}",
                helper.display()
            )
        })?;

        let stdin = child
            .stdin
            .take()
            .context("serve helper has no stdin pipe")?;
        let stdout = child
            .stdout
            .take()
            .context("serve helper has no stdout pipe")?;

        // Drain helper stderr through tracing (warnings classified as warn).
        // Detached: the thread lives until the helper dies (EOF), so kill and
        // Drop teardown need no coordination with it. Without a concurrent
        // drain the pipe buffer would fill during the minutes-long workspace
        // load and block the helper.
        if let Some(stderr) = child.stderr.take() {
            let label = solution
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| solution.display().to_string());
            thread::spawn(move || {
                super::csharp::drain_pipe_to_tracing(stderr, |line| {
                    if !line.is_empty() {
                        super::csharp::emit_helper_stderr_line("scip-csharp serve", &label, line);
                    }
                });
            });
        }

        let client = Self {
            stdin: Mutex::new(stdin),
            stdout: Mutex::new(BufReader::new(stdout)),
            child: Mutex::new(child),
            job: AtomicUsize::new(job),
        };

        client
            .wait_ready()
            .context("serve helper failed to become ready")?;
        Ok(client)
    }

    /// Kill the helper, then close the Job Object handle once: kill-on-close
    /// reaps the resident's surviving tree (the MSBuild worker nodes its
    /// workspace loads spawned). The swap makes the close exactly-once — a
    /// closed raw handle value may be recycled by the kernel.
    fn kill_and_sweep(&self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
        super::proc_cap::close_job_handle(self.job.swap(0, Ordering::Relaxed));
    }

    /// Blocks until the ready handshake line arrives. No timeout: a large
    /// solution loads for minutes BY DESIGN, and the find_impact budget (not
    /// a watchdog here) is what turns that wait into a structured busy
    /// answer for the caller while this lookup continues detached.
    fn wait_ready(&self) -> Result<()> {
        let line = self.read_response_line()?;
        let response: ServeResponse = serde_json::from_str(&line)
            .with_context(|| format!("serve handshake is not valid JSON: {line}"))?;
        if !response.ok || response.ready != Some(true) {
            anyhow::bail!(
                "serve handshake failed: {}",
                response.error.unwrap_or_default()
            );
        }
        Ok(())
    }

    /// Reads one protocol line from stdout. An empty read (EOF) means the
    /// helper died — surface as an error so the caller's fallback kicks in.
    fn read_response_line(&self) -> Result<String> {
        let mut line = String::new();
        let n = {
            let mut reader = self.stdout.lock().expect("serve stdout mutex poisoned");
            reader.read_line(&mut line)?
        };
        if n == 0 {
            anyhow::bail!("serve helper closed stdout (process died?)");
        }
        Ok(line)
    }
}

// ── Protocol wire types (snake_case — matches the helper's serializer) ──

#[derive(serde::Deserialize)]
struct ServeResponse {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    ready: Option<bool>,
    #[serde(default)]
    result: Option<ServeResult>,
    #[serde(default)]
    applied: Option<usize>,
}

#[derive(serde::Deserialize)]
struct ServeResult {
    #[serde(default)]
    references: Vec<ServeRef>,
    /// Absent in helper output from before warnings existed — default to
    /// empty so old binaries keep parsing as "complete".
    #[serde(default)]
    warnings: Vec<String>,
}

#[derive(serde::Deserialize)]
struct ServeRef {
    file: String,
    start_line: u32,
    end_line: u32,
    #[serde(default = "default_ref_kind")]
    kind: String,
}

fn default_ref_kind() -> String {
    "reference".to_string()
}

impl ServeClient {
    /// Sequential protocol: write one request line, then read exactly one
    /// response line.
    fn request(&self, op: &str, request: serde_json::Value) -> Result<ServeResponse> {
        {
            let mut stdin = self.stdin.lock().expect("serve stdin mutex poisoned");
            writeln!(stdin, "{request}")
                .with_context(|| format!("failed to write {op} request"))?;
            stdin
                .flush()
                .with_context(|| format!("failed to flush {op} request"))?;
        }

        let line = self.read_response_line()?;
        serde_json::from_str(&line)
            .with_context(|| format!("serve response is not valid JSON: {line}"))
    }
}

impl ClientLike for ServeClient {
    fn find_refs(&self, symbol: &str) -> Result<ResidentRefs> {
        let response = self.request(
            "find-refs",
            serde_json::json!({ "op": "find-refs", "symbol": symbol }),
        )?;

        if !response.ok {
            anyhow::bail!(
                "serve find-refs failed: {}",
                response
                    .error
                    .unwrap_or_else(|| "unknown error".to_string())
            );
        }

        let result = response
            .result
            .context("serve find-refs response has no result")?;
        Ok(ResidentRefs {
            references: result
                .references
                .into_iter()
                .map(|r| SymbolReference {
                    file: PathBuf::from(r.file),
                    start_line: r.start_line,
                    end_line: r.end_line,
                    kind: r.kind,
                })
                .collect(),
            warnings: result.warnings,
        })
    }

    fn update(&self, changed: &[PathBuf], deleted: &[PathBuf]) -> Result<UpdateOutcome> {
        let response = self.request(
            "update",
            serde_json::json!({ "op": "update", "changed": changed, "deleted": deleted }),
        )?;

        if response.ok {
            let applied = response
                .applied
                .context("serve update response has no applied count")?;
            return Ok(UpdateOutcome::Applied(applied));
        }
        let error = response
            .error
            .unwrap_or_else(|| "unknown error".to_string());
        if error.starts_with(crate::constants::SCIP_SERVE_NEEDS_RELOAD_PREFIX) {
            return Ok(UpdateOutcome::NeedsReload(error));
        }
        anyhow::bail!("serve update failed: {error}")
    }

    fn kill(&self) {
        self.kill_and_sweep();
    }
}

impl Drop for ServeClient {
    fn drop(&mut self) {
        // Backstop: if the pool ever loses the last reference without an
        // explicit kill, the child must not outlive the host.
        self.kill_and_sweep();
    }
}

// ── WorkspacePool — admission control IS the memory governor ────────────

/// Per-repo state inside the pool. The Arcs are cloned into every in-flight
/// request so eviction can observe "still in use" and defer the kill — the
/// counter-then-teardown discipline: in_flight is incremented under the same
/// pool lock that decides eviction, so an eviction decision can never miss an
/// in-flight request that grabbed its handle first.
struct PoolEntry {
    client: Arc<dyn ClientLike>,
    in_flight: Arc<AtomicUsize>,
    doomed: Arc<AtomicBool>,
    last_used: Instant,
}

pub struct WorkspacePool {
    /// Keyed by solution path (the workspace identity).
    entries: Mutex<HashMap<PathBuf, PoolEntry>>,
    /// Per-key spawn mutexes: two concurrent lookups on the SAME repo must
    /// not both pay the minutes-long workspace load. Different repos spawn
    /// in parallel. Entries are never removed (bounded by repo count).
    spawn_locks: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
    /// Bumped by `evict` and `update` for a solution, even with no resident
    /// entry — the only signal a spawn-in-progress can check itself
    /// against, since neither may wait on the per-key spawn lock for a spawn
    /// (that would block a rebuild for the full minutes-long load). Never removed
    /// (bounded by repo count, same as `spawn_locks`).
    generations: Mutex<HashMap<PathBuf, u64>>,
    /// Residents taken out of `entries` whose kill may still be running
    /// outside the pool lock (evict, TTL reap, admission) on a thread that
    /// does not hold the solution's spawn lock. A spawn kills any still
    /// alive for its solution first, so two helpers for one solution never
    /// coexist. Weak: the `ServeClient` drop backstop must still fire when
    /// the last in-flight user lets go.
    retiring: Mutex<HashMap<PathBuf, Vec<Weak<dyn ClientLike>>>>,
    max_resident: usize,
    idle: Duration,
    heap_cap: u64,
    spawn_fn: SpawnFn,
    /// Bounds spawn + initial workspace load only; requests to a resident
    /// helper never take it.
    gate: Arc<HelperGate>,
}

impl WorkspacePool {
    #[allow(dead_code)]
    pub(crate) fn new(
        max_resident: usize,
        idle: Duration,
        heap_cap: u64,
        spawn_fn: SpawnFn,
        gate: Arc<HelperGate>,
    ) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            spawn_locks: Mutex::new(HashMap::new()),
            generations: Mutex::new(HashMap::new()),
            retiring: Mutex::new(HashMap::new()),
            max_resident,
            idle,
            heap_cap,
            spawn_fn,
            gate,
        }
    }

    fn current_generation(&self, solution: &Path) -> u64 {
        *self
            .generations
            .lock()
            .expect("generations poisoned")
            .get(solution)
            .unwrap_or(&0)
    }

    /// Call under the pool lock: the install check in `with_resident` reads the
    /// generation under that same lock.
    fn bump_generation(&self, solution: &Path) {
        *self
            .generations
            .lock()
            .expect("generations poisoned")
            .entry(solution.to_path_buf())
            .or_insert(0) += 1;
    }

    fn key_lock(&self, solution: &Path) -> Arc<Mutex<()>> {
        let mut locks = self.spawn_locks.lock().expect("spawn locks poisoned");
        locks
            .entry(solution.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Record a resident just taken out of `entries`; call under the pool
    /// lock so a spawn can never miss it.
    fn retire(&self, solution: &Path, client: &Arc<dyn ClientLike>) {
        let mut retiring = self.retiring.lock().expect("retiring poisoned");
        let list = retiring.entry(solution.to_path_buf()).or_default();
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(client));
    }

    /// Kill every retired resident of `solution` still alive. `kill` is
    /// idempotent and returns once the process has exited, so a kill already
    /// running on another thread is waited out. Safe under the solution's
    /// spawn lock: every in-flight request on it holds that same lock.
    fn kill_retired(&self, solution: &Path) {
        let retired = self
            .retiring
            .lock()
            .expect("retiring poisoned")
            .remove(solution)
            .unwrap_or_default();
        for client in retired.iter().filter_map(Weak::upgrade) {
            client.kill();
        }
    }

    /// Resolve references for `symbol` via the resident workspace for
    /// `solution`, spawning the helper if the repo has no resident workspace
    /// yet. Errors here are expected and handled by the caller's one-shot
    /// fallback (spawn failure, heap-cap death, eviction race, protocol).
    /// Completeness warnings travel with the references — the caller
    /// persists them alongside the cached refs. `worktree_root` is the
    /// caller's repo, named in the helper gate's slow-wait log.
    pub(crate) fn find_refs(
        &self,
        helper: &Path,
        solution: &Path,
        worktree_root: &Path,
        symbol: &str,
    ) -> Result<ResidentRefs> {
        self.with_resident(helper, solution, worktree_root, |client| {
            client.find_refs(symbol)
        })
    }

    /// Load the resident workspace for `solution` without asking it anything,
    /// through the same admission, gate and single-flight path as
    /// `find_refs`. A no-op beyond touching `last_used` when it is resident.
    /// Fails, evicting the fresh helper, if shutdown began during the load.
    pub(crate) fn prewarm(
        &self,
        helper: &Path,
        solution: &Path,
        worktree_root: &Path,
    ) -> Result<()> {
        self.with_resident(helper, solution, worktree_root, |_| {
            if crate::constants::is_shutdown_requested() {
                self.evict(solution);
                anyhow::bail!("resident prewarm cancelled: shutdown requested");
            }
            Ok(())
        })
    }

    /// Admission cap, for callers sizing work against it.
    pub fn max_resident(&self) -> usize {
        self.max_resident
    }

    /// Run `op` against the resident workspace for `workspace` ONLY when one
    /// is already loaded — never spawns. `Ok(None)` = nothing resident.
    /// A resident that exists but fails to answer propagates the error —
    /// the caller decides fallback vs warning (that distinction is the
    /// whole point of returning the outcome, not flattening it).
    pub(crate) fn query_if_resident<T>(
        &self,
        workspace: &Path,
        op: impl FnOnce(&Arc<dyn ClientLike>) -> Result<T>,
    ) -> Result<Option<T>> {
        let Some((client, in_flight, doomed)) = self.acquire_existing(workspace) else {
            return Ok(None);
        };
        let outcome = op(&client);
        self.release_parts(&in_flight, &doomed, &client);
        outcome.map(Some)
    }

    /// Whether a resident workspace is loaded for `solution` — the cheap
    /// gate callers use to skip work that only matters when one exists
    /// (the pre-query tree diff, todo #384). `update` bumps the
    /// generation before checking, so an unconditional sync would keep
    /// in-flight spawns from ever installing.
    pub(crate) fn has_resident(&self, solution: &Path) -> bool {
        self.entries
            .lock()
            .expect("workspace pool poisoned")
            .contains_key(solution)
    }

    /// Test seam (todo #384): install a fake client as the resident for
    /// `workspace`, bypassing the spawn fn. Tests evict afterwards; the
    /// drop/kill backstops make a leaked fake harmless.
    #[cfg(test)]
    pub(crate) fn install_for_test(&self, workspace: &Path, client: Arc<dyn ClientLike>) {
        self.entries
            .lock()
            .expect("workspace pool poisoned")
            .insert(
                workspace.to_path_buf(),
                PoolEntry {
                    client,
                    in_flight: Arc::new(AtomicUsize::new(0)),
                    doomed: Arc::new(AtomicBool::new(false)),
                    last_used: Instant::now(),
                },
            );
    }

    /// Run `op` against the resident workspace for `solution`, spawning it
    /// first when absent. `op` runs exactly once, also on a workspace that
    /// predates a concurrent `evict` (then it is killed after the answer
    /// instead of installed).
    fn with_resident<T>(
        &self,
        helper: &Path,
        solution: &Path,
        worktree_root: &Path,
        op: impl FnOnce(&Arc<dyn ClientLike>) -> Result<T>,
    ) -> Result<T> {
        // Single-flight per repo: the second concurrent lookup on the same
        // repo waits for the first one's spawn instead of duplicating the
        // minutes-long workspace load.
        let key_lock = self.key_lock(solution);
        let _key_guard = key_lock.lock().expect("per-key spawn mutex poisoned");

        if let Some((client, in_flight, doomed)) = self.acquire_existing(solution) {
            let outcome = op(&client);
            self.release_parts(&in_flight, &doomed, &client);
            return outcome;
        }

        // Released once the workspace is loaded, before any request: an
        // error here returns to the caller's one-shot fallback slot-free.
        let spawn_permit = self
            .gate
            .acquire(HelperPurpose::ResidentSpawn, worktree_root)?;

        // Snapshot BEFORE the spawn: if `evict` bumps this generation while
        // we're mid-spawn (a rebuild landing during the minutes-long load),
        // the workspace we're about to install is already stale — caught
        // below without `evict` ever needing to block on `key_lock`.
        let gen_before_spawn = self.current_generation(solution);

        // Spawn OUTSIDE the pool lock — it takes minutes and must not block
        // lookups on other repos (admission still happens under the lock).
        self.enforce_admission();
        self.kill_retired(solution);
        let client = (self.spawn_fn)(helper, solution, self.heap_cap)?;
        drop(spawn_permit);
        let in_flight = Arc::new(AtomicUsize::new(1));
        let doomed = Arc::new(AtomicBool::new(false));

        {
            let mut entries = self.entries.lock().expect("workspace pool poisoned");
            // Race: another thread inserted this repo while we spawned. Kill
            // OUR fresh workspace and use the existing resident one instead —
            // two workspaces for one solution is exactly what the governor
            // exists to prevent. The reservation is taken under the same
            // lock that observes the existing entry.
            if let Some(existing) = entries.get_mut(solution) {
                existing.last_used = Instant::now();
                existing.in_flight.fetch_add(1, Ordering::SeqCst);
                let (c, inf, d) = (
                    existing.client.clone(),
                    existing.in_flight.clone(),
                    existing.doomed.clone(),
                );
                drop(entries);
                drop(client); // Drop impl kills our redundant child
                let outcome = op(&c);
                self.release_parts(&inf, &d, &c);
                return outcome;
            }
            // A rebuild evicted this solution while we were spawning: our
            // workspace already predates it. Answer this one caller from it
            // (it already paid the load cost) but do not install it as
            // resident — installing it would resurrect exactly the stale
            // answer `evict` was called to prevent.
            if self.current_generation(solution) != gen_before_spawn {
                drop(entries);
                let outcome = op(&client);
                client.kill();
                return outcome;
            }
            entries.insert(
                solution.to_path_buf(),
                PoolEntry {
                    client: client.clone(),
                    in_flight: Arc::clone(&in_flight),
                    doomed: Arc::clone(&doomed),
                    last_used: Instant::now(),
                },
            );
        }

        let outcome = op(&client);
        self.release_parts(&in_flight, &doomed, &client);
        outcome
    }

    /// Get the resident client for a repo, if any (TTL-checked). Takes the
    /// in-flight reservation under the pool lock and returns the reservation
    /// parts to the caller — release must NOT depend on the map, because the
    /// entry may be evicted (and its map slot removed) while the request is
    /// in flight.
    fn acquire_existing(&self, solution: &Path) -> Option<Reservation> {
        let mut to_kill: Vec<Arc<dyn ClientLike>> = Vec::new();
        let resident = {
            let mut entries = self.entries.lock().expect("workspace pool poisoned");

            // Lazy TTL reap while we hold the lock (counter-then-teardown:
            // in-flight entries are never reaped here — they can't be, the
            // filter requires in_flight == 0).
            let expired: Vec<PathBuf> = entries
                .iter()
                .filter(|(_, e)| {
                    e.last_used.elapsed() > self.idle && e.in_flight.load(Ordering::SeqCst) == 0
                })
                .map(|(k, _)| k.clone())
                .collect();
            for k in expired {
                if let Some(e) = entries.remove(&k) {
                    self.retire(&k, &e.client);
                    to_kill.push(e.client);
                }
            }

            let resident = match entries.get_mut(solution) {
                Some(entry) => {
                    entry.last_used = Instant::now();
                    entry.in_flight.fetch_add(1, Ordering::SeqCst);
                    Some((
                        entry.client.clone(),
                        entry.in_flight.clone(),
                        entry.doomed.clone(),
                    ))
                }
                None => None,
            };
            resident
        };
        for c in to_kill {
            c.kill(); // OS call — outside the pool lock
        }
        resident
    }

    /// Kill every resident workspace child — serve shutdown. Statics are
    /// never dropped at process exit, so neither the [`ServeClient::Drop`]
    /// kill nor TTL reaping runs there; without this a `scip-csharp serve`
    /// child keeps waiting on its stdin pipe after the host is gone.
    pub fn kill_all(&self) {
        let victims: Vec<Arc<dyn ClientLike>> = {
            let mut entries = self.entries.lock().expect("workspace pool poisoned");
            entries
                .drain()
                .map(|(k, e)| {
                    self.retire(&k, &e.client);
                    e.client
                })
                .collect()
        };
        for c in victims {
            c.kill(); // OS call — outside the pool lock
        }
    }

    /// Drop the resident workspace for `solution`, if any, so the next
    /// `find_refs` respawns against current on-disk source instead of
    /// answering from a compilation loaded before the latest change. A
    /// symbol rebuild refreshes the definitions layer (LMDB) but never
    /// touches this pool on its own — without this call a resident
    /// workspace can silently outlive the commit it was loaded for, up to
    /// the full idle TTL, with no warning surfaced to the caller.
    ///
    /// Also bumps this solution's generation counter unconditionally, even
    /// when nothing is resident to remove: a spawn already in flight for
    /// this solution has no entry yet, but `with_resident` checks the counter
    /// right before installing its result, so that spawn's answer is used
    /// once and discarded instead of being resurrected as resident.
    pub(crate) fn evict(&self, solution: &Path) {
        let victim = {
            let mut entries = self.entries.lock().expect("workspace pool poisoned");
            let removed = entries.remove(solution);
            if let Some(e) = &removed {
                self.retire(solution, &e.client);
            }
            let result = match removed {
                Some(e) if e.in_flight.load(Ordering::SeqCst) == 0 => Some(e.client),
                Some(e) => {
                    // In flight: same deferred-kill discipline as LRU eviction.
                    e.doomed.store(true, Ordering::SeqCst);
                    None
                }
                None => None,
            };
            self.bump_generation(solution);
            result
        };
        if let Some(v) = victim {
            v.kill();
        }
    }

    /// Apply edited (`changed`) and removed (`deleted`) documents to the
    /// resident workspace for `solution` in place, so it keeps serving
    /// instead of reloading. With a resident, runs under the solution's
    /// spawn lock like a request, touches `last_used`, and takes no
    /// helper-gate slot. `timeout` bounds the lock wait plus the helper's
    /// reply; a helper that misses it is evicted and killed, so neither its
    /// blocked pipe nor this lock outlives the call. Eviction on any other
    /// outcome is the caller's decision.
    ///
    /// Bumps the generation first, as `evict` does: a spawn in flight may
    /// have read pre-edit text, so it answers its caller once and is never
    /// installed resident. No resident → `NotResident` without waiting.
    pub(crate) fn update(
        &self,
        solution: &Path,
        changed: &[PathBuf],
        deleted: &[PathBuf],
        timeout: Duration,
    ) -> Result<UpdateOutcome> {
        let deadline = Instant::now() + timeout;
        let resident = {
            let entries = self.entries.lock().expect("workspace pool poisoned");
            self.bump_generation(solution);
            entries.contains_key(solution)
        };
        if !resident {
            return Ok(UpdateOutcome::NotResident);
        }

        let key_lock = self.key_lock(solution);
        let _key_guard = loop {
            match key_lock.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(
                        crate::constants::SCIP_RESIDENT_UPDATE_LOCK_POLL_MS,
                    ));
                }
                Err(TryLockError::WouldBlock) => anyhow::bail!(
                    "resident update timed out after {timeout:?} waiting for a request \
                     on the workspace"
                ),
                Err(TryLockError::Poisoned(_)) => panic!("per-key spawn mutex poisoned"),
            }
        };

        let Some((client, in_flight, doomed)) = self.acquire_existing(solution) else {
            return Ok(UpdateOutcome::NotResident);
        };
        let (tx, rx) = mpsc::channel();
        let worker = Arc::clone(&client);
        let (changed, deleted) = (changed.to_vec(), deleted.to_vec());
        thread::spawn(move || {
            let _ = tx.send(worker.update(&changed, &deleted));
        });
        let reply = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        if reply.is_err() {
            // Dooms our reservation; the release below performs the kill.
            self.evict(solution);
        }
        self.release_parts(&in_flight, &doomed, &client);
        reply.unwrap_or_else(|e| {
            Err(anyhow::anyhow!(
                "resident update got no reply within {timeout:?}: {e}"
            ))
        })
    }

    /// Evict as many residents as needed to admit a new workspace — LRU
    /// first. The admission decision AND the in_flight check happen under
    /// the same lock (counter-then-teardown); kills happen outside it.
    fn enforce_admission(&self) {
        let mut victims: Vec<Arc<dyn ClientLike>> = Vec::new();
        {
            let mut entries = self.entries.lock().expect("workspace pool poisoned");
            while entries.len() >= self.max_resident {
                let Some(lru_key) = entries
                    .iter()
                    .min_by_key(|(_, e)| e.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(e) = entries.remove(&lru_key) {
                    self.retire(&lru_key, &e.client);
                    if e.in_flight.load(Ordering::SeqCst) == 0 {
                        victims.push(e.client);
                    } else {
                        // In flight: defer the kill to its release — the
                        // request fails (the pipe dies with the process) and
                        // the caller's one-shot fallback keeps it correct.
                        e.doomed.store(true, Ordering::SeqCst);
                    }
                }
            }
        }
        for v in victims {
            v.kill();
        }
    }

    /// Release the in-flight reservation. Works from the caller-owned Arcs,
    /// NOT the map: the entry may have been evicted (map slot removed) while
    /// this request was in flight, and the deferred doomed-kill must still
    /// fire exactly once — on the decrement that reaches zero.
    fn release_parts(
        &self,
        in_flight: &Arc<AtomicUsize>,
        doomed: &Arc<AtomicBool>,
        client: &Arc<dyn ClientLike>,
    ) {
        // Reached zero on OUR decrement while doomed → the deferred kill is
        // ours to perform (eviction deferred it under the pool lock).
        if in_flight.fetch_sub(1, Ordering::SeqCst) == 1 && doomed.load(Ordering::SeqCst) {
            client.kill();
        }
    }
}

/// Bound for [`WorkspacePool::update`]: the env override when it is a
/// positive integer, else the default — a zero bound would evict on every
/// rebuild.
pub(crate) fn resident_update_timeout() -> Duration {
    let secs = std::env::var(crate::constants::SCIP_RESIDENT_UPDATE_TIMEOUT_SECS_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(crate::constants::SCIP_RESIDENT_UPDATE_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// The process-global pool. Config comes from env at first use (same pattern
/// as the find_impact budget resolver).
pub static WORKSPACE_POOL: std::sync::LazyLock<WorkspacePool> = std::sync::LazyLock::new(|| {
    let spawn: SpawnFn = Box::new(|helper: &Path, solution: &Path, heap_cap: u64| {
        Ok(Arc::new(ServeClient::spawn(helper, solution, heap_cap)?))
    });
    WorkspacePool::new(
        crate::constants::env_resolved(
            crate::constants::SCIP_MAX_RESIDENT_WORKSPACES_ENV,
            crate::constants::DEFAULT_SCIP_MAX_RESIDENT_WORKSPACES,
        ),
        Duration::from_secs(crate::constants::env_resolved(
            crate::constants::SCIP_WORKSPACE_IDLE_SECS_ENV,
            crate::constants::DEFAULT_SCIP_WORKSPACE_IDLE_SECS,
        )),
        crate::constants::env_resolved(
            crate::constants::SCIP_WORKSPACE_HEAP_CAP_ENV,
            crate::constants::DEFAULT_SCIP_WORKSPACE_HEAP_CAP,
        ),
        spawn,
        Arc::clone(helper_gate::global()),
    )
});
