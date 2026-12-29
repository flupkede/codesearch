//! Consolidated `status` tool (index/projects dispatch) + the status
//! internals. Extracted from `mod.rs` (todo #105) — the `#[tool]` method
//! registers through the per-module router merged in `mod.rs`'s
//! `merged_tool_router`.

use super::*;
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    tool, tool_router, ErrorData as McpError,
};

pub(crate) const LOCK_STATUS_INDEXING: &str = "indexing";
pub(crate) const LOCK_STATUS_BUSY: &str = "busy";
pub(crate) const LOCK_STATUS_HELD_IN_PROCESS: &str = "held-in-process";
pub(crate) const LOCK_STATUS_LOCKED_EXTERNALLY: &str = "locked-externally";
pub(crate) const LOCK_STATUS_AVAILABLE: &str = "available";

/// One full projects-measure pass for the background status-snapshot task
/// — the ONLY place these per-repo probes (metadata reads, try_read stats,
/// lock detection) run. `list_projects` answers from the stored result and
/// must never call this on the request path.
pub fn compute_projects_snapshot(serve_state: &dyn ServeHandle) -> (Vec<RepoInfo>, Vec<String>) {
    let config = serve_state.config_snapshot();
    let project_groups = config.project_groups();
    let mut repos_info = Vec::new();
    let mut list_warnings: Vec<String> = Vec::new();

    for (alias, path) in &config.repos {
        let db_path = path.join(crate::constants::DB_DIR_NAME);

        let (total_chunks, total_files, model, lock_status, error) = if db_path.exists() {
            let (model_name, _dims) = read_model_metadata(&db_path);

            // For repos already opened in DashMap, use the live SharedStores for stats
            // WITHOUT opening a new VectorStore connection.
            // For unopened repos, just report metadata — do NOT open the DB.
            let opened = serve_state.get_opened_stores(alias);
            // Never wait on the store lock: an indexing run holds it for
            // whole batches, and status must answer immediately.
            let stats_result = opened
                .as_ref()
                .and_then(|stores| stores.vector_store.try_read().ok().map(|vs| vs.stats()));
            if let Some(stats_result) = stats_result {
                // `0 chunks` alone reads exactly like "not indexed yet" — the
                // repo may in fact be full and simply failing to answer (the
                // read-only-incident shape this branch exists for). Attribute
                // the failure to THIS repo rather than a top-level channel:
                // list_projects returns one entry per repo, so per-item is the
                // shape that actually matches the fan-out.
                // `repo_stats_from_result` carries only the part of this
                // decision that varies by Ok/Err — see its doc comment.
                // `record_stats_or_warn` wraps it so this call site cannot
                // silently drop the warning half without also breaking the
                // counts it returns — see its own doc comment.
                let (total_chunks, total_files, error) =
                    record_stats_or_warn(stats_result, alias, &mut list_warnings);
                (
                    total_chunks,
                    total_files,
                    model_name,
                    serve_state
                        .repo_lock_status(alias)
                        .unwrap_or("unknown")
                        .to_string(),
                    error,
                )
            } else {
                // Not opened, or its store is busy — persisted stats from
                // metadata.json; do NOT open the DB. Recorded stats only: a
                // live-count fallback would full-scan a large LMDB inside
                // this cycle and stall every repo's refresh. Our own holders
                // are checked before the file-lock probe, which cannot tell
                // this process apart from another.
                let (md_chunks, md_files) = read_metadata_stats_recorded(&db_path);
                let lock_status = if serve_state.is_indexing(alias) {
                    LOCK_STATUS_INDEXING
                } else if opened.is_some() {
                    LOCK_STATUS_BUSY
                } else if serve_state.is_held_in_process(alias, &db_path) {
                    LOCK_STATUS_HELD_IN_PROCESS
                } else if crate::index::is_database_locked(&db_path) {
                    LOCK_STATUS_LOCKED_EXTERNALLY
                } else {
                    LOCK_STATUS_AVAILABLE
                };
                (
                    md_chunks,
                    md_files,
                    model_name,
                    lock_status.to_string(),
                    None,
                )
            }
        } else {
            (0, 0, "not indexed".to_string(), "unknown".to_string(), None)
        };

        repos_info.push(RepoInfo {
            alias: alias.clone(),
            project_path: path.display().to_string(),
            database_path: db_path.display().to_string(),
            total_chunks,
            total_files,
            model,
            lock_status,
            groups: project_groups.get(alias).cloned().unwrap_or_default(),
            error,
        });
    }

    (repos_info, list_warnings)
}

