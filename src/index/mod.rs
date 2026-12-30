use anyhow::Result;
use colored::Colorize;
use indicatif::{ProgressBar, ProgressStyle};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use crate::cache::{normalize_path, safe_canonicalize, storage_key, FileMetaStore};
use crate::chunker::SemanticChunker;
use crate::db_discovery::find_best_database;
use crate::embed::{EmbeddingModel, EmbeddingService};
use crate::file::FileWalker;
use crate::fts::FtsStore;
use crate::vectordb::{merge_metadata_atomic, VectorStore};

// Index manager module
mod manager;
pub use manager::{
    CSharpRebuildNotifier, IndexManager, IndexingHeartbeat, IndexingStatusCallback,
    SymbolRebuildSignal,
};
// The debounced branch-flush decision is shared with the serve wake sweep
// (todo #329): same shape, same constants, one implementation.
pub(crate) use manager::branch_flush_due;
// Hot-switch boost addressing (the info overlay's 'b' on a busy repo): the
// serve layer records requests against the db path the running pass reads.
pub(crate) use manager::boost_request;
// Store-open mechanics live in core; re-exported so `crate::index::` call
// sites (serve, mcp, tests) stay valid. The lock fn is reachable directly
// via codesearch_core::index; no crate-internal callers.
pub use codesearch_core::index::SharedStores;

mod build_log;
pub use build_log::BuildLog;

mod key_migration;
pub(crate) use key_migration::repair_legacy_index;

/// Registered roots strictly inside `codebase_path`, from the global
/// registry — the walker/watcher exclusion set for this repo: a nested
/// registered repo's subtree belongs to that repo's index alone, so the
/// parent neither walks nor watches it (mirror of longest-root-wins query
/// routing). Empty when the registry is unavailable or nothing nests here.
pub fn nested_registered_roots_for(codebase_path: &Path) -> Vec<PathBuf> {
    match crate::db_discovery::load_repos_config() {
        Ok(config) => crate::file::nested_registered_roots(codebase_path, &config.repos),
        Err(e) => {
            debug!("Registry unavailable, no nested-root exclusion: {e:#}");
            Vec::new()
        }
    }
}

/// Live indexing-progress registry (serve-state only; see module docs).
pub mod progress;

