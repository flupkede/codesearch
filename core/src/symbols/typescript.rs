//! TypeScript symbol indexer adapter.
//!
//! Detects `scip-typescript` (Sourcegraph's Node CLI, invoked via `npx` unless
//! overridden by `CODESEARCH_SCIP_TYPESCRIPT`), invokes it against a repo's
//! root `tsconfig.json` — or a repo-root `tsconfig.scip.json` override when
//! present — parses the standard SCIP protobuf output via
//! [`super::scip_proto::parse_scip_protobuf`], and stores references in LMDB.
//!
//! ## Single-pass reference model (simpler than the C# two-phase model)
//!
//! `scip-typescript` emits full occurrences (definitions AND references) in a
//! single indexing pass. Unlike the C# adapter (`csharp.rs`), there is no lazy
//! `find-refs` subprocess and no `scip_ref_cache` table: `rebuild()` populates
//! `scip_symbols` with everything up front, and `resolve_query()` /
//! `find_references_for_key()` only ever read LMDB.
//!
//! ## Incremental rebuild
//!
//! `scip-typescript` has no per-file filter flag, so `RebuildScope::Files` falls
//! back to a `Full` rebuild for this adapter (see `rebuild()` below).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::lmdb_registry::{create_named_db, open_named_db, TrackedEnv};
use anyhow::{Context, Result};
use heed::types::{Bytes, Str};
use heed::Database;

use super::scip_parse::{
    deserialize_keys_v1, deserialize_refs, extract_simple_name, fuzzy_symbol_match,
    serialize_keys_v1, serialize_refs, simple_name_key, StoredReference,
};
use super::scip_proto;
use super::{
    delete_scip_file_positions, delete_scip_prefixed, ImpactQuery, KeyMatch, RebuildScope,
    RebuildSummary, SymbolIndexer, SymbolReference,
};

use crate::constants::{
    LANG_TYPESCRIPT, SCIP_FILES_DB_NAME, SCIP_POSITION_DB_NAME, SCIP_SCHEME_TYPESCRIPT,
    SCIP_SIMPLE_NAMES_DB_NAME, SCIP_SIMPLE_NAME_SEP, SCIP_SYMBOLS_DB_NAME,
    SCIP_TYPESCRIPT_HEAD_SHA_KEY, SCIP_TYPESCRIPT_HELPER_ENV, SCIP_TYPESCRIPT_INDEX_WARNINGS_KEY,
    SCIP_TYPESCRIPT_INSTALL_FAILED_KEY, SCIP_TYPESCRIPT_INSTALL_STATE_KEY,
    SCIP_TYPESCRIPT_REBUILD_TIMESTAMP_KEY,
};

// ── Constants ─────────────────────────────────────────────────────

/// LMDB database name for the SCIP symbol table (definitions + references).
const SCIP_DB_NAME: &str = SCIP_SYMBOLS_DB_NAME;

/// LMDB database name for the rebuild timestamp / metadata table.
/// Shares the physical table with the C# adapter, but keys are namespaced
/// per-language (see `SCIP_TYPESCRIPT_REBUILD_TIMESTAMP_KEY`).
const SCIP_META_DB_NAME: &str = crate::constants::SCIP_META_DB_NAME;

/// LMDB database name for the position-to-symbols index.
const SCIP_POS_DB_NAME: &str = SCIP_POSITION_DB_NAME;

/// LMDB database name for the simple-name-to-symbols index.
const SCIP_NAMES_DB_NAME: &str = SCIP_SIMPLE_NAMES_DB_NAME;

/// Key in the meta database storing the last rebuild timestamp for TypeScript.
const META_REBUILD_TS: &str = SCIP_TYPESCRIPT_REBUILD_TIMESTAMP_KEY;

/// Key in the meta database storing the git HEAD sha the index was built for.
const META_HEAD_SHA: &str = SCIP_TYPESCRIPT_HEAD_SHA_KEY;

/// Key in the meta database storing the index-completeness warnings (a JSON
/// array) from the last `scip-typescript` run. Empty array = complete.
const META_INDEX_WARNINGS: &str = SCIP_TYPESCRIPT_INDEX_WARNINGS_KEY;

/// Key in the meta database storing the count of indexed symbols.
const META_SYMBOL_COUNT: &str = "symbol_count:typescript";

/// Meta key for the dependency install gate (see `crate::constants`).
const META_INSTALL_STATE: &str = SCIP_TYPESCRIPT_INSTALL_STATE_KEY;
const META_INSTALL_FAILED: &str = SCIP_TYPESCRIPT_INSTALL_FAILED_KEY;

/// Caller-facing warning find_impact attaches to every answer from a repo
/// whose dependency install is running (the TS analogue of C#'s
/// restore-pending warning).
pub const INSTALL_PENDING_INDEX_WARNING: &str =
    "dependency install in progress — index refresh pending; this answer comes from the previous index.";

// ── Dependency install gate ───────────────────────────────────────

/// Marker file written inside `node_modules` after a successful
/// codesearch-triggered install. Lives (and dies) with `node_modules`
/// itself, so removing `node_modules` resets the gate to `Missing`.
const INSTALL_MARKER_FILE: &str = ".codesearch-install";

/// How long a failed-install record keeps skipping the package manager:
/// past the window the install runs again — a transient outage (network
/// down, registry hiccup) must not pin the index stale forever.
const INSTALL_FAILURE_RETRY_SECS: u64 = 3600;

/// Dependency-install freshness for a TypeScript repo: `Missing` (no
/// `node_modules` or no marker — install needed), `Stale` (a lockfile is
/// newer than the marker — dependencies out of date), `Ready`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallState {
    Ready,
    Missing,
    Stale,
}

/// The lockfile-matched package manager for a repo. `None` = no recognized
/// lockfile: no auto-install (unpredictable what would resolve), the
/// helper run below fails on its own and lands as an index warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallCommand {
    Bun,
    Pnpm,
    Npm,
}

impl InstallCommand {
    /// Map a repo's lockfile to its package manager. First match wins —
    /// a repo with several lockfiles is driven by the first listed here
    /// (bun, then pnpm, then npm), the order mirroring typical monorepo
    /// migration direction.
    fn detect(repo_path: &Path) -> Option<Self> {
        if repo_path.join("bun.lock").is_file() || repo_path.join("bun.lockb").is_file() {
            Some(Self::Bun)
        } else if repo_path.join("pnpm-lock.yaml").is_file() {
            Some(Self::Pnpm)
        } else if repo_path.join("package-lock.json").is_file() {
            Some(Self::Npm)
        } else {
            None
        }
    }

    fn program(&self) -> &'static str {
        match self {
            Self::Bun => "bun",
            Self::Pnpm => "pnpm",
            Self::Npm => "npm",
        }
    }

    fn args(&self) -> &'static [&'static str] {
        match self {
            // Frozen lockfile everywhere: the install must reproduce the
            // committed resolution, never re-resolve.
            Self::Bun | Self::Pnpm => &["install", "--frozen-lockfile"],
            Self::Npm => &["ci"],
        }
    }

    fn describe(&self) -> String {
        format!("{} {}", self.program(), self.args().join(" "))
    }
}

/// One failed package-manager run, remembered in `scip_meta` so the next
/// rebuild does not blindly restart the package manager: unchanged inputs
/// (lockfile + `node_modules` mtimes) skip the retry, a changed lockfile
/// re-runs it, a newer `node_modules` (a manual install) is never
/// overwritten. The skip expires after [`INSTALL_FAILURE_RETRY_SECS`] —
/// a transient outage must not pin the index stale forever. Cleared on a
/// successful install.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct InstallFailureRecord {
    failed_at_secs: u64,
    lockfile_mtime_secs: Option<u64>,
    node_modules_mtime_secs: Option<u64>,
    /// The original failure warning, replayed with the remedy added when
    /// the gate skips — the skip never erases why it skips. `default`
    /// keeps records written before the field existed readable.
    #[serde(default)]
    warning: String,
}

