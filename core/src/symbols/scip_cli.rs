//! Generic single-pass SCIP indexers driven by a CLI helper that emits the
//! standard SCIP protobuf: Rust via `rust-analyzer scip`, Python via
//! `scip-python index`.
//!
//! Both helpers behave like `scip-typescript` — one indexing pass, full
//! occurrences, no lazy find-refs — so this module is the shared shape
//! behind two thin adapters: one [`ScipCliIndexer`] per language,
//! registered in [`SymbolIndexerRegistry::new`]. The differences are the
//! invocation command, the applicability probe and the meta keys; the
//! storage model (scheme-scoped deletes, namespaced simple names, the
//! `scip_files` coverage table) is shared with the TypeScript adapter so
//! several languages can index one repo without wiping each other.
//!
//! `rust-analyzer scip` needs no extra install (it ships with rust-analyzer
//! itself); `scip-python` is the npm package `@sourcegraph/scip-python` and
//! must be on `$PATH` or named by its override env var. A missing helper is
//! reported through `is_available()`/`applicability_hint()`, never a failed
//! index.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::constants::{
    SCIP_DEF_POSITIONS_DB_NAME, SCIP_FILES_DB_NAME, SCIP_META_DB_NAME, SCIP_POSITION_DB_NAME,
    SCIP_PYTHON_HEAD_SHA_KEY, SCIP_PYTHON_HELPER_ENV, SCIP_PYTHON_INDEX_WARNINGS_KEY,
    SCIP_PYTHON_REBUILD_TIMESTAMP_KEY, SCIP_PYTHON_SYMBOL_COUNT_KEY, SCIP_REF_WARNINGS_DB_NAME,
    SCIP_RUST_HEAD_SHA_KEY, SCIP_RUST_HELPER_ENV, SCIP_RUST_INDEX_WARNINGS_KEY,
    SCIP_RUST_REBUILD_TIMESTAMP_KEY, SCIP_RUST_SYMBOL_COUNT_KEY, SCIP_SCHEME_PYTHON,
    SCIP_SCHEME_RUST, SCIP_SIMPLE_NAMES_DB_NAME, SCIP_SYMBOLS_DB_NAME,
};
use crate::lmdb_registry::{create_named_db, open_named_db, TrackedEnv};
use anyhow::{anyhow, Context, Result};
use heed::types::{Bytes, Str};
use heed::Database;

use super::scip_parse::{
    deserialize_def_position, deserialize_keys_v1, extract_simple_name, fuzzy_symbol_match,
    serialize_def_position, serialize_keys_v1, serialize_refs, simple_name_key, DefPosition,
    StoredReference,
};
use super::scip_proto::parse_scip_protobuf_parts;
use super::{
    current_git_head, delete_scip_file_positions, delete_scip_prefixed, exit_status_text,
    ImpactQuery, KeyMatch, RebuildScope, RebuildSummary, SymbolIndexer, SymbolReference,
};

const SCIP_DB_NAME: &str = SCIP_SYMBOLS_DB_NAME;
const SCIP_POS_DB_NAME: &str = SCIP_POSITION_DB_NAME;

// ── Language table ────────────────────────────────────────────────

/// The two languages this module serves, each a row of constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    Python,
}

impl Lang {
    fn language(self) -> &'static str {
        match self {
            Lang::Rust => crate::constants::LANG_RUST,
            Lang::Python => crate::constants::LANG_PYTHON,
        }
    }

    fn scheme(self) -> &'static str {
        match self {
            Lang::Rust => SCIP_SCHEME_RUST,
            Lang::Python => SCIP_SCHEME_PYTHON,
        }
    }

    fn helper_env(self) -> &'static str {
        match self {
            Lang::Rust => SCIP_RUST_HELPER_ENV,
            Lang::Python => SCIP_PYTHON_HELPER_ENV,
        }
    }

    fn helper_name(self) -> &'static str {
        match self {
            Lang::Rust => "rust-analyzer",
            Lang::Python => "scip-python",
        }
    }

    /// Source-file extensions the size ceiling counts for this language.
    fn source_extensions(self) -> &'static [&'static str] {
        match self {
            Lang::Rust => &["rs"],
            Lang::Python => &["py"],
        }
    }

    fn meta_rebuild_ts(self) -> &'static str {
        match self {
            Lang::Rust => SCIP_RUST_REBUILD_TIMESTAMP_KEY,
            Lang::Python => SCIP_PYTHON_REBUILD_TIMESTAMP_KEY,
        }
    }

    /// The rebuild-START meta key, written in the same txn as
    /// `meta_rebuild_ts` (which records the end). Rust only — the
    /// resident sync layer diffs the working tree against it; Python has
    /// no resident backend to sync.
    fn meta_rebuild_start(self) -> Option<&'static str> {
        match self {
            Lang::Rust => Some(crate::constants::SCIP_RUST_REBUILD_START_KEY),
            Lang::Python => None,
        }
    }

    fn meta_head_sha(self) -> &'static str {
        match self {
            Lang::Rust => SCIP_RUST_HEAD_SHA_KEY,
            Lang::Python => SCIP_PYTHON_HEAD_SHA_KEY,
        }
    }

    fn meta_index_warnings(self) -> &'static str {
        match self {
            Lang::Rust => SCIP_RUST_INDEX_WARNINGS_KEY,
            Lang::Python => SCIP_PYTHON_INDEX_WARNINGS_KEY,
        }
    }

    fn meta_symbol_count(self) -> &'static str {
        match self {
            Lang::Rust => SCIP_RUST_SYMBOL_COUNT_KEY,
            Lang::Python => SCIP_PYTHON_SYMBOL_COUNT_KEY,
        }
    }

    /// The CLI invocation for this language: `rust-analyzer scip --output
    /// <out> <repo>` (verified against rust-analyzer 1.99) and
    /// `scip-python index <repo> --output <out>`. Both write the standard
    /// SCIP protobuf to the output path.
    fn command(self, helper: &HelperInvocation, repo_path: &Path, output_path: &Path) -> Command {
        let mut cmd = match helper {
            HelperInvocation::Direct(path) => Command::new(path),
        };
        match self {
            Lang::Rust => {
                cmd.arg("scip")
                    .arg("--output")
                    .arg(output_path)
                    .arg(repo_path);
            }
            Lang::Python => {
                cmd.arg("index")
                    .arg(repo_path)
                    .arg("--output")
                    .arg(output_path);
                cmd.current_dir(repo_path);
            }
        }
        cmd
    }

    /// The cheap applicability probe: a project marker at the repo root.
    fn applies_to(self, repo_path: &Path) -> bool {
        match self {
            Lang::Rust => repo_path.join("Cargo.toml").is_file(),
            Lang::Python => [
                "pyproject.toml",
                "setup.py",
                "setup.cfg",
                "requirements.txt",
            ]
            .iter()
            .any(|m| repo_path.join(m).is_file()),
        }
    }

    fn applicability_hint(self) -> &'static str {
        match self {
            Lang::Rust => {
                "the rust-analyzer adapter requires a root Cargo.toml — a crate \
                           in a subdirectory must be registered as its own project"
            }
            Lang::Python => {
                "the scip-python adapter requires a root pyproject.toml, setup.py, \
                 setup.cfg or requirements.txt — a package in a subdirectory must be \
                 registered as its own project"
            }
        }
    }
}