/// Ensure the HNSW vector index is built if it was never built in a previous
/// (possibly cancelled) run.
///
/// Returns `true` if the index was rebuilt, `false` if nothing needed to be
/// done (already indexed, or no chunks present). Returns an error only if the
/// database cannot be opened or `build_index` fails; a failure reading stats is
/// treated as a warning and returns `Ok(false)`.
pub(crate) fn ensure_hnsw_index_if_needed(
    db_path: &Path,
    dimensions: usize,
) -> anyhow::Result<bool> {
    let mut vs = VectorStore::new(db_path, dimensions)?;
    match vs.stats() {
        Ok(s) if s.total_chunks > 0 && !s.indexed => {
            vs.build_index()?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(e) => {
            tracing::warn!("could not check vector index status: {}", e);
            Ok(false)
        }
    }
}

/// Dimensions recorded in an index's `metadata.json` (fallback: the default).
///
/// The vector store MUST be opened with the dimensions the index was built
/// with. `codesearch stats` / `get_db_stats` used to pass a hardcoded 384, so
/// they reported `Dimensions: 384` for every index — including 768-dim
/// EmbeddingGemma ones — and opened those stores with the wrong dimension.
fn recorded_dimensions(db_path: &Path) -> usize {
    let from_metadata = std::fs::read_to_string(db_path.join("metadata.json"))
        .ok()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        .and_then(|j| j.get("dimensions").and_then(|v| v.as_u64()))
        .map(|d| d as usize);
    from_metadata
        .or_else(|| EmbeddingModel::from_index_metadata(db_path).map(|m| m.dimensions()))
        .unwrap_or(crate::constants::DEFAULT_EMBEDDING_DIMENSIONS)
}

/// Resolve the embedding model for an indexing run.
///
/// On an existing index the model recorded in `metadata.json` wins: embedding
/// with any other model (including the hardcoded default) either fails with a
/// dimension mismatch or silently mixes vector spaces. An explicit `--model`
/// that disagrees with the recorded model is rejected — the index must be
/// rebuilt with `--force` to change models.
///
/// This mirrors `IndexManager::resolve_embed_model`, which the serve and
/// watcher paths already use; the CLI `index` path used `model.unwrap_or_default()`
/// and therefore downgraded any non-default index to 384-dim MiniLM.
fn resolve_index_model(
    db_path: &Path,
    force: bool,
    requested: Option<EmbeddingModel>,
) -> Result<EmbeddingModel> {
    // `--force` deletes the database (see `get_db_path_smart`), so there is no
    // recorded model to honour; a non-existent/legacy index has none either.
    if force || !db_path.join("metadata.json").exists() {
        let model = requested.unwrap_or_default();
        model.try_dimensions()?;
        return Ok(model);
    }
    let (recorded, _dims) = IndexManager::resolve_embed_model(db_path)?;
    match requested {
        Some(req) if req != recorded => Err(anyhow::anyhow!(
            "Model mismatch: {} was indexed with '{}', but --model '{}' was requested.\n\
             To change models, rebuild the index: codesearch --model {} index <path> --force",
            db_path.display(),
            recorded.short_name(),
            req.short_name(),
            req.short_name()
        )),
        _ => Ok(recorded),
    }
}

/// Update metadata.json with current chunk/file counts so that `status(projects)`
/// can report accurate numbers without opening LMDB.
/// Uses atomic read-modify-write (temp+rename) so a crash never leaves an empty file.
pub(crate) fn update_metadata_stats(db_path: &Path, total_chunks: usize, total_files: usize) {
    if let Err(e) = merge_metadata_atomic(db_path, |obj| {
        obj.insert(
            "total_chunks".to_string(),
            serde_json::Value::Number(total_chunks.into()),
        );
        obj.insert(
            "total_files".to_string(),
            serde_json::Value::Number(total_files.into()),
        );
    }) {
        tracing::warn!("Failed to update metadata stats: {}", e);
    }
}

/// Get the database path and project path for a given directory
/// Uses automatic database discovery to find indexes in parent/global directories
fn get_db_path(path: Option<PathBuf>) -> Result<(PathBuf, PathBuf)> {
    use crate::db_discovery::resolve_database_with_message;
    resolve_database_with_message(path.as_deref(), "indexing")
}

/// Smart database path resolution that handles global/local/force scenarios
/// Ensures only ONE database per repository (local or global, never both)
///
/// # Safety Checks
/// - Detects git/hg/svn roots to prevent indexing subdirs
/// - Warns if trying to create a db in a non-root directory
fn get_db_path_smart(
    path: Option<PathBuf>,
    global: bool,
    force: bool,
) -> Result<(PathBuf, PathBuf)> {
    let target = path.as_deref();
    let project_path = path.as_deref().unwrap_or(Path::new("."));

    // Canonicalize and strip any Windows UNC prefix (\\?\) via the central helper.
    //
    // SECURITY: We deliberately propagate the error instead of falling back to
    // the raw user-supplied path. The previous `unwrap_or_else` fallback silently
    // bypassed canonicalization when the path did not exist or was inaccessible,
    // which defeated every downstream `starts_with`/`join` containment check
    // (Aikido group 30640695). Bailing here gives a clear error and guarantees
    // every later comparison operates on a real, canonicalized absolute path.
    let canonical_path = safe_canonicalize(project_path).map_err(|e| {
        anyhow::anyhow!(
            "Cannot resolve project path '{}': {}. \
             Ensure the path exists and is accessible before indexing.",
            project_path.display(),
            e
        )
    })?;

    // Step 1: Handle --force flag — delete databases
    if force {
        // 1a. First, check for a database directly in the project directory.
        //     This catches incomplete/corrupt databases that find_best_database
        //     would skip (it only returns valid databases).
        //     We always delete the local DB when --force is used from its own directory.
        let local_db = canonical_path.join(crate::constants::DB_DIR_NAME);
        if local_db.is_dir() {
            println!(
                "{}",
                format!(
                    "🗑️  Force rebuild: deleting existing database at {}",
                    local_db.display()
                )
                .yellow()
            );
            crate::lmdb_registry::close_shared_envs_under(&local_db);
            std::fs::remove_dir_all(&local_db).map_err(|e| {
                // On Windows, OS error 32 = "file in use by another process".
                // This typically means 'codesearch serve' has the LMDB memory-mapped.
                // The serve's /repos/{alias}/reindex endpoint should have been used instead.
                #[cfg(target_os = "windows")]
                if e.raw_os_error() == Some(32) {
                    return anyhow::anyhow!(
                        "Cannot delete database at {} — it is held open by another process \
                        (likely 'codesearch serve').\n\
                        Hint: 'codesearch index -f' automatically delegates to serve when it is \
                        running. The delegation may have failed because this repo is not registered \
                        in repos.json or the alias could not be resolved.\n\
                        Run 'codesearch serve --register .' to register this repo, then retry.",
                        local_db.display()
                    );
                }
                anyhow::anyhow!("Failed to delete database at {}: {}", local_db.display(), e)
            })?;
            // Wait for Windows to fully release file handles (memory-mapped files
            // from LMDB/tantivy may not be immediately released after deletion)
            std::thread::sleep(std::time::Duration::from_millis(1000));
            println!("✅ Existing database deleted");
        } else {
            // 1b. No local DB — check if find_best_database found one elsewhere.
            //     This handles --global or cases where the DB is in a parent dir.
            let existing_db = find_best_database(target)?;
            if let Some(ref db_info) = existing_db {
                // Safety check: only delete a database that belongs to this project.
                let db_project_normalized = normalize_path(&db_info.project_path);
                let canonical_path_str = normalize_path(&canonical_path);
                let db_is_for_this_project = db_project_normalized == canonical_path_str
                    || canonical_path
                        .as_path()
                        .starts_with(Path::new(&*db_project_normalized));

                if !db_is_for_this_project {
                    anyhow::bail!(
                        "Found database at {} for project '{}', but you are indexing '{}'. \
                         Cowardly refusing to delete another project's database. \
                         If the database is stale, delete it manually or run from the correct directory.",
                        db_info.db_path.display(),
                        db_project_normalized,
                        canonical_path_str
                    );
                }

                println!(
                    "{}",
                    format!(
                        "🗑️  Force rebuild: deleting existing database at {}",
                        db_info.db_path.display()
                    )
                    .yellow()
                );
                crate::lmdb_registry::close_shared_envs_under(&db_info.db_path);
                std::fs::remove_dir_all(&db_info.db_path)?;
                std::thread::sleep(std::time::Duration::from_millis(1000));
                println!("✅ Existing database deleted");
            }
        }
        // After deletion, continue to create new database
    }

    // Step 2: Check if there's an existing database (for non-force paths)
    let existing_db = if force {
        // Already handled above — DB was deleted, no existing DB to find
        None
    } else {
        find_best_database(target)?
    };

    // Step 3: Handle --global flag
    if global {
        // User explicitly wants global database
        if let Some(ref db_info) = existing_db {
            if !force && db_info.is_global {
                // Global database already exists, use it
                println!(
                    "{}",
                    format!(
                        "🌍 Using existing global database: {}",
                        db_info.db_path.display()
                    )
                    .dimmed()
                );
                return Ok((db_info.db_path.clone(), db_info.project_path.clone()));
            } else if !force && !db_info.is_global {
                // Local database exists but user wants global
                println!(
                    "{}",
                    format!(
                        "⚠️  Local database exists at {}\n   Moving to global database...",
                        db_info.db_path.display()
                    )
                    .yellow()
                );
                // Delete local database
                crate::lmdb_registry::close_shared_envs_under(&db_info.db_path);
                std::fs::remove_dir_all(&db_info.db_path)?;
                println!("✅ Local database removed");
            }
        }
        // Create or use global database
        return get_global_db_path(path);
    }

    // Step 4: Use automatic discovery (default behavior)
    // Skip when --force: old location may be wrong (e.g. not at git root).
    // Let Step 5 (find_git_root) determine the correct location.
    if !force {
        if let Some(db_info) = existing_db.as_ref() {
            // Use existing database (local or global)
            if !db_info.is_current {
                let current_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let relative_path = if let Ok(rel) = current_dir.strip_prefix(&db_info.project_path)
                {
                    format!("./{}", rel.display())
                } else {
                    db_info.project_path.display().to_string()
                };
                println!(
                    "{}",
                    format!(
                        "📂 Using database from: {}\n   (indexing from subfolder, project root: {})",
                        db_info.db_path.display(),
                        relative_path
                    )
                    .dimmed()
                );
            }
            return Ok((db_info.db_path.clone(), db_info.project_path.clone()));
        }
    }

    // Step 5: No existing database - SAFETY CHECK before creating
    // Detect if we're in a subdirectory of a git repository
    // Propagate errors (e.g. multiple child .git dirs found)
    let git_root = find_git_root(&canonical_path)?;

    if let Some(root) = git_root {
        if root != canonical_path {
            // We're in a subdirectory of a git repository!
            crate::output::print_info(format_args!(
                "{}",
                format!(
                    "⚠️  You are in a subdirectory: {}\n   Git repository root detected at: {}",
                    canonical_path.display(),
                    root.display()
                )
                .yellow()
            ));
            crate::output::print_info(format_args!(
                "{}",
                "   Creating database at repository root to avoid duplicate indexes.".yellow()
            ));
            let db_path = root.join(".codesearch.db");
            return Ok((db_path, root));
        }
        // We're at the git root, so fall through to create local database
    }
    // Not in a git repository or at git root - create local database

    // Step 6: Create local database in current directory
    let db_path = canonical_path.join(".codesearch.db");
    Ok((db_path, canonical_path))
}

/// Find the git repository root by looking for .git directory.
/// Searches upward (unlimited), then one level down if nothing found upward.
/// Returns `Ok(None)` if not in a git repo. Returns `Err` if multiple child repos found.
pub(crate) fn find_git_root(start_path: &Path) -> Result<Option<PathBuf>> {
    let mut current = safe_canonicalize(start_path)
        .map_err(|e| anyhow::anyhow!("Failed to canonicalize path: {}", e))?;

    // Search up the directory tree (unlimited levels)
    loop {
        let git_path = current.join(".git");

        if git_path.exists() {
            // Found a .git directory

            // Check if it's a git worktree file or a directory
            if git_path.is_file() {
                // Git worktree: the .git file points into the main repo's
                // .git/worktrees/<n> directory, but the worktree checkout
                // is its own independent working tree and deserves its own
                // codesearch index.  Return the directory that contains the
                // .git file (i.e. the worktree root) as the project root so
                // codesearch never confuses it with the main repo or resolves
                // to .git/worktrees (the old, buggy behaviour).
                return Ok(Some(current.to_path_buf()));
            } else {
                // Normal git repository - return immediately
                return Ok(Some(current.to_path_buf()));
            }
        }

        // Move to parent directory
        if let Some(parent) = current.parent() {
            current = parent.to_path_buf();
        } else {
            break;
        }
    }

    // Search down one level to check for multiple child .git dirs
    // Only do this if we didn't find any .git directory in the upward search
    if let Ok(entries) = std::fs::read_dir(start_path) {
        let mut child_git_dirs = Vec::new();

        for entry in entries.flatten() {
            let entry_path = entry.path();
            if entry_path.is_dir() {
                let child_git = entry_path.join(".git");
                if child_git.exists() {
                    child_git_dirs.push(entry_path);
                }
            }
        }

        match child_git_dirs.len() {
            0 => {}
            1 => return Ok(Some(child_git_dirs.into_iter().next().unwrap())),
            _ => {
                return Err(anyhow::anyhow!(
                    "❌ Multiple git repositories found in subdirectories:\n  {}\n\n\
                     Cannot create a single index spanning multiple repos.\n\
                     Run 'codesearch index' inside each repository separately.",
                    child_git_dirs
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join("\n  ")
                ));
            }
        }
    }

    // Not in a git repository - return None
    Ok(None)
}

/// Find the project root by looking for version control directories
/// Returns the directory containing .git, .hg, .svn, or Cargo.toml/package.json
#[allow(dead_code)]
fn find_project_root(start_path: &Path) -> Option<PathBuf> {
    // Project markers in order of priority
    let markers = [
        ".git",           // Git repository
        ".hg",            // Mercurial repository
        ".svn",           // Subversion repository
        "Cargo.toml",     // Rust project
        "package.json",   // Node.js project
        "pyproject.toml", // Python project
        "go.mod",         // Go project
        ".sln",           // .NET solution (check for any .sln file)
    ];

    let mut current = start_path.to_path_buf();

    loop {
        // Check for project markers
        for marker in &markers {
            let marker_path = current.join(marker);
            if marker_path.exists() {
                return Some(current);
            }
        }

        // Also check for .sln files (glob pattern)
        if let Ok(entries) = std::fs::read_dir(&current) {
            for entry in entries.flatten() {
                if let Some(ext) = entry.path().extension() {
                    if ext == "sln" {
                        return Some(current);
                    }
                }
            }
        }

        // Move to parent directory
        if let Some(parent) = current.parent() {
            current = parent.to_path_buf();
        } else {
            break;
        }
    }

    None
}

/// Root of the `--global` store area.
///
/// Honours `CODESEARCH_HOME` like every other global artifact (repos.json,
/// models cache, serve logs); the historic hardcoded `~/.codesearch.dbs`
/// wins when it already exists so indexes written by older binaries stay
/// reachable. Before this the root ignored the relocation knob entirely and
/// leaked stores into `$HOME` on machines that keep codesearch artifacts
/// elsewhere (the pilot's machine runs everything under `CODESEARCH_HOME`).
fn global_dbs_root() -> Result<PathBuf> {
    global_dbs_root_for(
        dirs::home_dir().as_deref(),
        &crate::constants::codesearch_home()?,
    )
}

/// Decision core of [`global_dbs_root`], split out so tests can drive the
/// legacy-vs-relocated choice: Windows `dirs::home_dir()` reads the profile
/// from the OS, not the environment, so no env override can redirect it.
fn global_dbs_root_for(home: Option<&Path>, cs_home: &Path) -> Result<PathBuf> {
    if let Some(home) = home {
        let legacy = home.join(".codesearch.dbs");
        if legacy.exists() {
            return Ok(legacy);
        }
    }
    Ok(cs_home.join("dbs"))
}

/// Per-project directory name inside [`global_dbs_root`].
///
/// Bare `file_name()` collides: two same-named projects at different paths
/// would silently share ONE store (and one model stamp), corrupting each
/// other's index. The slug keeps the readable name and appends a short digest
/// of the full canonical path so same-named projects stay distinct.
fn global_store_slug(canonical_path: &Path) -> String {
    use sha2::{Digest, Sha256};

    let name = canonical_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");
    let digest = Sha256::digest(canonical_path.to_string_lossy().as_bytes());
    let suffix: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{name}-{suffix}")
}

/// Directory holding the `--global` store for a canonical project path.
///
/// Tries the historic `<file_name>` layout first so indexes from older
/// binaries keep resolving; new projects get the collision-proof slug.
fn global_db_dir_for(canonical_path: &Path) -> Result<PathBuf> {
    global_db_dir_in(&global_dbs_root()?, canonical_path)
}

/// [`global_db_dir_for`] against an explicit root — the testable seam for
/// the legacy-layout preference (see [`global_dbs_root_for`]).
fn global_db_dir_in(root: &Path, canonical_path: &Path) -> Result<PathBuf> {
    let legacy_name = canonical_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");
    let legacy = root.join(legacy_name);
    if legacy.join(crate::constants::DB_DIR_NAME).exists() {
        return Ok(legacy);
    }
    Ok(root.join(global_store_slug(canonical_path)))
}

/// Whether a `--global` store exists for a canonical project path.
fn has_global_store(canonical_path: &Path) -> bool {
    global_db_dir_for(canonical_path)
        .map(|dir| dir.join(crate::constants::DB_DIR_NAME).exists())
        .unwrap_or(false)
}

/// Get the global database path for a given directory.
///
/// Lives under [`global_dbs_root`] (CODESEARCH_HOME-aware with a legacy
/// `~/.codesearch.dbs` fallback), one directory per project. Deliberately does
/// NOT register the repository: global indexes are documented as "not
/// auto-registered", and the old registration actively harmed serve —
/// discovery looks for the store at `<project>/.codesearch.db`, never finds
/// the out-of-tree one, and a running serve then builds a SECOND, empty local
/// store for the registered alias while the global index sits unused.
fn get_global_db_path(path: Option<PathBuf>) -> Result<(PathBuf, PathBuf)> {
    let project_path = path.unwrap_or_else(|| PathBuf::from("."));
    let canonical_path = safe_canonicalize(&project_path)?;

    let db_path = global_db_dir_for(&canonical_path)?.join(".codesearch.db");

    println!(
        "{}",
        format!(
            "🌍 Using global database: {}\n   (project: {})",
            db_path.display(),
            canonical_path.display()
        )
        .dimmed()
    );

    Ok((db_path, canonical_path))
}

/// Index a repository
///
/// # Arguments
/// * `path` - Path to index (defaults to current directory)
/// * `dry_run` - Preview what would be indexed without indexing
/// * `force` - Delete existing index and rebuild from scratch
/// * `global` - Create global index instead of local
/// * `model` - Override embedding model
/// * `quiet` - Suppress verbose output (for server/MCP mode)
#[allow(clippy::too_many_arguments)]
pub async fn index(
    path: Option<PathBuf>,
    dry_run: bool,
    force: bool,
    global: bool,
    model: Option<EmbeddingModel>,
    local: bool,
    log_file: Option<PathBuf>,
    cancel_token: CancellationToken,
) -> Result<()> {
    // Always try to delegate to a running serve instance via HTTP.
    // This avoids file-lock conflicts between CLI and serve holding the same LMDB.
    if !dry_run && !local {
        // Try to delegate; if serve is unresponsive (warming up), wait and retry.
        let delegate_result = serve_delegate_with_warmup_wait(|| {
            let path = path.clone();
            async move { try_delegate_reindex_to_serve(&path, force).await }
        })
        .await;

        match delegate_result {
            Ok((alias, project_path)) => {
                println!(
                    "{}",
                    format!(
                        "🔄 Delegated reindex to running serve instance (alias: '{}', path: {})",
                        alias,
                        project_path.display()
                    )
                    .bright_cyan()
                );
                return Ok(());
            }
            Err(DelegateError::ServeDown) => {
                // Serve is not running — index locally. Connection-refused is
                // detected immediately, so this fast path is not slowed down.
                debug!("serve not running; indexing locally");
            }
            Err(DelegateError::ServeUnresponsive) => {
                // Serve was reachable but never became ready within the wait budget.
                // Refusing to create a local duplicate — the user must decide.
                return Err(anyhow::anyhow!(
                    "codesearch serve is running but did not become ready within the wait \
                     budget (~2 min). Stop serve first to index locally, or wait for it \
                     to finish warming up."
                ));
            }
            Err(DelegateError::Failed(reason)) if reason.contains("already in progress") => {
                // The serve's 409 proves the work is IN FLIGHT (the first
                // POST landed; its 202 just never reached this client).
                // Two writers on one index are proven broken in the field
                // (the CLI died on the Tantivy lockfile mid-reindex) —
                // report and stop; the serve finishes the pass.
                return Err(anyhow::anyhow!(
                    "codesearch serve is running but could not delegate: {reason}\n\
                     The serve is already reindexing this alias — let it finish \
                     (check `codesearch status`). Indexing locally now would fight \
                     the in-flight pass for the LMDB/FTS locks."
                ));
            }
            Err(DelegateError::Failed(reason)) => {
                eprintln!(
                    "{}",
                    format!(
                        "⚠️  codesearch serve is running but could not delegate: {}",
                        reason
                    )
                    .yellow()
                );
                eprintln!(
                    "{}",
                    "   Running locally — LMDB file-lock conflicts are possible.".yellow()
                );
            }
        }
    }
    index_with_options(
        path,
        dry_run,
        force,
        global,
        model,
        false,
        log_file,
        cancel_token,
    )
    .await
}

/// Index a repository with quiet mode option (for server/MCP use)
pub async fn index_quiet(
    path: Option<PathBuf>,
    force: bool,
    global: bool,
    cancel_token: CancellationToken,
) -> Result<()> {
    index_quiet_with_model(path, force, global, None, cancel_token).await
}

/// Index a repository quietly while selecting the model for a new index.
pub async fn index_quiet_with_model(
    path: Option<PathBuf>,
    force: bool,
    global: bool,
    model: Option<EmbeddingModel>,
    cancel_token: CancellationToken,
) -> Result<()> {
    index_with_options(path, false, force, global, model, true, None, cancel_token).await
}

/// Internal index function with all options
#[allow(clippy::too_many_arguments)]
async fn index_with_options(
    path: Option<PathBuf>,
    dry_run: bool,
    force: bool,
    global: bool,
    model: Option<EmbeddingModel>,
    quiet: bool,
    log_file: Option<PathBuf>,
    cancel_token: CancellationToken,
) -> Result<()> {
    let (db_path, project_path) = get_db_path_smart(path, global, force)?;
    // Resolve the embedding model BEFORE touching the index: on an existing
    // index the model recorded in metadata.json wins, and an explicit `--model`
    // that disagrees is rejected (rebuild with --force). Defaulting here would
    // embed 384-dim MiniLM vectors into a 768-dim index. See `resolve_index_model`.
    let model_type = resolve_index_model(&db_path, force, model)?;

    // Clean build log: written next to the DB when stdout is redirected
    // (progress-bar redraws mangle piped output), or to --log-file always.
    let build_log = match BuildLog::open(&project_path, log_file.as_deref()) {
        Ok(l) => Some(l),
        Err(e) => {
            tracing::warn!("could not open build log: {}", e);
            None
        }
    };

    // Macro to conditionally print
    macro_rules! log_print {
        ($($arg:tt)*) => {{
            let msg = format!($($arg)*);
            if !quiet {
                println!("{}", msg);
            }
            if let Some(log) = &build_log {
                log.line(&msg);
            }
        }};
    }

    if let (Some(l), false) = (&build_log, quiet) {
        if let Some(p) = l.path() {
            log_print!("📝 Build log: {}", p.display());
        }
    }

    log_print!("{}", "🚀 Codesearch Indexer".bright_cyan().bold());
    log_print!("{}", "=".repeat(60));
    log_print!("📂 Project: {}", project_path.display());
    log_print!("💾 Database: {}", db_path.display());
    log_print!(
        "🧠 Model: {} ({} dims)",
        model_type.name(),
        model_type.dimensions()
    );

    if dry_run {
        log_print!("\n{}", "🔍 DRY RUN MODE".bright_yellow());
    }

    // Phase 1: File Discovery
    log_print!("\n{}", "Phase 1: File Discovery".bright_cyan());
    log_print!("{}", "-".repeat(60));

    let start = Instant::now();
    let walker = FileWalker::new(project_path.clone())
        .with_nested_roots(nested_registered_roots_for(&project_path));
    let (mut files, stats) = walker.walk()?;
    let discovery_duration = start.elapsed();

    log_print!(
        "✅ Found {} indexable files in {:?}",
        files.len(),
        discovery_duration
    );
    log_print!("   Total files scanned: {}", stats.total_files);
    log_print!("   Binary/skipped: {}", stats.skipped_binary);
    log_print!("   Total size: {:.2} MB", stats.total_size_mb());

    if files.is_empty() {
        log_print!("\n{}", "No files to index!".yellow());
        return Ok(());
    }

    if dry_run {
        log_print!("\n{}", "Dry run complete!".green());
        return Ok(());
    }

    let is_incremental = db_path.exists() && !force;

    // Load FileMetaStore for incremental indexing (will be used later to update metadata)
    let mut file_meta_store = if is_incremental {
        log_print!("\n{}", "📊 Incremental Indexing".bright_cyan());
        log_print!("{}", "-".repeat(60));

        Some(FileMetaStore::load_or_create(
            &db_path,
            model_type.short_name(),
            model_type.dimensions(),
        )?)
    } else {
        None
    };

    if is_incremental {
        let file_meta_store = file_meta_store.as_mut().unwrap();

        // B1 safety guard: if FileMetaStore is empty but VectorStore has chunks,
        // the metadata was lost/reset. Re-indexing without clearing would create
        // duplicate chunks. Detect and clear before proceeding.
        if file_meta_store.is_empty() {
            let mut vs = VectorStore::new(&db_path, model_type.dimensions())?;
            let existing_chunks = vs.stats().map(|s| s.total_chunks).unwrap_or(0);
            if existing_chunks > 0 {
                log_print!(
                    "{}",
                    format!(
                        "⚠️  FileMetaStore is empty but VectorStore has {} chunks — \
                         clearing to prevent duplicates (metadata was likely lost/reset)",
                        existing_chunks
                    )
                    .yellow()
                );
                vs.clear()?;
                drop(vs);
                // Also clear FTS
                let mut fts = FtsStore::new_with_writer(&db_path)?;
                fts.clear()?;
                drop(fts);
            } else {
                drop(vs);
            }
        }

        if !file_meta_store.is_empty() {
            let mut vs = VectorStore::new(&db_path, model_type.dimensions())?;
            let mut fts = FtsStore::new_with_writer(&db_path)?;
            if key_migration::repair_legacy_index(
                &project_path,
                file_meta_store,
                &mut vs,
                &mut fts,
            )? {
                file_meta_store.save(&db_path)?;
            }
        }

        // Find changed and deleted files
        let mut changed_files = Vec::new();
        let mut unchanged_files = 0;

        for file in &files {
            let key = storage_key(&file.path, &project_path);
            let (needs_reindex, _old_chunk_ids) = file_meta_store.check_file(&file.path, &key)?;

            if needs_reindex {
                changed_files.push(file.clone());
                debug!("📝 File changed (needs reindex): {}", file.path.display());
            } else {
                unchanged_files += 1;
                debug!("✅ File unchanged: {}", file.path.display());
            }
        }

        // Find deleted files (in metadata but not on disk)
        let deleted_files = file_meta_store.find_deleted_files(&project_path);

        for (file_path, _chunk_ids) in &deleted_files {
            debug!("🗑️  File deleted from disk: {}", file_path);
        }

        log_print!("   Unchanged files: {}", unchanged_files);
        log_print!("   Changed files: {}", changed_files.len());
        log_print!("   Deleted files: {}", deleted_files.len());

        // If no changes and no deleted files, we're done
        if changed_files.is_empty() && deleted_files.is_empty() {
            // Safety net: if a previous run was cancelled/interrupted mid-way,
            // the HNSW vector index may never have been built. Detect this and
            // rebuild now so the database is usable without requiring --force.
            match ensure_hnsw_index_if_needed(&db_path, model_type.dimensions()) {
                Ok(true) => {
                    log_print!(
                        "\n{}",
                        "🔨 Vector index not built from previous run — rebuilt successfully."
                            .yellow()
                    );
                }
                Ok(false) => {} // already indexed or no chunks — all good
                Err(e) => {
                    log_print!(
                        "{}",
                        format!("⚠️  Could not rebuild vector index: {}", e).yellow()
                    );
                }
            }

            log_print!("\n{}", "✅ Database is up to date!".green());
            return Ok(());
        }

        // Delete chunks for changed and deleted files
        let mut total_chunks_to_delete = 0u32;
        for (_, chunk_ids) in deleted_files.iter() {
            total_chunks_to_delete += chunk_ids.len() as u32;
        }

        if total_chunks_to_delete > 0 {
            log_print!("\n🔄 Deleting {} old chunks...", total_chunks_to_delete);

            let mut store = VectorStore::new(&db_path, model_type.dimensions())?;
            let mut fts_store = FtsStore::new_with_writer(&db_path)?;

            // Delete deleted files' metadata and chunks
            for (file_path, chunk_ids) in deleted_files {
                if !chunk_ids.is_empty() {
                    info!(
                        "🗑️  Deleting {} chunks for deleted file: {}",
                        chunk_ids.len(),
                        file_path
                    );
                    debug!("   File path: {}", file_path);
                    store.delete_chunks(&chunk_ids)?;
                    for chunk_id in &chunk_ids {
                        fts_store.delete_chunk(*chunk_id)?;
                    }
                }
                file_meta_store.remove_file(file_path.as_str());
            }

            fts_store.commit()?;

            // Rebuild vector index after deletions - critical for ANN search correctness
            log_print!("🔨 Rebuilding vector index after deletions...");
            store.build_index()?;

            log_print!("✅ Deleted {} chunks", total_chunks_to_delete);

            // Explicitly drop stores to release LMDB memory map before Phase 2
            drop(store);
            drop(fts_store);
        }

        // Only process changed files
        log_print!("\n🔄 Processing {} changed files...", changed_files.len());
        files = changed_files;
    } else {
        // Note: database deletion for --force is handled in get_db_path_smart()
        // (including the delay for Windows file handle release). This else branch
        // only runs when not in incremental mode, i.e., fresh index creation.
    }

    // Phase 2: Semantic Chunking + Embedding + Storage (Streaming)
    // We process files one at a time to keep memory usage low
    log_print!(
        "\n{}",
        "Phase 2: Semantic Chunking, Embedding & Storage".bright_cyan()
    );
    log_print!("{}", "-".repeat(60));

    let chunking_start = Instant::now();
    let mut chunker = SemanticChunker::new(100, 2000, 10);
    let mut total_chunks = 0;

    let pb = if quiet {
        ProgressBar::hidden()
    } else {
        let pb = ProgressBar::new(files.len() as u64);
        pb.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] {bar:40.cyan/blue} {pos}/{len} {msg}",
            )
            .expect("valid progress template")
            .progress_chars("█▓▒░ "),
        );
        pb
    };

    // Initialize embedding model (uses global models cache)
    let cache_dir = crate::constants::get_global_models_cache_dir()?;
    let mut embedding_service =
        EmbeddingService::with_cache_dir(model_type, Some(cache_dir.as_path()))?;

    // Check for shutdown after model loading (can take 5-10 seconds)
    if crate::constants::check_shutdown(&cancel_token) {
        log_print!(
            "\n{}",
            "⚠️  Indexing cancelled during model loading".yellow()
        );
        return Ok(());
    }

    // Initialize vector store
    let mut store = VectorStore::new(&db_path, embedding_service.dimensions())?;

    // Initialize FTS store
    let mut fts_store = FtsStore::new_with_writer(&db_path)?;

    // Track chunk IDs per file for metadata (memory efficient: only file paths, not chunk contents)
    let mut file_chunks: std::collections::HashMap<String, Vec<u32>> =
        std::collections::HashMap::new();

    // Arena reset interval: periodically recreate the ONNX session to free
    // arena allocator memory that grows monotonically. Model is on disk, so
    let mut skipped_files: Vec<String> = Vec::new();
    let mut cancelled = false;
    let mut embedding_error = None;
    for file in &files {
        // Check for cancellation before processing each file
        // Uses BOTH global AtomicBool (set by ctrlc OS handler) AND CancellationToken (for programmatic cancel)
        if crate::constants::check_shutdown(&cancel_token) {
            cancelled = true;
            break;
        }

        pb.set_message(format!(
            "{}",
            file.path.file_name().unwrap().to_string_lossy()
        ));

        debug!("📄 Processing file: {}", file.path.display());

        // Read file content with encoding fallback (UTF-8 → lossy)
        let source_code = match std::fs::read_to_string(&file.path) {
            Ok(content) => {
                // UTF-8 succeeded
                content
            }
            Err(utf8_err) if utf8_err.kind() == std::io::ErrorKind::InvalidData => {
                // UTF-8 failed — try lossy decode (handles ISO-8859-1, Windows-1252, etc.)
                match std::fs::read(&file.path) {
                    Ok(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                    Err(read_err) => {
                        skipped_files.push(format!(
                            "{} (read failed: {})",
                            file.path.display(),
                            read_err
                        ));
                        pb.inc(1);
                        continue;
                    }
                }
            }
            Err(e) => {
                // Other error (permission denied, file not found, etc.)
                skipped_files.push(format!("{} ({})", file.path.display(), e));
                pb.inc(1);
                continue;
            }
        };

        // Phase 2a: Chunk this file only (memory efficient!)
        // The path stored in chunk metadata is project-relative so the built
        // database stays machine-portable (snapshot tarballs move the DB dir).
        let rel_path = PathBuf::from(storage_key(&file.path, &project_path));
        let chunks = chunker.chunk_semantic(file.language, &rel_path, &source_code)?;
        let chunk_count = chunks.len();
        debug!(
            "   Created {} chunks for {}",
            chunk_count,
            file.path.display()
        );

        if chunks.is_empty() {
            if let Some(meta) = file_meta_store.as_ref() {
                let key = storage_key(&file.path, &project_path);
                let (_, old_ids) = meta.check_file(&file.path, &key)?;
                store.delete_chunks(&old_ids)?;
                for id in old_ids {
                    fts_store.delete_chunk(id)?;
                }
            }
            // Still track this file so we don't re-process it every run.
            // A file with 0 chunks (e.g. minified JS, empty file) is "processed
            // but unchunkable" — record it with an empty chunk list so check_file()
            // returns (unchanged) on future runs and doctor doesn't flag it.
            let path_str = storage_key(&file.path, &project_path);
            file_chunks.insert(path_str, vec![]);
            pb.inc(1);
            continue;
        }

        // Phase 2b: Embed chunks for this file only (batched internally)
        // If embedding is interrupted by CTRL-C, catch it as cancellation (not error)
        let embedded_chunks = match embedding_service.embed_chunks(chunks) {
            Ok(chunks) => chunks,
            Err(_) if crate::constants::is_shutdown_requested() => {
                cancelled = true;
                break;
            }
            Err(e) => {
                embedding_error = Some(e);
                cancelled = true;
                break;
            }
        };

        // Check cancellation after embedding (most CPU-intensive step)
        if crate::constants::check_shutdown(&cancel_token) {
            cancelled = true;
            break;
        }

        if let Some(meta) = file_meta_store.as_ref() {
            let key = storage_key(&file.path, &project_path);
            let (_, old_ids) = meta.check_file(&file.path, &key)?;
            store.delete_chunks(&old_ids)?;
            for id in old_ids {
                fts_store.delete_chunk(id)?;
            }
        }

        // Phase 2c: Extract lightweight FTS data before handing ownership to vector store.
        // We capture just the strings needed for FTS (content, path, signature, kind)
        // so we can pass full EmbeddedChunks to the vector store without cloning.
        let fts_data: Vec<(String, String, Option<String>, String)> = embedded_chunks
            .iter()
            .map(|ec| {
                (
                    ec.chunk.content.clone(),
                    ec.chunk.path.clone(),
                    ec.chunk.signature.clone(),
                    format!("{:?}", ec.chunk.kind),
                )
            })
            .collect();

        // Phase 2d: Insert into vector store (takes ownership, no clone needed)
        let chunk_ids = store.insert_chunks_with_ids(embedded_chunks)?;

        // Phase 2e: Insert into FTS with real chunk IDs from vector store.
        // FTS failures are non-fatal: vector search is the primary search method,
        // FTS (BM25) is supplementary for hybrid search. If tantivy encounters
        // I/O errors (common on Windows due to antivirus interference), we log
        // a warning and continue rather than aborting the entire indexing run.
        for ((content, path, signature, kind), &chunk_id) in fts_data.iter().zip(chunk_ids.iter()) {
            if let Err(e) = fts_store.add_chunk(chunk_id, content, path, signature.as_deref(), kind)
            {
                tracing::warn!(
                    "FTS add_chunk failed in {}: {} (continuing without FTS for this chunk)",
                    file.path.display(),
                    e
                );
            }
        }

        // Track chunk IDs per file for metadata (only paths and IDs, not chunk content)
        let file_path = storage_key(&file.path, &project_path);
        file_chunks.insert(file_path, chunk_ids.clone());

        total_chunks += chunk_count;
        pb.inc(1);

        // Periodic FTS commit to flush the in-memory segment to disk in a controlled
        // way. Non-fatal: if commit fails, we log and continue. Some FTS data may
        // be lost but vector search (primary) is unaffected.
        if total_chunks % 1000 == 0 && total_chunks > 0 {
            if let Err(e) = fts_store.commit() {
                tracing::warn!(
                    "Periodic FTS commit failed at {} chunks: {} (continuing, some FTS data may be lost)",
                    total_chunks,
                    e
                );
            }
        }

        // Memory is freed here - chunks/embeddings dropped before next file
    }

    // Handle cancellation: still finalize the index properly so the database
    // remains usable. Skipping build_index() was the old behaviour — it left
    // the database in a broken state that a subsequent incremental run could
    // not recover from (no changed files → early return → index never built).
    if cancelled {
        pb.finish_with_message("Cancelled!");
        log_print!(
            "\n{}",
            "⚠️  Indexing cancelled — finalising partial index...".yellow()
        );

        // Free ONNX model memory before build_index (releases hundreds of MB)
        drop(embedding_service);
        drop(chunker);

        // Commit FTS
        if total_chunks > 0 {
            if let Err(e) = fts_store.commit() {
                log_print!("{}   FTS commit warning: {}", "⚠️ ".yellow(), e);
            }
        }
        drop(fts_store);

        // Build vector index from the chunks that were successfully inserted
        if total_chunks > 0 {
            log_print!(
                "   Building vector index for {} partial chunks...",
                total_chunks
            );
            store.build_index()?;
            log_print!("   ✅ Vector index built");
        }

        // Save metadata — best-effort: log and continue on failure so the
        // partial chunks we already built are still searchable.
        // Uses read-modify-write so existing stats (total_chunks/total_files) are preserved.
        if let Err(e) = merge_metadata_atomic(&db_path, |obj| {
            model_type.write_metadata_fields(obj);
            obj.insert(
                "indexed_at".to_string(),
                serde_json::Value::String(chrono::Utc::now().to_rfc3339()),
            );
            obj.insert("partial".to_string(), serde_json::Value::Bool(true));
        }) {
            log_print!("{}   metadata.json write warning: {}", "⚠️ ".yellow(), e);
        }

        // Update FileMetaStore with the files that were actually processed.
        // Also best-effort: a failed save means the next incremental run will
        // re-process those files, which is acceptable for a cancelled index.
        if !file_chunks.is_empty() {
            let save_result = if is_incremental {
                let mut meta = file_meta_store.take().unwrap();
                for (file_path, chunk_ids) in file_chunks {
                    if let Err(e) =
                        meta.update_file(&project_path.join(&file_path), &file_path, chunk_ids)
                    {
                        log_print!(
                            "{}   file-meta update warning for '{}': {}",
                            "⚠️ ".yellow(),
                            file_path,
                            e
                        );
                    }
                }
                meta.save(&db_path)
            } else {
                let mut meta = FileMetaStore::new(
                    model_type.short_name().to_string(),
                    model_type.dimensions(),
                );
                for (file_path, chunk_ids) in file_chunks {
                    if let Err(e) =
                        meta.update_file(&project_path.join(&file_path), &file_path, chunk_ids)
                    {
                        log_print!(
                            "{}   file-meta update warning for '{}': {}",
                            "⚠️ ".yellow(),
                            file_path,
                            e
                        );
                    }
                }
                meta.save(&db_path)
            };
            if let Err(e) = save_result {
                log_print!("{}   file-meta save warning: {}", "⚠️ ".yellow(), e);
            }
        }

        // Persist stats — best-effort, only for display; failures are non-fatal.
        match store.stats() {
            Ok(db_stats) => {
                update_metadata_stats(&db_path, db_stats.total_chunks, db_stats.total_files);
                log_print!(
                    "   Partial index finalised: {} chunks, {} files",
                    db_stats.total_chunks,
                    db_stats.total_files
                );
            }
            Err(e) => {
                log_print!("{}   Could not read final stats: {}", "⚠️ ".yellow(), e);
            }
        }
        log_print!(
            "{}   Run {} to index the remaining files",
            "💡 ".cyan(),
            "codesearch index".bright_cyan()
        );

        if let Some(error) = embedding_error {
            return Err(error);
        }
        return Ok(());
    }

    // Free ONNX model + arena allocator memory before final index operations
    // This releases hundreds of MB of inference buffers
    drop(embedding_service);
    drop(chunker);

    // Commit FTS store (non-fatal: vector search works without FTS)
    if let Err(e) = fts_store.commit() {
        tracing::warn!(
            "Final FTS commit failed: {} (vector search will work, but hybrid/BM25 search may have gaps)",
            e
        );
    }

    if !skipped_files.is_empty() {
        log_print!(
            "   ⚠️  Skipped {} files (failed to read):",
            skipped_files.len()
        );
        for path in &skipped_files {
            log_print!("      - {}", path);
        }
    }

    pb.finish_with_message("Done!");
    let chunking_duration = chunking_start.elapsed();

    log_print!(
        "✅ Created and indexed {} chunks in {:?}",
        total_chunks,
        chunking_duration
    );

    if total_chunks == 0 {
        // Still save file metadata for files that were processed but produced 0 chunks
        // (e.g. minified JS, binary-like files). Without this, those files would be
        // detected as "changed" on every subsequent run and never stabilise.
        if !file_chunks.is_empty() {
            if is_incremental {
                let mut store = file_meta_store.take().unwrap();
                let file_count = file_chunks.len();
                for (file_path, chunk_ids) in file_chunks {
                    store.update_file(&project_path.join(&file_path), &file_path, chunk_ids)?;
                }
                store.save(&db_path)?;
                log_print!(
                    "✅ Updated metadata for {} unchunkable files (0 chunks produced)",
                    file_count
                );
            } else {
                let mut store = FileMetaStore::new(
                    model_type.short_name().to_string(),
                    model_type.dimensions(),
                );
                for (file_path, chunk_ids) in file_chunks {
                    store.update_file(&project_path.join(&file_path), &file_path, chunk_ids)?;
                }
                store.save(&db_path)?;
            }
        }
        log_print!("\n{}", "No chunks created!".yellow());
        return Ok(());
    }

    // Capture FTS stats before dropping the store to free memory
    let _fts_stats = fts_store.stats()?;

    // Drop FTS store before build_index() to free tantivy memory.
    // FTS is already committed above — keeping the store open during
    // build_index() wastes memory on tantivy's segment readers and buffers.
    drop(fts_store);

    // Build vector index (now that all chunks are inserted)
    let storage_start = Instant::now();
    store.build_index()?;
    let _storage_duration = storage_start.elapsed();

    // Save model metadata (read-modify-write so existing stats are preserved).
    // `partial: false` is explicit so the schema matches the cancel path
    // (which writes `partial: true`); readers can always check the field
    // regardless of how indexing completed.
    merge_metadata_atomic(&db_path, |obj| {
        model_type.write_metadata_fields(obj);
        obj.insert(
            "indexed_at".to_string(),
            serde_json::Value::String(chrono::Utc::now().to_rfc3339()),
        );
        obj.insert("partial".to_string(), serde_json::Value::Bool(false));
    })?;

    // Update FileMetaStore with new chunk IDs (incremental mode)
    if is_incremental {
        // IMPORTANT: Reuse the existing file_meta_store that already contains unchanged files!
        // Don't create a new one - that would lose all unchanged file metadata
        let mut file_meta_store = file_meta_store.take().unwrap();

        // Save FileMetaStore count before moving
        let file_count = file_chunks.len();

        // Update FileMetaStore with new/changed files (unchanged files are already preserved)
        for (file_path, chunk_ids) in file_chunks {
            file_meta_store.update_file(&project_path.join(&file_path), &file_path, chunk_ids)?;
        }

        // Save FileMetaStore (includes both unchanged + updated files)
        file_meta_store.save(&db_path)?;

        log_print!(
            "✅ Updated metadata for {} changed files (unchanged files preserved)",
            file_count
        );
    } else {
        // In full index mode, create a fresh FileMetaStore
        let mut file_meta_store =
            FileMetaStore::new(model_type.short_name().to_string(), model_type.dimensions());

        // Update FileMetaStore
        for (file_path, chunk_ids) in file_chunks {
            file_meta_store.update_file(&project_path.join(&file_path), &file_path, chunk_ids)?;
        }

        // Save FileMetaStore
        file_meta_store.save(&db_path)?;
    }

    // Show final stats
    let db_stats = store.stats()?;
    log_print!("\n{}", "📊 Final Statistics".bright_green().bold());
    log_print!("{}", "=".repeat(60));
    log_print!("   Total chunks: {}", db_stats.total_chunks);
    log_print!("   Total files: {}", db_stats.total_files);
    log_print!(
        "   Indexed: {}",
        if db_stats.indexed {
            "✅ Yes"
        } else {
            "❌ No"
        }
    );

    // Persist chunk/file counts in metadata.json for status(projects)
    update_metadata_stats(&db_path, db_stats.total_chunks, db_stats.total_files);

    // Calculate database size
    let mut total_size = 0u64;
    for entry in std::fs::read_dir(&db_path)? {
        let entry = entry?;
        total_size += entry.metadata()?.len();
    }
    log_print!(
        "   Database size: {:.2} MB",
        total_size as f64 / (1024.0 * 1024.0)
    );

    log_print!("\n{}", "✨ Indexing complete".bright_green().bold());
    log_print!(
        "   Run {} to search your codebase",
        "codesearch search <query>".bright_cyan()
    );

    Ok(())
}