#[tool_router(router = status_router, vis = "pub(crate)")]
impl CodesearchService {
    /// Unified status tool — dispatches based on `kind`.
    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = "Unified status/info tool. Set `kind` to choose the action:\n\n- `index` (default): get the status of the local search index (model info, chunk count, readiness)\n- `projects`: list all registered projects/repositories, groups, and their index status"
    )]
    pub async fn status(
        &self,
        Parameters(request): Parameters<StatusRequest>,
    ) -> Result<CallToolResult, McpError> {
        let kind = request.kind.as_deref().unwrap_or("index").to_lowercase();
        tracing::info!("📥 status(kind={})", kind);
        match kind.as_str() {
            "index" => self.index_status_impl(request.project, request.group).await,
            "projects" => self.list_projects().await,
            _ => Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "Unknown status kind '{}'. Use `index` or `projects`.",
                kind
            ))])),
        }
    }

    /// Model label for a grouped index-status response: the common model when
    /// every member agrees, `"mixed"` when a hub holds indexes built with
    /// different models.
    ///
    /// The status `model` field used to be the service's own model — the
    /// hardcoded default in serve mode — so every repo read as `minilm-l6-q`
    /// even when indexed with EmbeddingGemma. See the serve query-model fix.
    pub fn group_model_label(&self, aliases: &[String]) -> String {
        let mut common: Option<EmbeddingModel> = None;
        for alias in aliases {
            let model = self.query_model(Some(alias));
            match common {
                None => common = Some(model),
                Some(prev) if prev != model => return "mixed".to_string(),
                _ => {}
            }
        }
        common
            .unwrap_or_else(|| self.query_model(None))
            .short_name()
            .to_string()
    }

    /// Single-project status in serve mode, answered entirely from the latest
    /// background snapshot — never opens a store and never waits on the open
    /// lock (the cold open can hold it for minutes under startup symbol
    /// rebuilds; the caller used to get "still being opened" instead of a
    /// status). The snapshot task is the only prober; the message carries the
    /// snapshot age so the caller knows how stale the answer is.
    fn snapshot_project_status_response(
        serve_state: &dyn ServeHandle,
        alias: &str,
        repo_path: &std::path::Path,
        mode: Option<String>,
    ) -> CallToolResult {
        fn starting_response(
            mode: Option<String>,
            db_path: &str,
            project_path: &str,
            message: &str,
        ) -> CallToolResult {
            let response = IndexStatusResponse {
                indexed: true,
                status: "starting".to_string(),
                status_message: message.to_string(),
                total_chunks: 0,
                total_files: 0,
                model: "unknown".to_string(),
                dimensions: 0,
                max_chunk_id: 0,
                db_path: db_path.to_string(),
                project_path: project_path.to_string(),
                error_message: None,
                mode,
            };
            let json = serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());
            CallToolResult::success(vec![ContentBlock::text(json)])
        }
        let db_path = repo_path.join(crate::constants::DB_DIR_NAME);
        let Some(snap) = serve_state.latest_status_snapshot() else {
            return starting_response(
                mode,
                &db_path.display().to_string(),
                &repo_path.display().to_string(),
                "serve is computing its first status snapshot; retry in a few seconds",
            );
        };
        let info = snap.projects.iter().find(|r| r.alias == alias);
        let label = snap
            .repos
            .iter()
            .find(|(a, _)| a == alias)
            .map(|(_, r)| r.status);
        let Some((info, label)) = info.zip(label) else {
            return starting_response(
                mode,
                &db_path.display().to_string(),
                &repo_path.display().to_string(),
                "registered; the status snapshot has not measured this repo yet",
            );
        };
        let row = snap.repos.iter().find(|(a, _)| a == alias);
        let csharp = row.map(|(_, r)| r.csharp_index);
        let restore_degraded = row.and_then(|(_, r)| r.restore_degraded.as_deref());
        let (indexed, status, status_message) =
            snapshot_status_fields(info, label, snap.age_secs(), csharp, restore_degraded);
        let (total_chunks, total_files, model, error_message) = (
            info.total_chunks,
            info.total_files,
            info.model.clone(),
            info.error.clone(),
        );
        let dimensions = read_model_metadata(&db_path).1;
        let response = IndexStatusResponse {
            indexed,
            status,
            status_message,
            total_chunks,
            total_files,
            model,
            dimensions,
            max_chunk_id: 0,
            db_path: db_path.display().to_string(),
            project_path: repo_path.display().to_string(),
            error_message,
            mode,
        };
        let json = serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());
        CallToolResult::success(vec![ContentBlock::text(json)])
    }

    // ─────────────────────────────────────────────────────────────────
    /// Internal implementation for index_status with optional project/group routing.
    async fn index_status_impl(
        &self,
        project: Option<String>,
        group: Option<String>,
    ) -> Result<CallToolResult, McpError> {
        // When no project/group specified in serve mode, return lightweight aggregated
        // status WITHOUT opening any databases. Only a specific project/group request
        // should trigger DB activation.
        if project.is_none() && group.is_none() {
            if let Some(ref serve_state) = self.serve_state {
                let config = serve_state.config_snapshot();
                let repo_count = config.repos.len();
                // Count the virtual "all" group when repos are registered, so the
                // summary doesn't read "0 group(s)" while `all` is actually available.
                let group_count = config.groups.len() + if config.repos.is_empty() { 0 } else { 1 };
                // From the background snapshot, never an inline measure: under a
                // rebuild wave the snapshot task is the ONLY thing allowed to
                // touch the filesystem (the GET /status timeout fix) — and this
                // tool must always answer too. Pre-first-pass answers "starting".
                let Some(snap) = serve_state.latest_status_snapshot() else {
                    let response = IndexStatusResponse {
                        indexed: repo_count > 0,
                        status: "starting".to_string(),
                        status_message:
                            "serve is computing its first status snapshot; retry in a few seconds"
                                .to_string(),
                        total_chunks: 0,
                        total_files: 0,
                        model: self.model_type.short_name().to_string(),
                        dimensions: 0,
                        max_chunk_id: 0,
                        db_path: format!("({} repos)", repo_count),
                        project_path: format!("serve mode — {} repo(s)", repo_count),
                        error_message: None,
                        mode: self.mcp_mode(),
                    };
                    let json =
                        serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());
                    return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
                };
                let statuses = &snap.repos;
                let open_count = statuses
                    .iter()
                    .filter(|(_, r)| {
                        matches!(r.status, super::status_snapshot::RepoStateLabel::Open)
                    })
                    .count();
                let warm_count = statuses
                    .iter()
                    .filter(|(_, r)| {
                        matches!(r.status, super::status_snapshot::RepoStateLabel::Warm)
                    })
                    .count();
                let wait_count = statuses
                    .iter()
                    .filter(|(_, r)| {
                        matches!(r.status, super::status_snapshot::RepoStateLabel::Wait)
                    })
                    .count();
                let idle_count = statuses
                    .iter()
                    .filter(|(_, r)| {
                        matches!(r.status, super::status_snapshot::RepoStateLabel::Idle)
                    })
                    .count();
                // Counting logic lives in `aggregate_serve_index_status`
                // (responses.rs): idle repos still have their index on disk
                // and are searchable, so they count as indexed.
                let (indexed, status, status_message) = aggregate_serve_index_status(
                    repo_count,
                    group_count,
                    open_count,
                    warm_count,
                    wait_count,
                    idle_count,
                );

                let response = IndexStatusResponse {
                    indexed,
                    status,
                    status_message,
                    total_chunks: 0, // Not available without opening DBs
                    total_files: 0,
                    model: self.model_type.short_name().to_string(),
                    dimensions: 0,
                    max_chunk_id: 0,
                    db_path: format!("({} repos)", repo_count),
                    project_path: format!("serve mode — {} repo(s)", repo_count),
                    error_message: None,
                    mode: self.mcp_mode(),
                };

                let json = serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());
                return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
            }
        }

        // Serve mode + a specific local project: answer from the background
        // snapshot. A status call must never trigger or await a store open —
        // under startup symbol rebuilds the cold open holds the open lock for
        // minutes, and the caller got "still being opened" instead of a
        // status. Remote-routed and unknown names fall through to
        // resolve_routing, which owns their error messages.
        if group.is_none() {
            if let Some(alias) = project.as_ref() {
                if let Some(serve_state) = self.serve_state.as_deref() {
                    let config = serve_state.config_snapshot();
                    if let Some(path) = config.repos.get(alias) {
                        // Routing used to record this call; the snapshot
                        // answer skips it, so the dashboard row went stale
                        // while an agent actively polled. Recording is an
                        // in-memory write — the no-open contract holds.
                        serve_state.record_tool_call(alias, "status");
                        serve_state.touch_access(alias);
                        return Ok(Self::snapshot_project_status_response(
                            serve_state,
                            alias,
                            path,
                            self.mcp_mode(),
                        ));
                    }
                }
            }
        }

        // Resolve project/group routing — status is scope-free, allow unscoped fan-out
        let ctx = match self.resolve_routing(&project, &group, true, "status").await {
            Ok(c) => c,
            Err(e) => return Ok(CallToolResult::success(vec![ContentBlock::text(e)])),
        };

        if ctx.needs_local_db {
            let indexed = self.db_path.exists();

            if !indexed {
                let response = IndexStatusResponse {
                    indexed: false,
                    status: "not_indexed".to_string(),
                    status_message: "No index found. Run 'codesearch index' or start with --create-index=true to automatically create one.".to_string(),
                    total_chunks: 0,
                    total_files: 0,
                    model: "none".to_string(),
                    dimensions: 0,
                    max_chunk_id: 0,
                    db_path: self.db_path.display().to_string(),
                    project_path: self.project_path.display().to_string(),
                    error_message: None,
                    mode: self.mcp_mode(),
                };
                let json = serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());
                return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
            }
        }

        if let Some(ref sv) = ctx.stores_vec {
            // Multi-store: aggregate stats across all group members
            let mut total_chunks = 0usize;
            let mut total_files = 0usize;
            let mut max_chunk_id = 0u32;
            let mut dimensions = 0usize;
            let mut all_indexed = true;
            // Separate from `all_indexed`: a store that FAILED to report stats
            // must not make the summary claim "not built" (the failure already
            // rides the `warnings` channel). This tracks only the graph state of
            // stores that answered.
            let mut all_built = true;
            let aliases = ctx.aliases();
            let mut stats_warnings: Vec<String> = Vec::new();
            let mut failed_count = 0usize;

            for (i, store_arc) in sv.iter().enumerate() {
                // Never wait on the store lock: an indexing run holds it for
                // whole batches and build_index() for minutes, and status must
                // answer immediately — the same contract as list_projects. A
                // busy store is attributed to THIS store, never skipped
                // silently.
                let stats_result = store_arc
                    .vector_store
                    .try_read()
                    .ok()
                    .map(|store| store.stats());
                match stats_result {
                    Some(Ok(stats)) => {
                        total_chunks += stats.total_chunks;
                        total_files += stats.total_files;
                        if stats.max_chunk_id > max_chunk_id {
                            max_chunk_id = stats.max_chunk_id;
                        }
                        if stats.dimensions > 0 {
                            dimensions = stats.dimensions;
                        }
                        if !stats.indexed {
                            all_indexed = false;
                            all_built = false;
                        }
                    }
                    // `all_indexed = false` alone renders identically to "still
                    // warming" — the caller has no way to tell "wait" from "this
                    // store is down". This is the tool whose job is reporting index
                    // health, so it must not stay silent on the one signal that
                    // matters here: bind the error, carry it, never `Err(_)`.
                    Some(Err(ref e)) => {
                        all_indexed = false;
                        failed_count += 1;
                        note_store_failure(&mut stats_warnings, aliases, i, "stats", e);
                    }
                    None => {
                        all_indexed = false;
                        failed_count += 1;
                        let alias = aliases.get(i).map(|s| s.as_str()).unwrap_or("unknown");
                        push_store_warning(
                            &mut stats_warnings,
                            &store_warning(
                                alias,
                                "stats",
                                "store lock busy (an indexing run holds it); live stats \
                                 unavailable",
                            ),
                        );
                    }
                }
            }

            let any_indexing = self
                .serve_state
                .as_ref()
                .is_some_and(|s| ctx.aliases().iter().any(|a| s.is_indexing(a)));
            let (status, status_message) = index_status_summary(
                sv.len(),
                failed_count,
                total_chunks,
                all_built,
                any_indexing,
            );

            let response = IndexStatusResponse {
                indexed: all_indexed,
                status,
                status_message,
                total_chunks,
                total_files,
                model: self.group_model_label(ctx.aliases()),
                dimensions,
                max_chunk_id,
                db_path: format!("({} repos)", sv.len()),
                project_path: format!("group with {} repo(s)", sv.len()),
                error_message: None,
                mode: self.mcp_mode(),
            };

            return respond_with_object(&response, &stats_warnings);
        }

        // Single-store path
        let stats = match self
            .with_vector_store_read_for(
                |store| store.stats().context("Error getting index stats"),
                ctx.stores.clone(),
            )
            .await
        {
            Ok(s) => s,
            Err(e) => {
                let response = IndexStatusResponse {
                    indexed: false,
                    status: "error".to_string(),
                    status_message: format!("{}", e),
                    total_chunks: 0,
                    total_files: 0,
                    model: self
                        .query_model(ctx.project_alias.as_deref())
                        .short_name()
                        .to_string(),
                    dimensions: 0,
                    max_chunk_id: 0,
                    db_path: self.db_path.display().to_string(),
                    project_path: self.project_path.display().to_string(),
                    error_message: Some(format!("{}", e)),
                    mode: self.mcp_mode(),
                };
                let json = serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());
                return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
            }
        };

        // Determine status based on database state. `stats.indexed` (the HNSW
        // graph is built) is load-bearing — see `single_index_status`.
        let indexing = self
            .serve_state
            .as_ref()
            .zip(ctx.project_alias.as_deref())
            .is_some_and(|(s, a)| s.is_indexing(a));
        let (status, status_message) =
            single_index_status(stats.total_chunks, stats.indexed, indexing);

        let response = IndexStatusResponse {
            indexed: stats.indexed,
            status,
            status_message,
            total_chunks: stats.total_chunks,
            total_files: stats.total_files,
            model: self
                .query_model(ctx.project_alias.as_deref())
                .short_name()
                .to_string(),
            dimensions: stats.dimensions,
            max_chunk_id: stats.max_chunk_id,
            db_path: self.db_path.display().to_string(),
            project_path: self.project_path.display().to_string(),
            error_message: None,
            mode: self.mcp_mode(),
        };

        let json = serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    /// List all registered projects and groups. Called by `status(kind="projects")`.
    /// Build the `remote_projects` listing (opt-in mounts) for `list_projects`.
    fn remote_projects_listing(
        config: &crate::db_discovery::repos::ReposConfig,
    ) -> Vec<RemoteProjectInfo> {
        config
            .mounted_remote_projects()
            .into_iter()
            .filter_map(|(name, target)| match target {
                crate::db_discovery::repos::Target::RemoteProject {
                    peer_name,
                    peer,
                    remote_alias,
                } => Some(RemoteProjectInfo {
                    name,
                    peer: peer_name,
                    remote_alias,
                    peer_url: peer.url,
                }),
                _ => None,
            })
            .collect()
    }

    async fn list_projects(&self) -> Result<CallToolResult, McpError> {
        let current_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

        let serve_active = self.serve_state.is_some();
        let serve_url = if serve_active {
            Some(serve_url_from_env())
        } else {
            None
        };

        // When serve is active, use ServeState as source of truth for lock status
        if let Some(ref serve_state) = self.serve_state {
            let config = serve_state.config_snapshot();
            // From the background snapshot, never an inline measure — the same
            // contract as /status and status(kind=index): under a rebuild wave
            // the measuring task is the only thing that touches the filesystem,
            // and the project list must still answer (it was the second timeout
            // in the 2026-10-16 field case). Pre-first-pass answers an empty
            // list with an explicit warming warning instead of hanging.
            let (repos_info, list_warnings) = match serve_state.latest_status_snapshot() {
                Some(snap) => (snap.projects.clone(), snap.projects_warnings.clone()),
                None => (
                    Vec::new(),
                    vec![
                        "status snapshot still warming up — the project list is empty for a few \
                     seconds after serve startup; retry shortly"
                            .to_string(),
                    ],
                ),
            };

            let response = ListProjectsResponse {
                repos: repos_info,
                groups: config.groups_with_virtual_all(),
                remote_projects: Self::remote_projects_listing(&config),
                serve_active,
                serve_url,
                current_directory: current_dir.display().to_string(),
            };

            return respond_with_object(&response, &list_warnings);
        }

        // Stdio mode: fall back to disk-based lock detection
        let config = load_repos_config().unwrap_or_default();
        let project_groups = config.project_groups();
        let mut repos_info = Vec::new();
        for (alias, path) in &config.repos {
            let db_path = path.join(crate::constants::DB_DIR_NAME);

            // Get stats
            let (total_chunks, total_files, model, lock_status) = if db_path.exists() {
                let (model_name, dims) = read_model_metadata(&db_path);

                let lock = if crate::index::is_database_locked(&db_path) {
                    "conflicted"
                } else {
                    "available"
                };

                if let Ok(store) = VectorStore::new(&db_path, dims) {
                    if let Ok(stats) = store.stats() {
                        (
                            stats.total_chunks,
                            stats.total_files,
                            model_name,
                            lock.to_string(),
                        )
                    } else {
                        (0, 0, model_name, lock.to_string())
                    }
                } else {
                    (0, 0, model_name, "readonly".to_string())
                }
            } else {
                (0, 0, "not indexed".to_string(), "unknown".to_string())
            };

            // Stdio mode is single-repo-at-a-time CLI usage, not the live multi-repo
            // federation this fan-out fix targets — a stats() failure here is out of
            // scope for this fix (VectorStore::new/stats failing locally is a different
            // shape than a store going down mid-request in a shared serve process).
            repos_info.push(RepoInfo {
                alias: alias.clone(),
                project_path: path.display().to_string(),
                database_path: db_path.display().to_string(),
                total_chunks,
                total_files,
                model,
                lock_status,
                groups: project_groups.get(alias).cloned().unwrap_or_default(),
                error: None,
            });
        }

        let response = ListProjectsResponse {
            repos: repos_info,
            groups: config.groups_with_virtual_all(),
            remote_projects: Self::remote_projects_listing(&config),
            serve_active,
            serve_url,
            current_directory: current_dir.display().to_string(),
        };

        let json = serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }
}

