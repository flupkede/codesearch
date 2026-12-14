//! Inversion point between core MCP handlers and the CLI serve orchestrator.
//!
//! `ServeState` (axum routes, TUI, file-watching, lifecycle) stays in the CLI
//! crate; the MCP handlers in core only need its question-answering surface.
//! This trait mirrors exactly that surface. The CLI implements it for
//! `ServeState`, and `CodesearchService` holds `Option<Arc<dyn ServeHandle>>`
//! so handler call sites keep their method names.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;

use crate::db_discovery::ReposConfig;
use crate::embed::{EmbeddingModel, EmbeddingServicePool};
use crate::index::SharedStores;
use crate::symbols::SymbolIndexerRegistry;

use super::status_snapshot::StatusSnapshot;

/// The serve-side surface MCP handlers may touch. All reads only — lifecycle
/// (indexing, pruning, watching) stays on the concrete CLI type.
#[async_trait]
pub trait ServeHandle: Send + Sync {
    fn config_snapshot(&self) -> ReposConfig;
    async fn get_or_open_stores(
        &self,
        alias: &str,
        touch: bool,
    ) -> Result<Arc<SharedStores>, String>;
    fn get_opened_stores(&self, alias: &str) -> Option<Arc<SharedStores>>;
    fn is_held_in_process(&self, alias: &str, db_path: &Path) -> bool;
    fn repo_lock_status(&self, alias: &str) -> Option<&'static str>;
    fn is_indexing(&self, alias: &str) -> bool;
    fn touch_access(&self, alias: &str);
    fn record_tool_call(&self, alias: &str, tool_name: &str);
    fn record_remote_peer_activity(&self, peer_name: &str);
    fn session_disconnected(&self);
    fn resolve_group_aliases(&self, group: &str) -> Result<Vec<String>, String>;
    async fn backfill_group_identities(&self, group: &str);
    fn symbol_registry(&self) -> Arc<SymbolIndexerRegistry>;
    fn embedding_pool(&self) -> Arc<EmbeddingServicePool>;
    fn default_model(&self) -> Option<EmbeddingModel>;
    /// Per-repo recorded embedding model, if the repo's index metadata says one.
    fn model_for_alias(&self, alias: &str) -> Option<EmbeddingModel>;
    /// One-shot latch: true only the first time a legacy-model warning fires
    /// for this repo, so the warning logs once per serve lifetime.
    fn mark_legacy_model_warned(&self, alias: &str) -> bool;
    fn latest_status_snapshot(&self) -> Option<Arc<StatusSnapshot>>;
    /// Wait until `alias` leaves its indexing state, waking on every marker
    /// change; false on timeout. The default answers false immediately (no
    /// serve orchestrator, e.g. local stdio mode) so callers degrade to
    /// answering now instead of blocking.
    async fn wait_indexing_settled(&self, alias: &str, max_secs: u64) -> bool {
        let _ = (alias, max_secs);
        false
    }
    /// Fire-and-forget rebuild of a stale symbol index; `Arc<Self>` because
    /// the implementation spawns blocking work that must outlive the call.
    async fn heal_missing_symbol_index(self: Arc<Self>, alias: &str, lang: &str);

    /// Blocking refresh of ONE language's symbol index to the repo's
    /// current HEAD. A fresh index (stored sha == HEAD) is a no-op. On
    /// timeout the rebuild keeps running detached — its in-flight slot
    /// stays held, so an immediate retry reports `Busy` instead of
    /// interleaving LMDB passes. `timeout_secs == 0` waits indefinitely.
    async fn refresh_symbol_index(
        self: Arc<Self>,
        alias: &str,
        lang: &str,
        timeout_secs: u64,
    ) -> SymbolRefreshOutcome;
}

/// One language's outcome of a `refresh_symbol_index` call, serialized
/// verbatim into the tool answer — the caller reads `action` first.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SymbolRefreshOutcome {
    /// Stored sha equals HEAD and an index exists — nothing ran.
    Fresh { index_head_sha: String },
    /// The rebuild ran to completion within the budget.
    Rebuilt {
        index_head_sha: String,
        duration_ms: u64,
        warnings: Vec<String>,
    },
    /// The budget elapsed; the rebuild keeps running in the background.
    TimedOut { timeout_secs: u64 },
    /// A rebuild for this (alias, language) is already running.
    Busy,
    /// The rebuild ran and did not bring the index to HEAD; the previous
    /// index (if any) stays live.
    Failed { error: String },
    /// No helper for this language on this machine.
    HelperMissing { hint: String },
    /// The language's entrypoint marker is absent at this root.
    NotApplicable { hint: String },
}