/// List all indexed repositories
#[allow(dead_code)]
pub async fn list() -> Result<()> {
    use crate::db_discovery::repos::ReposConfig;

    println!("{}", "📚 Indexed Repositories".bright_cyan().bold());
    println!("{}", "=".repeat(60));

    let config = ReposConfig::load().unwrap_or_default();

    if config.repos.is_empty() {
        println!("\n  No repositories registered.");
    } else {
        let mut entries: Vec<_> = config.repos.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));

        for (alias, project_path) in &entries {
            println!();
            println!("  {}", alias.bright_green());
            let db_path = project_path.join(".codesearch.db");
            print_repo_stats(project_path, &db_path)?;
        }

        println!();
        println!("  {} repositories registered.", entries.len());
    }

    // Show a loose local DB if the user is standing in one that is not registered
    let current_dir = std::env::current_dir()?;
    let current_db = current_dir.join(".codesearch.db");
    let current_alias = config.alias_for_path(&current_dir);

    if current_db.exists() && current_alias.is_none() {
        println!();
        println!("{}", "Local (unregistered):".bright_yellow());
        print_repo_stats(&current_dir, &current_db)?;
    }

    Ok(())
}

/// Show statistics about the vector database
pub async fn stats(path: Option<PathBuf>) -> Result<()> {
    let (db_path, project_path) = get_db_path(path)?;

    if !db_path.exists() {
        println!("{}", "❌ No database found!".red());
        println!("   Run {} first", "codesearch index".bright_cyan());
        return Ok(());
    }

    println!("{}", "📊 Database Statistics".bright_cyan().bold());
    println!("{}", "=".repeat(60));
    println!("💾 Database: {}", db_path.display());
    println!("📂 Project: {}", project_path.display());

    let store = VectorStore::new(&db_path, recorded_dimensions(&db_path))?;
    let stats = store.stats()?;

    println!("\n{}", "Vector Store:".bright_green());
    println!("   Total chunks: {}", stats.total_chunks);
    println!("   Total files: {}", stats.total_files);
    println!(
        "   Indexed: {}",
        if stats.indexed { "✅ Yes" } else { "❌ No" }
    );
    println!("   Dimensions: {}", stats.dimensions);

    // Calculate database size
    let mut total_size = 0u64;
    for entry in std::fs::read_dir(&db_path)? {
        let entry = entry?;
        total_size += entry.metadata()?.len();
    }

    println!("\n{}", "Storage:".bright_green());
    println!(
        "   Database size: {:.2} MB",
        total_size as f64 / (1024.0 * 1024.0)
    );
    println!(
        "   Avg per chunk: {:.2} KB",
        (total_size as f64 / stats.total_chunks as f64) / 1024.0
    );

    Ok(())
}

/// Clear the vector database
pub async fn clear(path: Option<PathBuf>, yes: bool) -> Result<()> {
    let (db_path, project_path) = get_db_path(path)?;

    if !db_path.exists() {
        println!("{}", "❌ No database found!".red());
        return Ok(());
    }

    println!("{}", "🗑️  Clear Database".bright_yellow().bold());
    println!("{}", "=".repeat(60));
    println!("💾 Database: {}", db_path.display());
    println!("📂 Project: {}", project_path.display());

    if !yes {
        println!("\n{}", "⚠️  This will delete all indexed data!".yellow());
        print!("Are you sure? (y/N): ");
        use std::io::{self, Write};
        io::stdout().flush()?;

        let mut input = String::new();
        io::stdin().read_line(&mut input)?;

        if !input.trim().eq_ignore_ascii_case("y") {
            println!("{}", "Cancelled.".dimmed());
            return Ok(());
        }
    }

    println!("\n🔄 Removing database...");
    crate::lmdb_registry::close_shared_envs_under(&db_path);
    std::fs::remove_dir_all(&db_path)?;

    println!("{}", "✅ Database cleared!".green());

    Ok(())
}

/// Chunk/file counts recorded in an index's `metadata.json`.
///
/// `update_metadata_stats` writes these on every index run and incremental
/// refresh precisely so callers can report counts without opening LMDB — a
/// full `stats()` scan deserializes every chunk record and takes minutes on
/// multi-GB stores.
fn read_recorded_stats(db_path: &Path) -> Option<(usize, usize)> {
    let contents = std::fs::read_to_string(db_path.join("metadata.json")).ok()?;
    let json = serde_json::from_str::<serde_json::Value>(&contents).ok()?;
    let total_chunks = json.get("total_chunks")?.as_u64()? as usize;
    let total_files = json.get("total_files")?.as_u64()? as usize;
    // Recorded 0 chunks is the clobbered-stats state core's
    // read_metadata_stats_recorded documents (core/src/mcp/responses.rs) —
    // return None so the caller re-derives the live count instead of printing
    // "0 chunks in 0 files" until the next index run.
    if total_chunks == 0 {
        return None;
    }
    Some((total_chunks, total_files))
}

/// One repo's stats line: recorded counts when metadata.json carries them
/// (no LMDB open at all), otherwise a read-only store open — listing never
/// takes LMDB write transactions against a live serve; the full scan in
/// `stats()` remains the price of counting unique files on legacy stores.
fn repo_stats_line(db_path: &Path) -> String {
    if let Some((total_chunks, total_files)) = read_recorded_stats(db_path) {
        return format!("      {} chunks in {} files", total_chunks, total_files);
    }
    match VectorStore::open_readonly(db_path, recorded_dimensions(db_path)) {
        Ok(store) => match store.stats() {
            Ok(stats) => {
                format!(
                    "      {} chunks in {} files",
                    stats.total_chunks, stats.total_files
                )
            }
            Err(_) => format!("      {}", "Could not load stats".dimmed()),
        },
        Err(_) => format!("      {}", "Could not open database".dimmed()),
    }
}

/// Helper to print repository stats
#[allow(dead_code)] // Used by list() function
fn print_repo_stats(repo_path: &Path, db_path: &Path) -> Result<()> {
    println!("   📂 {}", repo_path.display());
    println!("{}", repo_stats_line(db_path));
    Ok(())
}

/// Add a repository to the index (creates local or global)
/// Remove stale entries from `repos.json`.
///
/// For each registered repo whose path no longer exists on disk (e.g. its
/// folder was renamed/moved), a best-effort git-identity relocation is tried
/// first; only entries that cannot be relocated are unregistered. Prints a
/// summary of what was relocated/removed.
pub async fn prune_index() -> Result<()> {
    use crate::db_discovery::repos::ReposConfig;

    let mut config = ReposConfig::load()?;
    let (relocated, removed) = config.prune_stale();

    if relocated.is_empty() && removed.is_empty() {
        println!("✅ No stale repositories found — repos.json is clean.");
        return Ok(());
    }

    config.save()?;

    for (alias, path) in &relocated {
        println!("📍 relocated '{}' → {}", alias, path.display());
    }
    for (alias, path) in &removed {
        println!(
            "🗑️  removed stale entry '{}' (last seen at {})",
            alias,
            path.display()
        );
    }
    println!(
        "✅ Prune complete: {} relocated, {} removed.",
        relocated.len(),
        removed.len()
    );

    Ok(())
}

/// Warn when the path being registered is an umbrella over separate git repos.
///
/// Registering a parent directory makes every child resolve to the parent's
/// alias: a session in `kcharts/druid` searches the `kcharts` index, and the
/// child's own ignore rules, history and freshness never apply. The failure is
/// silent (the parent index just looks incomplete), so name the fix here.
fn warn_nested_git_roots(project_path: &Path) {
    let nested = crate::db_discovery::repos::nested_git_roots(project_path);
    if nested.is_empty() {
        return;
    }
    println!(
        "{}",
        format!(
            "⚠️  {} nested git repositor{} under this path:",
            nested.len(),
            if nested.len() == 1 { "y" } else { "ies" }
        )
        .yellow()
        .bold()
    );
    for path in nested.iter().take(5) {
        println!("   - {}", path.display());
    }
    if nested.len() > 5 {
        println!("   … and {} more", nested.len() - 5);
    }
    println!(
        "   Registering the parent indexes them as ONE project: a session inside a\n   \
         child resolves to the parent's alias and only the parent's ignore rules\n   \
         apply. For a complete per-repo index register each child instead:\n   \
         codesearch index add <child-path>   (and a group for cross-repo search)"
    );
}

