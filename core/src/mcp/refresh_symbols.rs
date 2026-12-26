//! `refresh_symbol_index` — explicit, blocking refresh of a project's
//! symbol indexes to its current HEAD.
//!
//! The on-demand backends (Rust, Python) never auto-rebuild (todo #339):
//! `find_impact` surfaces their drift with a label, and this tool is the
//! explicit "bring it current" action. C#/TypeScript ride the same call —
//! their watcher keeps them fresh, so the sha check makes the call a no-op
//! unless a real refresh is due.

use super::types::RefreshSymbolsRequest;
use super::{CodesearchService, SymbolRefreshOutcome};
use crate::symbols::{RebuildScope, SymbolIndexerRegistry};
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    tool, tool_router, ErrorData as McpError,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

/// Process-wide serialization for local-mode refreshes: two pipelined
/// calls must never interleave their LMDB clear/write passes (serve mode
/// has the per-(alias, language) slot; stdio mode has this gate).
static LOCAL_REFRESH_GATE: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

#[tool_router(router = refresh_symbols_router, vis = "pub(crate)")]
impl CodesearchService {
    /// Bring a project's symbol index(es) up to date with its current HEAD.
    #[tool(
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = "Bring a project's symbol index up to date with its current HEAD, blocking until done or the caller-given timeout.\n\nUSE AFTER `find_impact` reports `index_stale: true` or an `absent`/`stale` symbol_index state — e.g. at review time, when impact must reflect the code actually being reviewed — or after a `degraded` restore hint names this tool. A fresh index (stored sha == HEAD) is a NO-OP and the answer says so — unless a degraded-restore record is set: the index is then rebuilt even at the same HEAD, and repeating the call helps only after the restore cause itself is fixed.\n\nEach result carries `{\"language\", \"outcome\": {\"action\", ...}}` where action is:\n- `fresh` — nothing ran, `index_head_sha` already equals HEAD\n- `rebuilt` — the pass completed: `index_head_sha`, `duration_ms`, `warnings` (non-empty = possibly incomplete, like find_impact's warnings)\n- `timed_out` — the wait budget elapsed; the rebuild KEEPS RUNNING in the background, retry later\n- `busy` — a rebuild for this language is already running\n- `failed` — the pass did not bring the index to HEAD; the previous index stays live\n- `helper_missing` — install the backend (named in `hint`)\n- `not_applicable` — the language's entrypoint marker is absent at this root\n\nCOST: an actual rebuild runs the language's full SCIP pass (Rust: `rust-analyzer scip`; Python: `scip-python`; C#/TypeScript: their own helpers) — minutes on large repos. This is the only way Rust/Python indexes ever refresh besides the explicit CLI/REST reindex.\n\n`language` restricts the call to one backend; omitted = every language that applies to the repo root. `timeout_secs` bounds the WAIT per language (`0` = wait indefinitely; default 900, env `CODESEARCH_SYMBOL_REFRESH_TIMEOUT_SECS`).\n\nIMPORTANT (multi-repo): in serve mode always pass `project` (or `cwd`) — the refresh must go through the serve orchestrator, an unrouted serve-mode call is refused."
    )]
    pub async fn refresh_symbol_index(
        &self,
        Parameters(request): Parameters<RefreshSymbolsRequest>,
    ) -> Result<CallToolResult, McpError> {
        tracing::info!(
            "📥 refresh_symbol_index(language={:?}, timeout_secs={:?}, project={:?})",
            request.language,
            request.timeout_secs,
            request.project,
        );

        // Resolve project/group routing
        let ctx = match self
            .resolve_routing(
                &request.project,
                &request.group,
                false,
                "refresh_symbol_index",
            )
            .await
        {
            Ok(c) => c,
            Err(e) => return Ok(CallToolResult::success(vec![ContentBlock::text(e)])),
        };

        // Determine project root and db_path for the symbol index
        let (project_root, db_path) = if let Some(ref alias) = ctx.project_alias {
            let root = ctx
                .alias_roots
                .get(alias)
                .map(PathBuf::from)
                .unwrap_or_else(|| self.project_path.clone());
            // The symbol index DB lives alongside the vector DB
            (root.clone(), root.join(crate::constants::DB_DIR_NAME))
        } else {
            // Single-repo / stdio mode: use the service's own paths
            (self.project_path.clone(), self.db_path.clone())
        };
        let timeout_secs = request
            .timeout_secs
            .unwrap_or_else(crate::constants::symbol_refresh_timeout_secs);

        // Language selection: explicit, or every language that applies here.
        // Applicability reads the filesystem — off the runtime like every
        // blocking call.
        let registry = self.symbol_registry.clone();
        let languages: Vec<String> = match request.language.as_deref().map(str::trim) {
            Some(lang) if !lang.is_empty() => {
                if registry.get(lang).is_none() {
                    let installed = registry.installed_languages().join(", ");
                    return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                        "Unknown language '{lang}'. Installed symbol languages: {installed}."
                    ))]));
                }
                vec![lang.to_string()]
            }
            _ => {
                let root = project_root.clone();
                match tokio::task::spawn_blocking(move || {
                    registry
                        .installed_languages()
                        .into_iter()
                        .filter(|l| registry.get(l).is_some_and(|ix| ix.applies_to(&root)))
                        .collect::<Vec<String>>()
                })
                .await
                {
                    Ok(langs) => langs,
                    Err(e) => {
                        return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                            "language applicability task failed: {e:#}"
                        ))]))
                    }
                }
            }
        };
        if languages.is_empty() {
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                "No symbol language applies to this project — no .sln, tsconfig.json, \
                 Cargo.toml or Python entrypoint at the root."
                    .to_string(),
            )]));
        }

        // Serve mode MUST route through the orchestrator (markers, TUI
        // status, in-flight slots) — a direct registry rebuild here would
        // race the watcher's passes with no slot held.
        let mut outcomes: Vec<(String, SymbolRefreshOutcome)> = Vec::new();
        if self.serve_state.is_some() {
            let Some(ref alias) = ctx.project_alias else {
                return Ok(CallToolResult::success(vec![ContentBlock::text(
                    "refresh_symbol_index in serve mode requires a registered project — \
                     pass `project` (or `cwd`) so the refresh goes through the serve \
                     orchestrator."
                        .to_string(),
                )]));
            };
            let serve = self.serve_state.clone().expect("checked Some");
            for lang in &languages {
                let outcome = serve
                    .clone()
                    .refresh_symbol_index(alias, lang, timeout_secs)
                    .await;
                outcomes.push((lang.clone(), outcome));
            }
        } else {
            for lang in &languages {
                let outcome = refresh_local(
                    self.symbol_registry.clone(),
                    &project_root,
                    &db_path,
                    lang,
                    timeout_secs,
                )
                .await;
                outcomes.push((lang.clone(), outcome));
            }
        }

        let refreshed = outcomes
            .iter()
            .any(|(_, o)| matches!(o, SymbolRefreshOutcome::Rebuilt { .. }));
        let results: Vec<serde_json::Value> = outcomes
            .into_iter()
            .map(|(language, outcome)| serde_json::json!({ "language": language, "outcome": outcome }))
            .collect();
        let body = serde_json::json!({
            "project": ctx.project_alias,
            "timeout_secs": timeout_secs,
            "refreshed": refreshed,
            "results": results,
        });
        Ok(CallToolResult::success(vec![ContentBlock::text(
            serde_json::to_string(&body)
                .unwrap_or_else(|_| "{\"error\":\"serialization failed\"}".to_string()),
        )]))
    }
}