/// Map one snapshot entry to the index-status `(indexed, status, message)`
/// triple. Pure so the serve wiring above stays a thin lookup. `csharp` is
/// the repo's C# symbol state from the same snapshot: a text-ready index
/// whose symbols are partial/indexing must not read as a bare "ready".
/// `restore_degraded` is the rendered degraded-restore hint (todo #377):
/// environment state appended to the message so the agent learns the fix
/// command wherever it reads status.
fn snapshot_status_fields(
    info: &RepoInfo,
    label: super::status_snapshot::RepoStateLabel,
    age_secs: u64,
    csharp: Option<super::status_snapshot::CSharpIndexStatus>,
    restore_degraded: Option<&str>,
) -> (bool, String, String) {
    let (indexed, status, mut message) = match label {
        super::status_snapshot::RepoStateLabel::NoIndex => (
            false,
            "not_indexed".to_string(),
            "No index found. Run 'codesearch index' to create one.".to_string(),
        ),
        super::status_snapshot::RepoStateLabel::Error => (
            true,
            "error".to_string(),
            info.error
                .clone()
                .unwrap_or_else(|| "store failed to report stats".to_string()),
        ),
        super::status_snapshot::RepoStateLabel::Indexing => (
            true,
            "indexing".to_string(),
            "index run in progress; counts appear when the run records stats".to_string(),
        ),
        super::status_snapshot::RepoStateLabel::Wait => (
            true,
            "wait".to_string(),
            "startup warmup queued; index on disk, stores open when this repo is reached"
                .to_string(),
        ),
        super::status_snapshot::RepoStateLabel::Open
        | super::status_snapshot::RepoStateLabel::Warm
        | super::status_snapshot::RepoStateLabel::Readonly
        | super::status_snapshot::RepoStateLabel::Idle => {
            if info.total_chunks > 0 {
                (
                    true,
                    "ready".to_string(),
                    "Index is ready for searching.".to_string(),
                )
            } else {
                (
                    true,
                    "ready".to_string(),
                    "index present; recorded stats not yet written by an index run".to_string(),
                )
            }
        }
    };
    if status == "ready" {
        match csharp {
            Some(super::status_snapshot::CSharpIndexStatus::Partial) => {
                message.push_str(
                    "; C# symbol index partial (stale/degraded/restore-pending — \
                     see find_impact warnings)",
                );
            }
            Some(super::status_snapshot::CSharpIndexStatus::Indexing) => {
                message.push_str("; C# symbol index rebuilding");
            }
            Some(super::status_snapshot::CSharpIndexStatus::Error) => {
                message.push_str("; C# symbol index error");
            }
            _ => {}
        }
    }
    if let Some(hint) = restore_degraded {
        message.push_str("; ");
        message.push_str(hint);
    }
    if label != super::status_snapshot::RepoStateLabel::NoIndex
        && info.lock_status != LOCK_STATUS_AVAILABLE
    {
        message.push_str(&format!("; store {}", info.lock_status));
    }
    message.push_str(&format!(" (status snapshot {age_secs}s old)"));
    (indexed, status, message)
}