pub async fn add_to_index(
    path: Option<PathBuf>,
    global: bool,
    local: bool,
    log_file: Option<PathBuf>,
    model: Option<EmbeddingModel>,
    force: bool,
    cancel_token: CancellationToken,
) -> Result<()> {
    let project_path = path.as_deref().unwrap_or_else(|| Path::new("."));
    let canonical_path = safe_canonicalize(project_path)?;

    println!("{}", "➕ Add to Index".bright_green().bold());
    println!("{}", "=".repeat(60));
    println!("📂 Project: {}", canonical_path.display());
    warn_nested_git_roots(&canonical_path);

    // Hidden-path guard (same rule as the serve's POST /repos and the
    // post-checkout hook's skip): a checkout under a dot-prefixed folder
    // (.tmpXXXX scratch, .opencode/worktrees, CI dot-dirs) is throwaway
    // and gets no index. Refused before any build starts; --force overrides.
    if !force && crate::db_discovery::repos::has_hidden_component(&canonical_path) {
        anyhow::bail!(
            "'{}' contains a hidden (dot-prefixed) folder — such checkouts are \
             throwaway and get no index. Move it out of the hidden folder, or \
             pass --force to register it anyway.",
            canonical_path.display()
        );
    }

    // Try delegating to a running serve instance first.
    // Serve handles: register in repos.json + create index + warmup.
    // `--local` short-circuits the delegation attempt entirely.
    let add_delegate = if local {
        println!(
            "{}",
            "🏠 --local: building in-process (serve delegation skipped).".cyan()
        );
        Err(DelegateError::ServeDown)
    } else {
        serve_delegate_with_warmup_wait(|| {
            let path = path.clone();
            // Alias is always derived from the directory name; the CLI no longer
            // lets the user set it. Pass None so serve derives it consistently.
            async move { try_delegate_add_to_serve(&path, &None, global, &model, force).await }
        })
        .await
    };

    match add_delegate {
        Ok((assigned_alias, _)) => {
            println!("\n{}", "✅ Delegated to running serve instance.".green());
            println!("   Registered as '{}'.", assigned_alias);
            println!("   Index creation running in background on the server.");
            return Ok(());
        }
        Err(DelegateError::ServeDown) => {
            // Serve not running — fall through to local add (fast: refused is instant).
            tracing::debug!("add_to_index: serve not running, adding locally");
        }
        Err(DelegateError::ServeUnresponsive) => {
            return Err(anyhow::anyhow!(
                "codesearch serve is running but did not become ready within the wait \
                 budget (~2 min). Stop serve first to add locally, or wait for it to \
                 finish warming up."
            ));
        }
        Err(DelegateError::Failed(reason)) if reason.contains("already in progress") => {
            // The serve's 409 proves the add/reindex is IN FLIGHT (the first
            // POST landed; its 202 just never reached this client). Two
            // writers on one index are proven broken in the field — report
            // and stop; the serve finishes the work.
            return Err(anyhow::anyhow!(
                "serve is running but could not delegate the add: {reason}\n\
                 The serve is already indexing this alias — let it finish (check \
                 `codesearch status`). Adding locally now would fight the in-flight \
                 pass for the LMDB/FTS locks."
            ));
        }
        Err(DelegateError::Failed(reason)) => {
            eprintln!(
                "{}",
                format!("⚠️  serve is running but could not delegate: {}", reason).yellow()
            );
            eprintln!("   Adding locally instead.");
        }
    }

    // Local build path: honor the `--forget` tombstone too — the guard in
    // add_repo_handler only covers serve-delegated registration. The alias
    // is always the directory name (CLI cannot set one).
    let derived_alias = canonical_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if !force {
        if let Some(removed_at) = crate::db_discovery::repos::tombstone_date(&derived_alias) {
            anyhow::bail!(
                "Alias '{}' was removed with --forget on {}; refusing to index it again \
                 locally. Pass --force to override.",
                derived_alias,
                removed_at
            );
        }
    } else if !derived_alias.is_empty() {
        if let Err(e) = crate::db_discovery::repos::untombstone_alias(&derived_alias) {
            tracing::warn!("Failed to clear tombstone for '{}': {}", derived_alias, e);
        }
    }

    // Check if ANY index exists (current directory OR parent directories OR global)
    let db_info = find_best_database(path.as_deref())?;

    if let Some(db) = db_info {
        println!("\n{}", "⚠️  An index already exists!".yellow());
        println!("\n{}", "Existing Index:".cyan());
        println!("   Path: {}", db.db_path.display());

        if db.is_global {
            println!("   Type: {}", "Global".bright_green());
        } else if !db.is_current {
            println!("   Type: {} (parent directory)", "Local".bright_green());
        } else {
            println!("   Type: {}", "Local".bright_green());
        }

        // If this is a local DB in the current dir, ensure it is registered in
        // repos.json (for legacy DBs that predate auto-registration). The alias
        // is always derived from the directory name.
        if db.is_current && !db.is_global {
            let mut config = crate::db_discovery::repos::ReposConfig::load().unwrap_or_default();
            if let Some(existing) = config.alias_for_path(&canonical_path) {
                println!("   Already registered as '{}'.", existing);
            } else {
                let assigned = config.register(canonical_path.clone());
                if let Err(e) = config.save() {
                    eprintln!("⚠️ Failed to save repos config: {}", e);
                } else {
                    println!("   ✅ Registered as '{}'.", assigned);
                }
            }
            return Ok(());
        }

        println!(
            "\n{}",
            "You cannot create a separate index for a subdirectory.".yellow()
        );
        println!(
            "{}",
            if db.is_global {
                "The global index will be used for all projects."
            } else if !db.is_current {
                "The parent directory index will be used for this subdirectory."
            } else {
                "An index already exists for this project."
            }
        );

        println!("\n{}", "To use the existing index, simply run:".cyan());
        println!("  codesearch index");

        return Err(anyhow::anyhow!(
            "Index already exists in parent or current directory"
        ));
    }

    // Check if any index already exists for THIS directory (not parent)
    let local_db = canonical_path.join(".codesearch.db");
    let has_local = local_db.exists();

    // Real existence check of the out-of-tree `--global` store (see
    // remove_from_index for why the repos.json registration is not it).
    let has_global = has_global_store(&canonical_path);

    // Conflict checks
    if global && has_local {
        println!("\n{}", "❌ Error: Local index already exists!".red());
        println!("   A local index already exists at: {}", local_db.display());
        println!("   Remove it first with: codesearch index rm");
        return Err(anyhow::anyhow!("Local index exists"));
    }

    if has_local || has_global {
        println!(
            "\n{}",
            "⚠️  Index already exists for this project!".yellow()
        );
        println!("   Local: {}", if has_local { "✅" } else { "❌" });
        println!("   Global: {}", if has_global { "✅" } else { "❌" });
        return Ok(());
    }

    // Create the index
    if global {
        println!("\n{}", "Creating global index...".cyan());
        index(
            Some(canonical_path.clone()),
            false,
            false,
            true,
            model,
            local,
            log_file,
            cancel_token.clone(),
        )
        .await?;
        println!("\n{}", "✅ Global index created!".green());
        eprintln!("⚠️ Global indexes are not auto-registered. Use 'index add' without --global for serve discovery.");
    } else {
        println!("\n{}", "Creating local index...".cyan());
        index(
            Some(canonical_path.clone()),
            false,
            false,
            false,
            model,
            local,
            log_file,
            cancel_token,
        )
        .await?;
        println!("\n{}", "✅ Local index created!".green());

        // Auto-register in repos.json for serve discovery
        let config_path = match crate::db_discovery::repos::ReposConfig::path() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("⚠️ Could not determine repos config path: {}", e);
                return Ok(());
            }
        };

        let mut config = crate::db_discovery::repos::ReposConfig::load().unwrap_or_default();

        if let Some(existing) = config.alias_for_path(&canonical_path) {
            eprintln!("ℹ️ Already registered as '{}'.", existing);
        } else {
            let assigned = config.register(canonical_path.clone());
            if let Err(e) = config.save() {
                eprintln!("⚠️ Index created, but failed to save repos config: {}", e);
                eprintln!("   Config path: {}", config_path.display());
            } else {
                eprintln!("✅ Registered as '{}'.", assigned);
            }
        }
    }

    Ok(())
}

/// Remove the index (local or global, auto-detected)
pub async fn remove_from_index(
    path: Option<PathBuf>,
    keep_config: bool,
    forget: bool,
) -> Result<()> {
    // If the argument names a registered alias, resolve it to that repo's path;
    // otherwise treat it as a filesystem path (existing behavior). This lets
    // `codesearch index rm <alias>` work by alias in addition to by path.
    let mut resolved_alias: Option<String> = None;
    let effective_path: Option<PathBuf> = match &path {
        Some(p) => {
            let raw = p.to_string_lossy();
            match crate::db_discovery::repos::ReposConfig::load() {
                Ok(cfg) => match cfg.resolve(&raw) {
                    Some(resolved) => {
                        println!(
                            "{}",
                            format!("🏷️  Resolved alias '{}' → {}", raw, resolved.display()).cyan()
                        );
                        resolved_alias = Some(raw.to_string());
                        Some(resolved)
                    }
                    None => path.clone(),
                },
                Err(_) => path.clone(),
            }
        }
        None => path.clone(),
    };

    let project_path = effective_path.clone().unwrap_or_else(|| PathBuf::from("."));
    let canonical_path = safe_canonicalize(&project_path)?;

    println!("{}", "➖ Remove Index".bright_red().bold());
    println!("{}", "=".repeat(60));
    println!("📂 Project: {}", canonical_path.display());

    // Delegate to a running serve instance first: it is the only path that
    // releases the handles deterministically (FSW stop + bounded join evicts
    // the LMDB mmap and the worktree watch handle before the DB delete), so
    // --keep-config delegates too — serve skips just the unregister step.
    // Only a serve that is not reachable falls through to the local path.
    match try_delegate_rm_to_serve(&effective_path, keep_config).await {
        Ok(removed) => {
            println!("\n{}", "✅ Delegated to running serve instance.".green());
            println!("   Removed alias '{}'.", removed.alias);
            if keep_config {
                println!("   FSW stopped, repo evicted from memory; repos.json entry preserved (--keep-config).");
            } else {
                println!("   FSW stopped, repo evicted from memory, unregistered from repos.json.");
            }
            if removed.db_deleted {
                println!("   Database files deleted.");
            } else {
                // Serve answered 200 but its DB dir survived the delete
                // (`removed_db_locked`): report what actually happened —
                // never claim a delete that did not occur. This stays Ok
                // rather than Err because the removal itself succeeded (and
                // without --keep-config serve has already unregistered the
                // alias, so the leftover files are retryable — the next run
                // skips delegation and finishes via the local file-delete
                // path below).
                let db_dir = removed.project_path.join(crate::constants::DB_DIR_NAME);
                eprintln!(
                    "⚠️ Database files could not be deleted and are still on disk at {}: {}",
                    db_dir.display(),
                    removed
                        .db_delete_error
                        .as_deref()
                        .unwrap_or("unknown error")
                );
                if keep_config {
                    eprintln!("The entry is preserved (--keep-config); re-run the same command to retry the file delete.");
                } else {
                    eprintln!("The alias is already unregistered; re-run the same command to retry the file delete.");
                }
            }
            if forget {
                record_tombstone(&removed.alias);
            }
            return Ok(());
        }
        Err(reason) => {
            // Serve not running or delegation failed — fall through to local operation.
            tracing::debug!("remove_from_index: delegation skipped ({})", reason);
        }
    }

    // Check what exists
    let local_db = canonical_path.join(".codesearch.db");
    let has_local = local_db.exists();

    // Real existence check of the out-of-tree `--global` store — the old
    // `is_registered_repository` here conflated the repos.json registration
    // with a global store and then printed "Global index removed!" without
    // deleting any files. Registration is tracked separately below so a
    // stale repos.json entry can still be cleaned up without any store.
    let has_global = has_global_store(&canonical_path);
    let registered = crate::db_discovery::is_registered_repository(&canonical_path)?;

    if !has_local && !has_global && !registered {
        println!("\n{}", "⚠️  No index found for this project.".yellow());
        return Ok(());
    }

    // FILE REMOVAL FIRST. The previous order (unregister from repos.json,
    // then delete the files) left an inconsistent state whenever the delete
    // failed — typically LMDB files still held by a serve instance the
    // delegation probe could not see (a second serve on another port, a
    // crashed one, or a CLI process holding the env): the entry was already
    // gone from repos.json while the still-locked database sat on disk, and
    // nothing could clean that up except a manual serve-stop. Now repos.json
    // is only mutated after the files are actually gone, so a failed delete
    // leaves the config untouched and the same command can simply be retried.
    if has_local {
        if has_global {
            println!(
                "\n{}",
                "⚠️  Warning: Both local and global indexes exist!".yellow()
            );
        }
        println!("\n{}", "Removing local index...".cyan());
        crate::lmdb_registry::close_shared_envs_under(&local_db);
        if let Err(e) = fs::remove_dir_all(&local_db) {
            eprintln!(
                "⚠️ Database files may be locked by a running codesearch serve. \
                 repos.json was NOT modified — stop the locking process and re-run \
                 the same command."
            );
            return Err(anyhow::anyhow!("Failed to remove local index: {}", e));
        }
        println!("{}", "✅ Local index removed!".green());
    }

    // Files are gone (or never existed) — only now update repos.json.
    // (This also folds the old "both exist" early-return into the same
    // files-then-config flow: that path used to print "(Global index
    // remains)" AFTER the unregister above had already removed the global
    // entry, and the global-only path used to unregister twice.)
    if !keep_config {
        let mut config = crate::db_discovery::repos::ReposConfig::load().unwrap_or_default();
        if config.unregister_path(&canonical_path) {
            if let Err(e) = config.save() {
                // The files are gone but the registry still names them. Say so
                // and fail loudly instead of reporting partial success as Ok —
                // re-running the same command finishes the job (the file
                // removal step is now a no-op).
                eprintln!(
                    "⚠️ Local index files were removed, but saving repos.json failed. \
                     The config entry remains; re-run the same command to unregister it."
                );
                return Err(anyhow::anyhow!("Failed to update repos config: {}", e));
            }
            println!("{}", "🗑️  Unregistered from repos.json".green());
        }
    } else {
        println!("{}", "ℹ️ Config entry preserved.".cyan());
    }

    // The `--global` store lives out-of-tree; delete its files too. The old
    // code only printed "Global index removed!" after the unregister — the
    // actual store survived on disk, and once registration stopped implying a
    // global store the message became pure fiction.
    if has_global && !keep_config {
        if let Ok(global_dir) = global_db_dir_for(&canonical_path) {
            let global_db = global_dir.join(".codesearch.db");
            if global_db.exists() {
                println!("\n{}", "Removing global index...".cyan());
                crate::lmdb_registry::close_shared_envs_under(&global_db);
                if let Err(e) = fs::remove_dir_all(&global_db) {
                    eprintln!(
                        "{}",
                        "⚠️ Global store files may be locked by a running codesearch serve."
                            .yellow()
                    );
                    return Err(anyhow::anyhow!("Failed to remove global index: {}", e));
                }
            }
        }
        println!("{}", "✅ Global index removed!".green());
    }

    if forget {
        // The tombstone keys on the ALIAS. An alias argument recorded it at
        // resolve time; a path argument derives it — registered alias first,
        // else the dir name `index add` would assign to this path anyway.
        let alias = resolved_alias
            .or_else(|| {
                crate::db_discovery::repos::ReposConfig::load()
                    .ok()
                    .and_then(|cfg| cfg.alias_for_path(&canonical_path))
                    .map(|a| a.to_string())
            })
            .unwrap_or_else(|| {
                canonical_path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default()
            });
        if alias.is_empty() {
            eprintln!("⚠️ --forget could not determine an alias; nothing tombstoned.");
        } else {
            record_tombstone(&alias);
        }
    }

    Ok(())
}

/// Write a `--forget` tombstone for `alias`, reporting the outcome inline.
fn record_tombstone(alias: &str) {
    match crate::db_discovery::repos::tombstone_alias(alias) {
        Ok(()) => println!(
            "{}",
            format!(
                "🪦 Alias '{}' tombstoned: re-registration via `index add` is refused \
                 until it is cleared with --force.",
                alias
            )
            .bright_red()
        ),
        Err(e) => eprintln!("⚠️ Failed to tombstone '{}': {}", alias, e),
    }
}

/// Show index status — lists all repos registered in repos.json plus any
/// loose local DB in the current directory that is not yet registered.
pub async fn list_index_status() -> Result<()> {
    use crate::db_discovery::repos::ReposConfig;

    println!("{}", "📚 Indexed Repositories".bright_cyan().bold());
    println!("{}", "=".repeat(60));

    let config = ReposConfig::load().unwrap_or_default();

    if config.repos.is_empty() {
        println!("\n  No repositories registered.");
        println!("\n  Register one with:");
        println!("    codesearch index add          # register current directory");
        println!("    codesearch index add <path>   # register a specific path");
    } else {
        let mut entries: Vec<_> = config.repos.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));

        for (alias, project_path) in &entries {
            println!();
            println!("  {}", alias.bright_green());
            let db_path = project_path.join(".codesearch.db");
            print_repo_stats(project_path, &db_path)?;
        }

        println!();
        println!("  {} repositories registered.", entries.len());
    }

    // Show a loose local DB if the user is standing in one that is not registered
    let current_dir = std::env::current_dir()?;
    let current_db = current_dir.join(".codesearch.db");
    let current_alias = config.alias_for_path(&current_dir);

    if current_db.exists() && current_alias.is_none() {
        println!();
        println!("{}", "Local (unregistered):".bright_yellow());
        print_repo_stats(&current_dir, &current_db)?;
        println!("  Register with: codesearch index add");
    }

    Ok(())
}

/// `codesearch index status <alias>`: live indexing progress from the running
/// serve's in-process registry; without a reachable serve, the on-disk
/// totals plus the writer-lock state. Progress exists only while a pass
/// runs, so an absent key is the normal idle answer, not an error.
/// What `index status` should render after consulting the serve.
#[derive(Debug)]
enum IndexStatusAnswer {
    /// Serve answered and knows the alias: render this /status entry.
    Live(serde_json::Value),
    /// Serve unreachable or failed benignly: render on-disk state. The
    /// option is a stderr note explaining why (None for a plain
    /// connection failure — nothing to explain).
    Local(Option<String>),
}

/// Ask the running serve what `index status` should show for `alias`.
/// Decouples the dispatch decisions (serve-first, auth-abort, fallback)
/// from the printing so tests can pin them without stdout capture.
async fn fetch_index_status_answer(alias: &str) -> Result<IndexStatusAnswer> {
    let base_url = crate::cli::serve_base_url();

    // build_serve_client attaches the CODESEARCH_SERVE_API_KEY header when
    // set — a network-bound serve rejects bare clients (issue #132).
    let client =
        build_serve_client(std::time::Duration::from_secs(5)).map_err(|e| anyhow::anyhow!(e))?;
    let resp = client
        .get(format!("{base_url}{}", crate::constants::STATUS_PATH))
        .send()
        .await;

    match resp {
        Ok(resp) if resp.status().is_success() => {
            let body: serde_json::Value = resp
                .json()
                .await
                .map_err(|e| anyhow::anyhow!("serve /status returned invalid JSON: {e}"))?;
            let entry = body
                .get("repos")
                .and_then(|v| v.as_array())
                .and_then(|repos| {
                    repos
                        .iter()
                        .find(|r| r.get("alias").and_then(|a| a.as_str()) == Some(alias))
                });
            match entry {
                Some(entry) => Ok(IndexStatusAnswer::Live(entry.clone())),
                None => anyhow::bail!(
                    "Unknown alias '{alias}' on serve at {base_url} — use `codesearch index list` to see registered repos"
                ),
            }
        }
        Ok(resp) => {
            // A reachable serve that rejects us is NOT a fallback case: the
            // local view would silently hide a running pass.
            if let Some(hint) = auth_failure_hint(resp.status()) {
                return Err(anyhow::anyhow!(hint));
            }
            Ok(IndexStatusAnswer::Local(Some(format!(
                "serve returned {}",
                resp.status()
            ))))
        }
        // Serve down (refused/timeout): the on-disk view is the honest answer.
        Err(_) => Ok(IndexStatusAnswer::Local(None)),
    }
}