impl InstallFailureRecord {
    /// Snapshot the inputs AFTER the failure: a partial install may have
    /// created `node_modules` between the lockfile read and the bail.
    /// `warning` is the failure text the skip path replays later.
    fn capture(repo_path: &Path, warning: String) -> Self {
        Self {
            failed_at_secs: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            lockfile_mtime_secs: newest_lockfile_mtime(repo_path),
            node_modules_mtime_secs: file_mtime_secs(&repo_path.join("node_modules")),
            warning,
        }
    }

    /// True when the failure is older than the retry window — the gate
    /// then runs the package manager again instead of skipping.
    fn expired(&self, now_secs: u64) -> bool {
        now_secs.saturating_sub(self.failed_at_secs) > INSTALL_FAILURE_RETRY_SECS
    }
}

/// What the rebuild's install gate does given the remembered failure, the
/// repo's current state and the clock — an input + time comparison,
/// matrix-tested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallGateDecision {
    /// No remembered failure, or the lockfile changed: run the package
    /// manager.
    Run,
    /// Unchanged inputs since the recorded failure: skip the package
    /// manager — the failure is remembered, the rebuild degrades.
    SkipKnownFailure,
    /// `node_modules` is newer than at the recorded failure (a manual
    /// install): adopt it, never overwrite it.
    AdoptManualInstall,
}

fn install_gate_decision(
    record: Option<&InstallFailureRecord>,
    repo_path: &Path,
    now_secs: u64,
) -> InstallGateDecision {
    let Some(record) = record else {
        return InstallGateDecision::Run;
    };
    // A changed lockfile is a changed problem — retry the install.
    if newest_lockfile_mtime(repo_path) != record.lockfile_mtime_secs {
        return InstallGateDecision::Run;
    }
    // An expired record retries too: the failure was recorded over an
    // hour ago, so whatever broke may have healed — a skip must never
    // pin the index stale forever.
    if record.expired(now_secs) {
        return InstallGateDecision::Run;
    }
    let node_modules_now = file_mtime_secs(&repo_path.join("node_modules"));
    let manual_install = match (node_modules_now, record.node_modules_mtime_secs) {
        (Some(now), Some(then)) => now > then,
        (Some(_), None) => true,
        _ => false,
    };
    if manual_install {
        return InstallGateDecision::AdoptManualInstall;
    }
    InstallGateDecision::SkipKnownFailure
}

/// Newest mtime among the recognized lockfiles, as unix seconds.
fn newest_lockfile_mtime(repo_path: &Path) -> Option<u64> {
    [
        "bun.lock",
        "bun.lockb",
        "pnpm-lock.yaml",
        "package-lock.json",
    ]
    .iter()
    .filter_map(|f| file_mtime_secs(&repo_path.join(f)))
    .max()
}

fn file_mtime_secs(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

fn detect_install_state(repo_path: &Path) -> InstallState {
    let node_modules = repo_path.join("node_modules");
    if !node_modules.is_dir() {
        return InstallState::Missing;
    }
    let Some(marker_ts) = file_mtime_secs(&node_modules.join(INSTALL_MARKER_FILE)) else {
        return InstallState::Missing;
    };
    match newest_lockfile_mtime(repo_path) {
        Some(lock_ts) if lock_ts > marker_ts => InstallState::Stale,
        _ => InstallState::Ready,
    }
}

/// Drain a child pipe into a buffer on its own thread — a surviving tree
/// member holds the pipe open, so the read only ends once every holder is
/// gone (the same contract as the C# pipe readers).
fn pipe_reader<R: std::io::Read + Send + 'static>(
    pipe: Option<R>,
) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = std::io::Read::read_to_end(&mut pipe, &mut buf);
        }
        buf
    })
}

/// Run the lockfile-matched install to completion. Output is captured and
/// mirrored into the structured log (the same policy as the helper
/// invocation above); the marker is written LAST, after a successful exit,
/// so its mtime is the freshness stamp `detect_install_state` compares the
/// lockfiles against. Postinstall scripts run (no `--ignore-scripts`):
/// esbuild-class packages need them to place their native binary, and
/// without it tsc cannot run — the supply-chain trade-off is documented in
/// the README. The wait is bounded by the shared helper budget and runs in
/// a kill-on-close Job Object: a hung install (network stall, interactive
/// prompt) is killed and its whole tree reaped, never an eternal rebuild.
fn run_install(cmd: InstallCommand, repo_path: &Path) -> Result<()> {
    let mut c = if cfg!(windows) {
        // Same shim problem as `npx` above: bun/pnpm/npm are `.cmd` shims
        // on Windows; route through `cmd /C` so the shell resolves them.
        let mut c = Command::new("cmd");
        c.arg("/C").arg(cmd.program());
        c
    } else {
        Command::new(cmd.program())
    };
    for a in cmd.args() {
        c.arg(a);
    }
    c.current_dir(repo_path)
        // A piped stdin makes some CLIs read the terminal; null keeps a
        // confused installer from wedging the rebuild on a read that
        // never comes.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    tracing::info!(
        "Running dependency install in {:?}: {} (scip-typescript needs installed dependencies)",
        repo_path,
        cmd.describe()
    );
    let timeout_secs = crate::constants::scip_helper_timeout_secs();
    let (mut child, job) = super::proc_cap::spawn_capped(&mut c, 0).with_context(|| {
        format!(
            "Failed to execute {} for {}",
            cmd.describe(),
            repo_path.display()
        )
    })?;
    let stderr_reader = pipe_reader(child.stderr.take());
    let stdout_reader = pipe_reader(child.stdout.take());
    let status = super::proc_cap::wait_deadline(&mut child, timeout_secs)?;
    let Some(status) = status else {
        super::proc_cap::reap_on_deadline(&mut child, job);
        let stderr = stderr_reader.join().unwrap_or_default();
        for line in String::from_utf8_lossy(&stderr).lines() {
            if !line.is_empty() {
                tracing::info!("[{}] {}", cmd.program(), line);
            }
        }
        anyhow::bail!(
            "{} timed out after {timeout_secs}s for {} — killed, dependencies not \
             installed (raise {} to override)",
            cmd.describe(),
            repo_path.display(),
            crate::constants::SCIP_CLI_HELPER_TIMEOUT_SECS_ENV
        );
    };
    super::proc_cap::close_job_handle(job);
    let stderr = stderr_reader.join().unwrap_or_default();
    let stdout = stdout_reader.join().unwrap_or_default();

    for line in String::from_utf8_lossy(&stderr).lines() {
        if !line.is_empty() {
            tracing::info!("[{}] {}", cmd.program(), line);
        }
    }
    for line in String::from_utf8_lossy(&stdout).lines() {
        if !line.is_empty() {
            tracing::debug!("[{}] {}", cmd.program(), line);
        }
    }

    if !status.success() {
        anyhow::bail!(
            "{} exited with {} for {} — dependencies not installed",
            cmd.describe(),
            super::exit_status_text(&status),
            repo_path.display()
        );
    }

    let marker = repo_path.join("node_modules").join(INSTALL_MARKER_FILE);
    std::fs::write(&marker, b"")
        .with_context(|| format!("Failed to write install marker at {}", marker.display()))?;
    Ok(())
}

// ── TypeScriptSymbolIndexer ────────────────────────────────────────

/// TypeScript adapter: locates `scip-typescript` (bundled override or `npx`),
/// invokes it against the repo's root `tsconfig.json`, parses the resulting
/// SCIP protobuf index, and stores all definitions + references in LMDB in
/// a single pass.
pub struct TypeScriptSymbolIndexer {
    /// Cached detection result.
    /// `None` = not yet attempted.
    /// `Some(None)` = attempted, `scip-typescript` not resolvable.
    /// `Some(Some(invocation))` = resolved invocation (helper path or `npx`).
    helper: std::sync::Mutex<Option<Option<HelperInvocation>>>,
}

/// How to invoke `scip-typescript`: either a direct binary path (env override)
/// or via `npx @sourcegraph/scip-typescript` (the default, no bundled binary required).
#[derive(Debug, Clone)]
enum HelperInvocation {
    /// Direct path to a `scip-typescript` executable (env override).
    Direct(PathBuf),
    /// Invoke via `npx @sourcegraph/scip-typescript` (requires Node/npm on PATH).
    Npx,
}