#[cfg(test)]
mod snapshot_status_tests {
    use super::*;
    use crate::mcp::status_snapshot::RepoStateLabel;

    fn repo_info(chunks: usize, lock_status: &str, error: Option<String>) -> RepoInfo {
        RepoInfo {
            alias: "opencode".to_string(),
            project_path: "/repos/opencode".to_string(),
            database_path: "/repos/opencode/.codesearch.db".to_string(),
            total_chunks: chunks,
            total_files: chunks,
            model: "minilm-l6-q".to_string(),
            lock_status: lock_status.to_string(),
            groups: vec![],
            error,
        }
    }

    #[test]
    fn no_index_reports_not_indexed_without_lock_note() {
        let (indexed, status, msg) = snapshot_status_fields(
            &repo_info(0, LOCK_STATUS_INDEXING, None),
            RepoStateLabel::NoIndex,
            4,
            None,
            None,
        );
        assert!(!indexed);
        assert_eq!(status, "not_indexed");
        assert!(!msg.contains("store indexing"));
    }

    #[test]
    fn indexing_reports_in_progress_and_carries_the_lock() {
        let (indexed, status, msg) = snapshot_status_fields(
            &repo_info(0, LOCK_STATUS_INDEXING, None),
            RepoStateLabel::Indexing,
            4,
            None,
            None,
        );
        assert!(indexed);
        assert_eq!(status, "indexing");
        assert!(msg.contains("index run in progress"));
        assert!(msg.contains("store indexing"));
    }