pub async fn index_status(alias: &str) -> Result<()> {
    match fetch_index_status_answer(alias).await? {
        IndexStatusAnswer::Live(entry) => print_index_status_entry(alias, &entry),
        IndexStatusAnswer::Local(note) => {
            if let Some(note) = &note {
                eprintln!("{}", format!("⚠️  {note} — showing on-disk state").yellow());
            }
            print_local_index_status(alias, note.as_deref()).await?;
        }
    }
    Ok(())
}

/// The live-indexing counters a /status entry carries, parsed from the
/// untyped JSON. `None` when the entry has no `indexing_progress` key —
/// the normal idle answer.
struct StatusProgress {
    phase: String,
    files_done: u64,
    files_total: u64,
    files_percent: Option<u64>,
    chunks_done: u64,
    elapsed_secs: u64,
}

fn status_progress_fields(entry: &serde_json::Value) -> Option<StatusProgress> {
    let p = entry.get("indexing_progress")?;
    Some(StatusProgress {
        phase: p
            .get("phase")
            .and_then(|v| v.as_str())
            .unwrap_or("indexing")
            .to_string(),
        files_done: p.get("files_done").and_then(|v| v.as_u64()).unwrap_or(0),
        files_total: p.get("files_total").and_then(|v| v.as_u64()).unwrap_or(0),
        files_percent: p.get("files_percent").and_then(|v| v.as_u64()),
        chunks_done: p.get("chunks_done").and_then(|v| v.as_u64()).unwrap_or(0),
        elapsed_secs: p.get("elapsed_secs").and_then(|v| v.as_u64()).unwrap_or(0),
    })
}

/// Render one /status repo entry: live counters while a pass runs, the
/// repo's state label otherwise.
fn print_index_status_entry(alias: &str, entry: &serde_json::Value) {
    let status = entry
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    println!(
        "{}",
        format!("📊 Index status — {alias}").bright_cyan().bold()
    );
    match status_progress_fields(entry) {
        Some(p) => {
            let queued_phase =
                crate::index::progress::phase_name(crate::index::progress::PHASE_QUEUED);
            if p.phase == queued_phase {
                // The pass is registered but parked on the heavy-job gate —
                // the queue state, not an active indexer.
                println!("  Status:     {}", "waiting".bright_yellow());
                println!("  Queue:      waiting for a free indexing slot (CODESEARCH_INDEX_JOBS)");
                println!(
                    "  Queued for: {}",
                    crate::output::format_elapsed_secs(p.elapsed_secs)
                );
                return;
            }
            let files_txt = if p.files_total > 0 {
                format!("{}/{} files", p.files_done, p.files_total)
            } else {
                format!("{} files", p.files_done)
            };
            let pct_txt = p
                .files_percent
                .map(|pct| format!(" ({pct}%)"))
                .unwrap_or_default();
            println!("  Status:     {}", "indexing".bright_yellow());
            println!("  Phase:      {}", p.phase);
            println!("  Files:      {files_txt}{pct_txt}");
            println!("  Embeddings: {} chunks embedded", p.chunks_done);
            println!(
                "  Elapsed:    {}",
                crate::output::format_elapsed_secs(p.elapsed_secs)
            );
        }
        None => {
            println!("  Status:     {status}");
            println!("  No indexing pass running.");
            println!("  Start one with `codesearch index reindex {alias}` and rerun to watch live progress.");
        }
    }
}

/// Serve-less fallback for `index status`: what metadata.json knows plus the
/// writer-lock state. Deliberately opens no LMDB handle — the lock probe is
/// a file-lock try, so this cannot contend with a live writer. `serve_note`
/// explains why the serve path was not taken ("serve returned 503"); None
/// means the serve is simply not running.
async fn print_local_index_status(alias: &str, serve_note: Option<&str>) -> Result<()> {
    let config = crate::db_discovery::repos::ReposConfig::load().unwrap_or_default();
    let Some(project_path) = config.resolve(alias) else {
        anyhow::bail!(
            "Unknown alias '{alias}' — use `codesearch index list` to see registered repos"
        );
    };
    let db_path = project_path.join(crate::constants::DB_DIR_NAME);

    let reason = serve_note.unwrap_or("serve not running");
    println!(
        "{}",
        format!("📊 Index status — {alias} ({reason})")
            .bright_cyan()
            .bold()
    );
    if !db_path.exists() {
        println!("  No index database at {}", db_path.display());
        println!("  Index it with: codesearch index add");
        return Ok(());
    }

    let mut chunks = 0u64;
    let mut files = 0u64;
    let mut model = String::from("unknown");
    if let Ok(content) = std::fs::read_to_string(db_path.join("metadata.json")) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
            model = json
                .get("model_short_name")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            chunks = json
                .get("total_chunks")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            files = json
                .get("total_files")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
        }
    }
    let locked = codesearch_core::index::is_database_locked(&db_path);
    println!("  Chunks:     {chunks}");
    println!("  Files:      {files}");
    println!("  Model:      {model}");
    println!(
        "  Lock:       {}",
        if locked {
            "held (an indexing pass or writer is active)"
        } else {
            "free"
        }
    );
    if serve_note.is_some() {
        println!("  Live progress will reappear once the serve answers normally.");
    } else {
        println!("  Live progress is only visible while `codesearch serve` runs.");
    }
    Ok(())
}
#[allow(dead_code)]
async fn get_db_stats(db_path: &Path) -> Result<DbStats> {
    use crate::vectordb::VectorStore;

    if !db_path.exists() {
        return Ok(DbStats {
            chunk_count: 0,
            size_mb: 0.0,
            bloat_ratio: None,
        });
    }

    // Try to get stats from vector store
    let store = VectorStore::new(db_path, recorded_dimensions(db_path))?;
    let stats = store.stats()?;

    // Calculate database size
    let mut total_size = 0u64;
    for entry in std::fs::read_dir(db_path)? {
        let entry = entry?;
        total_size += entry.metadata()?.len();
    }

    // Calculate bloat ratio from database file size and chunk count
    // Bloat ratio = (total_size / chunk_count) * 100 - indicates storage efficiency
    let bloat_ratio = if stats.total_chunks > 0 {
        Some((total_size as f64 / stats.total_chunks as f64) * 100.0)
    } else {
        None
    };

    Ok(DbStats {
        chunk_count: stats.total_chunks,
        size_mb: total_size as f64 / (1024.0 * 1024.0),
        bloat_ratio: Some(bloat_ratio.unwrap_or(0.0)),
    })
}

#[allow(dead_code)]
struct DbStats {
    chunk_count: usize,
    size_mb: f64,
    bloat_ratio: Option<f64>,
}

/// Run a serve-delegation closure, waiting patiently if serve is reachable but
/// still warming up (e.g. opening LMDB handles for 15+ repos at startup).
///
/// - `Ok(result)` immediately on success.
/// - `Err(ServeDown)` immediately when nothing is listening (fast path preserved).
/// - On `ServeUnresponsive`: print progress and retry up to [`SERVE_WARMUP_RETRIES`]
///   times with [`SERVE_WARMUP_RETRY_SLEEP`] between attempts. Returns
///   `Err(ServeUnresponsive)` only after exhausting the retry budget.
/// - `Err(Failed(_))` propagated immediately.
async fn serve_delegate_with_warmup_wait<F, Fut, T>(
    mut f: F,
) -> std::result::Result<T, DelegateError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<T, DelegateError>>,
{
    match f().await {
        Ok(r) => return Ok(r),
        Err(DelegateError::ServeDown) => return Err(DelegateError::ServeDown),
        Err(DelegateError::Failed(e)) => return Err(DelegateError::Failed(e)),
        Err(DelegateError::ServeUnresponsive) => {
            // First encounter — print a friendly message and start waiting.
            eprintln!(
                "{}",
                "⏳ serve is starting up, waiting for it to become ready...".yellow()
            );
        }
    }

    for attempt in 1..=SERVE_WARMUP_RETRIES {
        tokio::time::sleep(SERVE_WARMUP_RETRY_SLEEP).await;
        match f().await {
            Ok(r) => {
                eprintln!("{}", "✅ serve is ready, delegating...".green());
                return Ok(r);
            }
            Err(DelegateError::ServeDown) => return Err(DelegateError::ServeDown),
            Err(DelegateError::Failed(e)) => return Err(DelegateError::Failed(e)),
            Err(DelegateError::ServeUnresponsive) => {
                eprintln!(
                    "{}",
                    format!("⏳ still warming up ({attempt}/{SERVE_WARMUP_RETRIES})...").yellow()
                );
            }
        }
    }

    Err(DelegateError::ServeUnresponsive)
}

/// Outcome of probing the serve `/health` endpoint.
enum ServeProbe {
    /// Serve answered — safe to delegate.
    Up,
    /// Nothing is listening (connection refused / cannot connect). Serve is not
    /// running, so local indexing is appropriate. Detected immediately — the
    /// HTTP timeout never elapses for a refused connection, so the common
    /// "no serve → index locally" path stays fast.
    Down,
    /// A socket is listening but did not answer in time (serve is busy, e.g.
    /// warming up many repos at startup). Callers MUST NOT create a local
    /// duplicate index in this case — that is the bug this distinction prevents.
    Unresponsive,
}

/// Why delegation to a running serve did not complete.
pub(crate) enum DelegateError {
    /// Serve is not running. Local indexing is the right fallback.
    ServeDown,
    /// Serve is running but did not respond to `/health` in time (busy/warming).
    /// Callers must surface this loudly and must NOT create a local duplicate.
    ServeUnresponsive,
    /// Serve responded but a later delegation step failed.
    Failed(String),
}

impl From<String> for DelegateError {
    fn from(s: String) -> Self {
        DelegateError::Failed(s)
    }
}

impl std::fmt::Display for DelegateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DelegateError::ServeDown => write!(f, "serve is not running"),
            DelegateError::ServeUnresponsive => {
                write!(f, "serve is running but did not respond in time (busy)")
            }
            DelegateError::Failed(reason) => write!(f, "{}", reason),
        }
    }
}

/// How many times to retry the serve `/health` probe on *timeout* (serve is
/// listening but busy, e.g. warming up repos at startup). Connection-refused is
/// never retried, so the "no serve → index locally" path stays fast.
const SERVE_HEALTH_RETRIES: u32 = 3;

/// When serve is reachable but still warming up, how many times to retry the
/// full delegation before giving up. Each iteration waits SERVE_WARMUP_RETRY_SLEEP
/// then probes health + attempts delegation again.
/// Budget: ~6 × (14s probe + 8s sleep) ≈ 2 min — covers a 15-repo warmup.
const SERVE_WARMUP_RETRIES: u32 = 6;
/// Sleep between warmup retries. Long enough for serve to finish warming one repo.
const SERVE_WARMUP_RETRY_SLEEP: std::time::Duration = std::time::Duration::from_secs(8);
/// Sleep between serve `/health` timeout retries.
const SERVE_HEALTH_RETRY_SLEEP: std::time::Duration = std::time::Duration::from_millis(600);

/// Build a `reqwest::Client` configured for talking to a running `codesearch serve`
/// instance.
///
/// If `CODESEARCH_SERVE_API_KEY` is set in the environment (and non-empty), the
/// key is attached as `Authorization: Bearer <key>` to *every* request the client
/// makes. This is required:
/// - when serve is bound to a non-localhost address (the `require_auth_for_network`
///   middleware guards ALL endpoints, including `/health`), and
/// - for management endpoints (`POST /repos`, `DELETE /repos/{alias}`,
///   `POST /repos/{alias}/reindex`, `POST /reload`) when serve is bound to
///   localhost with the key set.
///
/// Without this, delegation to a network-bound serve returns 401 and falls back
/// to local indexing, risking LMDB file-lock conflicts. See issue #132.
fn build_serve_client(
    timeout: std::time::Duration,
) -> std::result::Result<reqwest::Client, String> {
    let key = std::env::var(crate::constants::SERVE_API_KEY_ENV)
        .ok()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty());
    codesearch_core::federation::build_serve_client_with_key(timeout, key.as_deref())
}

/// When the server returns 401, produce a friendly, actionable error pointing at
/// the missing client-side API key instead of a bare "401 Unauthorized". Returns
/// `None` for any other status so callers can format their own error.
fn auth_failure_hint(status: reqwest::StatusCode) -> Option<String> {
    if status == reqwest::StatusCode::UNAUTHORIZED {
        Some(format!(
            "serve returned 401 Unauthorized. The server requires an API key — \
             set the {} environment variable on the client to the same value as the server.",
            crate::constants::SERVE_API_KEY_ENV
        ))
    } else {
        None
    }
}

/// Probe serve `/health`, distinguishing "not running" from "busy".
///
/// A *connection refused* (or any non-timeout connect error) returns
/// [`ServeProbe::Down`] immediately, so the common "no serve → index locally"
/// path is not slowed down. Only a *timeout* — a socket is listening but slow,
/// which is what happens while serve warms up many repos — triggers a small,
/// bounded set of retries before returning [`ServeProbe::Unresponsive`].
async fn probe_serve_health(
    client: &reqwest::Client,
    base_url: &str,
    max_timeout_retries: u32,
    retry_sleep: std::time::Duration,
) -> ServeProbe {
    let url = format!("{}/health", base_url);
    let mut attempt: u32 = 0;
    loop {
        match client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => return ServeProbe::Up,
            // A socket answered (even non-2xx) — serve is up and reachable.
            Ok(_) => return ServeProbe::Up,
            Err(e) if e.is_timeout() => {
                if attempt >= max_timeout_retries {
                    return ServeProbe::Unresponsive;
                }
                attempt += 1;
                tokio::time::sleep(retry_sleep).await;
            }
            // Connection refused / cannot connect → nothing is listening.
            Err(_) => return ServeProbe::Down,
        }
    }
}

/// Try to delegate a reindex to a running serve instance.
///
/// Returns `Ok((alias, project_path))` if the serve accepted the reindex request.
/// Returns `Err(reason)` with a human-readable reason if delegation failed.
async fn try_delegate_reindex_to_serve(
    path: &Option<PathBuf>,
    force: bool,
) -> std::result::Result<(String, PathBuf), DelegateError> {
    use crate::constants::{resolve_serve_host, DEFAULT_SERVE_PORT, SERVE_PORT_ENV};

    let port: u16 = std::env::var(SERVE_PORT_ENV)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_SERVE_PORT);
    let host = resolve_serve_host();

    let base_url = format!("http://{}:{}", host, port);

    // 1. Health check — is serve running (and responsive)?
    // build_serve_client() attaches the CODESEARCH_SERVE_API_KEY header (if set)
    // so the health probe and all subsequent POSTs authenticate to a network-bound
    // serve. See issue #132.
    let client = build_serve_client(std::time::Duration::from_secs(3))?;

    match probe_serve_health(
        &client,
        &base_url,
        SERVE_HEALTH_RETRIES,
        SERVE_HEALTH_RETRY_SLEEP,
    )
    .await
    {
        ServeProbe::Up => {}
        ServeProbe::Down => return Err(DelegateError::ServeDown),
        ServeProbe::Unresponsive => return Err(DelegateError::ServeUnresponsive),
    }

    // 2. Resolve the project path to an alias by loading repos config
    let raw_project_path = path
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    // Canonicalize and strip UNC prefix (\\?\) for reliable path operations.
    // normalize_user_path on the fallback handles caller-supplied MSYS POSIX
    // paths (`/c/...` → `C:/...`) even when canonicalize fails (path doesn't
    // exist yet) — same defect class as register(), see AGENTS.md.
    let project_path = safe_canonicalize(&raw_project_path)
        .unwrap_or_else(|_| crate::cache::normalize_user_path(&raw_project_path));

    let config = crate::db_discovery::repos::ReposConfig::load()
        .map_err(|e| format!("cannot load repos.json: {}", e))?;

    /// Normalize a path for alias comparison: canonicalize (resolves symlinks,
    /// relative components), then normalize via `cache::normalize_path` (strips
    /// Windows UNC prefix, converts backslashes) and lowercases for case-insensitive match.
    fn normalize_for_cmp(p: &std::path::Path) -> String {
        // Same translate-on-fallback discipline as the outer call site and the
        // twin closure in try_delegate_rm_to_serve — see stage-1/stage-2.
        let canonical =
            safe_canonicalize(p).unwrap_or_else(|_| crate::cache::normalize_user_path(p));
        crate::cache::normalize_path(&canonical).to_lowercase()
    }

    let project_norm = normalize_for_cmp(&project_path);

    // Find the alias for this path
    let alias = config
        .repos
        .iter()
        .find(|(_, p)| normalize_for_cmp(p) == project_norm)
        .map(|(a, _)| a.clone())
        .unwrap_or_else(|| {
            // Fallback: use the directory name as alias
            tracing::debug!(
                "try_delegate_reindex: path '{}' not found in repos.json, using dir name as alias",
                project_norm
            );
            project_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_string()
        });

    // 3. POST /repos/{alias}/reindex[?force=true]
    let url = if force {
        format!("{}/repos/{}/reindex?force=true", base_url, alias)
    } else {
        format!("{}/repos/{}/reindex", base_url, alias)
    };
    let reindex_resp = client
        .post(&url)
        .send()
        .await
        .map_err(|e| format!("reindex POST failed: {}", e))?;

    if reindex_resp.status().is_success() {
        return Ok((alias, project_path));
    }

    let status = reindex_resp.status();
    let body = reindex_resp.text().await.unwrap_or_default();

    // 401 means the client is missing the API key the server requires. Surface a
    // friendly hint rather than falling through to the 404/500 recovery paths
    // (those would also 401 on the auto-register POST). See issue #132.
    if let Some(hint) = auth_failure_hint(status) {
        return Err(DelegateError::Failed(hint));
    }

    // If 404, the alias is unknown to serve — auto-register via POST /repos, then retry reindex.
    if status == reqwest::StatusCode::NOT_FOUND {
        tracing::info!(
            "alias '{}' not known to serve (404), auto-registering via POST /repos",
            alias
        );

        // Register the repo with serve
        let mut add_body = serde_json::json!({
            "path": project_path,
            "global": false,
        });
        // Use the resolved alias so the reindex retry targets the same name
        add_body["alias"] = serde_json::Value::String(alias.clone());

        let add_resp = client
            .post(format!("{}/repos", base_url))
            .json(&add_body)
            .send()
            .await
            .map_err(|e| format!("auto-register POST /repos failed: {}", e))?;

        if !add_resp.status().is_success() {
            let add_status = add_resp.status();
            let add_text = add_resp.text().await.unwrap_or_default();
            if let Some(hint) = auth_failure_hint(add_status) {
                return Err(DelegateError::Failed(hint));
            }
            return Err(DelegateError::Failed(format!(
                "auto-register returned {} for alias '{}': {}",
                add_status, alias, add_text
            )));
        }

        // Auto-register returns 202 Accepted — indexing runs in background.
        // No need to retry the reindex; the database will be created by the
        // spawned background task.
        tracing::info!(
            "auto-register accepted for alias '{}', indexing in background",
            alias
        );
        Ok((alias, project_path))
    } else if status == reqwest::StatusCode::INTERNAL_SERVER_ERROR
        && body.contains("Database not found")
    {
        // Serve knows the alias but its database was deleted externally (e.g. the
        // previous serve run was killed mid-index and the DB never fully formed).
        // Treat this the same as 404: auto-register so serve creates the DB fresh.
        tracing::info!(
            "alias '{}' has no database on serve (500 Database not found), \
             auto-registering via POST /repos to recreate",
            alias
        );

        let mut add_body = serde_json::json!({
            "path": project_path,
            "global": false,
        });
        add_body["alias"] = serde_json::Value::String(alias.clone());

        let add_resp = client
            .post(format!("{}/repos", base_url))
            .json(&add_body)
            .send()
            .await
            .map_err(|e| format!("auto-register POST /repos failed: {}", e))?;

        if !add_resp.status().is_success() {
            let add_status = add_resp.status();
            let add_text = add_resp.text().await.unwrap_or_default();

            // 409 means serve already has this alias registered (the alias is in
            // repos.json) but the DB directory is missing. POST /repos correctly
            // rejects the duplicate registration. The right recovery is a force
            // reindex, which uses allow_create=true and re-creates the DB.
            if add_status == reqwest::StatusCode::CONFLICT {
                tracing::info!(
                    "alias '{}' already registered on serve (409), retrying as force reindex \
                     to recreate missing database",
                    alias
                );
                let force_url = format!("{}/repos/{}/reindex?force=true", base_url, alias);
                let force_resp = client
                    .post(&force_url)
                    .send()
                    .await
                    .map_err(|e| format!("force reindex POST failed: {}", e))?;
                if force_resp.status().is_success() {
                    tracing::info!(
                        "force reindex accepted for '{}', DB will be recreated in background",
                        alias
                    );
                    return Ok((alias, project_path));
                }
                let force_status = force_resp.status();
                let force_text = force_resp.text().await.unwrap_or_default();
                if let Some(hint) = auth_failure_hint(force_status) {
                    return Err(DelegateError::Failed(hint));
                }
                return Err(DelegateError::Failed(format!(
                    "force reindex returned {} for alias '{}': {}",
                    force_status, alias, force_text
                )));
            }

            if let Some(hint) = auth_failure_hint(add_status) {
                return Err(DelegateError::Failed(hint));
            }
            return Err(DelegateError::Failed(format!(
                "auto-register returned {} for alias '{}': {}",
                add_status, alias, add_text
            )));
        }

        tracing::info!(
            "auto-register accepted for alias '{}' (DB recreate), indexing in background",
            alias
        );
        Ok((alias, project_path))
    } else {
        Err(DelegateError::Failed(format!(
            "serve returned {} for alias '{}': {}",
            status, alias, body
        )))
    }
}