impl Default for TypeScriptSymbolIndexer {
    fn default() -> Self {
        Self::new()
    }
}

impl TypeScriptSymbolIndexer {
    pub fn new() -> Self {
        Self {
            helper: std::sync::Mutex::new(None),
        }
    }

    /// Locate how to invoke `scip-typescript`.
    ///
    /// Search order:
    /// 1. `CODESEARCH_SCIP_TYPESCRIPT` env var — direct path to a `scip-typescript` binary.
    /// 2. `npx` on `$PATH` — Node's package runner resolves/installs `scip-typescript`
    ///    on demand. Requires Node + npm; no bundled binary is shipped for TS (MVP).
    ///
    /// Results are cached — both positive (found) and negative (not found).
    fn detect_helper(&self) -> Option<HelperInvocation> {
        {
            let lock = self.helper.lock().unwrap();
            if let Some(cached) = lock.as_ref() {
                return cached.clone();
            }
        }

        let resolved = self.resolve_helper();
        let mut lock = self.helper.lock().unwrap();
        *lock = Some(resolved.clone());
        resolved
    }

    fn resolve_helper(&self) -> Option<HelperInvocation> {
        // 1. Environment variable override — direct binary path.
        if let Ok(path) = std::env::var(SCIP_TYPESCRIPT_HELPER_ENV) {
            let p = PathBuf::from(&path);
            if p.is_file() {
                tracing::debug!(
                    "scip-typescript helper found via {}={}",
                    SCIP_TYPESCRIPT_HELPER_ENV,
                    path
                );
                return Some(HelperInvocation::Direct(p));
            }
            tracing::warn!(
                "{}={} does not point to a regular file, falling back to npx",
                SCIP_TYPESCRIPT_HELPER_ENV,
                path
            );
        }

        // 2. `npx` on PATH.
        let lookup_cmd = if cfg!(windows) { "where" } else { "which" };
        if let Ok(output) = Command::new(lookup_cmd).arg("npx").output() {
            if output.status.success() {
                tracing::debug!("scip-typescript will be invoked via npx");
                return Some(HelperInvocation::Npx);
            }
        }

        None
    }

    /// Find the root `tsconfig.json` for a repo (MVP: top-level only, no
    /// monorepo multi-tsconfig resolution).
    fn find_tsconfig(repo_path: &Path) -> Option<PathBuf> {
        let candidate = repo_path.join("tsconfig.json");
        if candidate.is_file() {
            Some(candidate)
        } else {
            None
        }
    }

    /// The tsconfig `scip-typescript` should index: a repo-root
    /// `tsconfig.scip.json` override when present (machine-local, selective
    /// — tsc follows imports, so a narrow include still pulls the
    /// transitive closure), else `None` and the helper discovers the root
    /// `tsconfig.json` itself (the historical invocation, byte-identical).
    fn resolve_tsconfig_override(repo_path: &Path) -> Option<PathBuf> {
        let candidate = repo_path.join("tsconfig.scip.json");
        candidate.is_file().then_some(candidate)
    }

    /// Open the shared SCIP LMDB environment for a given repo database path.
    ///
    /// Delegates to [`crate::symbols::get_shared_scip_env`] — TS shares the
    /// C# adapter's `db_path/scip/` directory (distinguished by namespaced
    /// keys), so it must also share its environment: two adapters opening the
    /// same directory concurrently would trip the double-open guard.
    fn open_scip_env(&self, db_path: &Path) -> Result<Arc<TrackedEnv>> {
        crate::symbols::get_shared_scip_env(db_path)
    }

    /// Persist the install-gate state into the shared `scip_meta` table so
    /// the status composition and `find_impact` (running on other threads)
    /// see `install-pending` while the install subprocess runs. `None`
    /// deletes the key. Plain meta writes only — never touches the index
    /// tables.
    fn write_install_state(&self, db_path: &Path, state: Option<&str>) -> Result<()> {
        let env = self.open_scip_env(db_path)?;
        let meta_db = create_named_db::<Str, Str>(&env, SCIP_META_DB_NAME)?;
        let mut wtxn = env.write_txn()?;
        match state {
            Some(s) => meta_db.put(&mut wtxn, META_INSTALL_STATE, s)?,
            None => {
                meta_db.delete(&mut wtxn, META_INSTALL_STATE)?;
            }
        }
        wtxn.commit()?;
        Ok(())
    }

    /// Persist index-level warnings into `scip_meta[index_warnings]` — the
    /// durable channel the TUI's symbol-warnings section reads. A later
    /// successful rebuild overwrites the entry with an empty array.
    fn persist_index_warnings(&self, db_path: &Path, warnings: &[String]) -> Result<()> {
        let env = self.open_scip_env(db_path)?;
        let meta_db = create_named_db::<Str, Str>(&env, SCIP_META_DB_NAME)?;
        let mut wtxn = env.write_txn()?;
        meta_db.put(
            &mut wtxn,
            META_INDEX_WARNINGS,
            serde_json::to_string(warnings)
                .context("Failed to serialize TypeScript index warnings")?
                .as_str(),
        )?;
        wtxn.commit()?;
        Ok(())
    }

    /// Read the persisted install state (`None` = no gate activity).
    fn read_install_state(&self, db_path: &Path) -> Option<String> {
        let env = self.open_scip_env(db_path).ok()?;
        let meta_db = open_named_db::<Str, Str>(&env, SCIP_META_DB_NAME)
            .ok()
            .flatten()?;
        let rtxn = env.read_txn().ok()?;
        meta_db
            .get(&rtxn, META_INSTALL_STATE)
            .ok()
            .flatten()
            .map(str::to_string)
    }

    /// Persist/clear the failed-install record in `scip_meta` (`None`
    /// deletes the key) — same meta-write discipline as
    /// [`Self::write_install_state`].
    fn write_install_failed(
        &self,
        db_path: &Path,
        record: Option<&InstallFailureRecord>,
    ) -> Result<()> {
        let env = self.open_scip_env(db_path)?;
        let meta_db = create_named_db::<Str, Str>(&env, SCIP_META_DB_NAME)?;
        let mut wtxn = env.write_txn()?;
        match record {
            Some(r) => meta_db.put(
                &mut wtxn,
                META_INSTALL_FAILED,
                serde_json::to_string(r)
                    .context("Failed to serialize the TypeScript install-failure record")?
                    .as_str(),
            )?,
            None => {
                meta_db.delete(&mut wtxn, META_INSTALL_FAILED)?;
            }
        }
        wtxn.commit()?;
        Ok(())
    }

    /// Read the failed-install record. Missing or corrupt reads as `None` —
    /// the safe direction is retrying the install.
    fn read_install_failed(&self, db_path: &Path) -> Option<InstallFailureRecord> {
        let env = self.open_scip_env(db_path).ok()?;
        let meta_db = open_named_db::<Str, Str>(&env, SCIP_META_DB_NAME)
            .ok()
            .flatten()?;
        let rtxn = env.read_txn().ok()?;
        let raw = meta_db.get(&rtxn, META_INSTALL_FAILED).ok().flatten()?;
        serde_json::from_str(raw).ok()
    }