    #[test]
    fn wait_reports_queued_startup_warmup_with_an_index_on_disk() {
        let (indexed, status, msg) = snapshot_status_fields(
            &repo_info(137303, LOCK_STATUS_AVAILABLE, None),
            RepoStateLabel::Wait,
            2,
            None,
            None,
        );
        assert!(indexed);
        assert_eq!(status, "wait");
        assert!(msg.contains("startup warmup queued"), "got: {msg}");
        assert!(msg.contains("index on disk"), "got: {msg}");
    }

    #[test]
    fn ready_with_counts_and_zero_counts_get_distinct_messages() {
        let (_, status, msg) = snapshot_status_fields(
            &repo_info(137303, LOCK_STATUS_AVAILABLE, None),
            RepoStateLabel::Idle,
            2,
            None,
            None,
        );
        assert_eq!(status, "ready");
        assert!(msg.contains("ready for searching"));

        let (_, _, msg) = snapshot_status_fields(
            &repo_info(0, LOCK_STATUS_AVAILABLE, None),
            RepoStateLabel::Idle,
            2,
            None,
            None,
        );
        assert!(msg.contains("recorded stats not yet written"));
    }

    #[test]
    fn ready_with_partial_csharp_symbols_never_reads_bare_ready() {
        let (_, status, msg) = snapshot_status_fields(
            &repo_info(137303, LOCK_STATUS_AVAILABLE, None),
            RepoStateLabel::Idle,
            2,
            Some(crate::mcp::status_snapshot::CSharpIndexStatus::Partial),
            None,
        );
        assert_eq!(status, "ready");
        assert!(msg.contains("C# symbol index partial"));
        assert!(msg.contains("find_impact warnings"));
    }