/// Try to delegate `index add` to a running serve instance.
///
/// Returns `Ok((alias, project_path))` if the serve accepted the add request.
/// Returns `Err(reason)` with a human-readable reason if delegation failed
/// (e.g. serve not running, conflict).
pub(crate) async fn try_delegate_add_to_serve(
    path: &Option<PathBuf>,
    alias: &Option<String>,
    global: bool,
    model: &Option<EmbeddingModel>,
    force: bool,
) -> std::result::Result<(String, PathBuf), DelegateError> {
    use crate::constants::{resolve_serve_host, DEFAULT_SERVE_PORT, SERVE_PORT_ENV};

    let port: u16 = std::env::var(SERVE_PORT_ENV)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_SERVE_PORT);
    let host = resolve_serve_host();

    let base_url = format!("http://{}:{}", host, port);

    // 1. Health check — is serve running (and responsive)?
    // build_serve_client() attaches the CODESEARCH_SERVE_API_KEY header (if set)
    // so the health probe and the POST /repos authenticate to a network-bound
    // serve. See issue #132.
    let client = build_serve_client(std::time::Duration::from_secs(3))?;

    match probe_serve_health(
        &client,
        &base_url,
        SERVE_HEALTH_RETRIES,
        SERVE_HEALTH_RETRY_SLEEP,
    )
    .await
    {
        ServeProbe::Up => {}
        ServeProbe::Down => return Err(DelegateError::ServeDown),
        ServeProbe::Unresponsive => return Err(DelegateError::ServeUnresponsive),
    }

    // 2. Resolve path
    let raw_project_path = path
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    // normalize_user_path on the fallback: caller-supplied MSYS POSIX paths
    // (`/c/...` → `C:/...`) must not leak to the serve POST body.
    let project_path = safe_canonicalize(&raw_project_path)
        .unwrap_or_else(|_| crate::cache::normalize_user_path(&raw_project_path));

    // 3. Build request body
    let mut body = serde_json::json!({
        "path": project_path,
        "global": global,
    });
    if let Some(a) = alias {
        body["alias"] = serde_json::Value::String(a.clone());
    }
    if let Some(m) = model {
        body["model"] = serde_json::Value::String(m.short_name().to_string());
    }
    if force {
        body["force"] = serde_json::Value::Bool(true);
    }

    // 4. POST /repos
    let add_resp = client
        .post(format!("{}/repos", base_url))
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("add POST failed: {}", e))?;

    if add_resp.status().is_success() {
        let resp_body: serde_json::Value = add_resp.json().await.unwrap_or_default();
        let assigned_alias = resp_body["alias"]
            .as_str()
            .unwrap_or_else(|| {
                project_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown")
            })
            .to_string();
        Ok((assigned_alias, project_path))
    } else {
        let status = add_resp.status();
        let text = add_resp.text().await.unwrap_or_default();
        // Surface a friendly hint on 401. See issue #132.
        if let Some(hint) = auth_failure_hint(status) {
            return Err(DelegateError::Failed(hint));
        }
        Err(DelegateError::Failed(format!(
            "serve returned {}: {}",
            status, text
        )))
    }
}

/// The outcome a running serve instance reported for a delegated `index rm`
/// — the parsed `DELETE /repos/{alias}` success payload.
///
/// `db_deleted == false` means the repo is functionally removed (FSW stopped,
/// evicted from memory, unregistered from repos.json) but the database
/// directory is still on disk: serve's lock-class retry budget was exhausted
/// by a transient `Arc<SharedStores>` holder. Callers must report that
/// honestly instead of claiming the files were deleted (BUG2 class).
pub(crate) struct ServeRemoval {
    pub(crate) alias: String,
    pub(crate) project_path: PathBuf,
    pub(crate) db_deleted: bool,
    pub(crate) db_delete_error: Option<String>,
}

/// Try to delegate `index rm` to a running serve instance.
///
/// Returns `Ok(removed)` — including serve's honest DB-delete outcome — if
/// the serve accepted the remove request.
/// Returns `Err(reason)` with a human-readable reason if delegation failed.
pub(crate) async fn try_delegate_rm_to_serve(
    path: &Option<PathBuf>,
    keep_config: bool,
) -> std::result::Result<ServeRemoval, String> {
    use crate::constants::{resolve_serve_host, DEFAULT_SERVE_PORT, SERVE_PORT_ENV};

    let port: u16 = std::env::var(SERVE_PORT_ENV)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_SERVE_PORT);
    let host = resolve_serve_host();

    let base_url = format!("http://{}:{}", host, port);

    // 1. Health check
    // build_serve_client() attaches the CODESEARCH_SERVE_API_KEY header (if set)
    // so the health probe and the DELETE authenticate to a network-bound serve.
    // See issue #132.
    let client = build_serve_client(std::time::Duration::from_secs(3))?;

    let health_resp = client
        .get(format!("{}/health", base_url))
        .send()
        .await
        .map_err(|e| {
            format!(
                "serve not reachable at {} ({}). Is 'codesearch serve' running?",
                base_url, e
            )
        })?;

    if !health_resp.status().is_success() {
        // Surface a friendly hint on 401 so users know to set the API key.
        if let Some(hint) = auth_failure_hint(health_resp.status()) {
            return Err(hint);
        }
        return Err(format!(
            "serve health check returned {}",
            health_resp.status()
        ));
    }

    // 2. Resolve the project path to an alias
    let raw_project_path = path
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    // normalize_user_path on the fallback: same defect-class fix as register().
    let project_path = safe_canonicalize(&raw_project_path)
        .unwrap_or_else(|_| crate::cache::normalize_user_path(&raw_project_path));

    fn normalize_for_cmp(p: &std::path::Path) -> String {
        // Same translate-on-fallback discipline as the outer call site.
        let canonical =
            safe_canonicalize(p).unwrap_or_else(|_| crate::cache::normalize_user_path(p));
        crate::cache::normalize_path(&canonical).to_lowercase()
    }

    let project_norm = normalize_for_cmp(&project_path);
    let config = crate::db_discovery::repos::ReposConfig::load()
        .map_err(|e| format!("cannot load repos.json: {}", e))?;

    let alias = config
        .repos
        .iter()
        .find(|(_, p)| normalize_for_cmp(p) == project_norm)
        .map(|(a, _)| a.clone())
        .ok_or_else(|| format!("path '{}' not found in repos.json", project_path.display()))?;

    // 3. DELETE /repos/{alias}
    //
    // The DELETE needs its OWN client with a timeout that covers serve's
    // legitimate worst-case removal time: `remove_repo` can spend up to
    // BG_TASK_COOPERATIVE_TIMEOUT_SECS per cooperative join (FSW + index
    // task) plus the full DB_DELETE_RETRY_BUDGET_SECS lock-class retry
    // window while transient holders release. Reusing the 3 s health-probe
    // client here fired the CLI's own timeout MID-REMOVAL, surfaced as
    // "delete failed: operation timed out", and fell through to the local
    // path — whose delete then failed on the files serve was still tearing
    // down. That made "stop serve and re-run" the only working flow, which
    // is exactly what todo #48 Layer 2 removes. The health probe KEEPS the
    // short timeout: it must classify Down/Unresponsive quickly.
    let delete_client = build_serve_client(std::time::Duration::from_secs(
        crate::constants::DB_DELETE_RETRY_BUDGET_SECS
            + 2 * crate::constants::BG_TASK_COOPERATIVE_TIMEOUT_SECS
            + crate::constants::RM_DELEGATE_DELETE_MARGIN_SECS,
    ))?;
    let delete_resp = delete_client
        .delete(format!(
            "{}/repos/{}{}",
            base_url,
            alias,
            if keep_config { "?keep_config=true" } else { "" }
        ))
        .send()
        .await
        .map_err(|e| format!("delete failed: {}", e))?;

    if delete_resp.status().is_success() {
        // BUG2-class honesty: a 200 from `remove_repo_handler` is NOT a
        // guarantee the DB files are gone — serve reports the real outcome in
        // the body (`db_deleted` / `db_delete_error`) because a transient
        // Arc<SharedStores> holder can outlast its lock-class retry budget.
        // Parse and carry it; returning only `(alias, path)` flattened that
        // to plain success and the CLI printed "DB deleted." for files that
        // were still on disk.
        let body = delete_resp.text().await.unwrap_or_default();
        let payload: serde_json::Value =
            serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
        // Pre-BUG2 serves have no `db_deleted` field and only ever answered
        // "removed" — defaulting to true keeps their behavior unchanged
        // instead of fabricating a failure they did not report.
        let db_deleted = payload
            .get("db_deleted")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let db_delete_error = payload
            .get("db_delete_error")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        Ok(ServeRemoval {
            alias,
            project_path,
            db_deleted,
            db_delete_error,
        })
    } else {
        let status = delete_resp.status();
        let text = delete_resp.text().await.unwrap_or_default();
        // Surface a friendly hint on 401. See issue #132.
        if let Some(hint) = auth_failure_hint(status) {
            return Err(hint);
        }
        Err(format!(
            "serve returned {} for alias '{}': {}",
            status, alias, text
        ))
    }
}

#[cfg(test)]
mod serve_probe_tests {
    use super::{auth_failure_hint, probe_serve_health, ServeProbe};
    use codesearch_core::federation::build_serve_client_with_key;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Spawn a minimal HTTP server exposing `/health`. If `delay` is set, the
    /// handler sleeps that long before answering (to simulate a busy serve).
    async fn spawn_health_server(delay: Option<Duration>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/health",
            axum::routing::get(move || async move {
                if let Some(d) = delay {
                    tokio::time::sleep(d).await;
                }
                "ok"
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        // Give the accept loop a moment to start.
        tokio::time::sleep(Duration::from_millis(50)).await;
        format!("http://{}", addr)
    }

    fn client(timeout: Duration) -> reqwest::Client {
        reqwest::Client::builder().timeout(timeout).build().unwrap()
    }

    /// A responsive `/health` → `Up` (delegation proceeds normally).
    #[tokio::test]
    async fn probe_reports_up_when_health_responds() {
        let base = spawn_health_server(None).await;
        let c = client(Duration::from_secs(2));
        assert!(
            matches!(
                probe_serve_health(&c, &base, 3, Duration::from_millis(10)).await,
                ServeProbe::Up
            ),
            "responsive /health must be Up"
        );
    }

    /// A socket that listens but never answers in time must be `Unresponsive`,
    /// NOT `Down` — this is the core of the fix: the caller treats `Unresponsive`
    /// as "serve is up but busy" and refuses to create a local duplicate index,
    /// instead of silently indexing locally. This is exactly the warmup scenario
    /// that produced a duplicate index.
    ///
    /// (The `Down` branch — a *non-timeout* connect error such as connection
    /// refused → `Down`, fast, no retries — is intentionally not unit-tested:
    /// reliably producing a "refused" socket is OS-dependent. On this Windows
    /// host a just-closed loopback port and the reserved port `:1` both *hang*
    /// instead of refusing, which would make such a test flaky.)
    #[tokio::test]
    async fn probe_reports_unresponsive_when_listening_but_slow() {
        let base = spawn_health_server(Some(Duration::from_secs(30))).await;
        // Tiny per-request timeout so each attempt times out quickly.
        let c = client(Duration::from_millis(150));
        assert!(
            matches!(
                probe_serve_health(&c, &base, 2, Duration::from_millis(10)).await,
                ServeProbe::Unresponsive
            ),
            "listening-but-slow serve must be Unresponsive, not Down"
        );
    }

    // ---- auth_failure_hint (issue #132) -------------------------------------

    /// 401 must produce a friendly hint that names the env var, so users know
    /// *what* to set instead of seeing a bare "401 Unauthorized".
    #[test]
    fn auth_failure_hint_for_401_names_env_var() {
        let hint =
            auth_failure_hint(reqwest::StatusCode::UNAUTHORIZED).expect("401 must yield a hint");
        assert!(
            hint.contains("401"),
            "hint should mention the status: {hint}"
        );
        assert!(
            hint.contains(crate::constants::SERVE_API_KEY_ENV),
            "hint should name the env var so users know what to set: {hint}"
        );
    }

    /// Any non-401 status returns `None` so callers format their own error.
    #[test]
    fn auth_failure_hint_none_for_other_statuses() {
        for status in [
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::NOT_FOUND,
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            reqwest::StatusCode::OK,
        ] {
            assert!(
                auth_failure_hint(status).is_none(),
                "{status} must NOT trigger the auth-failure hint"
            );
        }
    }

    // ---- build_serve_client_with_key (issue #132) ---------------------------

    /// Headers the echo server saw on `/health`.
    #[derive(Clone, Default)]
    struct SeenHeaders {
        auth: Option<String>,
        client: Option<String>,
    }

    /// Spawn a server that records the `Authorization` and
    /// `X-Codesearch-Client` headers it receives on `/health` into the shared
    /// slot. Returns `(base_url, captured)`.
    async fn spawn_auth_echo_server() -> (String, Arc<Mutex<SeenHeaders>>) {
        let captured: Arc<Mutex<SeenHeaders>> = Arc::new(Mutex::new(SeenHeaders::default()));
        let captured_clone = captured.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/health",
            axum::routing::get(move |headers: axum::http::HeaderMap| async move {
                let mut seen = captured_clone.lock().unwrap();
                if let Some(v) = headers.get(reqwest::header::AUTHORIZATION) {
                    if let Ok(s) = v.to_str() {
                        seen.auth = Some(s.to_string());
                    }
                }
                if let Some(v) = headers.get(crate::constants::CLIENT_HEADER) {
                    if let Ok(s) = v.to_str() {
                        seen.client = Some(s.to_string());
                    }
                }
                "ok"
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        (format!("http://{}", addr), captured)
    }

    /// When a key is supplied, the client must send `Authorization: Bearer <key>`
    /// on every request — this is the core of the issue #132 fix.
    #[tokio::test]
    async fn build_serve_client_with_key_attaches_bearer_header() {
        let (base, captured) = spawn_auth_echo_server().await;
        let c = build_serve_client_with_key(Duration::from_secs(2), Some("hunter2"))
            .expect("client with valid key must build");

        // Send a GET — the client's default header must be applied automatically.
        c.get(format!("{base}/health"))
            .send()
            .await
            .expect("request must reach the server")
            .error_for_status()
            .expect("server must return 200");

        let seen = captured.lock().unwrap().clone();
        assert_eq!(
            seen.auth.as_deref(),
            Some("Bearer hunter2"),
            "client built with a key must send Authorization: Bearer <key>"
        );
        let client = seen.client.as_deref().unwrap_or("");
        assert!(
            client.starts_with("cli pid=") && client.contains("exe="),
            "client built with a key must identify itself via X-Codesearch-Client, got: {client:?}"
        );
    }

    /// When no key is supplied (`None`), the client must NOT send any
    /// Authorization header — it should behave like a plain client.
    #[tokio::test]
    async fn build_serve_client_without_key_sends_no_auth_header() {
        let (base, captured) = spawn_auth_echo_server().await;
        let c = build_serve_client_with_key(Duration::from_secs(2), None)
            .expect("client without key must build");

        c.get(format!("{base}/health"))
            .send()
            .await
            .expect("request must reach the server")
            .error_for_status()
            .expect("server must return 200");

        let seen = captured.lock().unwrap().clone();
        assert!(
            seen.auth.is_none(),
            "client built without a key must NOT send an Authorization header, got: {:?}",
            seen.auth
        );
        let client = seen.client.as_deref().unwrap_or("");
        assert!(
            client.starts_with("cli pid=") && client.contains("exe="),
            "client built WITHOUT a key must still identify itself via X-Codesearch-Client (the keyless local-dev serve is where the audit trail matters most), got: {client:?}"
        );
    }

    /// The inner builder treats any `Some(key)` literally — it does NOT trim or
    /// filter empties. That filtering is the responsibility of the outer
    /// `build_serve_client` (which reads the env var, `.trim()`s, and filters
    /// empties before calling this function). This test pins that contract so a
    /// future refactor doesn't silently move the filtering into the wrong layer.
    #[tokio::test]
    async fn inner_builder_attaches_header_for_any_some_value() {
        let (base, captured) = spawn_auth_echo_server().await;
        let c = build_serve_client_with_key(Duration::from_secs(2), Some("any-value"))
            .expect("Some value must build");
        c.get(format!("{base}/health"))
            .send()
            .await
            .expect("request must reach the server")
            .error_for_status()
            .expect("server must return 200");
        let seen = captured.lock().unwrap().clone();
        assert_eq!(
            seen.auth.as_deref(),
            Some("Bearer any-value"),
            "inner builder attaches Bearer <key> verbatim; trimming is the caller's job"
        );
    }

    /// A key containing characters invalid in a header value (control chars,
    /// CR/LF) must fail fast with a message naming the env var, rather than
    /// panicking or silently dropping the header.
    #[test]
    fn build_serve_client_with_invalid_key_fails_with_env_var_name() {
        // CR/LF is rejected by HeaderValue::from_str (header injection guard).
        let err = build_serve_client_with_key(Duration::from_secs(2), Some("bad\r\nkey"))
            .expect_err("invalid header chars must produce an error");
        assert!(
            err.contains(crate::constants::SERVE_API_KEY_ENV),
            "error should name the env var so the user knows which var to fix: {err}"
        );
    }
}

#[cfg(test)]
mod index_quality_tests {
    use super::ensure_hnsw_index_if_needed;
    use crate::chunker::{Chunk, ChunkKind};
    use crate::embed::EmbeddedChunk;
    use crate::vectordb::VectorStore;
    use tempfile::tempdir;

    /// Helper: create a minimal EmbeddedChunk with `dims`-dimensional embedding.
    fn fake_chunk(path: &str, dims: usize) -> EmbeddedChunk {
        EmbeddedChunk::new(
            Chunk::new(
                "fn dummy() {}".to_string(),
                0,
                1,
                ChunkKind::Function,
                path.to_string(),
            ),
            vec![1.0_f32 / (dims as f32).sqrt(); dims],
        )
    }

    /// `ensure_hnsw_index_if_needed` returns `true` and leaves the DB indexed
    /// when there are chunks but the HNSW index was never built (simulates a
    /// prior cancellation that finished inserting chunks but never called
    /// `build_index`).
    #[test]
    fn rebuilds_unindexed_db_with_chunks() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        const DIMS: usize = 4;

        // Insert a chunk without calling build_index — simulate cancelled run.
        {
            let mut vs = VectorStore::new(&db_path, DIMS).unwrap();
            vs.insert_chunks(vec![fake_chunk("foo.rs", DIMS)]).unwrap();
            // Deliberately do NOT call vs.build_index()
            let s = vs.stats().unwrap();
            assert!(s.total_chunks > 0, "precondition: DB has chunks");
            assert!(!s.indexed, "precondition: index not yet built");
        }

        // Safety-net must detect and rebuild the index.
        let rebuilt = ensure_hnsw_index_if_needed(&db_path, DIMS)
            .expect("ensure_hnsw_index_if_needed should not error");
        assert!(
            rebuilt,
            "expected the function to report it rebuilt the index"
        );

        // Verify: DB is now indexed.
        let vs = VectorStore::new(&db_path, DIMS).unwrap();
        assert!(
            vs.is_indexed(),
            "VectorStore must be indexed after ensure_hnsw_index_if_needed"
        );
    }

    /// `ensure_hnsw_index_if_needed` returns `false` (no rebuild) when the DB
    /// is already indexed — repeated calls must be idempotent.
    #[test]
    fn no_rebuild_when_already_indexed() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        const DIMS: usize = 4;

        {
            let mut vs = VectorStore::new(&db_path, DIMS).unwrap();
            vs.insert_chunks(vec![fake_chunk("bar.rs", DIMS)]).unwrap();
            vs.build_index().unwrap();
            assert!(vs.is_indexed(), "precondition: already indexed");
        }

        let rebuilt = ensure_hnsw_index_if_needed(&db_path, DIMS)
            .expect("should succeed on already-indexed DB");
        assert!(
            !rebuilt,
            "should not report a rebuild on an already-indexed DB"
        );
    }

    /// `ensure_hnsw_index_if_needed` returns `false` (no rebuild) for an empty
    /// DB (no chunks, nothing to index).
    #[test]
    fn no_rebuild_for_empty_db() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        const DIMS: usize = 4;

        // Empty DB — no chunks inserted.
        {
            let _vs = VectorStore::new(&db_path, DIMS).unwrap();
        }

        let rebuilt =
            ensure_hnsw_index_if_needed(&db_path, DIMS).expect("should succeed on empty DB");
        assert!(!rebuilt, "empty DB needs no rebuild");
    }
}

/// Regression tests for `remove_from_index`'s operation ORDER (todo #48).
///
/// The bug: repos.json was unregistered BEFORE the database files were
/// deleted. When the delete failed — typically LMDB files locked by a serve
/// instance the delegation probe could not see — the command errored out
/// with the config entry already gone: the registry claimed the repo no
/// longer existed while its still-locked database sat on disk. The fix
/// deletes the files first and only mutates repos.json on success, so a
/// failed delete leaves the config untouched and the same command can be
/// retried after stopping the locking process.
#[cfg(test)]
mod remove_order_tests {
    use super::remove_from_index;
    use crate::db_discovery::repos::ReposConfig;
    use crate::index::add_to_index;
    use crate::testing::EnvRestore;
    use serial_test::serial;
    use std::path::{Path, PathBuf};