    /// Invoke `scip-typescript index` against `project_root`, writing the SCIP
    /// protobuf index to `output_path`. `tsconfig_override` (a repo-root
    /// `tsconfig.scip.json`) is passed as the positional project argument;
    /// `None` keeps the historical discovery-based invocation. Returns the
    /// completeness warning when
    /// the run exited non-zero (partial output is acceptable, mirroring the
    /// C# adapter) — the caller persists it so the partial index stays honest.
    /// `db_path` persists the timeout warning on the durable index-warnings
    /// channel: the old index stays live after an aborted rebuild, so the
    /// next answers must say why it is stale.
    fn invoke_index_helper(
        &self,
        invocation: &HelperInvocation,
        project_root: &Path,
        db_path: &Path,
        output_path: &Path,
        tsconfig_override: Option<&Path>,
    ) -> Result<Option<String>> {
        let mut cmd = match invocation {
            HelperInvocation::Direct(path) => Command::new(path),
            HelperInvocation::Npx => {
                // On Windows, `npx` is a shell shim (`npx.cmd`/`npx.ps1`), not a bare
                // `.exe` — `std::process::Command` does NOT consult `PATHEXT` the way
                // `cmd.exe` does, so `Command::new("npx")` fails with "program not
                // found" even though `where npx` (used in `resolve_helper`) succeeds.
                // Route through `cmd /C` on Windows so the shell resolves the shim.
                // NOTE: the unscoped npm name `scip-typescript` is a squatted
                // security placeholder (0.0.1-security, no functionality) — the
                // real Sourcegraph package is published as the scoped package
                // `@sourcegraph/scip-typescript` (bin name `scip-typescript`).
                // `-y` avoids an interactive "ok to install?" prompt.
                if cfg!(windows) {
                    let mut c = Command::new("cmd");
                    c.arg("/C")
                        .arg("npx")
                        .arg("-y")
                        .arg("@sourcegraph/scip-typescript");
                    c
                } else {
                    let mut c = Command::new("npx");
                    c.arg("-y").arg("@sourcegraph/scip-typescript");
                    c
                }
            }
        };

        cmd.arg("index")
            .arg("--output")
            .arg(output_path)
            .current_dir(project_root)
            // tsc reads stdin when it is a pipe; a null stdin keeps a
            // confused helper from wedging the rebuild on a terminal read
            // that never comes.
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Positional project argument AFTER the flags — commander parses
        // them in any order, this reads like the documented usage.
        if let Some(tsconfig) = tsconfig_override {
            cmd.arg(tsconfig);
        }

        tracing::info!(
            "Running scip-typescript index in {:?}: {:?}",
            project_root,
            cmd
        );

        // Same bounds as every one-shot helper: the shared wall-clock
        // budget, a kill-on-close Job Object and a typed timeout failure
        // — a hung tsc must never wedge the rebuild.
        let timeout_secs = crate::constants::scip_helper_timeout_secs();
        let (mut child, job) = super::proc_cap::spawn_capped(&mut cmd, 0).with_context(|| {
            format!(
                "Failed to execute scip-typescript for {}",
                project_root.display()
            )
        })?;
        let stderr_reader = pipe_reader(child.stderr.take());
        let stdout_reader = pipe_reader(child.stdout.take());
        let status = super::proc_cap::wait_deadline(&mut child, timeout_secs)?;
        let Some(status) = status else {
            super::proc_cap::reap_on_deadline(&mut child, job);
            // The old index stays live after an aborted rebuild: persist the
            // timeout on ITS warnings channel so the next answers say why
            // it is stale (the same contract as the non-zero exit below).
            let warning = format!(
                "scip-typescript index timed out after {timeout_secs}s for {} — killed, \
                 no index written; the previous index is stale (raise {} to override)",
                project_root.display(),
                crate::constants::SCIP_CLI_HELPER_TIMEOUT_SECS_ENV
            );
            tracing::warn!("{warning}");
            let _ = self.persist_index_warnings(db_path, std::slice::from_ref(&warning));
            anyhow::bail!(
                "scip-typescript index timed out after {timeout_secs}s for {} — killed, \
                 no index written (raise {} to override)",
                project_root.display(),
                crate::constants::SCIP_CLI_HELPER_TIMEOUT_SECS_ENV
            );
        };
        super::proc_cap::close_job_handle(job);
        let stderr = stderr_reader.join().unwrap_or_default();
        let stdout = stdout_reader.join().unwrap_or_default();

        for line in String::from_utf8_lossy(&stderr).lines() {
            if !line.is_empty() {
                tracing::info!("[scip-typescript] {}", line);
            }
        }
        for line in String::from_utf8_lossy(&stdout).lines() {
            if !line.is_empty() {
                tracing::debug!("[scip-typescript] {}", line);
            }
        }

        if !status.success() {
            let warning = format!(
                "scip-typescript exited with {} for {} — index may be incomplete",
                super::exit_status_text(&status),
                project_root.display()
            );
            tracing::warn!("{warning}");
            // Don't bail — partial output is acceptable, mirroring the C#
            // adapter — but the warning travels to the caller, which
            // persists it so the partial index can never pass for complete.
            return Ok(Some(warning));
        }

        Ok(None)
    }

    /// Resolve a user-supplied symbol query to canonical SCIP key(s).
    /// Exact match first, then fuzzy match via the simple-name index.
    ///
    /// Several fuzzy matches come back as `KeyMatch::Ambiguous` — the old
    /// behaviour silently picked the shortest candidate, which hid
    /// overloads from the caller.
    fn resolve_name_key(&self, env: &TrackedEnv, symbol: &str) -> Result<KeyMatch> {
        let symbols_db: Database<'static, Str, Bytes> =
            match open_named_db::<Str, Bytes>(env, SCIP_DB_NAME)? {
                Some(db) => db,
                None => return Ok(KeyMatch::NotFound),
            };

        let simple_names_db: Database<'static, Str, Bytes> =
            match open_named_db::<Str, Bytes>(env, SCIP_NAMES_DB_NAME)? {
                Some(db) => db,
                None => return Ok(KeyMatch::NotFound),
            };
        // Open the named DBs before the read txn: each open commits its own
        // txn, and a rtxn started earlier would not know the handles.
        let rtxn = env.read_txn()?;

        if symbols_db.get(&rtxn, symbol)?.is_some() {
            return Ok(KeyMatch::Resolved(symbol.to_string()));
        }

        let simple = extract_simple_name(symbol);
        // Scheme-namespaced: the shared table holds several languages'
        // simple-name lists side by side.
        let key = simple_name_key(SCIP_SCHEME_TYPESCRIPT, &simple);
        let candidates: Vec<String> = match simple_names_db.get(&rtxn, key.as_str())? {
            Some(b) => deserialize_keys_v1(b)?,
            None => return Ok(KeyMatch::NotFound),
        };

        let mut matches: Vec<String> = candidates
            .into_iter()
            .filter(|k| fuzzy_symbol_match(symbol, k))
            .collect();
        matches.sort();
        matches.dedup();
        Ok(match matches.len() {
            0 => KeyMatch::NotFound,
            1 => KeyMatch::Resolved(matches.pop().expect("len checked")),
            _ => KeyMatch::Ambiguous(matches),
        })
    }
}

impl SymbolIndexer for TypeScriptSymbolIndexer {
    fn language(&self) -> &str {
        LANG_TYPESCRIPT
    }