    #[test]
    fn ready_status_appends_the_degraded_restore_hint() {
        let (_, status, msg) = snapshot_status_fields(
            &repo_info(137303, LOCK_STATUS_AVAILABLE, None),
            RepoStateLabel::Idle,
            2,
            None,
            Some(
                "2 project(s) failed their own restore (A.csproj) — C# index degraded; \
                 run 'dotnet restore' on the solution to fix",
            ),
        );
        assert_eq!(status, "ready");
        assert!(msg.starts_with("Index is ready"), "got: {msg}");
        assert!(
            msg.contains("2 project(s) failed their own restore"),
            "got: {msg}"
        );
        assert!(msg.contains("dotnet restore"), "got: {msg}");
    }

    #[test]
    fn degraded_restore_hint_also_rides_a_partial_row() {
        let (_, _, msg) = snapshot_status_fields(
            &repo_info(137303, LOCK_STATUS_AVAILABLE, None),
            RepoStateLabel::Idle,
            2,
            Some(crate::mcp::status_snapshot::CSharpIndexStatus::Partial),
            Some("1 project(s) failed their own restore (B.csproj) — C# index degraded"),
        );
        assert!(msg.contains("C# symbol index partial"), "got: {msg}");
        assert!(
            msg.contains("1 project(s) failed their own restore"),
            "got: {msg}"
        );
    }