    // Every test in this module is `#[serial]`: they mutate the
    // process-global CODESEARCH_REPOS_CONFIG (the same var the doctor
    // tests read) and CODESEARCH_SERVE_PORT. The EnvRestore guard returned
    // by seed_repos_config snapshots and restores both on drop, so even a
    // panicking assertion cannot leak a stale value into a later test.

    /// Create a project dir and return its CANONICAL path. Everything in
    /// these tests (db path, registered path, assertions) must use the
    /// canonical form — `ReposConfig::register` canonicalizes before
    /// storing, and on Windows CI the temp root sits under an 8.3 short
    /// name (`RUNNER~1`) that only `canonicalize` resolves (the same trap
    /// the MSYS regression tests hit in PR #197).
    fn make_proj(tmp: &std::path::Path, name: &str) -> PathBuf {
        let raw = tmp.join(name);
        std::fs::create_dir(&raw).unwrap();
        crate::cache::safe_canonicalize(&raw).unwrap()
    }

    /// Bind an ephemeral listener whose connections are accepted and closed
    /// immediately (TCP RST). Pointing CODESEARCH_SERVE_PORT here makes the
    /// delegation health probe inside `remove_from_index` fail FAST and
    /// hermetically: the reset surfaces as a non-timeout connect error, which
    /// the probe classifies as `ServeProbe::Down` on the first attempt.
    /// Without this the probe would either reach a REAL serve on the default
    /// port (live DELETE /repos/<alias> against the developer's registry —
    /// observed during review) or, on an unused port, hit the Windows
    /// loopback hang: 3 retries x 3s client timeout of dead air per
    /// delegating test.
    async fn spawn_reset_server() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                if listener.accept().await.is_err() {
                    break;
                }
                // The accepted TcpStream drops at the end of this arm ->
                // immediate close -> RST to the probing client.
            }
        });
        port
    }

    /// Seed an isolated repos.json with `proj` registered, and isolate both
    /// env vars the remove path reads (config path + serve port). The
    /// returned guard restores the previous values when the test ends.
    fn seed_repos_config(
        tmp: &std::path::Path,
        proj: &std::path::Path,
        serve_port: u16,
    ) -> EnvRestore {
        let cfg_path = tmp.join("repos.json");
        // Env vars FIRST, then save: `ReposConfig::save()` resolves its
        // destination the same way `load()` does (env override, else the
        // global default). Saving before the override is set writes the
        // seed into the developer's REAL ~/.codesearch/repos.json — which
        // is exactly how this test once destroyed a registry during
        // development. The canary below pins that invariant.
        //
        // SERVE_HOST_ENV is pinned too: `try_delegate_rm_to_serve` resolves
        // the probe host via `resolve_serve_host()` — a machine with the var
        // set would send the delegation somewhere other than the 127.0.0.1
        // listener these tests bind (same trap the serve e2e test documents).
        let guard = EnvRestore::set(&[
            (
                crate::constants::REPOS_CONFIG_ENV,
                &cfg_path.to_string_lossy(),
            ),
            (
                crate::constants::SERVE_PORT_ENV,
                serve_port.to_string().as_str(),
            ),
            (crate::constants::SERVE_HOST_ENV, "127.0.0.1"),
        ]);
        let mut cfg = ReposConfig::default();
        cfg.register(proj.to_path_buf());
        cfg.save().expect("seed repos.json save must succeed");
        // Paranoia guard: the seed MUST have landed in the temp dir.
        assert!(
            cfg_path.exists(),
            "seed repos.json must be written to the temp path, not the global default"
        );
        guard
    }

    /// Snapshot of the developer's REAL global repos.json (if present).
    /// Tests assert it is byte-identical when they finish — a mis-ordered
    /// seed or a stray save must fail the test, not silently destroy the
    /// registry.
    fn global_config_canary() -> Option<String> {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_default();
        if home.is_empty() {
            return None;
        }
        let p = std::path::Path::new(&home)
            .join(".codesearch")
            .join("repos.json");
        std::fs::read_to_string(p).ok()
    }

    fn assert_global_config_unchanged(before: Option<String>) {
        let now = global_config_canary();
        assert_eq!(
            before, now,
            "the developer's global repos.json changed during the test — \
             a save bypassed the CODESEARCH_REPOS_CONFIG override"
        );
    }

    fn registered_paths() -> Vec<String> {
        ReposConfig::load()
            .expect("repos.json load must succeed")
            .repos
            .values()
            .map(|p| p.to_string_lossy().to_string())
            .collect()
    }

    /// The actual defect: a delete that FAILS must leave repos.json
    /// untouched. `.codesearch.db` as a FILE (not a directory) makes
    /// `fs::remove_dir_all` fail deterministically on every platform —
    /// standing in for a locked LMDB dir.
    #[tokio::test]
    #[serial]
    async fn failed_delete_leaves_repos_json_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = make_proj(tmp.path(), "proj");
        std::fs::write(proj.join(".codesearch.db"), b"not a directory").unwrap();
        let _env = seed_repos_config(tmp.path(), &proj, spawn_reset_server().await);
        let _canary = global_config_canary();

        let result = remove_from_index(Some(proj.clone()), false, false).await;
        assert!(
            result.is_err(),
            "remove must fail when the db dir cannot be deleted"
        );

        // The entry must STILL be registered — the whole point of the fix.
        let paths = registered_paths();
        assert!(
            paths.iter().any(|p| Path::new(p) == proj),
            "repos.json must be untouched after a failed delete, got: {:?}",
            paths
        );
        // And the db file itself is still there (nothing half-deleted).
        assert!(
            proj.join(".codesearch.db").exists(),
            "the db path must still exist"
        );
        assert_global_config_unchanged(_canary);
    }

    /// Happy path: files removed AND entry unregistered, in that order.
    #[tokio::test]
    #[serial]
    async fn successful_delete_unregisters_from_repos_json() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = make_proj(tmp.path(), "proj");
        let db = proj.join(".codesearch.db");
        std::fs::create_dir_all(&db).unwrap();
        std::fs::write(db.join("data.mdb"), b"fake").unwrap();
        let _env = seed_repos_config(tmp.path(), &proj, spawn_reset_server().await);
        let _canary = global_config_canary();

        remove_from_index(Some(proj.clone()), false, false)
            .await
            .expect("remove must succeed when nothing locks the db");

        assert!(!db.exists(), "db dir must be gone");
        let paths = registered_paths();
        assert!(
            !paths.iter().any(|p| Path::new(p) == proj),
            "entry must be unregistered after successful delete, got: {:?}",
            paths
        );
        assert_global_config_unchanged(_canary);
    }

    /// `rm --forget` records a tombstone so a later `index add` (local build
    /// path) refuses the same alias — the "removed repo keeps coming back"
    /// class dies here.
    #[tokio::test]
    #[serial]
    async fn rm_forget_tombstones_and_local_add_refuses() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = make_proj(tmp.path(), "custom");
        let db = proj.join(".codesearch.db");
        std::fs::create_dir_all(&db).unwrap();
        std::fs::write(db.join("data.mdb"), b"fake").unwrap();
        let _env = seed_repos_config(tmp.path(), &proj, spawn_reset_server().await);
        let _canary = global_config_canary();
        // Tombstones live under CODESEARCH_HOME; relocate so the write hits
        // the test dir (the save-path guard panics otherwise). The explicit
        // REPOS_CONFIG_ENV set above keeps repos.json where it was seeded.
        let _home = crate::testing::EnvRestore::set(&[(
            crate::constants::CODESEARCH_HOME_ENV,
            tmp.path().to_str().unwrap(),
        )]);

        let alias = proj.file_name().unwrap().to_string_lossy().to_string();
        remove_from_index(Some(proj.clone()), false, true)
            .await
            .expect("remove must succeed");
        assert!(
            crate::db_discovery::repos::tombstone_date(&alias).is_some(),
            "rm --forget must record the alias as tombstoned"
        );

        // Local add (serve delegation short-circuited) must refuse.
        let refused = add_to_index(
            Some(proj.clone()),
            false,
            true,
            None,
            None,
            false,
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
        assert!(
            refused.is_err(),
            "local add of a tombstoned alias must be refused"
        );
        assert!(
            crate::db_discovery::repos::tombstone_date(&alias).is_some(),
            "a refused add must not clear the tombstone"
        );
        assert_global_config_unchanged(_canary);
    }

    /// `--keep-config`: files removed, entry preserved.
    #[tokio::test]
    #[serial]
    async fn keep_config_removes_files_but_preserves_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = make_proj(tmp.path(), "proj");
        let db = proj.join(".codesearch.db");
        std::fs::create_dir_all(&db).unwrap();
        std::fs::write(db.join("data.mdb"), b"fake").unwrap();
        let _env = seed_repos_config(tmp.path(), &proj, spawn_reset_server().await);
        let _canary = global_config_canary();

        remove_from_index(Some(proj.clone()), true, false)
            .await
            .expect("keep-config remove must succeed");

        assert!(!db.exists(), "db dir must be gone");
        let paths = registered_paths();
        assert!(
            paths.iter().any(|p| Path::new(p) == proj),
            "entry must be PRESERVED with keep_config, got: {:?}",
            paths
        );
        assert_global_config_unchanged(_canary);
    }

    /// Global-only WITH `--keep-config`: the entry must survive. Before the
    /// todo #48 rework this quadrant ran `unregister_repository(..)?` in an
    /// `else if has_global` arm that never consulted `keep_config`, so the
    /// flag was silently ignored and the entry was removed anyway.
    #[tokio::test]
    #[serial]
    async fn keep_config_global_only_preserves_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = make_proj(tmp.path(), "proj"); // no .codesearch.db at all
        let _env = seed_repos_config(tmp.path(), &proj, spawn_reset_server().await);
        let _canary = global_config_canary();

        remove_from_index(Some(proj.clone()), true, false)
            .await
            .expect("keep-config global-only remove must succeed");

        let paths = registered_paths();
        assert!(
            paths.iter().any(|p| Path::new(p) == proj),
            "entry must be PRESERVED with keep_config in the global-only case, got: {:?}",
            paths
        );
        assert_global_config_unchanged(_canary);
    }

    /// Global-only (no local db, only a repos.json entry): unregister works,
    /// previously via a redundant second unregister call.
    #[tokio::test]
    #[serial]
    async fn global_only_unregisters_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = make_proj(tmp.path(), "proj"); // no .codesearch.db at all
        let _env = seed_repos_config(tmp.path(), &proj, spawn_reset_server().await);
        let _canary = global_config_canary();

        remove_from_index(Some(proj.clone()), false, false)
            .await
            .expect("global-only remove must succeed");

        let paths = registered_paths();
        assert!(
            !paths.iter().any(|p| Path::new(p) == proj),
            "entry must be unregistered in global-only case, got: {:?}",
            paths
        );
        assert_global_config_unchanged(_canary);
    }

    /// Serve answered 200 but honestly reported `removed_db_locked` — the
    /// delegated removal must CARRY that outcome (`db_deleted == false` plus
    /// the reason), never flatten it to plain success. The old delegation
    /// checked only `status().is_success()`, so the CLI printed "DB deleted."
    /// for files that were still on disk (BUG2 class, at the IPC boundary).
    #[tokio::test]
    #[serial]
    async fn delegated_removal_carries_locked_db_outcome() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = make_proj(tmp.path(), "proj");
        let db = proj.join(".codesearch.db");
        std::fs::create_dir_all(&db).unwrap();
        std::fs::write(db.join("data.mdb"), b"fake").unwrap();

        // A stand-in serve answering what `remove_repo_handler` emits when
        // the lock-class retry budget is exhausted: 200 + honest payload.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new()
            .route(
                "/health",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({ "codesearch_server": true }))
                }),
            )
            .route(
                "/repos/{alias}",
                axum::routing::delete(
                    |axum::extract::Path(alias): axum::extract::Path<String>| async move {
                        axum::Json(serde_json::json!({
                            "status": "removed_db_locked",
                            "alias": alias,
                            "db_deleted": false,
                            "db_delete_error": "mock: dir still held by a transient store holder",
                        }))
                    },
                ),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        // Bounded readiness wait (same pattern as the serve e2e test — take
        // `.port()`, never the SocketAddr, or URLs silently degrade).
        for _ in 0..200 {
            if tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let _env = seed_repos_config(tmp.path(), &proj, port);
        let _canary = global_config_canary();

        let removed = super::try_delegate_rm_to_serve(&Some(proj.clone()), false)
            .await
            .expect("delegation must succeed against a 200-answering serve");

        assert_eq!(removed.alias, "proj");
        assert_eq!(removed.project_path, proj);
        assert!(
            !removed.db_deleted,
            "the locked-DB outcome must be carried, not flattened to success"
        );
        assert_eq!(
            removed.db_delete_error.as_deref(),
            Some("mock: dir still held by a transient store holder"),
            "serve's delete-error reason must survive the IPC boundary"
        );
        // The stand-in left the files alone, exactly like a locked serve.
        assert!(db.exists(), "db dir must still be on disk in this scenario");
        assert_global_config_unchanged(_canary);
    }

    /// The DELETE request must wait out serve's legitimate slow removal
    /// instead of firing the CLI's own 3 s health-probe timeout
    /// mid-removal (todo #48 L2: "file-delete succeeds without
    /// serve-stop"). A stand-in serve whose DELETE handler sleeps 4 s —
    /// past the old client timeout, far under the new budget-derived one —
    /// then answers the honest payload: delegation must succeed and carry
    /// the outcome. Under the old shared 3 s client this test fails with
    /// "delete failed: operation timed out" (mutation-verified), which in
    /// production dropped the CLI onto the local path whose delete then
    /// failed on the files serve was still tearing down.
    #[tokio::test]
    #[serial]
    async fn delegated_rm_delete_outlives_slow_serve_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = make_proj(tmp.path(), "slowproj");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // 4 s: comfortably past the old 3 s client timeout, comfortably
        // under the new one (60 + 2*5 + 10 = 80 s) so the test stays fast.
        let app = axum::Router::new()
            .route(
                "/health",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({ "codesearch_server": true }))
                }),
            )
            .route(
                "/repos/{alias}",
                axum::routing::delete(
                    |axum::extract::Path(alias): axum::extract::Path<String>| async move {
                        tokio::time::sleep(std::time::Duration::from_secs(4)).await;
                        axum::Json(serde_json::json!({
                            "status": "removed",
                            "alias": alias,
                            "db_deleted": true,
                            "db_delete_error": serde_json::Value::Null,
                        }))
                    },
                ),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        // Bounded readiness wait (same pattern as the serve e2e test — take
        // `.port()`, never the SocketAddr, or URLs silently degrade).
        for _ in 0..200 {
            if tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let _env = seed_repos_config(tmp.path(), &proj, port);
        let _canary = global_config_canary();

        let removed = super::try_delegate_rm_to_serve(&Some(proj.clone()), false)
            .await
            .expect("the DELETE must outlive a slow serve removal, not time out at 3 s");

        assert_eq!(removed.alias, "slowproj");
        assert!(
            removed.db_deleted,
            "the slow-but-successful outcome must be carried"
        );
        assert_global_config_unchanged(_canary);
    }

    /// `--keep-config` must delegate too: the DELETE carries
    /// `?keep_config=true` and serve skips only the unregister step. Before
    /// this the CLI skipped delegation for `--keep-config` entirely and fell
    /// back to its local path, which cannot release serve's LMDB mmap or FSW
    /// watch handle — the worktree stayed undeletable until the idle
    /// eviction (2026-12-08 worktree-cleanup pattern).
    #[tokio::test]
    #[serial]
    async fn delegated_rm_keep_config_sends_the_query_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = make_proj(tmp.path(), "kcfg");

        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen_h = seen.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new()
            .route(
                "/health",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({ "codesearch_server": true }))
                }),
            )
            .route(
                "/repos/{alias}",
                axum::routing::delete(move |uri: axum::http::Uri| async move {
                    *seen_h.lock().unwrap() = uri.query().unwrap_or("").to_string();
                    axum::Json(serde_json::json!({
                        "status": "removed",
                        "alias": "kcfg",
                        "db_deleted": true,
                        "db_delete_error": serde_json::Value::Null,
                    }))
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        // Bounded readiness wait (same pattern as the serve e2e test — take
        // `.port()`, never the SocketAddr, or URLs silently degrade).
        for _ in 0..200 {
            if tokio::net::TcpStream::connect(format!("127.0.0.1:{port}"))
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let _env = seed_repos_config(tmp.path(), &proj, port);
        let _canary = global_config_canary();

        let removed = super::try_delegate_rm_to_serve(&Some(proj.clone()), true)
            .await
            .expect("delegation must succeed with keep_config");
        assert!(
            removed.db_deleted,
            "keep_config delegation must still delete the DB files"
        );
        assert_eq!(
            seen.lock().unwrap().as_str(),
            "keep_config=true",
            "the DELETE must carry the keep_config flag for serve to skip the unregister"
        );

        // Control: a plain rm sends no query string.
        *seen.lock().unwrap() = String::new();
        let _ = super::try_delegate_rm_to_serve(&Some(proj.clone()), false)
            .await
            .expect("delegation must succeed without keep_config");
        assert_eq!(
            seen.lock().unwrap().as_str(),
            "",
            "a plain rm must not send a keep_config query string"
        );

        // Gate proof: `remove_from_index` itself must ATTEMPT delegation for
        // --keep-config (the DELETE below only happens when the gate lets
        // keep_config through; the old gate skipped it and fell back to the
        // local path, leaving serve's handles in place).
        *seen.lock().unwrap() = String::new();
        super::remove_from_index(Some(proj.clone()), true, false)
            .await
            .expect("remove_from_index with keep_config must delegate");
        assert_eq!(
            seen.lock().unwrap().as_str(),
            "keep_config=true",
            "remove_from_index must delegate --keep-config to serve with the flag"
        );
    }

    // --- --global store root: CODESEARCH_HOME-aware, collision-proof slugs ----

    /// `index --global` must keep every artifact under the relocatable
    /// codesearch root and must not map two same-named projects onto ONE
    /// store (the bare `file_name()` layout did both).
    #[test]
    #[serial]
    fn global_db_path_honours_codesearch_home_and_slug_is_collision_proof() {
        let tmp = tempfile::tempdir().unwrap();
        let cs_home = tmp.path().join("cs-home");
        std::fs::create_dir_all(&cs_home).unwrap();
        // A separate $HOME with no legacy `.codesearch.dbs` keeps the test
        // hermetic on machines that happen to have the old layout at home.
        let bare_home = tmp.path().join("bare-home");
        std::fs::create_dir_all(&bare_home).unwrap();
        let repos_cfg = tmp.path().join("repos.json");
        let _env = EnvRestore::set(&[
            (
                crate::constants::CODESEARCH_HOME_ENV,
                cs_home.to_str().unwrap(),
            ),
            ("HOME", bare_home.to_str().unwrap()),
            (
                crate::constants::REPOS_CONFIG_ENV,
                repos_cfg.to_str().unwrap(),
            ),
        ]);

        std::fs::create_dir_all(tmp.path().join("a").join("foo")).unwrap();
        std::fs::create_dir_all(tmp.path().join("b").join("foo")).unwrap();
        let foo_a = crate::cache::safe_canonicalize(&tmp.path().join("a").join("foo"))
            .expect("project dir must exist");
        let foo_b = crate::cache::safe_canonicalize(&tmp.path().join("b").join("foo"))
            .expect("project dir must exist");

        let (db_a, proj_a) = super::get_global_db_path(Some(foo_a.clone())).unwrap();
        let (db_b, _) = super::get_global_db_path(Some(foo_b.clone())).unwrap();

        assert_eq!(proj_a, foo_a, "project path round-trips canonicalized");
        assert_ne!(
            db_a, db_b,
            "same-named projects must not share one global store"
        );
        for db in [&db_a, &db_b] {
            assert!(
                db.starts_with(cs_home.join("dbs")),
                "global stores must live under CODESEARCH_HOME/dbs, got {}",
                db.display()
            );
        }
        let slug = db_a
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            slug.starts_with("foo-") && slug.len() > "foo-".len(),
            "slug must keep the readable name plus a path digest: {slug}"
        );

        // No auto-registration side effect: a running serve would otherwise
        // resolve the alias to <project>/.codesearch.db and build an empty
        // LOCAL store while the out-of-tree global one sits unused.
        assert!(
            !repos_cfg.exists(),
            "get_global_db_path must not register the repo in repos.json"
        );

        // Existence-based detection: only the project whose store was
        // materialized reports a global index.
        std::fs::create_dir_all(&db_a).unwrap();
        assert!(super::has_global_store(&foo_a));
        assert!(!super::has_global_store(&foo_b));
    }

    /// Stores written by older binaries into the hardcoded `~/.codesearch.dbs`
    /// keep resolving after the fix — the legacy layout wins when present.
    ///
    /// Windows `dirs::home_dir()` reads the profile from the OS, not the
    /// environment, so the decision is driven through the injected seam
    /// ([`global_dbs_root_for`] / [`global_db_dir_in`]) with a simulated home.
    #[test]
    fn global_db_path_prefers_legacy_home_layout_when_it_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let old_home = tmp.path().join("old-home");
        let legacy_root = old_home.join(".codesearch.dbs");
        let proj = tmp.path().join("proj").join("foo");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(legacy_root.join("foo").join(".codesearch.db")).unwrap();
        let cs_home = tmp.path().join("cs-home");

        let canonical = crate::cache::safe_canonicalize(&proj).unwrap();
        let root = super::global_dbs_root_for(Some(old_home.as_path()), &cs_home).unwrap();
        assert_eq!(
            root, legacy_root,
            "an existing legacy store must keep resolving from ~/.codesearch.dbs"
        );
        let db = super::global_db_dir_in(&root, &canonical).unwrap();
        assert!(
            db.starts_with(&legacy_root),
            "an existing legacy store must keep resolving from ~/.codesearch.dbs, got {}",
            db.display()
        );
        assert_eq!(
            db.file_name().unwrap(),
            "foo",
            "legacy layout uses the bare project name"
        );
    }
}