    fn rebuild(
        &self,
        repo_path: &Path,
        db_path: &Path,
        scope: RebuildScope,
    ) -> Result<RebuildSummary> {
        let invocation = self.detect_helper().ok_or_else(|| {
            anyhow::anyhow!(
                "scip-typescript not resolvable (no npx on PATH and {} unset). \
                 Install Node.js or set {} to a scip-typescript binary path.",
                SCIP_TYPESCRIPT_HELPER_ENV,
                SCIP_TYPESCRIPT_HELPER_ENV
            )
        })?;

        // RebuildScope::Files has no per-file equivalent for scip-typescript
        // (no --filter-project style flag), so we always do a Full rebuild.
        // RebuildScope::Project(_) falls through the same way: TS MVP only
        // supports a single root tsconfig.json, so a "project scope" rebuild
        // is indistinguishable from a Full one.
        if let RebuildScope::Files { .. } = scope {
            tracing::debug!(
                "TypeScript adapter: RebuildScope::Files requested, falling back to Full \
                 (scip-typescript has no incremental/file-filter mode)"
            );
        }

        if Self::find_tsconfig(repo_path).is_none() {
            anyhow::bail!("No tsconfig.json found in {}", repo_path.display());
        }
        // scip-typescript discovers tsconfig.json from project_root itself,
        // so we only need to confirm one exists above — the root path is
        // never passed to the CLI. The one exception is the
        // `tsconfig.scip.json` override, which travels as the positional
        // project argument (see `resolve_tsconfig_override`).

        let start = std::time::Instant::now();
        // Set by the adopt arm below: the marker/state/record writes are
        // deferred until the helper run succeeds (a failing run must leave
        // the failure record standing).
        let mut adopt_pending = false;

        // ── Dependency install gate ────────────────────────────────
        // scip-typescript drives tsc; a repo without installed dependencies
        // fails the run instantly and the index stays absent forever. C#
        // waits for an external restorer (exit 75); TS has none, so the
        // adapter installs proactively. ONE attempt per rebuild, no retry
        // loop: a first monorepo install takes minutes and a C#-style
        // backoff would only delay the same outcome. Failure degrades to
        // stale-but-usable — the previous index stands untouched and the
        // failure travels as an index warning, never a red error.
        if detect_install_state(repo_path) == InstallState::Ready {
            // Reconcile a crashed run: a process that died between the
            // marker write and the terminal meta write leaves `installing`
            // behind, and this gate is the only writer — without the
            // reconcile the pending flag would stick forever, breaching
            // the trait's "lifts when the install ends either way".
            if self.read_install_state(db_path).as_deref() == Some("installing") {
                self.write_install_state(db_path, Some("ready"))?;
            }
        } else {
            match InstallCommand::detect(repo_path) {
                Some(cmd) => {
                    // Remembered failure: ONE failed install is enough — a
                    // dead registry makes every retry cost minutes and end
                    // in the same warning, so the gate consults the record
                    // before starting the package manager again. The skip
                    // expires with the record (INSTALL_FAILURE_RETRY_SECS).
                    let remembered = self.read_install_failed(db_path);
                    let now_secs = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    match install_gate_decision(remembered.as_ref(), repo_path, now_secs) {
                        InstallGateDecision::SkipKnownFailure => {
                            // Replay the recorded failure reason with the
                            // remedy appended — a skip must never erase WHY
                            // it skips.
                            let original = remembered
                                .as_ref()
                                .map(|r| r.warning.as_str())
                                .unwrap_or("a previous install failed with unchanged inputs");
                            let warning = format!(
                                "dependency install skipped — {original} (lockfile and \
                                 node_modules untouched since); symbol index left unchanged; \
                                 run a manual install then refresh_symbol_index to retry sooner"
                            );
                            tracing::warn!("{warning}");
                            self.persist_index_warnings(db_path, std::slice::from_ref(&warning))?;
                            return Ok(RebuildSummary {
                                symbols_indexed: 0,
                                references_stored: 0,
                                duration_ms: start.elapsed().as_millis() as u64,
                                index_warnings: vec![warning],
                            });
                        }
                        InstallGateDecision::AdoptManualInstall => {
                            // A manual install landed after the failure: it
                            // is never overwritten, and the helper run
                            // below decides. The marker/state/record
                            // writes are DEFERRED until the helper
                            // succeeds — a failing run must leave the
                            // failure record standing, or the next rebuild
                            // would reinstall over the manual install.
                            tracing::info!(
                                "node_modules changed since the recorded install failure — \
                                 adopting the manual install (package manager not run)"
                            );
                            adopt_pending = true;
                        }
                        InstallGateDecision::Run => {
                            self.write_install_state(db_path, Some("installing"))?;
                            match run_install(cmd, repo_path) {
                                Ok(()) => {
                                    self.write_install_state(db_path, Some("ready"))?;
                                    self.write_install_failed(db_path, None)?;
                                }
                                Err(e) => {
                                    let warning = format!(
                                        "dependency install failed — symbol index left unchanged: {e:#}"
                                    );
                                    tracing::warn!("{warning}");
                                    self.write_install_state(db_path, Some("failed"))?;
                                    self.write_install_failed(
                                        db_path,
                                        Some(&InstallFailureRecord::capture(
                                            repo_path,
                                            warning.clone(),
                                        )),
                                    )?;
                                    // Durable record on the channel every sibling
                                    // failure path uses; the next successful
                                    // rebuild overwrites it with an empty array.
                                    self.persist_index_warnings(
                                        db_path,
                                        std::slice::from_ref(&warning),
                                    )?;
                                    return Ok(RebuildSummary {
                                        symbols_indexed: 0,
                                        references_stored: 0,
                                        duration_ms: start.elapsed().as_millis() as u64,
                                        index_warnings: vec![warning],
                                    });
                                }
                            }
                        }
                    }
                }
                None => {
                    // No recognized lockfile: auto-install would be
                    // unpredictable (whatever versions resolve). The helper
                    // run below fails on its own and its warning lands in
                    // the normal index-warning path. Also reconcile: a
                    // crashed install whose lockfile has since been
                    // removed would otherwise leave `installing` behind.
                    if self.read_install_state(db_path).as_deref() == Some("installing") {
                        self.write_install_state(db_path, None)?;
                    }
                    tracing::warn!(
                        "no node_modules and no recognized lockfile in {} — skipping auto-install",
                        repo_path.display()
                    );
                }
            }
        }

        let temp_dir = std::env::temp_dir().join("codesearch-scip-ts");
        std::fs::create_dir_all(&temp_dir)?;
        // Include PID + wall-clock nanoseconds (not Instant::elapsed(), which
        // is tiny/low-entropy right after creation) to avoid filename
        // collisions when multiple TS rebuilds for repos sharing a directory
        // basename are in flight concurrently - mirrors the same pattern in
        // csharp.rs's temp-file naming.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let output_path = temp_dir.join(format!(
            "index-{}-{}-{:x}.scip",
            repo_path.file_name().unwrap_or_default().to_string_lossy(),
            std::process::id(),
            nanos
        ));
        struct TempFileGuard(PathBuf);
        impl Drop for TempFileGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _output_guard = TempFileGuard(output_path.clone());

        let tsconfig_override = Self::resolve_tsconfig_override(repo_path);
        if tsconfig_override.is_some() {
            tracing::info!(
                "tsconfig.scip.json override present in {} — indexing the selective tsconfig",
                repo_path.display()
            );
        }

        let index_warning = self.invoke_index_helper(
            &invocation,
            repo_path,
            db_path,
            &output_path,
            tsconfig_override.as_deref(),
        )?;

        let index_data = std::fs::read(&output_path)
            .with_context(|| format!("Failed to read SCIP index at {}", output_path.display()))?;

        let index = scip_proto::parse_scip_protobuf(&index_data)?;

        // The helper run produced a usable index: now the adopted manual
        // install is a fact — stamp the freshness marker, lift the gate
        // state and clear the failure record (the same three writes a
        // successful codesearch-triggered install does). Placed AFTER the
        // read+parse: a run that bails (timeout, spawn failure, missing or
        // corrupt output) must leave the failure record standing, or the
        // next rebuild would reinstall over the manual install.
        if adopt_pending {
            let marker = repo_path.join("node_modules").join(INSTALL_MARKER_FILE);
            std::fs::write(&marker, b"").with_context(|| {
                format!("Failed to write install marker at {}", marker.display())
            })?;
            self.write_install_state(db_path, Some("ready"))?;
            self.write_install_failed(db_path, None)?;
        }

        let env = self.open_scip_env(db_path)?;

        // heed 0.23: creation commits its own transaction — one per database,
        // before the single data-write transaction below.
        let symbols_db = create_named_db::<Str, Bytes>(&env, SCIP_DB_NAME)?;
        let meta_db = create_named_db::<Str, Str>(&env, SCIP_META_DB_NAME)?;
        let positions_db = create_named_db::<Str, Bytes>(&env, SCIP_POS_DB_NAME)?;
        let simple_names_db = create_named_db::<Str, Bytes>(&env, SCIP_NAMES_DB_NAME)?;
        let files_db = create_named_db::<Str, Bytes>(&env, SCIP_FILES_DB_NAME)?;

        // The previously indexed files of THIS language, read before the
        // write txn: the position entries to delete are derived from them.
        let scheme_prefix = format!("{SCIP_SCHEME_TYPESCRIPT} ");
        let old_files: Vec<String> = {
            let rtxn = env.read_txn()?;
            let mut out = Vec::new();
            if let Some(db) = open_named_db::<Str, Bytes>(&env, SCIP_FILES_DB_NAME)? {
                let cursor = db.range(
                    &rtxn,
                    &(
                        std::ops::Bound::Included(scheme_prefix.as_str()),
                        std::ops::Bound::Unbounded,
                    ),
                )?;
                for item in cursor {
                    let (key, _) = item?;
                    if !key.starts_with(&scheme_prefix) {
                        break;
                    }
                    out.push(key[scheme_prefix.len()..].to_string());
                }
            }
            out
        };

        let mut wtxn = env.write_txn()?;

        // Scheme-scoped deletes: this language's own slice of the shared
        // tables, never another language's data. (The pre-multi-language
        // MVP cleared the whole tables; polyglot repos made that a data
        // loss across languages, so deletes are scoped by scheme and the
        // simple names are namespaced `<scheme>|<name>`.)
        delete_scip_prefixed(&symbols_db, &mut wtxn, &scheme_prefix)?;
        delete_scip_prefixed(
            &simple_names_db,
            &mut wtxn,
            &format!("{SCIP_SCHEME_TYPESCRIPT}{}", SCIP_SIMPLE_NAME_SEP),
        )?;
        for file in &old_files {
            delete_scip_file_positions(&positions_db, &mut wtxn, file)?;
        }
        delete_scip_prefixed(&files_db, &mut wtxn, &scheme_prefix)?;

        let mut total_symbols = 0usize;
        let mut total_refs = 0usize;

        for (symbol_name, refs) in index.iter() {
            let stored: Vec<StoredReference> = refs
                .iter()
                .map(|r| StoredReference {
                    file: r.file.clone(),
                    start_line: r.start_line,
                    end_line: r.end_line,
                    kind: r.kind.clone(),
                })
                .collect();

            let value_bytes = serialize_refs(&stored)
                .with_context(|| format!("Failed to serialize references for {}", symbol_name))?;
            symbols_db.put(&mut wtxn, symbol_name.as_str(), &value_bytes)?;

            total_refs += stored.len();
            total_symbols += 1;
        }

        // ── Build position index (definitions only) ────────────────
        let mut positions: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for (symbol_name, refs) in index.iter() {
            for r in refs.iter().filter(|r| r.kind == "definition") {
                let pos_key = format!(
                    "{}:{}",
                    r.file.to_string_lossy().replace('\\', "/"),
                    r.start_line
                );
                positions
                    .entry(pos_key)
                    .or_default()
                    .push(symbol_name.clone());
            }
        }
        for (key, keys) in &positions {
            let bytes = serialize_keys_v1(keys)
                .with_context(|| format!("Failed to serialize position key: {}", key))?;
            positions_db.put(&mut wtxn, key.as_str(), &bytes)?;
        }

        // ── Build simple-name index ─────────────────────────────────
        let mut all_simple_names: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for symbol_name in index.keys() {
            let simple = extract_simple_name(symbol_name);
            if !simple.is_empty() {
                all_simple_names
                    .entry(simple)
                    .or_default()
                    .push(symbol_name.clone());
            }
        }
        for (simple, keys) in &all_simple_names {
            let bytes = serialize_keys_v1(keys)
                .with_context(|| format!("Failed to serialize simple name key: {}", simple))?;
            let key = simple_name_key(SCIP_SCHEME_TYPESCRIPT, simple);
            simple_names_db.put(&mut wtxn, key.as_str(), &bytes)?;
        }

        let mut indexed_files: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        for refs in index.values() {
            for r in refs.iter().filter(|r| r.kind == "definition") {
                indexed_files.insert(r.file.to_string_lossy().replace('\\', "/"));
            }
        }
        for file in &indexed_files {
            let key = super::scip_parse::indexed_file_key(SCIP_SCHEME_TYPESCRIPT, file);
            files_db.put(&mut wtxn, key.as_str(), &[])?;
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        meta_db.put(&mut wtxn, META_REBUILD_TS, now.to_string().as_str())?;
        meta_db.put(
            &mut wtxn,
            META_SYMBOL_COUNT,
            total_symbols.to_string().as_str(),
        )?;
        // Fingerprint the index: which HEAD it was built for (language-
        // prefixed key — the meta table is shared with the C# adapter).
        // Skipped when git is unreadable, same policy as the C# adapter.
        if let Some(sha) = super::current_git_head(repo_path) {
            meta_db.put(&mut wtxn, META_HEAD_SHA, sha.as_str())?;
        }
        // Persist index completeness as a JSON array. ALWAYS written — also
        // on a clean run, as an empty array — so a successful reindex clears
        // stale warnings instead of leaving a fixed index claiming partiality.
        let index_warnings: Vec<String> = index_warning.into_iter().collect();
        meta_db.put(
            &mut wtxn,
            META_INDEX_WARNINGS,
            serde_json::to_string(&index_warnings)
                .context("Failed to serialize TypeScript index warnings")?
                .as_str(),
        )?;

        wtxn.commit()?;

        let duration_ms = start.elapsed().as_millis() as u64;

        tracing::info!(
            "scip-typescript rebuild complete: {} symbols, {} reference entries in {}ms",
            total_symbols,
            total_refs,
            duration_ms
        );

        Ok(RebuildSummary {
            symbols_indexed: total_symbols,
            references_stored: total_refs,
            duration_ms,
            index_warnings: Vec::new(),
        })
    }

    fn resolve_query(&self, db_path: &Path, query: &ImpactQuery) -> Result<KeyMatch> {
        match query {
            ImpactQuery::ExactKey(key) => {
                // Explicit selection: presence check only, no fuzzy
                // fallback. A key that is not in the index is NotFound —
                // the handler turns that into a loud failure, never a
                // guess at a near-miss symbol.
                let env = self.open_scip_env(db_path)?;
                let present = match open_named_db::<Str, Bytes>(&env, SCIP_DB_NAME)? {
                    Some(db) => {
                        // Open the named DB before the read txn (the open
                        // commits its own).
                        let rtxn = env.read_txn()?;
                        db.get(&rtxn, key as &str)?.is_some()
                    }
                    None => false,
                };
                Ok(if present {
                    KeyMatch::Resolved(key.clone())
                } else {
                    KeyMatch::NotFound
                })
            }
            ImpactQuery::Name(name) => {
                let env = self.open_scip_env(db_path)?;
                self.resolve_name_key(&env, name)
            }
            ImpactQuery::Position { file, line } => {
                let env = self.open_scip_env(db_path)?;

                let positions_db: Database<'static, Str, Bytes> =
                    open_named_db::<Str, Bytes>(&env, SCIP_POS_DB_NAME)?.ok_or_else(|| {
                        anyhow::anyhow!("Position index not found. Run a rebuild first.")
                    })?;
                // Open the named DB before the read txn (the open commits
                // its own).
                let rtxn = env.read_txn()?;

                let pos_key = format!("{}:{}", file.to_string_lossy().replace('\\', "/"), line);

                let mut candidates: Vec<String> = match positions_db.get(&rtxn, &pos_key as &str)? {
                    Some(b) => deserialize_keys_v1(b)?,
                    None => return Ok(KeyMatch::NotFound),
                };
                candidates.sort();
                candidates.dedup();

                // Several symbols on one line are ambiguity, not a licence
                // to pick the shortest.
                Ok(match candidates.len() {
                    0 => KeyMatch::NotFound,
                    1 => KeyMatch::Resolved(candidates.pop().expect("len checked")),
                    _ => KeyMatch::Ambiguous(candidates),
                })
            }
        }
    }

    fn find_references_for_key(
        &self,
        db_path: &Path,
        canonical_key: &str,
    ) -> Result<Vec<SymbolReference>> {
        let env = self.open_scip_env(db_path)?;

        let symbols_db: Database<'static, Str, Bytes> =
            match open_named_db::<Str, Bytes>(&env, SCIP_DB_NAME)? {
                Some(db) => db,
                None => return Ok(vec![]),
            };
        // Open the named DB before the read txn (the open commits its own).
        let rtxn = env.read_txn()?;

        let stored = match symbols_db.get(&rtxn, canonical_key)? {
            Some(bytes) => deserialize_refs(bytes)?,
            None => return Ok(vec![]),
        };

        Ok(stored
            .into_iter()
            .map(|r| SymbolReference {
                file: r.file,
                start_line: r.start_line,
                end_line: r.end_line,
                kind: r.kind,
            })
            .collect())
    }

    fn lookup_warnings(&self, db_path: &Path, _canonical: &str) -> Vec<String> {
        // Plain LMDB read — never a helper invocation. The meta entry is
        // per-INDEX, not per-symbol (scip-typescript has no per-symbol
        // resolution), so every canonical key of this index reports the
        // same warnings. Absence (pre-warnings indexes) reads as complete.
        let Some(env) = self.open_scip_env(db_path).ok() else {
            return Vec::new();
        };
        // Open the named DB before the read txn (the open commits its own).
        let raw = match open_named_db::<Str, Str>(&env, SCIP_META_DB_NAME) {
            Ok(Some(meta)) => {
                let Ok(rtxn) = env.read_txn() else {
                    return Vec::new();
                };
                match meta.get(&rtxn, META_INDEX_WARNINGS) {
                    // Owned: the txn ends with this arm, the value must not
                    // borrow from it.
                    Ok(Some(raw)) => raw.to_string(),
                    _ => return Vec::new(),
                }
            }
            _ => return Vec::new(),
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    /// True while the proactive dependency install is running — the meta
    /// state the rebuild gate wrote before spawning the install subprocess,
    /// so answers served while it runs carry the install-pending warning.
    fn install_pending(&self, db_path: &Path) -> bool {
        self.read_install_state(db_path).as_deref() == Some("installing")
    }

    fn index_age(&self, db_path: &Path) -> u64 {
        let env = match self.open_scip_env(db_path) {
            Ok(e) => e,
            Err(_) => return u64::MAX,
        };

        let meta_db: Database<'static, Str, Str> =
            match open_named_db::<Str, Str>(&env, SCIP_META_DB_NAME) {
                Ok(Some(db)) => db,
                _ => return u64::MAX,
            };
        // Open the named DB before the read txn (the open commits its own).
        let rtxn = match env.read_txn() {
            Ok(t) => t,
            Err(_) => return u64::MAX,
        };

        let ts_str: &str = match meta_db.get(&rtxn, META_REBUILD_TS) {
            Ok(Some(s)) => s,
            _ => return u64::MAX,
        };

        let stored_ts: u64 = match ts_str.parse() {
            Ok(v) => v,
            Err(_) => return u64::MAX,
        };

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        now.saturating_sub(stored_ts)
    }

    fn index_head_sha(&self, db_path: &Path) -> Option<String> {
        let env = self.open_scip_env(db_path).ok()?;
        // Open the named DB before the read txn (the open commits its own).
        let meta_db: Database<'static, Str, Str> =
            open_named_db::<Str, Str>(&env, SCIP_META_DB_NAME)
                .ok()
                .flatten()?;
        let rtxn = env.read_txn().ok()?;
        let sha = meta_db.get(&rtxn, META_HEAD_SHA).ok().flatten()?;
        let sha = sha.trim().to_string();
        (!sha.is_empty()).then_some(sha)
    }

    fn has_index(&self, db_path: &Path) -> bool {
        let scip_dir = db_path.join("scip");
        if !scip_dir.exists() {
            return false;
        }
        self.index_age(db_path) != u64::MAX
    }

    fn is_available(&self) -> bool {
        self.detect_helper().is_some()
    }

    /// TypeScript adapter is only applicable when a top-level `tsconfig.json` exists.
    fn applies_to(&self, repo_path: &Path) -> bool {
        Self::find_tsconfig(repo_path).is_some()
    }

    fn applicability_hint(&self) -> &'static str {
        "the scip-typescript adapter requires a top-level tsconfig.json (monorepo layouts are not resolved yet)"
    }

    fn owns_symbol_key(&self, key: &str) -> bool {
        super::symbol_key_scheme(key) == Some(crate::constants::SCIP_SCHEME_TYPESCRIPT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbols::scip_parse::{
        deserialize_refs, KEYS_LIST_SCHEMA_VERSION, STORED_REFERENCE_SCHEMA_VERSION,
    };

    /// Golden bytes produced by real bincode 1.3.3 (`bincode::serialize`) for
    /// `vec!["alpha", "b"]`. Pins `config::legacy()` to the bincode-1 wire
    /// format so stored key lists keep decoding without a reindex.
    #[test]
    fn test_keys_still_read_bincode1_bytes() {
        const GOLDEN: [u8; 30] = [
            0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // vec len = 2
            0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x61, 0x6c, 0x70, 0x68,
            0x61, // "alpha"
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x62, // "b"
        ];
        let keys = vec!["alpha".to_string(), "b".to_string()];
        let encoded = serialize_keys_v1(&keys).unwrap();
        assert_eq!(encoded[0], KEYS_LIST_SCHEMA_VERSION);
        assert_eq!(&encoded[1..], GOLDEN, "legacy() must match bincode 1");

        let mut bytes = vec![KEYS_LIST_SCHEMA_VERSION];
        bytes.extend_from_slice(&GOLDEN);
        assert_eq!(deserialize_keys_v1(&bytes).unwrap(), keys);
    }

    /// Pins the read-txn ordering every symbol adapter needs under heed 0.23:
    /// `open_named_db` commits its own txn (persisting the DBI handle), so a
    /// read txn started BEFORE the open does not know the handle and fails
    /// with EINVAL (os error 22) — the `readonly_reopen` landmine, symbol
    /// side. `get_shared_scip_env`'s init normally masks this by pre-opening
    /// every named DB; this test reopens the env WITHOUT init (the DBs are
    /// already on disk) so each adapter's own ordering is load-bearing.
    #[test]
    fn symbol_query_opens_named_dbs_before_read_txn() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path();

        // First open runs init: all six named DBs exist on disk afterwards.
        let env1 = crate::symbols::get_shared_scip_env(db_path).unwrap();
        drop(env1);
        let closed = crate::lmdb_registry::close_shared_envs_under(db_path);
        assert_eq!(closed.len(), 1, "the scip env must leave the shared cache");

        // Reopen WITHOUT init — production adapters must open every named DB
        // themselves before their first read txn.
        let env2 = crate::lmdb_registry::get_or_open_shared_env(
            &db_path.join("scip"),
            "SCIP(ordering-pin)",
            |opts| {
                let map_size_mb = std::env::var(crate::constants::SCIP_LMDB_MAP_SIZE_MB_ENV)
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(crate::constants::SCIP_LMDB_DEFAULT_MAP_SIZE_MB);
                opts.map_size(map_size_mb * 1024 * 1024).max_dbs(10);
                // SAFETY: `NO_TLS` only changes reader-slot tracking. See `BASE_ENV_FLAGS`.
                unsafe { opts.flags(crate::lmdb_registry::BASE_ENV_FLAGS) };
            },
            |_| Ok(()),
        )
        .unwrap();

        // TypeScript: ExactKey resolves through symbols_db (rtxn AFTER the open).
        let ts = TypeScriptSymbolIndexer::new();
        let m = ts
            .resolve_query(
                db_path,
                &ImpactQuery::ExactKey("definitely-not-a-key".into()),
            )
            .unwrap();
        assert_eq!(m, KeyMatch::NotFound);

        // C#: same query shape through its own adapter.
        let cs = crate::symbols::csharp::CSharpSymbolIndexer::new();
        let m = cs
            .resolve_query(
                db_path,
                &ImpactQuery::ExactKey("definitely-not-a-key".into()),
            )
            .unwrap();
        assert_eq!(m, KeyMatch::NotFound);

        drop(env2);
        crate::lmdb_registry::close_shared_envs_under(db_path);
        // tmp cleans up only once no open LMDB env remains under it.
    }

    #[test]
    fn test_extract_simple_name() {
        assert_eq!(
            extract_simple_name("scip-typescript npm mypkg 1.0.0 `src/math.ts`/add()."),
            "add"
        );
        assert_eq!(extract_simple_name("MyClass#method()."), "method");
        assert_eq!(extract_simple_name(""), "");
    }

    #[test]
    fn test_fuzzy_symbol_match() {
        assert!(fuzzy_symbol_match(
            "add",
            "scip-typescript npm mypkg 1.0.0 `src/math.ts`/add()."
        ));
        assert!(!fuzzy_symbol_match(
            "subtract",
            "scip-typescript npm mypkg 1.0.0 `src/math.ts`/add()."
        ));
        assert!(!fuzzy_symbol_match("", "anything"));
    }

    #[test]
    fn test_serialize_refs_round_trip() {
        let refs = vec![StoredReference {
            file: PathBuf::from("a.ts"),
            start_line: 1,
            end_line: 1,
            kind: "definition".into(),
        }];
        let bytes = serialize_refs(&refs).unwrap();
        assert_eq!(bytes[0], STORED_REFERENCE_SCHEMA_VERSION);
        let decoded = deserialize_refs(&bytes).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].kind, "definition");
    }

    #[test]
    fn test_deserialize_refs_rejects_empty() {
        assert!(deserialize_refs(&[]).is_err());
    }

    #[test]
    fn test_deserialize_refs_rejects_bad_version() {
        assert!(deserialize_refs(&[99, 1, 2, 3]).is_err());
    }

    /// The `tsconfig.scip.json` override wins over the root tsconfig when
    /// present; without it the helper keeps its discovery-based invocation.
    #[test]
    fn tsconfig_scip_json_preferred_over_root_tsconfig() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path();
        assert_eq!(
            TypeScriptSymbolIndexer::resolve_tsconfig_override(dir),
            None
        );
        std::fs::write(dir.join("tsconfig.scip.json"), "{}").unwrap();
        assert_eq!(
            TypeScriptSymbolIndexer::resolve_tsconfig_override(dir),
            Some(dir.join("tsconfig.scip.json"))
        );
    }

    const ARGV_HELPER_SRC: &str = r#"