/// Local (stdio) single-language refresh: same contract as the serve path,
/// with the process-wide gate standing in for the per-(alias, language)
/// slot. The rebuild runs detached owning the gate — a timed-out caller
/// abandons only the WAIT; the pass runs to completion and the gate stays
/// held until it does, so a retry queues behind it instead of interleaving.
async fn refresh_local(
    registry: Arc<SymbolIndexerRegistry>,
    root: &Path,
    db_path: &Path,
    lang: &str,
    timeout_secs: u64,
) -> SymbolRefreshOutcome {
    enum Probe {
        Unregistered,
        NotApplicable(String),
        Fresh(String),
        HelperMissing(String),
        Ready,
    }
    // One blocking probe owns a registry clone and answers applicability,
    // freshness and availability in one go — `Registry::get` returns a
    // borrowed `&dyn SymbolIndexer`, and `spawn_blocking` demands 'static.
    let probe = {
        let reg = registry.clone();
        let r = root.to_path_buf();
        let d = db_path.to_path_buf();
        let l = lang.to_string();
        tokio::task::spawn_blocking(move || {
            let Some(ix) = reg.get(&l) else {
                return Probe::Unregistered;
            };
            if !ix.applies_to(&r) {
                return Probe::NotApplicable(ix.applicability_hint().to_string());
            }
            // Fresh check BEFORE availability: a current index needs no
            // helper — unless a degraded-restore record is set (todo #377):
            // at the same HEAD nothing else would ever trigger the rebuild
            // that re-observes the restore state.
            let head = crate::symbols::current_git_head(&r);
            let indexed = ix.index_head_sha(&d);
            let has_idx = ix.has_index(&d);
            let degraded = ix.restore_degraded(&d).is_some();
            if crate::symbols::fresh_shortcut(has_idx, indexed.clone(), head, degraded) {
                if let Some(sha) = indexed {
                    return Probe::Fresh(sha);
                }
            }
            if !ix.is_available() {
                return Probe::HelperMissing(ix.applicability_hint().to_string());
            }
            Probe::Ready
        })
        .await
    };
    match probe {
        Err(e) => {
            return SymbolRefreshOutcome::Failed {
                error: format!("refresh probe task failed: {e}"),
            }
        }
        Ok(Probe::Unregistered) => {
            return SymbolRefreshOutcome::Failed {
                error: format!("No symbol indexer registered for '{lang}'"),
            }
        }
        Ok(Probe::NotApplicable(hint)) => return SymbolRefreshOutcome::NotApplicable { hint },
        Ok(Probe::Fresh(sha)) => {
            return SymbolRefreshOutcome::Fresh {
                index_head_sha: sha,
            }
        }
        Ok(Probe::HelperMissing(hint)) => return SymbolRefreshOutcome::HelperMissing { hint },
        Ok(Probe::Ready) => {}
    }

    let (tx, rx) = tokio::sync::oneshot::channel();
    let reg = registry.clone();
    let r = root.to_path_buf();
    let d = db_path.to_path_buf();
    let l = lang.to_string();
    tokio::spawn(async move {
        let _gate = LOCAL_REFRESH_GATE.lock().await;
        let built = tokio::task::spawn_blocking(move || match reg.get(&l) {
            Some(ix) => ix.rebuild(&r, &d, RebuildScope::Full),
            None => Err(anyhow::anyhow!("No symbol indexer registered for '{l}'")),
        })
        .await;
        let _ = tx.send(built);
    });
    let started = Instant::now();
    let built = if timeout_secs == 0 {
        rx.await
    } else {
        match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), rx).await {
            Ok(built) => built,
            Err(_) => return SymbolRefreshOutcome::TimedOut { timeout_secs },
        }
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    let built = match built {
        Ok(built) => built,
        Err(_) => {
            return SymbolRefreshOutcome::Failed {
                error: "refresh task was dropped before completing".to_string(),
            }
        }
    };
    // Two layers remain: the JoinError (task panicked) and, inside it, the
    // rebuild's own Result. Peeling only the outer one — the historical
    // shape — let a failed pass fall through to the verify, which answers
    // `rebuilt` whenever the old index already sits at HEAD.
    let built = match built {
        Ok(built) => built,
        Err(e) => {
            return SymbolRefreshOutcome::Failed {
                error: format!("refresh rebuild task panicked: {e}"),
            }
        }
    };
    if let Err(e) = built {
        return SymbolRefreshOutcome::Failed {
            error: format!("{e:#}"),
        };
    }
    // The pass succeeded; verify the recorded sha actually reached HEAD.
    let verified = {
        let reg = registry.clone();
        let d = db_path.to_path_buf();
        let l = lang.to_string();
        let r = root.to_path_buf();
        tokio::task::spawn_blocking(move || match reg.get(&l) {
            Some(ix) => (
                crate::symbols::current_git_head(&r),
                ix.index_head_sha(&d),
                ix.index_warnings(&d),
            ),
            None => (None, None, Vec::new()),
        })
        .await
    };
    let (head, new_sha, warnings) = match verified {
        Ok(v) => v,
        Err(e) => {
            return SymbolRefreshOutcome::Failed {
                error: format!("refresh verify task failed: {e}"),
            }
        }
    };
    match (new_sha, head) {
        (Some(sha), Some(head)) if sha == head => SymbolRefreshOutcome::Rebuilt {
            index_head_sha: sha,
            duration_ms,
            warnings,
        },
        (Some(sha), head) => SymbolRefreshOutcome::Failed {
            error: format!(
                "rebuild finished but the index is at '{sha}', HEAD is {} — see logs",
                head.as_deref().unwrap_or("<unknown>")
            ),
        },
        (None, _) => SymbolRefreshOutcome::Failed {
            error: "rebuild finished but recorded no head sha — see logs".to_string(),
        },
    }
}

#[cfg(test)]
#[path = "refresh_symbols_tests.rs"]
mod refresh_symbols_tests;

// `#[path]` is load-bearing: a plain `mod` from refresh_symbols.rs would
// resolve under src/mcp/refresh_symbols/, and the file stays at src/mcp/.