/// Model resolution for the CLI `index` path: the model recorded in the index's
/// `metadata.json` must win, so re-indexing a non-default index (e.g. rebuilt
/// with EmbeddingGemma) does not silently downgrade it to 384-dim MiniLM.
///
/// Regression guard for `index_with_options` using `model.unwrap_or_default()`:
/// with the defect reintroduced, `resolve_index_model` returns the default for
/// the gemma case below and the test fails.
#[cfg(test)]
mod index_model_resolution_tests {
    use super::*;

    /// Write an index metadata.json recording `model` (as the indexer does).
    fn write_metadata(db_path: &Path, model: EmbeddingModel) {
        std::fs::create_dir_all(db_path).unwrap();
        let mut obj = serde_json::Map::new();
        model.write_metadata_fields(&mut obj);
        std::fs::write(
            db_path.join("metadata.json"),
            serde_json::to_string(&obj).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn recorded_dimensions_reads_metadata_dimensions() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(".codesearch.db");
        write_metadata(
            &db,
            EmbeddingModel::Local(crate::embed::ModelType::EmbeddingGemma300MQ4),
        );
        assert_eq!(recorded_dimensions(&db), 768);
    }

    #[test]
    fn recorded_dimensions_falls_back_to_model_then_default() {
        // Dimensions key absent, model known -> model's dimensions.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(".codesearch.db");
        std::fs::create_dir_all(&db).unwrap();
        std::fs::write(
            db.join("metadata.json"),
            r#"{"model_short_name":"embeddinggemma-q4"}"#,
        )
        .unwrap();
        assert_eq!(recorded_dimensions(&db), 768);

        // No metadata at all -> default.
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            recorded_dimensions(&dir.path().join(".codesearch.db")),
            crate::constants::DEFAULT_EMBEDDING_DIMENSIONS
        );
    }

    #[test]
    fn read_recorded_stats_parses_metadata_counts() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(".codesearch.db");
        std::fs::create_dir_all(&db).unwrap();
        std::fs::write(
            db.join("metadata.json"),
            r#"{"total_chunks":41121,"total_files":3175,"dimensions":384}"#,
        )
        .unwrap();
        assert_eq!(read_recorded_stats(&db), Some((41121, 3175)));
    }

    #[test]
    fn read_recorded_stats_none_without_counts() {
        // No metadata at all, and metadata missing the keys: both None so
        // callers fall back to opening the store.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(".codesearch.db");
        assert_eq!(read_recorded_stats(&db), None);

        std::fs::create_dir_all(&db).unwrap();
        std::fs::write(db.join("metadata.json"), r#"{"dimensions":384}"#).unwrap();
        assert_eq!(read_recorded_stats(&db), None);

        // Clobbered stats (keys present, chunks 0): None, mirroring core's
        // read_metadata_stats_recorded, so the live count is re-derived.
        std::fs::write(
            db.join("metadata.json"),
            r#"{"total_chunks":0,"total_files":0}"#,
        )
        .unwrap();
        assert_eq!(read_recorded_stats(&db), None);
    }

    #[test]
    fn repo_stats_line_prefers_recorded_stats_without_lmdb() {
        // metadata.json with counts and NO LMDB files in the dir: the line
        // must come from the recorded stats. If the early return were dropped,
        // open_readonly would fail (no data.mdb) and the unavailable message
        // would print instead — so this pins the short-circuit itself.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(".codesearch.db");
        std::fs::create_dir_all(&db).unwrap();
        std::fs::write(
            db.join("metadata.json"),
            r#"{"total_chunks":41121,"total_files":3175}"#,
        )
        .unwrap();
        let line = repo_stats_line(&db);
        assert!(
            line.contains("41121 chunks in 3175 files"),
            "line: {}",
            line
        );
    }

    #[test]
    fn repo_stats_line_reports_unavailable_without_store() {
        let dir = tempfile::tempdir().unwrap();
        let line = repo_stats_line(&dir.path().join(".codesearch.db"));
        assert!(line.contains("Could not open database"), "line: {}", line);
    }

    #[test]
    fn resolve_index_model_prefers_recorded_model_on_existing_index() {
        // The defect: a bare `codesearch index` on a gemma index picked the
        // default (384-dim MiniLM). The recorded model must win.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(".codesearch.db");
        write_metadata(
            &db,
            EmbeddingModel::Local(crate::embed::ModelType::EmbeddingGemma300MQ4),
        );

        assert_eq!(
            resolve_index_model(&db, false, None).unwrap(),
            EmbeddingModel::Local(crate::embed::ModelType::EmbeddingGemma300MQ4),
            "an existing index's recorded model must be used, not the default"
        );
        // An explicit --model that agrees is accepted.
        assert_eq!(
            resolve_index_model(
                &db,
                false,
                Some(EmbeddingModel::Local(
                    crate::embed::ModelType::EmbeddingGemma300MQ4
                ))
            )
            .unwrap(),
            EmbeddingModel::Local(crate::embed::ModelType::EmbeddingGemma300MQ4)
        );
    }

    #[test]
    fn resolve_index_model_rejects_disagreeing_override_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(".codesearch.db");
        write_metadata(
            &db,
            EmbeddingModel::Local(crate::embed::ModelType::EmbeddingGemma300MQ4),
        );

        let err = resolve_index_model(
            &db,
            false,
            Some(EmbeddingModel::Local(
                crate::embed::ModelType::AllMiniLML6V2Q,
            )),
        )
        .expect_err("a --model that disagrees with the index must be rejected");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("Model mismatch") && msg.contains("embeddinggemma-q4"),
            "error must name the recorded model and the mismatch, got: {msg}"
        );

        // --force deletes the DB, so the requested model is honoured.
        assert_eq!(
            resolve_index_model(
                &db,
                true,
                Some(EmbeddingModel::Local(
                    crate::embed::ModelType::AllMiniLML6V2Q
                ))
            )
            .unwrap(),
            EmbeddingModel::Local(crate::embed::ModelType::AllMiniLML6V2Q)
        );
    }

    #[test]
    fn resolve_index_model_uses_requested_model_for_a_fresh_index() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(".codesearch.db"); // does not exist

        assert_eq!(
            resolve_index_model(
                &db,
                false,
                Some(EmbeddingModel::Local(
                    crate::embed::ModelType::EmbeddingGemma300MQ4
                ))
            )
            .unwrap(),
            EmbeddingModel::Local(crate::embed::ModelType::EmbeddingGemma300MQ4)
        );
        assert_eq!(
            resolve_index_model(&db, false, None).unwrap(),
            EmbeddingModel::default()
        );
    }
}

/// Tests for the `index status` dispatch decisions (serve-first, auth
/// abort, benign-failure fallback, unreachable fallback) and the
/// untyped-JSON progress parse — the orchestration layer between the
/// tested wire contract (serve tests) and the printers.
#[cfg(test)]
mod index_status_tests {
    use super::{fetch_index_status_answer, status_progress_fields, IndexStatusAnswer};
    use crate::testing::EnvRestore;
    use serial_test::serial;
    use std::time::Duration;

    // Every test here is `#[serial]`: they repoint the process-global serve
    // address (port + host env vars) the fetch reads.

    fn serve_env_guard(port: u16) -> EnvRestore {
        EnvRestore::set(&[
            (crate::constants::SERVE_PORT_ENV, port.to_string().as_str()),
            (crate::constants::SERVE_HOST_ENV, "127.0.0.1"),
        ])
    }

    /// Bind an ephemeral serve answering GET /status with `status`/`body`.
    async fn spawn_status_server(status: u16, body: serde_json::Value) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/status",
                axum::routing::get(move || async move {
                    (
                        axum::http::StatusCode::from_u16(status).unwrap(),
                        axum::Json(body),
                    )
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        port
    }

    /// Bind an ephemeral listener whose connections are accepted and closed
    /// immediately (TCP RST) — the hermetic "serve is down" shape: the reset
    /// surfaces as a non-timeout connect error, classified as unreachable.
    async fn spawn_reset_server() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                if listener.accept().await.is_err() {
                    break;
                }
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        port
    }

    fn live_body() -> serde_json::Value {
        serde_json::json!({
            "repos": [{
                "alias": "demo",
                "status": "idle",
                "indexing_progress": {
                    "phase": "embedding",
                    "files_done": 3,
                    "files_total": 4,
                    "files_percent": 75,
                    "chunks_done": 42,
                    "elapsed_secs": 65
                }
            }]
        })
    }

    #[tokio::test]
    #[serial]
    async fn live_entry_from_a_healthy_serve_is_parsed() {
        let port = spawn_status_server(200, live_body()).await;
        let _guard = serve_env_guard(port);
        match fetch_index_status_answer("demo").await.unwrap() {
            IndexStatusAnswer::Live(entry) => {
                let p = status_progress_fields(&entry).expect("progress present");
                assert_eq!(p.phase, "embedding");
                assert_eq!(p.files_done, 3);
                assert_eq!(p.files_total, 4);
                assert_eq!(p.files_percent, Some(75));
                assert_eq!(p.chunks_done, 42);
                assert_eq!(p.elapsed_secs, 65);
            }
            other => panic!("expected Live, got {other:?}"),
        }
    }

    /// An entry without `indexing_progress` is the idle answer, not an error:
    /// the parse must yield None so the renderer takes the idle branch.
    #[tokio::test]
    #[serial]
    async fn idle_entry_parses_to_none() {
        let body = serde_json::json!({"repos": [{"alias": "demo", "status": "idle"}]});
        let port = spawn_status_server(200, body).await;
        let _guard = serve_env_guard(port);
        match fetch_index_status_answer("demo").await.unwrap() {
            IndexStatusAnswer::Live(entry) => {
                assert!(status_progress_fields(&entry).is_none());
            }
            other => panic!("expected Live, got {other:?}"),
        }
    }

    #[tokio::test]
    #[serial]
    async fn unknown_alias_on_a_healthy_serve_errors() {
        let port = spawn_status_server(200, serde_json::json!({"repos": []})).await;
        let _guard = serve_env_guard(port);
        let err = fetch_index_status_answer("nope").await.unwrap_err();
        assert!(err.to_string().contains("Unknown alias"), "{err}");
    }

    /// A reachable serve that rejects us is NOT a fallback case: the local
    /// view would silently hide a running pass.
    #[tokio::test]
    #[serial]
    async fn auth_rejection_aborts_instead_of_falling_back() {
        let port = spawn_status_server(401, serde_json::json!({"error": "unauthorized"})).await;
        let _guard = serve_env_guard(port);
        let err = fetch_index_status_answer("demo").await.unwrap_err();
        assert!(err.to_string().contains("401"), "{err}");
    }

    #[tokio::test]
    #[serial]
    async fn benign_serve_failure_falls_back_with_a_note() {
        let port = spawn_status_server(503, serde_json::json!({"error": "busy"})).await;
        let _guard = serve_env_guard(port);
        match fetch_index_status_answer("demo").await.unwrap() {
            IndexStatusAnswer::Local(Some(note)) => assert!(note.contains("503"), "{note}"),
            other => panic!("expected Local with note, got {other:?}"),
        }
    }

    #[tokio::test]
    #[serial]
    async fn unreachable_serve_falls_back_without_a_note() {
        let port = spawn_reset_server().await;
        let _guard = serve_env_guard(port);
        match fetch_index_status_answer("demo").await.unwrap() {
            IndexStatusAnswer::Local(None) => {}
            other => panic!("expected Local(None), got {other:?}"),
        }
    }
}

#[cfg(test)]
mod nested_registry_tests {
    use super::nested_registered_roots_for;
    use crate::db_discovery::repos::ReposConfig;
    use crate::testing::EnvRestore;
    use serial_test::serial;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use tempfile::tempdir;

    /// The registry-derived exclusion set: a nested registered repo's root
    /// comes out of the env-pointed registry, the parent's own root does
    /// not. Mutation guard: an empty return here silently disables the
    /// whole exclusion across every walker and watcher call site.
    #[test]
    #[serial]
    fn nested_registered_roots_for_reads_the_registry() {
        let temp = tempdir().unwrap();
        let parent = temp.path().join("umbrella");
        let child = parent.join("tools/audit");
        std::fs::create_dir_all(&child).unwrap();
        let repos_path = temp.path().join("repos.json");
        ReposConfig {
            repos: HashMap::from([
                ("umbrella".to_string(), parent.clone()),
                ("audit".to_string(), child.clone()),
            ]),
            ..Default::default()
        }
        .save_to(&repos_path)
        .unwrap();
        let _env = EnvRestore::set(&[(
            crate::constants::REPOS_CONFIG_ENV,
            repos_path.to_str().unwrap(),
        )]);

        assert_eq!(
            nested_registered_roots_for(&parent),
            vec![PathBuf::from(crate::cache::normalize_path(&child))],
        );
        assert!(
            nested_registered_roots_for(&child).is_empty(),
            "the parent is never inside its own child"
        );
    }
}