fn main() {
    let args: Vec<String> = std::env::args().collect();
    std::fs::write("argv.txt", args.join("\n")).unwrap();
}
"#;

    /// The override must actually REACH the helper as the positional project
    /// argument — a resolver-only test stays green if the wiring is deleted.
    /// A rustc-compiled fake helper captures its argv (the C# adapter's
    /// `build_fake_csharp_helper` pattern); the child's cwd is the project
    /// root, so it drops `argv.txt` there.
    #[test]
    fn override_tsconfig_reaches_the_helper_as_positional_arg() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path();
        let helper = {
            let src = dir.join("argv_helper.rs");
            std::fs::write(&src, ARGV_HELPER_SRC).unwrap();
            let exe = dir.join(if cfg!(windows) {
                "argv-helper.exe"
            } else {
                "argv-helper"
            });
            let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
            let status = std::process::Command::new(rustc)
                .args(["--edition", "2021", "-Cdebuginfo=0"])
                .arg("-o")
                .arg(&exe)
                .arg(&src)
                .status()
                .expect("spawn rustc to build the argv-capture helper");
            assert!(status.success(), "rustc failed to compile the argv helper");
            exe
        };
        std::fs::write(dir.join("tsconfig.scip.json"), "{}").unwrap();
        let indexer = TypeScriptSymbolIndexer::new();
        let invocation = HelperInvocation::Direct(helper);

        // With the override: the positional arg carries the override path.
        // The db path is a scratch path: these invocation tests never hit
        // the timeout arm that persists to it.
        let out1 = dir.join("out1.scip");
        indexer
            .invoke_index_helper(
                &invocation,
                dir,
                &dir.join("scratch-db"),
                &out1,
                Some(&dir.join("tsconfig.scip.json")),
            )
            .unwrap();
        let argv1 = std::fs::read_to_string(dir.join("argv.txt")).unwrap();
        assert!(
            argv1.lines().any(|a| a.ends_with("tsconfig.scip.json")),
            "override must reach the helper as the positional project arg: {argv1}"
        );

        // Without: the historical discovery invocation, no positional arg.
        std::fs::remove_file(dir.join("argv.txt")).unwrap();
        let out2 = dir.join("out2.scip");
        indexer
            .invoke_index_helper(&invocation, dir, &dir.join("scratch-db"), &out2, None)
            .unwrap();
        let argv2 = std::fs::read_to_string(dir.join("argv.txt")).unwrap();
        assert!(
            !argv2.lines().any(|a| a.contains("tsconfig")),
            "no override must mean no positional arg (discovery invocation): {argv2}"
        );
    }

    #[test]
    fn test_find_tsconfig_requires_root_file() {
        // Use tempfile::TempDir so cleanup runs on panic too. The previous
        // manual std::env::temp_dir().join(unique) + bare last-line
        // remove_dir_all leaked the dir on any mid-test assertion failure.
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path();
        assert!(TypeScriptSymbolIndexer::find_tsconfig(dir).is_none());
        std::fs::write(dir.join("tsconfig.json"), "{}").unwrap();
        assert!(TypeScriptSymbolIndexer::find_tsconfig(dir).is_some());
        // `tmp` dropped at end of scope → dir removed even on panic.
    }

    /// Lockfile → package-manager mapping, priority order bun > pnpm > npm.
    #[test]
    fn lockfile_detects_bun_pnpm_and_npm() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path();
        assert_eq!(
            InstallCommand::detect(dir),
            None,
            "no lockfile, no auto-install"
        );
        std::fs::write(dir.join("package-lock.json"), "{}").unwrap();
        assert_eq!(InstallCommand::detect(dir), Some(InstallCommand::Npm));
        std::fs::write(dir.join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(InstallCommand::detect(dir), Some(InstallCommand::Pnpm));
        std::fs::write(dir.join("bun.lock"), "").unwrap();
        assert_eq!(InstallCommand::detect(dir), Some(InstallCommand::Bun));

        let tmp2 = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp2.path().join("bun.lockb"), "").unwrap();
        assert_eq!(
            InstallCommand::detect(tmp2.path()),
            Some(InstallCommand::Bun)
        );
    }

    #[test]
    fn missing_node_modules_reports_missing_state() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("bun.lock"), "").unwrap();
        assert_eq!(detect_install_state(dir), InstallState::Missing);
        std::fs::create_dir(dir.join("node_modules")).unwrap();
        // node_modules without an install marker is still Missing.
        assert_eq!(detect_install_state(dir), InstallState::Missing);
    }

    /// Marker freshness decides Ready vs Stale: a lockfile newer than the
    /// marker means the committed resolution changed since the install.
    /// Mtimes are pinned explicitly (std FileTimes) — no sleeps, no
    /// filesystem timestamp-granularity races.
    #[test]
    fn stale_lockfile_reports_stale_state() {
        use std::fs::FileTimes;
        let stamp = |path: &Path, secs_ago: u64| {
            let f = std::fs::File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)
                .unwrap();
            let past = SystemTime::now() - std::time::Duration::from_secs(secs_ago);
            f.set_times(FileTimes::new().set_modified(past)).unwrap();
        };
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path();
        std::fs::create_dir(dir.join("node_modules")).unwrap();
        stamp(&dir.join("node_modules").join(INSTALL_MARKER_FILE), 50);
        std::fs::write(dir.join("bun.lock"), "").unwrap();
        stamp(&dir.join("bun.lock"), 100);
        assert_eq!(
            detect_install_state(dir),
            InstallState::Ready,
            "marker newer than the lockfile = install is current"
        );

        stamp(&dir.join("bun.lock"), 10);
        assert_eq!(
            detect_install_state(dir),
            InstallState::Stale,
            "lockfile newer than the marker = dependencies out of date"
        );
    }
}

/// Ambiguity-resolution tests for `resolve_query` (hand-populated LMDB —
/// no helper). Sibling `_tests.rs` file per repo convention.
#[cfg(test)]
#[path = "typescript_tests.rs"]
mod typescript_tests;