/// How to invoke the helper: a direct binary path (env override) or by name
/// on `$PATH`.
#[derive(Debug, Clone)]
enum HelperInvocation {
    Direct(PathBuf),
}

// ── ScipCliIndexer ────────────────────────────────────────────────

/// One generic adapter instance per language. The cached detection result
/// follows the TypeScript adapter's shape: `None` = not yet attempted,
/// `Some(None)` = attempted, helper not resolvable.
pub struct ScipCliIndexer {
    lang: Lang,
    helper: Mutex<Option<Option<HelperInvocation>>>,
}

impl ScipCliIndexer {
    pub fn rust() -> Self {
        Self::new(Lang::Rust)
    }

    pub fn python() -> Self {
        Self::new(Lang::Python)
    }

    fn new(lang: Lang) -> Self {
        Self {
            lang,
            helper: Mutex::new(None),
        }
    }

    /// Locate how to invoke the helper.
    ///
    /// Search order:
    /// 1. the language's override env var — a direct path to the binary. Set
    ///    but unusable is a refusal, never a silent fallback.
    /// 2. the helper's name on `$PATH` (`.exe`/`.cmd` appended on Windows,
    ///    bare last — see [`find_on_path`]).
    ///
    /// Results are cached — both positive (found) and negative (not found).
    fn detect_helper(&self) -> Option<HelperInvocation> {
        let mut lock = self.helper.lock().unwrap();
        if let Some(cached) = lock.as_ref() {
            return cached.clone();
        }
        let detected = (|| {
            if let Ok(raw) = std::env::var(self.lang.helper_env()) {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return None;
                }
                let path = PathBuf::from(trimmed);
                return path.is_file().then_some(HelperInvocation::Direct(path));
            }
            find_on_path(self.lang.helper_name()).map(HelperInvocation::Direct)
        })();
        *lock = Some(detected.clone());
        detected
    }

    fn open_scip_env(&self, db_path: &Path) -> Result<Arc<TrackedEnv>> {
        super::get_shared_scip_env(db_path)
    }

    /// Best-effort append of one warning to this language's per-index
    /// warnings array in the shared meta. Read-modify-write so concurrent
    /// writers cannot stack duplicates; a failure here must not fail the
    /// rebuild that produced it. The next successful rebuild rewrites the
    /// whole array.
    fn append_index_warning(&self, db_path: &Path, warning: &str) {
        let Ok(env) = crate::symbols::get_shared_scip_env(db_path) else {
            return;
        };
        let Ok(Some(meta_db)) = open_named_db::<Str, Str>(&env, SCIP_META_DB_NAME) else {
            return;
        };
        let Ok(mut wtxn) = env.write_txn() else {
            return;
        };
        let mut list: Vec<String> = meta_db
            .get(&wtxn, self.lang.meta_index_warnings())
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        let warning = warning.to_string();
        if !list.contains(&warning) {
            list.push(warning);
        }
        if let Ok(json) = serde_json::to_string(&list) {
            let _ = meta_db.put(&mut wtxn, self.lang.meta_index_warnings(), json.as_str());
        }
        let _ = wtxn.commit();
    }

    /// Run the helper and return its index-level warning, if any. A
    /// non-zero exit is survived (partial output acceptable, mirroring the
    /// TypeScript adapter) but the warning travels to the caller, which
    /// persists it so the partial index can never pass for complete.
    /// A run past the wall-clock budget is killed and errors out — a hung
    /// helper must not block the rebuild forever, and a killed run has no
    /// loadable `.scip` to survive on.
    fn invoke_index_helper(
        &self,
        invocation: &HelperInvocation,
        repo_path: &Path,
        db_path: &Path,
        output_path: &Path,
    ) -> Result<Option<String>> {
        // The heaviest helpers in the process (a batch rust-analyzer holds a
        // full crate graph; scip-python a whole project) share one bounded
        // budget with the C# side: per-worktree serialization plus the global
        // helper-gate slots. Rust batch runs have their OWN gate (cap 1,
        // separate from the C# budget) and never run next to a resident:
        // both hold a full crate graph, so the resident is evicted before
        // the batch spawn. Blocking is fine — both rebuild entrypoints
        // (trigger_symbol_rebuild, the fsw rebuild runner) run on blocking
        // threads. A shutdown while queued bails here and the rebuild reports
        // a typed failure.
        if self.lang == Lang::Rust {
            super::rust_lsp::RUST_WORKSPACE_POOL.evict(repo_path);
        }
        let gate = if self.lang == Lang::Rust {
            super::helper_gate::rust_batch()
        } else {
            super::helper_gate::global()
        };
        let _permit = gate.acquire(super::helper_gate::HelperPurpose::Rebuild, repo_path)?;

        let mut cmd = self.lang.command(invocation, repo_path, output_path);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        tracing::info!(
            "Running {} for {}: {:?}",
            self.lang.helper_name(),
            repo_path.display(),
            cmd
        );

        let (mut child, job) =
            super::proc_cap::spawn_capped(&mut cmd, crate::constants::scip_cli_batch_heap_cap())
                .with_context(|| {
                    format!(
                        "Failed to execute {} for {}",
                        self.lang.helper_name(),
                        repo_path.display()
                    )
                })?;

        // Drain both pipes on reader threads — `cmd.output()` used to do
        // this implicitly; a manual wait loop must too, or a full OS pipe
        // buffer deadlocks the helper while we wait on it.
        let stdout_pipe = child.stdout.take().expect("stdout piped");
        let stderr_pipe = child.stderr.take().expect("stderr piped");
        let stdout_reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut pipe = stdout_pipe;
            let _ = std::io::Read::read_to_end(&mut pipe, &mut buf);
            buf
        });
        let stderr_reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut pipe = stderr_pipe;
            let _ = std::io::Read::read_to_end(&mut pipe, &mut buf);
            buf
        });

        let timeout_secs = crate::constants::scip_helper_timeout_secs();
        let status = super::proc_cap::wait_deadline(&mut child, timeout_secs)?;

        let Some(status) = status else {
            let _ = child.kill();
            let _ = child.wait();
            super::proc_cap::close_job_handle(job);
            let stderr = stderr_reader.join().unwrap_or_default();
            for line in String::from_utf8_lossy(&stderr).lines() {
                if !line.is_empty() {
                    tracing::info!("[{}] {}", self.lang.helper_name(), line);
                }
            }
            // The old index stays live after an aborted rebuild: persist the
            // timeout on ITS warnings array (best-effort) so the stale index
            // says why, the same channel the non-zero-exit path uses.
            self.append_index_warning(
                db_path,
                &format!(
                    "{} timed out after {}s — rebuild killed, index may be stale",
                    self.lang.helper_name(),
                    timeout_secs
                ),
            );
            anyhow::bail!(
                "{} timed out after {}s for {} — killed, no index written \
                 (raise {} to override)",
                self.lang.helper_name(),
                timeout_secs,
                repo_path.display(),
                crate::constants::SCIP_CLI_HELPER_TIMEOUT_SECS_ENV
            );
        };

        // Child reaped — closing the job now can no longer kill a live
        // helper; it releases the kernel's job bookkeeping.
        super::proc_cap::close_job_handle(job);

        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();

        for line in String::from_utf8_lossy(&stderr).lines() {
            if !line.is_empty() {
                tracing::info!("[{}] {}", self.lang.helper_name(), line);
            }
        }
        for line in String::from_utf8_lossy(&stdout).lines() {
            if !line.is_empty() {
                tracing::debug!("[{}] {}", self.lang.helper_name(), line);
            }
        }

        if !status.success() {
            let warning = format!(
                "{} exited with {} for {} — index may be incomplete",
                self.lang.helper_name(),
                exit_status_text(&status),
                repo_path.display()
            );
            tracing::warn!("{warning}");
            return Ok(Some(warning));
        }

        Ok(None)
    }

    /// Resolve a user-supplied symbol query to canonical SCIP key(s).
    /// Exact match first, then fuzzy match via the namespaced simple-name
    /// index. Several fuzzy matches come back as `KeyMatch::Ambiguous` —
    /// never a silent pick of the shortest candidate.
    fn resolve_name_key(&self, env: &TrackedEnv, symbol: &str) -> Result<KeyMatch> {
        let symbols_db: Database<'static, Str, Bytes> =
            match open_named_db::<Str, Bytes>(env, SCIP_DB_NAME)? {
                Some(db) => db,
                None => return Ok(KeyMatch::NotFound),
            };

        let names_db: Database<'static, Str, Bytes> =
            match open_named_db::<Str, Bytes>(env, SCIP_SIMPLE_NAMES_DB_NAME)? {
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
        let key = simple_name_key(self.lang.scheme(), &simple);
        let candidates: Vec<String> = match names_db.get(&rtxn, key.as_str())? {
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

    /// The 0-based file/line/column of `canonical`'s first definition, as
    /// recorded by the last batch rebuild — the anchor the resident
    /// rust-analyzer client re-queries a live server at. `None` when the
    /// index predates the def-position store or the symbol has no
    /// definition occurrence.
    pub(crate) fn definition_position(
        &self,
        db_path: &Path,
        canonical: &str,
    ) -> Option<DefPosition> {
        let env = self.open_scip_env(db_path).ok()?;
        let defpos_db: Database<'static, Str, Bytes> =
            open_named_db::<Str, Bytes>(&env, SCIP_DEF_POSITIONS_DB_NAME).ok()??;
        let rtxn = env.read_txn().ok()?;
        let bytes = defpos_db.get(&rtxn, canonical).ok()??;
        deserialize_def_position(bytes).ok()
    }

    /// Pre-query sync shared by the keyed and key-less resident paths:
    /// a resident only knows the tree as of its last push — diff the
    /// working tree against the batch rebuild's start and forward the
    /// result before trusting a live half. The drop list is the
    /// discovery diff itself: durable across serve restarts and
    /// rebuild-safe, where an in-memory registry was not (a rebuild
    /// cleared it, losing edits made while it ran). No start key
    /// (pre-#384 index) means no baseline: nothing is synced and
    /// nothing will be dropped. `NotCurrent` carries the honesty
    /// warning and has already evicted where eviction was needed.
    fn pre_query_sync(&self, db_path: &Path, repo_root: &Path) -> PreQuerySync {
        let mut synced: std::collections::HashSet<String> = Default::default();
        let mut deleted: std::collections::HashSet<String> = Default::default();
        match super::rust_lsp::sync_plan(repo_root, db_path) {
            super::rust_lsp::SyncPlan::NoStart => {}
            super::rust_lsp::SyncPlan::WorkspaceInputsChanged => {
                // The crate graph itself moved: a resident's answers
                // are stale by definition — evict, the caller answers
                // from the stored index as unavailable.
                super::rust_lsp::RUST_WORKSPACE_POOL.evict(repo_root);
                return PreQuerySync::NotCurrent(
                    "Cargo.toml/Cargo.lock changed since the batch rebuild — \
                     the resident rust-analyzer's crate graph is stale; answering \
                     from the stored index"
                        .to_string(),
                );
            }
            super::rust_lsp::SyncPlan::Sync(changes) => {
                for path in changes.changed.iter() {
                    synced.insert(super::rust_lsp::synced_file_key(repo_root, path));
                }
                for path in changes.deleted.iter() {
                    let key = super::rust_lsp::synced_file_key(repo_root, path);
                    deleted.insert(key.clone());
                    synced.insert(key);
                }
                // `update` bumps the generation before its resident
                // check, which would keep an in-flight spawn from
                // installing — so gate on `has_resident` first.
                if super::rust_lsp::RUST_WORKSPACE_POOL.has_resident(repo_root)
                    && (!changes.changed.is_empty() || !changes.deleted.is_empty())
                {
                    match super::rust_lsp::RUST_WORKSPACE_POOL.update(
                        repo_root,
                        &changes.changed,
                        &changes.deleted,
                        super::resident::resident_update_timeout(),
                    ) {
                        Ok(super::resident::UpdateOutcome::Applied(_))
                        | Ok(super::resident::UpdateOutcome::NotResident) => {}
                        outcome => {
                            // NeedsReload or a failed push: the
                            // resident's view is not current — do not
                            // trust a live half for this query.
                            if matches!(outcome, Ok(super::resident::UpdateOutcome::NeedsReload(_)))
                            {
                                super::rust_lsp::RUST_WORKSPACE_POOL.evict(repo_root);
                            }
                            let reason = match outcome {
                                Ok(super::resident::UpdateOutcome::NeedsReload(r)) => r,
                                Err(ref e) => format!("{e:#}"),
                                _ => unreachable!("matched above"),
                            };
                            return PreQuerySync::NotCurrent(format!(
                                "resident sync failed ({reason}) — answering from the \
                                 stored index, which may lag uncommitted changes"
                            ));
                        }
                    }
                }
            }
        }
        PreQuerySync::Synced { synced, deleted }
    }

    /// Freshness layer over the stored batch index (Rust only): when a
    /// resident rust-analyzer is ALREADY loaded for this repo, its answer
    /// reflects the current working tree — union it with the stored refs.
    /// Neither side alone is complete: the live server only covers loaded
    /// workspace members, the batch index also covers vendored and foreign
    /// crates. Never blocks on a spawn — a cold rust-analyzer load takes
    /// minutes and no find_impact budget absorbs that; instead a resident
    /// load is kicked off in the background (once, deduped by the pool)
    /// and THIS query answers from the stored index.
    ///
    /// A resident that exists but fails to answer (still indexing past the
    /// budget, dead pipe) leaves the stored answer behind a per-symbol
    /// honesty warning — the same channel C# uses — because uncommitted
    /// working-tree changes may not be reflected.
    fn merge_resident_refs(
        &self,
        db_path: &Path,
        canonical: &str,
        stored: Vec<SymbolReference>,
    ) -> Result<Vec<SymbolReference>> {
        let Some(anchor) = self.definition_position(db_path, canonical) else {
            self.store_resident_state(
                db_path,
                canonical,
                crate::constants::RESIDENT_STATE_UNAVAILABLE,
            );
            return Ok(stored);
        };
        let Some(invocation) = self.detect_helper() else {
            self.store_resident_state(
                db_path,
                canonical,
                crate::constants::RESIDENT_STATE_UNAVAILABLE,
            );
            return Ok(stored);
        };
        let repo_root = db_path.parent().unwrap_or(db_path).to_path_buf();
        let helper_path = match invocation {
            HelperInvocation::Direct(path) => path.clone(),
        };
        // The defpos path is repo-relative (scip relative_path, separators
        // as the helper wrote them); join is separator-tolerant on Windows.
        let anchor_abs = repo_root.join(&anchor.file);
        // The anchor was written at batch rebuild; an edit that inserts or
        // removes lines above the definition moves the text under the fixed
        // position, and a resident query there would return ANOTHER
        // symbol's references merged in as this one's. Verify the
        // identifier at the anchor still matches the symbol's simple name
        // before trusting the live half; on mismatch within a readable
        // file, relocate the anchor via the resident's document symbols
        // (narrowed by the key's container path — `new`/`from`/`default`
        // repeat per impl). No unique match, or an unreadable file — fail
        // closed: answer from the stored index behind the honesty warning.
        let expected = super::scip_parse::extract_simple_name(canonical);
        let (mut anchor_line, mut anchor_col) = (anchor.line, anchor.col);
        let verified =
            match anchor_identifier_matches(&anchor_abs, anchor.line, anchor.col, &expected) {
                Ok(true) => None,
                Ok(false) => {
                    let relocated = super::rust_lsp::RUST_WORKSPACE_POOL
                        .query_if_resident(&repo_root, |client| {
                            Ok(relocate_anchor(
                                &client.document_symbols(&anchor_abs)?,
                                canonical,
                                &expected,
                            ))
                        })
                        .ok()
                        .flatten()
                        .flatten();
                    match relocated {
                        Some((line, col)) => {
                            tracing::debug!(
                                "anchor for '{canonical}' relocated within {} from {}:{} to {}:{}",
                                anchor.file.display(),
                                anchor.line,
                                anchor.col,
                                line,
                                col
                            );
                            anchor_line = line;
                            anchor_col = col;
                            None
                        }
                        None => Some(format!(
                            "definition anchor {}:{}:{} no longer holds '{expected}' — the tree \
                         moved since the batch rebuild; answering from the stored index",
                            anchor.file.display(),
                            anchor.line,
                            anchor.col
                        )),
                    }
                }
                Err(e) => Some(format!(
                    "cannot verify the definition anchor at {}:{}:{} ({e:#}); answering from \
                 the stored index",
                    anchor.file.display(),
                    anchor.line,
                    anchor.col
                )),
            };
        if let Some(warning) = verified {
            tracing::warn!("{warning} (symbol '{canonical}')");
            self.store_ref_warnings(db_path, canonical, &[warning]);
            self.store_resident_state(
                db_path,
                canonical,
                crate::constants::RESIDENT_STATE_UNAVAILABLE,
            );
            return Ok(stored);
        }

        // Layer off: no resident state to report beyond `disabled`, which
        // the read side derives from the env var — and no resident query.
        if !super::rust_lsp::rust_resident_enabled() {
            return Ok(stored);
        }

        // The drop list is the discovery diff itself (see pre_query_sync);
        // a NotCurrent outcome refuses the live half below.
        let (synced, synced_deleted) = match self.pre_query_sync(db_path, &repo_root) {
            PreQuerySync::Synced { synced, deleted } => (synced, deleted),
            PreQuerySync::NotCurrent(warning) => {
                tracing::warn!("{warning} (symbol '{canonical}')");
                self.store_ref_warnings(db_path, canonical, &[warning]);
                self.store_resident_state(
                    db_path,
                    canonical,
                    crate::constants::RESIDENT_STATE_UNAVAILABLE,
                );
                return Ok(stored);
            }
        };

        match super::rust_lsp::RUST_WORKSPACE_POOL.query_if_resident(&repo_root, |client| {
            client.find_refs_at(&anchor_abs, anchor_line, anchor_col)
        }) {
            Ok(Some(resident)) => {
                // The live half IS the current tree for the synced files:
                // their stored refs are redundant at best and ghost call
                // sites at worst (deleted or moved since the index was
                // built) — drop them instead of unioning them back in.
                // A synced file that loses all its stored refs and gets
                // none back is named in a warning: it may sit outside the
                // resident's workspace, and the loss must not be silent.
                let mut warnings = resident.warnings;
                let stored = if synced.is_empty() {
                    stored
                } else {
                    let (stored, lost) = drop_stored_in_synced(
                        stored,
                        &resident.references,
                        &synced,
                        &synced_deleted,
                    );
                    warnings.extend(lost);
                    stored
                };
                let merged = merge_live_and_stored(resident.references, stored);
                // A live answer IS the current tree: clear any fallback
                // warning a previous query left behind.
                self.store_ref_warnings(db_path, canonical, &warnings);
                self.store_resident_state(
                    db_path,
                    canonical,
                    crate::constants::RESIDENT_STATE_LIVE,
                );
                Ok(merged)
            }
            Ok(None) => {
                // Nothing resident: kick a background load so LATER queries
                // get live answers — never inline, a cold load outruns
                // every query budget. This query still answers from the
                // stored index.
                self.store_resident_state(
                    db_path,
                    canonical,
                    crate::constants::RESIDENT_STATE_NOT_LOADED,
                );
                super::rust_lsp::maybe_spawn_resident(&repo_root, &helper_path);
                Ok(stored)
            }
            Err(e) => {
                let warning = format!(
                    "resident rust-analyzer did not answer ({e:#}) — answering from the \
                     stored index, which may lag uncommitted changes"
                );
                tracing::warn!("{warning} (symbol '{canonical}')");
                self.store_ref_warnings(db_path, canonical, &[warning]);
                self.store_resident_state(
                    db_path,
                    canonical,
                    crate::constants::RESIDENT_STATE_UNAVAILABLE,
                );
                Ok(stored)
            }
        }
    }

    /// Write (or, when empty, clear) the per-symbol resolution warnings in
    /// the shared `scip_ref_warnings` db. Best-effort: a warning that
    /// cannot be persisted must not fail the lookup that produced it.
    fn store_ref_warnings(&self, db_path: &Path, canonical: &str, warnings: &[String]) {
        let Ok(env) = self.open_scip_env(db_path) else {
            return;
        };
        let Ok(Some(db)) = open_named_db::<Str, Bytes>(&env, SCIP_REF_WARNINGS_DB_NAME) else {
            return;
        };
        let Ok(mut wtxn) = env.write_txn() else {
            return;
        };
        if super::csharp::store_ref_warnings(&db, &mut wtxn, canonical, warnings).is_ok() {
            let _ = wtxn.commit();
        }
    }

    /// Persist the resident's part for this canonical key — the state the
    /// answer envelope reports beside `index_stale`, and a warm retry
    /// reads back after a budget overrun. Best-effort, same policy as
    /// the per-symbol warnings. `create_named_db`: the db may not exist
    /// yet on a fresh index (`open_named_db` only finds).
    fn store_resident_state(&self, db_path: &Path, canonical: &str, state: &str) {
        let Ok(env) = self.open_scip_env(db_path) else {
            return;
        };
        let Ok(db) = crate::lmdb_registry::create_named_db::<Str, Str>(
            &env,
            crate::constants::SCIP_RESIDENT_STATE_DB_NAME,
        ) else {
            return;
        };
        let Ok(mut wtxn) = env.write_txn() else {
            return;
        };
        if db.put(&mut wtxn, canonical, state).is_ok() {
            let _ = wtxn.commit();
        }
    }
}

/// True when the identifier starting at `(line, col)` (0-based, the LSP
/// encoding the defpos store keeps) in `file` is `expected`. A file that
/// cannot be read fails closed: the tree state at the anchor is unknown,
/// and the caller falls back to the stored index behind the honesty
/// warning.
fn anchor_identifier_matches(file: &Path, line: u32, col: u32, expected: &str) -> Result<bool> {
    use std::io::BufRead;
    let handle = std::fs::File::open(file).with_context(|| {
        format!(
            "failed to open {} to verify the definition anchor",
            file.display()
        )
    })?;
    let text_line = std::io::BufReader::new(handle)
        .lines()
        .nth(line as usize)
        .ok_or_else(|| anyhow!("anchor line {} beyond end of {}", line, file.display()))?
        .with_context(|| format!("failed to read line {} of {}", line, file.display()))?;
    let ident: String = text_line
        .chars()
        .skip(col as usize)
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    Ok(ident == expected)
}

// ── SymbolIndexer impl ────────────────────────────────────────────

impl SymbolIndexer for ScipCliIndexer {
    fn language(&self) -> &str {
        self.lang.language()
    }

    fn rebuild(
        &self,
        repo_path: &Path,
        db_path: &Path,
        scope: RebuildScope,
    ) -> Result<RebuildSummary> {
        let start = Instant::now();
        // The rebuild-START wall clock, persisted beside the end
        // timestamp: the resident sync layer diffs the working tree
        // against this instant (todo #384).
        let start_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let invocation = self.detect_helper().ok_or_else(|| {
            anyhow::anyhow!(
                "{} helper not available — install it or set {}",
                self.lang.helper_name(),
                self.lang.helper_env()
            )
        })?;
        if !self.lang.applies_to(repo_path) {
            anyhow::bail!(
                "{} adapter: {} ({})",
                self.lang.language(),
                self.lang.applicability_hint(),
                repo_path.display()
            );
        }
        // No per-file filter flag on either helper: a scoped request falls
        // back to Full, same policy as the TypeScript adapter.
        if let RebuildScope::Files { .. } = scope {
            tracing::warn!(
                "{} adapter: RebuildScope::Files requested, falling back to Full rebuild",
                self.lang.language()
            );
        }

        // Size ceiling before any helper run: a repo too big for the batch
        // pass is refused up front with the reason, never half-indexed.
        let max_files = crate::constants::scip_max_source_files();
        let file_count = count_source_files(repo_path, self.lang.source_extensions());
        if file_count > max_files {
            anyhow::bail!(
                "{} adapter: not indexed, too large — {} source files exceed the \
                 ceiling of {} for {} (raise {} to override)",
                self.lang.language(),
                file_count,
                max_files,
                repo_path.display(),
                crate::constants::SCIP_CLI_MAX_SOURCE_FILES_ENV
            );
        }

        let temp_dir =
            std::env::temp_dir().join(format!("codesearch-scip-{}", self.lang.language()));
        std::fs::create_dir_all(&temp_dir)
            .with_context(|| format!("Failed to create temp dir {}", temp_dir.display()))?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let output_path = temp_dir.join(format!("{}-{nanos}.scip", self.lang.language()));
        struct TempFileGuard(PathBuf);
        impl Drop for TempFileGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _output_guard = TempFileGuard(output_path.clone());

        let index_warning =
            self.invoke_index_helper(&invocation, repo_path, db_path, &output_path)?;

        let index_data = std::fs::read(&output_path)
            .with_context(|| format!("Failed to read SCIP index at {}", output_path.display()))?;
        let (index, def_positions) = parse_scip_protobuf_parts(&index_data)?;

        let env = self.open_scip_env(db_path)?;

        // heed 0.23: creation commits its own transaction — one per database,
        // before the single data-write transaction below.
        let symbols_db = create_named_db::<Str, Bytes>(&env, SCIP_DB_NAME)?;
        let meta_db = create_named_db::<Str, Str>(&env, SCIP_META_DB_NAME)?;
        let positions_db = create_named_db::<Str, Bytes>(&env, SCIP_POS_DB_NAME)?;
        let names_db = create_named_db::<Str, Bytes>(&env, SCIP_SIMPLE_NAMES_DB_NAME)?;
        let files_db = create_named_db::<Str, Bytes>(&env, SCIP_FILES_DB_NAME)?;
        let defpos_db = create_named_db::<Str, Bytes>(&env, SCIP_DEF_POSITIONS_DB_NAME)?;

        // The previously indexed files of THIS language, read before the
        // write txn: the position entries to delete are derived from them.
        let scheme_prefix = format!("{} ", self.lang.scheme());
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
        // tables, never another language's data.
        delete_scip_prefixed(&symbols_db, &mut wtxn, &scheme_prefix)?;
        delete_scip_prefixed(
            &names_db,
            &mut wtxn,
            &format!(
                "{}{}",
                self.lang.scheme(),
                crate::constants::SCIP_SIMPLE_NAME_SEP
            ),
        )?;
        for file in &old_files {
            delete_scip_file_positions(&positions_db, &mut wtxn, file)?;
        }
        delete_scip_prefixed(&files_db, &mut wtxn, &scheme_prefix)?;
        // Definition anchors are keyed by canonical symbol (scheme-prefixed),
        // so the scheme-scoped prefix delete covers this language's slice.
        delete_scip_prefixed(&defpos_db, &mut wtxn, &scheme_prefix)?;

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

            if let Some(pos) = def_positions.get(symbol_name) {
                let pos_bytes = serialize_def_position(pos).with_context(|| {
                    format!("Failed to serialize def position for {}", symbol_name)
                })?;
                defpos_db.put(&mut wtxn, symbol_name.as_str(), &pos_bytes)?;
            }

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

        // ── Build simple-name index (scheme-namespaced keys) ───────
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
            let key = simple_name_key(self.lang.scheme(), simple);
            names_db.put(&mut wtxn, key.as_str(), &bytes)?;
        }

        // ── Coverage table: which files this language indexed ──────
        let mut files: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for refs in index.values() {
            for r in refs.iter().filter(|r| r.kind == "definition") {
                files.insert(r.file.to_string_lossy().replace('\\', "/"));
            }
        }
        for file in &files {
            let key = super::scip_parse::indexed_file_key(self.lang.scheme(), file);
            files_db.put(&mut wtxn, key.as_str(), &[])?;
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        meta_db.put(
            &mut wtxn,
            self.lang.meta_rebuild_ts(),
            now.to_string().as_str(),
        )?;
        if let Some(start_key) = self.lang.meta_rebuild_start() {
            meta_db.put(&mut wtxn, start_key, start_secs.to_string().as_str())?;
        }
        meta_db.put(
            &mut wtxn,
            self.lang.meta_symbol_count(),
            total_symbols.to_string().as_str(),
        )?;
        // Fingerprint the index: which HEAD it was built for. Skipped when
        // git is unreadable, same policy as the other adapters.
        if let Some(sha) = current_git_head(repo_path) {
            meta_db.put(&mut wtxn, self.lang.meta_head_sha(), sha.as_str())?;
        }
        // Persist index completeness as a JSON array. ALWAYS written — also
        // on a clean run, as an empty array — so a successful reindex clears
        // stale warnings instead of leaving a fixed index claiming partiality.
        let index_warnings: Vec<String> = index_warning.into_iter().collect();
        meta_db.put(
            &mut wtxn,
            self.lang.meta_index_warnings(),
            serde_json::to_string(&index_warnings)
                .context("Failed to serialize index warnings")?
                .as_str(),
        )?;

        wtxn.commit()?;

        // The stored index is fresh: the tree-scan cache resets — the
        // new start timestamp is the baseline the next sync diffs
        // against (the drop list is derived from it, nothing in-memory
        // to clear).
        if matches!(self.lang, Lang::Rust) {
            super::rust_lsp::clear_tree_scan(repo_path);
        }

        let duration_ms = start.elapsed().as_millis() as u64;

        tracing::info!(
            "{} rebuild complete: {} symbols, {} reference entries in {}ms",
            self.lang.helper_name(),
            total_symbols,
            total_refs,
            duration_ms
        );

        Ok(RebuildSummary {
            symbols_indexed: total_symbols,
            references_stored: total_refs,
            duration_ms,
            index_warnings,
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
            Some(bytes) => super::scip_parse::deserialize_refs(bytes)?,
            None => return Ok(vec![]),
        };
        drop(rtxn);

        let stored_refs: Vec<SymbolReference> = stored
            .into_iter()
            .map(|r| SymbolReference {
                file: r.file,
                start_line: r.start_line,
                end_line: r.end_line,
                kind: r.kind,
            })
            .collect();

        // Python stays batch-only: no resident backend exists for it.
        if self.lang != Lang::Rust {
            return Ok(stored_refs);
        }
        self.merge_resident_refs(db_path, canonical_key, stored_refs)
    }

    fn lookup_warnings(&self, db_path: &Path, canonical: &str) -> Vec<String> {
        // Plain LMDB read — never a helper invocation. The meta entry is
        // per-INDEX, not per-symbol (these helpers have no per-symbol
        // resolution), so every canonical key of this index reports the
        // same warnings. Absence reads as complete.
        let Some(env) = self.open_scip_env(db_path).ok() else {
            return Vec::new();
        };
        // Per-symbol warnings first (the resident merge's fallback note),
        // then the per-index ones: neither layer masks the other, or a
        // non-empty per-symbol list would hide "index may be incomplete"
        // and the watcher-stale note from the answer.
        let mut out = super::csharp::read_ref_warnings(&env, canonical);
        let per_index: Vec<String> = match open_named_db::<Str, Str>(&env, SCIP_META_DB_NAME) {
            Ok(Some(meta)) => {
                let Ok(rtxn) = env.read_txn() else {
                    return out;
                };
                match meta.get(&rtxn, self.lang.meta_index_warnings()) {
                    Ok(Some(raw)) => serde_json::from_str(raw).unwrap_or_default(),
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        };
        for warning in per_index {
            if !out.contains(&warning) {
                out.push(warning);
            }
        }
        out
    }

    fn resident_state(&self, db_path: &Path, canonical: &str) -> Option<String> {
        // Python has no resident backend: the answer omits the field.
        if self.lang != Lang::Rust {
            return None;
        }
        if !super::rust_lsp::rust_resident_enabled() {
            return Some(crate::constants::RESIDENT_STATE_DISABLED.to_string());
        }
        let env = self.open_scip_env(db_path).ok()?;
        let db = open_named_db::<Str, Str>(&env, crate::constants::SCIP_RESIDENT_STATE_DB_NAME)
            .ok()??;
        let rtxn = env.read_txn().ok()?;
        let state = db.get(&rtxn, canonical).ok()?.map(str::to_string);
        drop(rtxn);
        // A pre-#384 index never wrote a state: the resident's part is
        // unknown, not absent — report unavailable rather than omitting.
        Some(state.unwrap_or_else(|| crate::constants::RESIDENT_STATE_UNAVAILABLE.to_string()))
    }

    fn resident_position_lookup(
        &self,
        db_path: &Path,
        file: &Path,
        line: u32,
    ) -> Result<Option<super::resident::PositionLookup>> {
        if self.lang != Lang::Rust || !super::rust_lsp::rust_resident_enabled() {
            return Ok(None);
        }
        let repo_root = db_path.parent().unwrap_or(db_path).to_path_buf();
        // Same freshness gate as the keyed path: a resident whose view is
        // not current must not answer, and there is no canonical key to
        // hang the honesty warning on — None falls back to the stored
        // answer's own failure envelope.
        if matches!(
            self.pre_query_sync(db_path, &repo_root),
            PreQuerySync::NotCurrent(_)
        ) {
            return Ok(None);
        }
        let file_abs = repo_root.join(file);
        match super::rust_lsp::RUST_WORKSPACE_POOL
            .query_if_resident(&repo_root, |client| client.refs_for_line(&file_abs, line))
        {
            Ok(Some(lookup)) => Ok(Some(lookup)),
            Ok(None) => Ok(None),
            // The resident query itself failed (no symbol at the line,
            // transport): a loud failure naming the error, never a
            // silent None that would fall through to the stored
            // position-table miss wording.
            Err(e) => Err(anyhow::anyhow!(
                "resident position lookup for {}:{} failed: {e:#}",
                file.display(),
                line
            )),
        }
    }

    fn resident_name_lookup(
        &self,
        db_path: &Path,
        name: &str,
    ) -> Result<Option<super::resident::NameLookup>> {
        if self.lang != Lang::Rust || !super::rust_lsp::rust_resident_enabled() {
            return Ok(None);
        }
        let repo_root = db_path.parent().unwrap_or(db_path).to_path_buf();
        // Same freshness gate as both other resident paths.
        if matches!(
            self.pre_query_sync(db_path, &repo_root),
            PreQuerySync::NotCurrent(_)
        ) {
            return Ok(None);
        }
        match super::rust_lsp::RUST_WORKSPACE_POOL
            .query_if_resident(&repo_root, |client| client.workspace_symbols(name))
        {
            Ok(Some(super::resident::NameLookup::Live(hits))) => Ok(Some(
                super::resident::NameLookup::Live(narrow_ws_hits(hits, name)),
            )),
            Ok(Some(busy @ super::resident::NameLookup::Busy)) => Ok(Some(busy)),
            // The resident query itself failed (transport): a loud error,
            // never a silent None that would read as "no such symbol".
            Err(e) => Err(anyhow::anyhow!(
                "resident workspace/symbol lookup for '{name}' failed: {e:#}"
            )),
            Ok(None) => Ok(None),
        }
    }

    fn file_changed_since_rebuild(&self, db_path: &Path, file: &Path) -> Option<bool> {
        if self.lang != Lang::Rust {
            return None;
        }
        let repo_root = db_path.parent().unwrap_or(db_path).to_path_buf();
        match super::rust_lsp::sync_plan(&repo_root, db_path) {
            // No baseline: the stored position table is all there is.
            super::rust_lsp::SyncPlan::NoStart => None,
            // The crate graph moved: every file's stored positions are
            // suspect.
            super::rust_lsp::SyncPlan::WorkspaceInputsChanged => Some(true),
            super::rust_lsp::SyncPlan::Sync(changes) => {
                let key = super::rust_lsp::synced_file_key(&repo_root, file);
                Some(
                    changes
                        .changed
                        .iter()
                        .any(|p| super::rust_lsp::synced_file_key(&repo_root, p) == key)
                        || changes
                            .deleted
                            .iter()
                            .any(|p| super::rust_lsp::synced_file_key(&repo_root, p) == key),
                )
            }
        }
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
        let rtxn = match env.read_txn() {
            Ok(t) => t,
            Err(_) => return u64::MAX,
        };

        let ts_str: &str = match meta_db.get(&rtxn, self.lang.meta_rebuild_ts()) {
            Ok(Some(v)) => v,
            _ => return u64::MAX,
        };
        let ts: u64 = match ts_str.parse() {
            Ok(v) => v,
            Err(_) => return u64::MAX,
        };

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        now.saturating_sub(ts)
    }

    /// The git HEAD sha this index was built for, read back from the same
    /// meta key the rebuild writes (`head_sha:<lang>`). Without this
    /// override the trait default answers `None` for every Rust/Python
    /// index — the stale label could never fire (caught by the stage-4
    /// refresh tests, todo #339).
    fn index_head_sha(&self, db_path: &Path) -> Option<String> {
        let env = self.open_scip_env(db_path).ok()?;
        let meta_db: Database<'static, Str, Str> =
            open_named_db::<Str, Str>(&env, SCIP_META_DB_NAME).ok()??;
        let rtxn = env.read_txn().ok()?;
        meta_db
            .get(&rtxn, self.lang.meta_head_sha())
            .ok()?
            .map(str::to_string)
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

    fn applies_to(&self, repo_path: &Path) -> bool {
        self.lang.applies_to(repo_path)
    }

    fn applicability_hint(&self) -> &'static str {
        self.lang.applicability_hint()
    }

    fn auto_full_rebuild(&self) -> bool {
        // Both helpers here run one full-repo pass per invocation — exactly
        // the cost the owner constraint refuses during coding, so the batch
        // adapters answer only to explicit demand.
        false
    }

    fn owns_symbol_key(&self, key: &str) -> bool {
        super::symbol_key_scheme(key) == Some(self.lang.scheme())
    }
}

/// Resolve `name` against `$PATH` to a SPAWNABLE path. On Windows the bare
/// name is checked LAST and the resolved path is always returned: npm
/// global installs ship `scip-python.cmd` (a shell shim), `std::process::
/// Command` does not consult `PATHEXT`, and the extensionless file npm also
/// lays down is a POSIX-sh shim that Windows cannot execute — spawning the
/// bare name or returning "found" for it would both fail. `.exe` wins over
/// `.cmd` (a real binary beats a shim); on Unix the bare name is the real
/// entry (shebang) and no extension probing happens.
pub(crate) fn find_on_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if cfg!(windows) {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
            let cmd_shim = dir.join(format!("{name}.cmd"));
            if cmd_shim.is_file() {
                return Some(cmd_shim);
            }
        }
        let direct = dir.join(name);
        if direct.is_file() {
            return Some(direct);
        }
    }
    None
}

/// Count source files under `repo_path` matching `extensions`, walking
/// gitignore-aware (target/, node_modules/, venvs are typically ignored —
/// the same trees the helpers skip). Walk errors count nothing: the ceiling
/// is a size proxy, not a census.
fn count_source_files(repo_path: &Path, extensions: &[&str]) -> usize {
    let mut count = 0usize;
    for entry in ignore::WalkBuilder::new(repo_path).build() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let is_source = entry
            .path()
            .extension()
            .is_some_and(|ext| extensions.contains(&ext.to_string_lossy().as_ref()));
        if is_source {
            count += 1;
        }
    }
    count
}

/// Whether `repo_path` is a Rust workspace — the watcher flush's gate.
/// Free fn because `Lang` itself is private.
pub fn rust_applies_to(repo_path: &Path) -> bool {
    Lang::Rust.applies_to(repo_path)
}

/// Outcome of the shared pre-query sync: the discovered drop list, or
/// the honesty warning when the resident's view is not current.
enum PreQuerySync {
    Synced {
        synced: std::collections::HashSet<String>,
        deleted: std::collections::HashSet<String>,
    },
    NotCurrent(String),
}

/// Relocate a stale definition anchor among the resident's document
/// symbols: a unique name match wins; several narrow by the key's
/// container chain (`new`/`from`/`default` repeat per impl); still
/// ambiguous or absent → None — a guessed anchor would merge ANOTHER
/// symbol's references in as this one's, so the caller fails closed.
/// Pure so the narrowing rule is unit-testable.
fn relocate_anchor(
    symbols: &[super::resident::DocSymbol],
    canonical: &str,
    expected: &str,
) -> Option<(u32, u32)> {
    let candidates: Vec<&super::resident::DocSymbol> =
        symbols.iter().filter(|s| s.name == expected).collect();
    match candidates.as_slice() {
        [] => None,
        [one] => Some((one.line, one.col)),
        many => {
            let containers = super::scip_parse::extract_container_names(canonical);
            if containers.is_empty() {
                return None;
            }
            // Compare normalized: SCIP keys write `impl#[X]`, the
            // resident's hierarchical documentSymbol names the block
            // `impl X` — both narrow to the type name.
            let normalized: Vec<&str> = containers.iter().map(|c| normalize_container(c)).collect();
            let narrowed: Vec<&&super::resident::DocSymbol> = many
                .iter()
                .filter(|s| {
                    s.containers
                        .iter()
                        .map(|c| normalize_container(c))
                        .collect::<Vec<_>>()
                        .ends_with(&normalized)
                })
                .collect();
            match narrowed.as_slice() {
                [one] => Some((one.line, one.col)),
                _ => None,
            }
        }
    }
}

/// Split a qualified symbol name into (container, name): `.` and `::`
/// both qualify (SCIP keys use `.`, rust-analyzer's workspace/symbol
/// answers use `::`), the LAST segment is the name.
fn split_qualified(name: &str) -> (Option<&str>, &str) {
    match name.rsplit_once("::") {
        Some((c, n)) if !c.is_empty() && !n.is_empty() => (Some(c), n),
        _ => match name.rsplit_once('.') {
            Some((c, n)) if !c.is_empty() && !n.is_empty() => (Some(c), n),
            _ => (None, name),
        },
    }
}

/// Normalize a container name for comparison across wire shapes: a SCIP
/// key writes `impl#[X]` / `X`, rust-analyzer's hierarchical
/// documentSymbol names an impl block `impl X` / `impl Trait for X` —
/// all of those narrow to the type name `X`.
fn normalize_container(c: &str) -> &str {
    let impl_block = c.strip_prefix("impl").map(|rest| rest.trim());
    let c = match impl_block {
        // `impl Trait for X` — the implemented-for type is the container
        // a SCIP key names; the trait itself is not.
        Some(rest) if rest.contains(" for ") => rest.rsplit(" for ").next().unwrap_or(rest),
        Some(rest) => rest,
        None => c,
    };
    let c = c.strip_prefix('#').unwrap_or(c);
    let c = c.strip_prefix('[').unwrap_or(c);
    let c = c.strip_suffix(']').unwrap_or(c);
    c.trim()
}

/// Narrow fuzzy `workspace/symbol` hits to exact matches: the query's
/// last segment is the name, a leading segment is the container
/// (`Type.method` / `Type::method`); a hit matches when its own last
/// segment equals the name and, when the query names a container, the
/// hit sits inside it. Duplicate (name, file, line) entries collapse.
/// Pure so the rule is unit-testable.
fn narrow_ws_hits(
    hits: Vec<super::resident::WsSymbolHit>,
    query: &str,
) -> Vec<super::resident::WsSymbolHit> {
    let (container, name) = split_qualified(query);
    let mut seen = std::collections::HashSet::new();
    hits.into_iter()
        .filter(|hit| {
            let (hit_container, hit_name) = split_qualified(&hit.name);
            hit_name == name
                && container
                    .map(|c| {
                        hit_container
                            .is_some_and(|hc| normalize_container(hc) == normalize_container(c))
                    })
                    .unwrap_or(true)
        })
        .filter(|hit| seen.insert((hit.name.clone(), hit.file.clone(), hit.line)))
        .collect()
}

/// Stored refs from files the pre-query sync forwarded to the resident:
/// the live answer covers those files as the tree is now, so the stored
/// half only adds ghost call sites. A synced file that had stored refs and
/// gets none back from the resident is named in a warning — it may sit
/// outside the resident's workspace, and the dropped sites must not vanish
/// silently. Deleted files drop without a warning: no live refs for a gone
/// file is the correct answer, not a suspicious one. Pure so the drop rule
/// is unit-testable.
fn drop_stored_in_synced(
    stored: Vec<SymbolReference>,
    live: &[SymbolReference],
    synced: &std::collections::HashSet<String>,
    deleted: &std::collections::HashSet<String>,
) -> (Vec<SymbolReference>, Vec<String>) {
    let norm = |p: &Path| p.to_string_lossy().replace('\\', "/");
    let had_stored: std::collections::HashSet<String> = stored
        .iter()
        .map(|r| norm(&r.file))
        .filter(|key| synced.contains(key))
        .collect();
    let live_files: std::collections::HashSet<String> =
        live.iter().map(|r| norm(&r.file)).collect();
    let warnings = had_stored
        .into_iter()
        .filter(|key| !deleted.contains(key) && !live_files.contains(key))
        .map(|key| {
            format!(
                "no live references came back for synced file {key} — it may be outside \
                 the resident's workspace; its stored call sites were dropped"
            )
        })
        .collect();
    let kept = stored
        .into_iter()
        .filter(|r| !synced.contains(&norm(&r.file)))
        .collect();
    (kept, warnings)
}

/// Union of the live (working-tree) and stored (indexed-commit) reference
/// sets, deduped on `(file, start, end)` with separators normalized — the
/// live server and the batch helper disagree on path separators. Stored
/// entries lead, so a site the index knows keeps its true kind.
fn merge_live_and_stored(
    live: Vec<SymbolReference>,
    stored: Vec<SymbolReference>,
) -> Vec<SymbolReference> {
    // Dedup on POSITION only: the live (LSP) side has a coarser kind
    // vocabulary (definition/call) than the stored SCIP roles
    // (definition/import/write/call/reference), so a kind in the key kept
    // the same site twice — once per vocabulary. Stored entries go in
    // first so a site the index knows keeps its true kind; only genuinely
    // new working-tree sites carry the live kind.
    let key = |r: &SymbolReference| {
        (
            r.file.to_string_lossy().replace('\\', "/"),
            r.start_line,
            r.end_line,
        )
    };
    let mut merged = stored;
    let mut seen: std::collections::HashSet<(String, u32, u32)> = merged.iter().map(&key).collect();
    for r in live {
        if seen.insert(key(&r)) {
            merged.push(r);
        }
    }
    merged
}

#[cfg(test)]
#[path = "scip_cli_tests.rs"]
mod scip_cli_tests;