    #[test]
    fn error_surfaces_the_store_error() {
        let (_, status, msg) = snapshot_status_fields(
            &repo_info(0, LOCK_STATUS_AVAILABLE, Some("env failed".to_string())),
            RepoStateLabel::Error,
            2,
            None,
            None,
        );
        assert_eq!(status, "error");
        assert!(msg.contains("env failed"));
    }

    #[test]
    fn recorded_stats_reader_never_touches_the_database() {
        let base = std::env::temp_dir().join(format!(
            "codesearch-md-rec-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        // Missing metadata.json → (0, 0), no live-count attempt.
        assert_eq!(read_metadata_stats_recorded(&base.join("missing")), (0, 0));
        // Recorded counts win verbatim.
        let full = base.join("full");
        std::fs::create_dir_all(&full).unwrap();
        std::fs::write(
            full.join("metadata.json"),
            r#"{"total_chunks": 137303, "total_files": 5043}"#,
        )
        .unwrap();
        assert_eq!(read_metadata_stats_recorded(&full), (137303, 5043));
        // Zeroed counts count as absent (the clobbered-stats defense).
        let zeroed = base.join("zeroed");
        std::fs::create_dir_all(&zeroed).unwrap();
        std::fs::write(
            zeroed.join("metadata.json"),
            r#"{"total_chunks": 0, "total_files": 0}"#,
        )
        .unwrap();
        assert_eq!(read_metadata_stats_recorded(&zeroed), (0, 0));
        let _ = std::fs::remove_dir_all(&base);
    }
}
