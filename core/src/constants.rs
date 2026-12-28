//! Central constants for codesearch configuration
//!
//! All string literals for paths, filenames, and configuration should be defined here
//! to avoid duplication and ensure consistency across the codebase.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

/// Global shutdown flag, set by the CTRL-C handler.
///
/// This uses a raw `AtomicBool` instead of relying solely on `CancellationToken`
/// because the indexing pipeline is largely synchronous (ONNX inference, file I/O)
/// and the flag must be visible from any thread without async polling.
///
/// Checked between files and between embedding mini-batches so that CTRL-C
/// is honoured within a few seconds even during heavy CPU work.
pub static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Grace for blocking tasks after serve returns; anything still running is
/// abandoned with the process.
pub const RUNTIME_SHUTDOWN_GRACE_SECS: u64 = 5;

/// Check whether a graceful shutdown has been requested (CTRL-C).
#[inline]
pub fn is_shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::SeqCst)
}

/// Check whether a graceful shutdown has been requested via either
/// the global AtomicBool (OS signal) or a CancellationToken.
///
/// This helper consolidates the two shutdown mechanisms used throughout the codebase
/// to reduce duplication and improve maintainability.
#[inline]
pub fn check_shutdown(cancel_token: &tokio_util::sync::CancellationToken) -> bool {
    is_shutdown_requested() || cancel_token.is_cancelled()
}

/// Name of the database directory in project roots
pub const DB_DIR_NAME: &str = ".codesearch.db";

/// Name of the global config directory in user home
pub const CONFIG_DIR_NAME: &str = ".codesearch";

/// Name of the file metadata database
pub const FILE_META_DB_NAME: &str = "file_meta.json";

/// Name of the persisted default-model choice in `<codesearch_home>/`.
///
/// Written by `codesearch setup`, adopted by `codesearch serve` when its own
/// `--model` flag is absent — so an operator's setup choice survives across
/// serve launches instead of being silently dropped.
pub const DEFAULT_MODEL_FILE: &str = "default_model.json";

/// Subdirectory name for embedding models within the global config dir
const MODELS_SUBDIR: &str = "models";

/// Log directory name within .codesearch.db
pub const LOG_DIR_NAME: &str = "logs";

/// Default log file name
pub const LOG_FILE_NAME: &str = "codesearch.log";

/// Serve-specific log file name (written to ~/.codesearch/logs/)
pub const SERVE_LOG_FILE_NAME: &str = "serve.log";

/// Default number of log files to retain
pub const DEFAULT_LOG_MAX_FILES: usize = 5;

/// Default log retention period in days
pub const DEFAULT_LOG_RETENTION_DAYS: u64 = 5;

/// Environment variable relocating the entire global codesearch root.
///
/// When set to a non-empty absolute path, every global artifact — repos.json,
/// the embedding-models cache, serve logs, serve_url, the global
/// .codesearchignore and extensions.json — resolves under it instead of
/// `~/.codesearch`. This is the single knob for machines that keep large
/// artifacts off the home directory. Per-file overrides such as
/// [`REPOS_CONFIG_ENV`] and [`EXTENSION_MAP_ENV`] still win when set.
pub const CODESEARCH_HOME_ENV: &str = "CODESEARCH_HOME";

/// Resolve the global codesearch root directory.
///
/// Returns `$CODESEARCH_HOME` when set and non-empty (it must be absolute — a
/// relative value would silently resolve against the current working
/// directory and fragment state between runs), otherwise `~/.codesearch`.
/// All global-path accessors derive from this single point, so one hook
/// relocates everything.
pub fn codesearch_home() -> anyhow::Result<PathBuf> {
    if let Ok(dir) = std::env::var(CODESEARCH_HOME_ENV) {
        let dir = dir.trim();
        if !dir.is_empty() {
            let path = PathBuf::from(dir);
            if !path.is_absolute() {
                anyhow::bail!(
                    "{} must be an absolute path, got: {}",
                    CODESEARCH_HOME_ENV,
                    dir
                );
            }
            return Ok(path);
        }
    }
    dirs::home_dir()
        .map(|home| home.join(CONFIG_DIR_NAME))
        .ok_or_else(|| anyhow::anyhow!("Could not determine home directory"))
}

/// Get the global models cache directory (`<codesearch_home>/models/`).
///
/// This centralizes embedding model downloads so they are shared across all
/// databases instead of being duplicated per-project. Relocated wholesale via
/// [`CODESEARCH_HOME_ENV`]. The directory is created if it does not exist.
pub fn get_global_models_cache_dir() -> anyhow::Result<PathBuf> {
    let models_dir = codesearch_home()?.join(MODELS_SUBDIR);

    if !models_dir.exists() {
        std::fs::create_dir_all(&models_dir).map_err(|e| {
            anyhow::anyhow!(
                "Failed to create global models cache directory {}: {}",
                models_dir.display(),
                e
            )
        })?;
    }

    Ok(models_dir)
}

/// Get the global cache directory (`<codesearch_home>/`).
///
/// Used for client/auto mode logging when no local DB is available.
/// Relocated wholesale via [`CODESEARCH_HOME_ENV`]. The directory is created
/// if it does not exist.
pub fn get_global_cache_dir() -> PathBuf {
    let cache_dir = codesearch_home().unwrap_or_else(|_| {
        std::env::current_dir()
            .unwrap_or_default()
            .join(CONFIG_DIR_NAME)
    });
    if !cache_dir.exists() {
        let _ = std::fs::create_dir_all(&cache_dir);
    }
    cache_dir
}

/// Name of the global codesearchignore file in ~/.codesearch/
pub const GLOBAL_CODESEARCHIGNORE_FILE: &str = ".codesearchignore";

/// Name of the per-repo and global whitelist file. When it exists (repo
/// root or ~/.codesearch/), ONLY files matching its gitignore-style rules
/// are indexed — ignore rules still win first. Absent = index everything
/// the ignore rules allow (the historical behavior).
pub const CODESEARCHINCLUDE_FILE: &str = ".codesearchinclude";

/// Tombstone registry for `index rm --forget`: aliases recorded here are
/// refused by re-registration (`POST /repos`, `index add`) until cleared
/// with an explicit force. Lives in `<codesearch_home>/`.
pub const REMOVED_ALIASES_FILE: &str = "removed_aliases.json";

/// Tombstone time-to-live in days. After this a removed alias becomes
/// re-addable and worktree-discoverable again: the registry self-cleans
/// instead of growing forever, and a worktree recreated at the same path
/// weeks later is picked up normally without a manual tombstone override.
pub const REMOVED_ALIAS_TTL_DAYS: u64 = 30;

/// Get the path to the global .codesearchignore file
/// (`<codesearch_home>/.codesearchignore`).
///
/// This file uses the same gitignore syntax and is applied to all indexed repos,
/// providing a way to set ignore rules without modifying repo-local files.
/// Repo-local `.codesearchignore` and `.gitignore` take precedence.
/// Relocated wholesale via [`CODESEARCH_HOME_ENV`].
///
/// Returns `None` only if the root cannot be resolved.
pub fn global_codesearchignore_path() -> Option<PathBuf> {
    codesearch_home()
        .ok()
        .map(|root| root.join(GLOBAL_CODESEARCHIGNORE_FILE))
}

/// Path of the tombstone registry written by `index rm --forget`
/// (`<codesearch_home>/removed_aliases.json`). Relocated wholesale via
/// [`CODESEARCH_HOME_ENV`] like every other global path.
pub fn removed_aliases_path() -> Option<PathBuf> {
    codesearch_home()
        .ok()
        .map(|root| root.join(REMOVED_ALIASES_FILE))
}

/// The global whitelist file in ~/.codesearch/ (applies to every repo).
pub fn global_codesearchinclude_path() -> Option<PathBuf> {
    codesearch_home()
        .ok()
        .map(|root| root.join(CODESEARCHINCLUDE_FILE))
}

/// Name of the global extension→language map file in ~/.codesearch/
pub const GLOBAL_EXTENSION_MAP_FILE: &str = "extensions.json";

/// Env var overriding the location of the extension-map file.
///
/// Mainly for tests and power users who keep config outside `~/.codesearch/`.
pub const EXTENSION_MAP_ENV: &str = "CODESEARCH_EXTENSION_MAP";

/// Get the path to the global extension→language map.
///
/// This is a small JSON object mapping a file extension (with or without the
/// leading dot) to a language name, e.g. `{ "inc": "php", "h": "cpp" }`. It is
/// applied to every indexed repo and lets users teach codesearch about
/// non-standard extensions (or deliberately remap known ones) without touching
/// the binary. User overrides take precedence over the built-in extension table.
///
/// The path resolves to `$CODESEARCH_EXTENSION_MAP` when set and non-empty,
/// otherwise `<codesearch_home>/extensions.json`. Returns `None` only when
/// neither the env var nor a resolvable root is available.
pub fn global_extension_map_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var(EXTENSION_MAP_ENV) {
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    codesearch_home()
        .ok()
        .map(|root| root.join(GLOBAL_EXTENSION_MAP_FILE))
}

/// Name of the repos configuration file
pub const REPOS_CONFIG_FILE: &str = "repos.json";

/// Reserved name of the virtual group that resolves to ALL registered repos.
///
/// This group is NOT stored in `repos.json` — it is resolved dynamically by
/// `ServeState::resolve_group_aliases` and `ReposConfig::resolve_group`, so it
/// always reflects the current set of registered aliases. Because it is reserved,
/// `codesearch groups add all` is rejected. See issue #131.
pub const ALL_GROUP_NAME: &str = "all";

/// Default LMDB map size in megabytes (1024MB).
///
/// This is the maximum virtual address space reserved for the memory-mapped database.
/// On Linux/macOS this is just an address space reservation (no physical RAM until data is written).
/// On Windows the file may be pre-allocated to this size, so keeping it small matters.
/// 1024MB is sufficient for most codebases (~200k chunks × ~5KB = ~1024MB).
/// Override with `CODESEARCH_LMDB_MAP_SIZE_MB` environment variable.
pub const DEFAULT_LMDB_MAP_SIZE_MB: usize = 1024;

/// Maximum LMDB map size in megabytes (16384MB = 16GB).
///
/// This is the hard upper limit for auto-resizing when MDB_MAP_FULL errors occur.
/// Prevents unbounded growth and potential disk exhaustion. On 64-bit Linux/macOS
/// the mapsize is only a virtual-address-space reservation (free until written),
/// so a high cap is safe; on Windows the LMDB file may be pre-allocated to the
/// current (grown) size, but growth only happens on demand when MDB_MAP_FULL
/// actually bites, so raising the ceiling does not change the steady-state size.
///
/// The previous 8GB cap was too low for very large corpora — e.g. a 1GB /
/// 53k-file cargo-registry source producing >1.2M chunks legitimately exceeds
/// it (GitHub issue #189). 16GB is ample headroom for monorepo-scale indexes
/// (the #189 repro needed just past 8GB; ~1.2M 384-dim quantized vectors +
/// arroy overhead ≈ 1.8GB raw), without risking disk exhaustion.
///
/// Override at runtime with `CODESEARCH_MAX_LMDB_MAP_SIZE_MB` (see
/// [`max_lmdb_map_size_mb`]); the override is clamped to at least
/// [`DEFAULT_LMDB_MAP_SIZE_MB`] — use it to raise the ceiling on extreme corpora
/// that need more than the 16GB default.
pub const MAX_LMDB_MAP_SIZE_MB: usize = 16384;

/// Resolve the effective maximum LMDB map size in MB for the current process.
///
/// Reads the `CODESEARCH_MAX_LMDB_MAP_SIZE_MB` env var if set (clamped to at
/// least [`DEFAULT_LMDB_MAP_SIZE_MB`]); otherwise falls back to the
/// [`MAX_LMDB_MAP_SIZE_MB`] compile-time default. This lets operators with
/// extreme corpora — or Windows instances that want a lower ceiling — tune the
/// auto-resize cap without rebuilding.
pub fn max_lmdb_map_size_mb() -> usize {
    std::env::var("CODESEARCH_MAX_LMDB_MAP_SIZE_MB")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|v| v.max(DEFAULT_LMDB_MAP_SIZE_MB))
        .unwrap_or(MAX_LMDB_MAP_SIZE_MB)
}

#[allow(dead_code)]
/// Default maximum number of entries in persistent embedding cache.
///
/// The persistent embedding cache stores computed embeddings on disk keyed by
/// content hash (SHA256), allowing fast branch switches by reusing embeddings
/// across branches. Measured on-disk cost is ~3.2 KB per entry (SHA256 key +
/// 384-dim `Vec<f32>` + LMDB page overhead), so:
/// - 1,000,000 entries ≈ 3.2 GB on disk
/// - Enough that a whole large repo (29k chunks) plus many branches fit
///   without evicting entries that were just written
/// - Override with `CODESEARCH_EMBEDDING_CACHE_MAX_ENTRIES` environment variable.
pub const DEFAULT_EMBEDDING_CACHE_MAX_ENTRIES: usize = 1_000_000;

/// Default embedding cache memory limit in MB.
///
/// The embedding cache stores recently computed embeddings in memory (Moka LRU cache)
/// to avoid re-computing them during incremental indexing. This is real physical memory.
/// 100MB is sufficient since files are processed sequentially during indexing.
/// Override with `CODESEARCH_CACHE_MAX_MEMORY` environment variable.
pub const DEFAULT_CACHE_MAX_MEMORY_MB: usize = 100;

/// Default LMDB map size (in MB) for the **persistent** embedding cache
/// (`PersistentEmbeddingCache` at `~/.codesearch/embedding_cache/<model>/`).
///
/// Each cache entry is a SHA256 key + `Vec<f32>` of 384 dims ≈ 3.2 KB on disk
/// (measured, including LMDB page overhead), so 512 MB holds roughly 160k
/// embeddings. The cache auto-resizes (doubling, up to [`MAX_LMDB_MAP_SIZE_MB`])
/// on `MDB_MAP_FULL`, so this is only the *starting* size: the 1M-entry default
/// cap ([`DEFAULT_EMBEDDING_CACHE_MAX_ENTRIES`], ~3.2 GB) is reached after a few
/// doublings, and very large corpora (e.g. the >1.2M-chunk cargo-registry repro
/// from issue #189) will grow past it on demand.
///
/// Distinct from [`DEFAULT_LMDB_MAP_SIZE_MB`] (the *vector store* starting size,
/// 1024 MB) because the cache holds only `(hash → Vec<f32>)`, no arroy tree or
/// chunk metadata, so it is smaller per-entry.
pub const DEFAULT_EMBEDDING_CACHE_LMDB_MAP_SIZE_MB: usize = 512;

/// File watcher debounce time in milliseconds
pub const DEFAULT_FSW_DEBOUNCE_MS: u64 = 2000;

/// Lock file name to indicate an active writer instance
/// This prevents multiple processes from writing to the same database
pub const WRITER_LOCK_FILE: &str = ".writer.lock";

/// Default host for `codesearch serve` (MCP streamable HTTP mode).
/// Override with `--host` or `CODESEARCH_SERVE_HOST`.
/// Use `0.0.0.0` to bind on all interfaces (e.g. in Docker containers).
pub const DEFAULT_SERVE_HOST: &str = "127.0.0.1";

/// Environment variable to override the serve host.
pub const SERVE_HOST_ENV: &str = "CODESEARCH_SERVE_HOST";

/// Default port for `codesearch serve` (MCP streamable HTTP mode).
/// Override with `--port` or `CODESEARCH_SERVE_PORT`.
pub const DEFAULT_SERVE_PORT: u16 = 39725;

/// Environment variable to override the serve port.
pub const SERVE_PORT_ENV: &str = "CODESEARCH_SERVE_PORT";

/// Environment variable overriding the file-watcher text-batch quiet gate in
/// milliseconds (default 5000, floor 250). Higher = fewer, larger embedding
/// flushes under continuous editing.
pub const FSW_TEXT_QUIET_MS_ENV: &str = "CODESEARCH_FSW_TEXT_QUIET_MS";

/// Resolve the effective serve host from env or default.
/// Returns owned `String` because env vars are runtime values.
/// Used by CLI delegation, MCP client, and serve startup to construct URLs.
pub fn resolve_serve_host() -> String {
    std::env::var(SERVE_HOST_ENV)
        .ok()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| DEFAULT_SERVE_HOST.to_string())
}

/// Environment variable to set the admin API key for management endpoints.
/// When set, all management routes (`POST /repos`, `DELETE /repos/{alias}`,
/// `POST /repos/{alias}/reindex`, `POST /reload`) require this key.
/// When unset or empty, management routes are unauthenticated (backward compatible).
/// The key is validated against `Authorization: Bearer <key>` or `X-API-Key: <key>` headers.
pub const SERVE_API_KEY_ENV: &str = "CODESEARCH_SERVE_API_KEY";

/// Header every codesearch client attaches to mutating requests so the serve
/// audit log can name the caller (`AUDIT`/request lines): the calling CLI's
/// pid, parent pid and executable name. Non-codesearch callers simply omit it.
pub const CLIENT_HEADER: &str = "X-Codesearch-Client";

/// Environment variable to restrict which filesystem roots can be indexed.
/// Semicolon-separated list of canonical directory paths. When set, `POST /repos`
/// and `--register` paths must reside under one of the listed roots.
/// When unset or empty, all paths are allowed (backward compatible).
/// Example: `CODESEARCH_ALLOWED_ROOTS=/home/user/repos;/opt/code`
pub const ALLOWED_ROOTS_ENV: &str = "CODESEARCH_ALLOWED_ROOTS";

/// Environment variable to override the rmcp Streamable HTTP server's
/// `allowed_hosts` list (DNS-rebinding defence, GHSA-89vp-x53w-74fx).
///
/// rmcp's default is loopback-only (`["localhost", "127.0.0.1", "::1"]`),
/// which rejects the container hostname in containerised deployments with
/// `WARN ... rejected request with disallowed Host header`. Setting this
/// env var to a comma-separated list of hostnames / `host:port` replaces
/// the default allowlist.
///
/// When unset or empty, the rmcp default applies. See issue #149.
/// Example: `CODESEARCH_ALLOWED_HOSTS=codesearch.internal, codesearch:39725`
pub const ALLOWED_HOSTS_ENV: &str = "CODESEARCH_ALLOWED_HOSTS";

/// Environment variable to disable the rmcp Streamable HTTP server's
/// `Host` header validation entirely.
///
/// **Dangerous**: turns off DNS-rebinding protection (GHSA-89vp-x53w-74fx).
/// Only set when codesearch runs behind a reverse proxy (nginx, Caddy,
/// Traefik) that itself validates the `Host` header against an allowlist.
/// Any other value leaves validation enabled.
///
/// Accepts `1` or `true` (case-insensitive) to disable.
/// Example: `CODESEARCH_DISABLE_HOST_VALIDATION=1`
pub const DISABLE_HOST_VALIDATION_ENV: &str = "CODESEARCH_DISABLE_HOST_VALIDATION";

/// Default base URL for connecting to a local `codesearch serve` instance.
/// Used as the clap `--url` default and in `serve_base_url()`.
///
/// **Must stay in sync with `DEFAULT_SERVE_PORT`.**
/// A `#[test]` in this module asserts `DEFAULT_SERVE_URL` contains the port string
/// from `DEFAULT_SERVE_PORT`, so bumping one without the other will fail `cargo test`.
pub const DEFAULT_SERVE_URL: &str = "http://127.0.0.1:39725";

/// Management collection route served by `codesearch serve`:
/// `POST /repos { path, alias?, model? }` registers + indexes a new repo.
///
/// Per-repo routes are derived from this: `DELETE {REPOS_PATH}/:alias`,
/// `POST {REPOS_PATH}/:alias/reindex`, `GET {REPOS_PATH}/:alias/info`.
pub const REPOS_PATH: &str = "/repos";

/// Path prefix for the per-repo reindex HTTP API route.
/// Full path: `{REPOS_PATH}/{alias}{REPO_REINDEX_PATH_SUFFIX}`.
pub const REPO_REINDEX_PATH_PREFIX: &str = "/repos/";

/// Path suffix for the per-repo reindex HTTP API route.
pub const REPO_REINDEX_PATH_SUFFIX: &str = "/reindex";

/// Path suffix for the per-repo info HTTP API route.
/// Full path: `{REPOS_PATH}/{alias}{REPO_INFO_PATH_SUFFIX}`.
pub const REPO_INFO_PATH_SUFFIX: &str = "/info";

/// Health-check path served by `codesearch serve`.
pub const HEALTH_PATH: &str = "/health";

/// Unauthenticated liveness-probe path served by `codesearch serve`.
///
/// Unlike `HEALTH_PATH` (which reports the version and sits behind the
/// network-auth layer), this endpoint is ALWAYS reachable without an API key —
/// even on a non-localhost bind — and returns a fixed `{"status":"ok"}` body
/// with no version or repo information. Intended for container-orchestrator
/// liveness/readiness probes (e.g. Azure Container Apps) that cannot present
/// the Bearer key.
pub const HEALTHZ_PATH: &str = "/healthz";

/// MCP endpoint path served by `codesearch serve` (streamable HTTP).
pub const MCP_ENDPOINT_PATH: &str = "/mcp";

/// POST endpoint that stops a running serve instance gracefully — the same
/// cancellation the TUI's `q` key and Ctrl+C trigger (drain, helper-children
/// cleanup, access-time persist, `serve_url` removal). A management endpoint:
/// requires the admin key when `CODESEARCH_SERVE_API_KEY` is set.
pub const SHUTDOWN_PATH: &str = "/shutdown";

/// File name (under the config dir) where `codesearch serve` records its URL
/// at boot, for `serve stop`, hooks and the standalone TUI to find the
/// running instance.
pub const SERVE_URL_FILE: &str = "serve_url";

/// Status endpoint path served by `codesearch serve`.
/// Returns JSON snapshot of all repo states, sessions, and CPU usage.
pub const STATUS_PATH: &str = "/status";

/// Indexing-freshness endpoint path served by `codesearch serve`.
///
/// Cheap single-question probe for the grep-guard hook (and any caller that
/// needs to distinguish "no results" from "index mid-rebuild"): takes
/// `?path=<absolute path>`, resolves the containing registered repo, and
/// returns `{"covered":bool,"alias":..,"indexing":bool,"waited_ms":n}` —
/// `indexing` is true while that repo has an active (non-stale) reindex in
/// flight, which includes the full refresh fired by a branch switch.
///
/// `&wait=<seconds>` makes it a long poll: the server holds the request until
/// those markers clear (a Notify fan-out, not a timer) or the wait expires,
/// and answers with the state at that moment, so a caller waits on one
/// request instead of re-probing. `waited_ms` reports the hold, which is how
/// a client tells this server from one that ignores the parameter. Same auth class as
/// [`STATUS_PATH`]: reachable without the admin key on localhost, protected
/// by `require_auth_for_network` on network binds. `/healthz` remains the
/// ONLY always-unauthenticated endpoint — liveness and freshness are
/// different questions and stay on different paths.
pub const INDEXING_PATH: &str = "/indexing";

/// Remotes endpoint path served by `codesearch serve`.
///
/// Observability companion to [`STATUS_PATH`]: lists the configured federation
/// peers (the `remotes` map from `repos.json`) so an operator can see which
/// remotes this serve fans out to. Read-only and status-like — reachable
/// without the admin key on localhost, protected only by
/// `require_auth_for_network` on network binds (NOT in the `is_management`
/// set). **Never** exposes `api_key`: the handler projects each peer into a
/// dedicated `RemotePeerInfo` struct that structurally omits the secret.
pub const REMOTES_PATH: &str = "/remotes";

/// REST search endpoint (federation-friendly HTTP mirror of the `search` MCP
/// tool). POST a `SearchRequest` body; returns the tool's JSON payload.
pub const SEARCH_PATH: &str = "/search";

/// REST find endpoint (HTTP mirror of the `find` MCP tool).
/// POST a `FindRequest` body.
pub const FIND_PATH: &str = "/find";

/// REST explore endpoint (HTTP mirror of the `explore` MCP tool).
/// POST an `ExploreRequest` body.
pub const EXPLORE_PATH: &str = "/explore";

/// REST get-chunk endpoint (HTTP mirror of the `get_chunk` MCP tool).
/// GET `/chunk/{id}?context_lines=&project=&group=`.
pub const CHUNK_PATH: &str = "/chunk/{id}";

/// REST find-impact endpoint (HTTP mirror of the `find_impact` MCP tool).
/// POST a `FindImpactRequest` body; returns the tool's JSON payload
/// (busy envelope and index-freshness fields included).
pub const FIND_IMPACT_PATH: &str = "/find-impact";

/// REST refresh-symbols endpoint (HTTP mirror of the `refresh_symbol_index`
/// MCP tool). POST a `RefreshSymbolsRequest` body; the tool's text payload
/// comes back as `{ "content": ..., "is_error": ... }`. The one non-read-only
/// mirror: it triggers the serve-orchestrated symbol rebuild (sha no-op,
/// in-flight slot, per-language outcomes), so the audit harvest can start a
/// refresh without an MCP session.
pub const REFRESH_SYMBOLS_PATH: &str = "/refresh-symbols";

/// How long an open repo may remain idle (no queries) before it is evicted.
/// Eviction closes the DB handles, stops the FSW, and releases memory.
/// The repo is automatically re-opened on the next query.
/// Override with `CODESEARCH_REPO_IDLE_TIMEOUT_SECS`.
pub const REPO_IDLE_TIMEOUT_SECS: u64 = 30 * 60; // 30 minutes

/// Idle MCP session reap bound (rmcp `LocalSessionManager` keep_alive).
/// A wedged session keeps its socket and its FIFO-serialized worker alive
/// indefinitely; 30 minutes is far beyond any human pause in local
/// interactive use, yet guarantees a stuck session eventually goes away
/// without a serve restart.
pub const MCP_IDLE_SESSION_SECS: u64 = 30 * 60; // 30 minutes

/// How often the idle-reaper background task checks for repos to evict.
pub const REAPER_INTERVAL_SECS: u64 = 5 * 60; // 5 minutes

/// Minimum spacing between worktree-discovery passes. The status refresher
/// drives discovery on its own (sub-10s) cadence, and each pass spawns one
/// `git worktree list` per registered repo — the throttle keeps that a
/// bounded cost. Also the head start the serve gives its startup phases:
/// the first pass runs one interval after boot, never during warmup.
pub const WORKTREE_DISCOVERY_INTERVAL_SECS: u64 = 60;

/// Upper bound for a semantic search's `wait_secs` — the time it may hold
/// the tool call open waiting for a repo's first vector-index build to
/// finish. Kept under typical MCP client timeouts so a caller that asks for
/// more still gets an answer, not a client-side disconnect.
pub const SEARCH_WAIT_MAX_SECS: u64 = 120;

/// Longest a query waits for another task's cold open of the same repo.
/// Kept well under the MCP client's request timeout so the caller gets a
/// "retry shortly" error instead of a cancelled request whose handler lingers.
pub const REPO_OPEN_WAIT_SECS: u64 = 20;

/// Environment variable to override the repo idle timeout.
pub const REPO_IDLE_TIMEOUT_ENV: &str = "CODESEARCH_REPO_IDLE_TIMEOUT_SECS";

/// Repos whose persisted last use is older than this many days are NOT opened
/// by the phase-1 startup warmup — they open lazily on the first tool call
/// that names them. Bounds the serve's resident footprint: every warmed repo
/// maps its whole index (LMDB/Tantivy pages land in the working set), so
/// warming every registered repo pinned ~17 GB of file-backed cache right
/// after boot while the private heap stayed at ~0.3 GB. Repos with no
/// recorded use are treated as older than any age and stay cold too.
/// `0` disables the gate (warm everything, the historical behavior).
/// Override with `CODESEARCH_WARMUP_MAX_AGE_DAYS`.
pub const DEFAULT_WARMUP_MAX_AGE_DAYS: u64 = 5;

/// Environment variable to override the warmup max age (in days; 0 = off).
pub const WARMUP_MAX_AGE_DAYS_ENV: &str = "CODESEARCH_WARMUP_MAX_AGE_DAYS";

/// Set to `0` to skip the phase-2 startup symbol-rebuild pass entirely.
/// Phase-2 compiles whole solutions (scip-csharp), and a registry of stale
/// C# repos can saturate the machine for a long window right after boot —
/// with the warmup age gate skipping their phase-1 open, an eager phase-2
/// turned every serve start into a compile storm. `0` defers all rebuilds
/// to the watcher/branch-change/explicit paths.
pub const PHASE2_SYMBOL_REBUILD_ENV: &str = "CODESEARCH_PHASE2_SYMBOL_REBUILD";

/// Idle-reaper auto-compact cadence: an evicted repo whose
/// `last_compact_unix_ms` (metadata.json) is older is compacted right after
/// eviction. `0` disables auto-compaction (manual `index compact` still
/// works). Override with `CODESEARCH_COMPACT_INTERVAL_DAYS`.
pub const DEFAULT_COMPACT_INTERVAL_DAYS: u64 = 5;

/// Environment variable to override the auto-compact cadence (days; 0 = off).
pub const COMPACT_INTERVAL_DAYS_ENV: &str = "CODESEARCH_COMPACT_INTERVAL_DAYS";

/// Delay before an auto-compact task starts after the idle reaper evicted
/// the repo — the evicted FSW task drains asynchronously, and compacting
/// against a not-yet-closed mmap fails with a sharing violation.
pub const AUTO_COMPACT_SETTLE_SECS: u64 = 30;

/// Bound on one compaction: the mdb copy takes the DB write lock for the
/// whole run, so a wedged lock would otherwise hold the copy-source env open
/// forever and wedge the repo behind the double-open guard (todo #334,
/// 2026-12-12 opencode incident). Base floor in seconds.
pub const COMPACT_TIMEOUT_BASE_SECS: u64 = 300;

/// Added per 100 MB of `data.mdb` (a 2.2 GB index gets ~12 min).
pub const COMPACT_TIMEOUT_SECS_PER_100MB: u64 = 20;

/// Hard cap on the per-compaction bound.
pub const COMPACT_TIMEOUT_MAX_SECS: u64 = 1800;

/// The cooperative timeout for one compaction of `old_bytes` (see
/// [`COMPACT_TIMEOUT_BASE_SECS`]).
pub fn compact_timeout_secs(old_bytes: u64) -> u64 {
    let per_size = old_bytes / (100 * 1024 * 1024) * COMPACT_TIMEOUT_SECS_PER_100MB;
    (COMPACT_TIMEOUT_BASE_SECS + per_size).min(COMPACT_TIMEOUT_MAX_SECS)
}

// --- Cloud keep-warm (scale-to-zero suspend after idle) ----------------------

/// URL serve self-pings (its own ingress FQDN) to stay warm while active.
///
/// In a scale-to-zero host (e.g. Azure Container Apps), no ingress traffic →
/// the platform suspends the replica after its cooldown. While the most recent
/// real tool call is younger than `IDLE_SUSPEND_SECS_ENV`, serve periodically
/// GETs `<url>/healthz` to generate ingress traffic and stay warm. Once idle
/// exceeds that window it stops, letting the host suspend; the next real
/// request wakes it automatically. Empty/unset disables keep-warm.
///
/// Set via `--keep-warm-url` or this env var (flag takes precedence).
pub const KEEP_WARM_URL_ENV: &str = "CODESEARCH_KEEP_WARM_URL";

/// Environment variable to override the idle-before-suspend window.
pub const IDLE_SUSPEND_SECS_ENV: &str = "CODESEARCH_IDLE_SUSPEND_SECS";

/// Default idle window before serve stops self-pinging and lets the host
/// suspend the replica (2 hours).
pub const DEFAULT_IDLE_SUSPEND_SECS: u64 = 2 * 60 * 60;

/// How often the keep-warm task pings its own ingress while active.
pub const KEEP_WARM_INTERVAL_SECS: u64 = 2 * 60; // 2 minutes

// --- MCP proxy idle-disconnect (client side of scale-to-zero) -----------------

/// Environment variable to override how long the local `codesearch mcp` proxy
/// keeps its HTTP MCP session to the remote `codesearch serve` open while no
/// tool calls are flowing.
///
/// This is the client-side counterpart of `IDLE_SUSPEND_SECS_ENV`: a single
/// long-lived Streamable-HTTP session registers as a permanently open request at
/// the remote's ingress, so a scale-to-zero host (e.g. Azure Container Apps with
/// a KEDA HTTP scaler) never observes 0 concurrent requests and never suspends
/// the replica. Closing the session while idle lets it scale down; the next tool
/// call reconnects on demand.
pub const MCP_PROXY_IDLE_DISCONNECT_SECS_ENV: &str = "CODESEARCH_MCP_PROXY_IDLE_DISCONNECT_SECS";

/// Default idle window before the local MCP proxy closes its connection to the
/// remote serve hub (1 minute).
///
/// Deliberately short: it has to elapse *before* the host's own scale-in
/// cooldown can start, otherwise the replica never gets the chance to suspend
/// after real use stops. Still long enough that closely-spaced tool calls (an
/// agent issuing `search` → `get_chunk` → `find` in sequence) reuse one session
/// instead of thrashing connect/teardown.
///
/// `0` disables idle-disconnect entirely, restoring the previous behaviour of
/// one connection held open for the whole lifetime of the proxy process.
pub const DEFAULT_MCP_PROXY_IDLE_DISCONNECT_SECS: u64 = 60;

/// How often the MCP proxy's idle-checker task ticks. Bounds how long past the
/// configured window a connection may linger before being closed.
pub const MCP_PROXY_IDLE_CHECK_INTERVAL_SECS: u64 = 10;

/// Default per-peer federation request timeout (seconds) when a remote peer
/// does not specify its own `timeout_secs`. Shared by the federation client
/// and the `remote` CLI command so both report/apply the same default.
pub const DEFAULT_REMOTE_TIMEOUT_SECS: u64 = 15;

/// How long after a federated peer's `/status` refresh the embedded TUI still
/// considers that peer's activity "live" before reverting the activity column to
/// a stale `-`.
///
/// There is **no background `/status` poll of a federated peer at all**: a peer
/// is contacted only when a real tool call hits it (event-driven, see
/// `ServeState::record_remote_peer_activity`) or on an explicit operator
/// keypress (`i` info overlay). Outside of active use a mount's activity column
/// simply reads `-`, so this window only governs how long a *poked* value stays
/// visible before going stale again.
pub const REMOTE_ACTIVITY_FRESH_SECS: u64 = 5 * 60; // 5 minutes

/// Cadence of the embedded TUI's **config-only** mounted-remote row rebuild.
///
/// This tick issues NO HTTP to any peer: it re-reads the repos config (via
/// `ServeState::config_snapshot`) and rebuilds the mounted-remote rows so
/// mount/unmount edits and `l` reloads show up promptly. Because it never
/// contacts a peer it cannot wake a scale-to-zero replica, which is precisely
/// why it is safe to run on a short interval.
pub const REMOTE_ROW_REFRESH_SECS: u64 = 5;

/// Maximum wall-clock duration a single reindex may take before its
/// `active_reindexes` entry is considered **stale** (leaked).
///
/// Background indexing tasks (`reindex_handler`, `add_repo_handler`,
/// `spawn_force_reindex`, `trigger_symbol_rebuild`, and the file-watcher
/// branch-change callback) insert into `active_reindexes` at the start and
/// remove at the end.  Some of these tasks run inside fire-and-forget
/// `tokio::spawn` calls whose `JoinHandle` is discarded — a panic or
/// cancellation between insert and remove silently leaks the entry, leaving
/// the TUI stuck on "Indexing" forever.
///
/// Rather than chase every leak path, a marker older than this threshold is
/// treated as absent by all read sites (`repo_statuses_lightweight`,
/// `evict_idle_repos`, and the reindex 409 guard) and lazily evicted — but
/// only when no tracked indexing task for the alias is still alive. A live
/// task (queued on the job gate, or in a long uninterruptible build) renews
/// its marker instead, so a backlog drains rather than being cancelled as
/// "leaked"; the system stays self-healing for genuinely dead tasks without
/// killing slow ones.
///
/// 30 minutes is deliberately generous: a force reindex of a very large repo
/// or a full scip-csharp solution rebuild can legitimately take many minutes.
/// Override with `CODESEARCH_MAX_INDEXING_SECS`.
pub const MAX_INDEXING_SECS: u64 = 30 * 60; // 30 minutes

/// Environment variable to override the maximum indexing duration.
pub const MAX_INDEXING_SECS_ENV: &str = "CODESEARCH_MAX_INDEXING_SECS";

/// Upper bound on `GET /indexing?wait=<seconds>`, so a caller cannot pin a
/// connection (and its worker) indefinitely. The grep guard asks for 120 s,
/// which leaves room for a large repository's refresh without letting a
/// malicious or buggy caller hold a request open for minutes.
pub const MAX_INDEXING_WAIT_SECS: f64 = 300.0;

/// How often a flow without its own progress callback (the SCIP symbol
/// rebuild) renews its indexing marker so it never ages out at
/// `MAX_INDEXING_SECS` mid-run. Must stay well below that threshold.
pub const INDEXING_MARKER_HEARTBEAT_SECS: u64 = 60;

/// Upper bound on how long a symbol rebuild waits for its alias's text
/// pass to finish and free memory to recover above the
/// `CODESEARCH_MIN_FREE_MB` floor before spawning its (multi-GiB) helper.
/// Bounded, never unbounded: a stuck text pass must not pin the rebuild
/// forever — after the cap it proceeds with a warning, restoring the old
/// behaviour. 15 min covers a full force-reindex embed wave.
pub const SYMBOL_REBUILD_ADMISSION_WAIT_SECS: u64 = 900;

/// Environment override for [`SYMBOL_REBUILD_ADMISSION_WAIT_SECS`] —
/// exists so tests can shrink the budget instead of sleeping minutes.
pub const SYMBOL_REBUILD_ADMISSION_WAIT_SECS_ENV: &str =
    "CODESEARCH_SYMBOL_REBUILD_ADMISSION_WAIT_SECS";

/// [`SYMBOL_REBUILD_ADMISSION_WAIT_SECS`] from the environment.
pub fn symbol_rebuild_admission_wait_secs() -> u64 {
    env_resolved(
        SYMBOL_REBUILD_ADMISSION_WAIT_SECS_ENV,
        SYMBOL_REBUILD_ADMISSION_WAIT_SECS,
    )
}

/// How long an MCP handler may wait for the vector-store read lock before
/// giving up with a "store busy" error.
///
/// A handler queued on this lock keeps its `Arc<SharedStores>` — and with it
/// the repo's LMDB env and `.writer.lock` — alive for the whole wait, and a
/// cancelled rmcp request does not reliably drop its handler future. An
/// unbounded wait therefore pinned stores open long after the client gave
/// up, blocking idle eviction and writer-lock recovery. The bound also turns
/// a wait behind a long `build_index()` into a retryable error instead of a
/// hang. Generous by design: it must outlast any legitimate reader queue
/// behind a single batch or graph build, not the whole warmup.
pub const STORE_LOCK_WAIT_SECS: u64 = 300;

/// Environment variable overriding [`STORE_LOCK_WAIT_SECS`].
pub const STORE_LOCK_WAIT_SECS_ENV: &str = "CODESEARCH_STORE_LOCK_WAIT_SECS";

/// How long a lazy embedding-model load may take before it is abandoned
/// with an actionable error.
///
/// `EmbeddingService::with_cache_dir` resolves model files through hf-hub,
/// which on a cold cache means a network download. On networks that
/// black-hole the model host this fetch never completes — and never errors —
/// so an unbounded load wedges every caller stuck on the model's init lock
/// (observed as a whole-night serve stall). The bound turns that into a
/// fail-fast error pointing at `codesearch setup`; generous enough to let a
/// legitimate first-time download through.
pub const MODEL_LOAD_TIMEOUT_SECS: u64 = 600;

/// Environment variable overriding [`MODEL_LOAD_TIMEOUT_SECS`].
pub const MODEL_LOAD_TIMEOUT_SECS_ENV: &str = "CODESEARCH_MODEL_LOAD_TIMEOUT_SECS";

/// Total number of attempts (initial request + retries) the federation client
/// makes against a remote peer that answers with a transient HTTP status
/// (502/503/504). Federated peers commonly run on scale-to-zero hosts (Azure
/// Container Apps): the first request after an idle period can hit a cold
/// start and surface as a 503 even though the peer is perfectly healthy. A
/// short bounded retry inside the active tool call absorbs most cold starts
/// before the caller ever sees them. This is NOT a poll: retries only happen
/// while a user-initiated tool call is already in flight against that peer
/// (the "never contact a federated peer on a cadence" rule in AGENTS.md is
/// about timers, and stays intact).
pub const REMOTE_PEER_RETRY_ATTEMPTS: u32 = 3;

/// Backoff (milliseconds) between federation retry attempts, one entry per
/// retry (so `REMOTE_PEER_RETRY_ATTEMPTS - 1` entries; the last entry is
/// reused if there are ever more retries than entries). Short by design —
/// the retry exists to catch a peer that is already warming, not to outwait
/// a long deployment. If the peer is still transient-failing after the last
/// attempt, the error message tells the caller to retry the same call in
/// ~30s instead of blocking the tool call longer.
pub const REMOTE_PEER_RETRY_BACKOFF_MS: &[u64] = &[3000, 8000];

/// Environment variable overriding every federation retry backoff with a
/// single millisecond value (test hook so retry tests don't sleep for real).
pub const REMOTE_PEER_RETRY_BACKOFF_ENV: &str = "CODESEARCH_REMOTE_RETRY_BACKOFF_MS";

/// Cadence of the background status-snapshot refresher (seconds). Read
/// endpoints answer from the stored snapshot, so this only trades staleness
/// (`snapshot_age_secs`) for probing cost — under load the cadence
/// stretches on its own; this knob only sets the idle pace.
pub const STATUS_REFRESH_SECS_ENV: &str = "CODESEARCH_STATUS_REFRESH_SECS";

/// Wake sweep poll interval (seconds): how often the serve re-reads the HEAD
/// file of every registered repo it does not currently watch (Warm/evicted),
/// so a branch switch on an idle repo starts converging the indexes instead
/// of waiting for the first MCP call to cold-open the repo.
pub const WAKE_POLL_SECS_ENV: &str = "CODESEARCH_WAKE_POLL_SECS";

/// Default wake poll interval; a switch detected at poll N wakes the repo
/// after the branch-flush quiet window on top, so repeated switches
/// coalesce rather than restart the reindex.
pub const WAKE_POLL_DEFAULT_SECS: u64 = 15;

/// Kill-switch for the wake sweep ("0"/"false" disables; default on).
pub const WAKE_ENABLED_ENV: &str = "CODESEARCH_WAKE_ENABLED";

/// Cooperative join window (seconds) for `await_index_task` and
/// `await_fsw_shutdown`: how long a background indexing / file-watcher task
/// is given to observe its `CancellationToken` and exit on its own before it
/// is force-aborted. Kept short so a stuck task cannot wedge `remove_repo`;
/// the follow-on DB-delete retry budget (`DB_DELETE_RETRY_BUDGET_SECS`) is
/// the outer bound for the whole shutdown.
pub const BG_TASK_COOPERATIVE_TIMEOUT_SECS: u64 = 5;

/// How long a `force` reindex waits (seconds) for an preempted in-flight
/// pass to observe its cancellation and release the alias's indexing
/// marker before giving up with a 409. Cancellation lands at the next
/// batch/phase boundary (`ensure_indexing_active`), and one large GPU
/// embed batch runs for minutes, so the budget must cover one batch —
/// 5 s (the cooperative join window) is far too tight here.
pub const FORCE_PREEMPT_WAIT_SECS: u64 = 360;

/// Total wall-clock budget (seconds) `remove_repo` spends retrying a locked
/// `.codesearch.db` delete after the background task is aborted. An indexing
/// task that ignores its token is force-aborted, but its `Arc<SharedStores>`
/// / LMDB handles are only released once the runtime finishes dropping the
/// aborted future; this budget covers that release window plus any OS
/// handle-close lag on Windows.
pub const DB_DELETE_RETRY_BUDGET_SECS: u64 = 60;

/// Initial backoff (milliseconds) for the locked-DB delete retry loop in
/// `remove_repo`; doubled each attempt up to `DB_DELETE_RETRY_BACKOFF_CAP_MS`.
pub const DB_DELETE_RETRY_INITIAL_MS: u64 = 200;

/// Upper bound (milliseconds) for the exponential backoff between locked-DB
/// delete retries in `remove_repo`.
pub const DB_DELETE_RETRY_BACKOFF_CAP_MS: u64 = 2000;

/// Poll interval (milliseconds) for the in-process LMDB-holder release wait
/// inside `remove_repo`'s locked-DB delete retry loop. After a lock-class
/// delete failure the loop polls `lmdb_registry::open_holders_under` at this
/// cadence until every in-process env under the DB dir is released (or
/// `DB_DELETE_RETRY_BUDGET_SECS` expires), so the next attempt runs against
/// an actually-unlocked directory instead of burning attempts blind.
pub const DB_DELETE_ENV_RELEASE_POLL_MS: u64 = 100;

/// Unallocated margin (seconds) the CLI's delegated `DELETE /repos/{alias}`
/// request adds on top of serve's legitimate worst-case removal time —
/// `DB_DELETE_RETRY_BUDGET_SECS` plus one `BG_TASK_COOPERATIVE_TIMEOUT_SECS`
/// per cooperative join (FSW task + index task) — so the CLI receives
/// serve's honest locked-DB outcome (`db_deleted` / payload) instead of its
/// own request timeout firing first. The shared delegation client's 3 s
/// total timeout is fine for the `/health` probe but far shorter than a
/// legitimate slow removal (warmup cancellation + env-release wait +
/// retries); `try_delegate_rm_to_serve` builds the DELETE its own client
/// sized from these constants.
pub const RM_DELEGATE_DELETE_MARGIN_SECS: u64 = 10;

/// Default embedding dimensions used when metadata is missing or unreadable.
pub const DEFAULT_EMBEDDING_DIMENSIONS: usize = 384;

/// Environment variable to override repos config file path.
pub const REPOS_CONFIG_ENV: &str = "CODESEARCH_REPOS_CONFIG";

/// Environment variable to override how deep relocation scans for a moved repo.
pub const RELOCATE_MAX_DEPTH_ENV: &str = "CODESEARCH_RELOCATE_MAX_DEPTH";

/// Default bounded depth for the relocation scan (directories below the nearest
/// existing ancestor of a stale repo path).
pub const DEFAULT_RELOCATE_MAX_DEPTH: usize = 3;

/// Environment variable to set MCP mode: "auto", "client", or "local".
pub const MCP_MODE_ENV: &str = "CODESEARCH_MCP_MODE";

/// Timeout for serve health probe in auto/client mode (milliseconds).
pub const MCP_HEALTH_PROBE_TIMEOUT_MS: u64 = 500;

/// Environment variable to override the scip-csharp helper path.
pub const SCIP_CSHARP_HELPER_ENV: &str = "CODESEARCH_SCIP_CSHARP";

/// Helper binary name for the C# symbol indexer (without extension).
pub const SCIP_CSHARP_HELPER_NAME: &str = "scip-csharp";

/// Subdirectory within the codesearch install dir where language helpers live.
pub const HELPERS_SUBDIR: &str = "helpers";

/// Debounce time in milliseconds for .cs file changes triggering a symbol rebuild.
pub const SCIP_CSHARP_DEBOUNCE_MS: u64 = 60_000; // 60 seconds

/// Maximum staleness a debounced Git HEAD-move flush may reach (milliseconds).
/// A continuous move storm keeps resetting the quiet window, so this cap
/// fires the flush regardless — the index must not stay stale forever.
pub const SCIP_BRANCH_DEBOUNCE_MAX_MS: u64 = 600_000; // 10 minutes

/// Above this many .csproj groups an incremental C# symbol rebuild falls
/// back to ONE full solution rebuild: each cold incremental run pays
/// workspace_open (16–67s measured), so past a few groups N runs cost more
/// than one Full (16 groups = ~10 min on 2026-11-24).
pub const CSHARP_MAX_INCREMENTAL_GROUPS: usize = 4;

/// Environment variable overriding the restore-pending retry interval in
/// seconds (issue #225). Values ≤ 0 or unparseable fall back to the
/// built-in interval (a zero interval would hot-spin the helper); tests
/// use 1 to exercise the retry loop in seconds instead of minutes.
pub const SCIP_RESTORE_RETRY_INTERVAL_SECS_ENV: &str = "CODESEARCH_RESTORE_RETRY_INTERVAL_SECS";

/// File names whose change invalidates NuGet restore state: the serve file
/// watcher fires a FULL C# symbol rebuild when any of these changes, not
/// just the per-project incremental (.cs) rebuild — a central-package-
/// management bump invalidates every project at once (issue #225). Must
/// stay in sync with the C# helper's `RestoreInputs` (helpers/csharp/
/// RestorePolicy.cs), which gates the workspace load on the same names.
/// Compared case-insensitively by the watcher.
pub const CSHARP_RESTORE_INPUT_FILES: &[&str] = &[
    "Directory.Packages.props",
    "Directory.Build.props",
    "Directory.Build.targets",
    "NuGet.config",
    "global.json",
];

/// LMDB database name for the SCIP symbols table.
pub const SCIP_SYMBOLS_DB_NAME: &str = "scip_symbols";

/// LMDB database name for the SCIP per-repo metadata table.
pub const SCIP_META_DB_NAME: &str = "scip_meta";

/// LMDB metadata key for the last rebuild timestamp.
pub const SCIP_REBUILD_TIMESTAMP_KEY: &str = "last_rebuild_ts";

/// LMDB metadata key for the git HEAD sha the symbol index was built for.
/// Written on rebuild when the repo HEAD is readable; absent means unknown
/// (never written, or git could not be read at build time).
pub const SCIP_HEAD_SHA_KEY: &str = "head_sha";

/// LMDB metadata key recording which symbol-key format generation an index
/// was built with. Written at every C# SCIP rebuild; `has_index` refuses an
/// index whose value is absent or differs from [`SCIP_KEY_FORMAT`], so a
/// change to the canonical key format forces exactly one rebuild instead of
/// old-format keys being served as fresh.
pub const SCIP_KEY_FORMAT_KEY: &str = "key_format";

/// LMDB metadata key holding a JSON array of index-level completeness
/// warnings from the last rebuild (workspace/MSBuild failures the helper
/// survived while still producing an index). Absent or empty = built clean.
/// Surfaced on every `find_impact` answer from that index — a reference
/// list out of a partially loaded solution may be missing callers.
pub const SCIP_INDEX_WARNINGS_KEY: &str = "index_warnings";

/// LMDB metadata key holding the JSON degraded-restore record from the
/// last C# rebuild (todo #377): the projects whose individual
/// `dotnet restore` failed while the helper still produced an index from
/// surviving assets. Environment state — rendered as an agent-facing
/// hint on status, doctor and scopeable answers, never as a ⚠/ladder
/// state. Written-or-cleared on every rebuild, like
/// [`SCIP_INDEX_WARNINGS_KEY`].
pub const SCIP_RESTORE_DEGRADED_KEY: &str = "restore_degraded";

/// LMDB metadata key stamping which index-builder generation produced the
/// index (chunk file-meta cache and SCIP symbol meta alike).
/// The rebuild gates treat an index whose stamp is absent or differs from
/// [`INDEX_BUILDER_VERSION`] as stale: after a conventions change, serve
/// rebuilds the indexes itself at startup instead of waiting for a manual
/// command.
pub const SCIP_INDEX_BUILDER_VERSION_KEY: &str = "index_builder_version";

/// The value written for [`SCIP_INDEX_BUILDER_VERSION_KEY`] by this binary.
///
/// A HAND-BUMPED generation marker, deliberately NOT tied to the package
/// version: the patch version bumps on every merged PR, and a per-build
/// stamp wiped every repo's chunk cache and symbol indexes at each binary
/// swap (field incident 14–15 Oct 2026: ten patch bumps in one day meant a
/// full fleet re-embed per restart, and the long commit windows let the
/// Windows AV/Search-Indexer lock race kill builds, leaving repos
/// registered with 0 chunks). Bump this ONLY when the chunker or SCIP
/// conventions change shape — not for code or dependency changes that do
/// not alter what gets written.
pub const INDEX_BUILDER_VERSION: &str = "2026-10.1";

/// Stamp for the SCIP symbol indexes specifically. Split from
/// [`INDEX_BUILDER_VERSION`] so a SCIP-only convention change (the helper
/// now emits #line-mapped .razor/.cshtml paths) forces a symbol rebuild
/// WITHOUT a text re-embed wave: file_meta keeps comparing
/// [`INDEX_BUILDER_VERSION`].
pub const SCIP_INDEX_BUILDER_VERSION: &str = "2026-10.2";

/// Current value written for [`SCIP_KEY_FORMAT_KEY`]. Bump whenever the
/// canonical SCIP symbol key format produced by a language helper changes
/// shape (B4: C# generic arity / containing-type path / fully qualified
/// parameter types).
pub const SCIP_KEY_FORMAT: &str = "2";

/// `metadata.version` values accepted from `scip-csharp index` output; the
/// later version adds the optional precomputed `references` list.
pub const SCIP_CSHARP_INDEX_VERSIONS: &[&str] = &["2.0", "2.1"];

/// LMDB metadata key recording how much of `scip_ref_cache` a C# rebuild
/// precomputed. Absent means the index predates the stamp and is stale.
pub const SCIP_REFS_COVERAGE_KEY: &str = "refs_coverage";

/// Every symbol has a cache entry, empty when nothing references it.
pub const SCIP_REFS_COVERAGE_COMPLETE: &str = "complete";

/// Only symbols with at least one reference are cached; a miss resolves lazily.
pub const SCIP_REFS_COVERAGE_PARTIAL: &str = "partial";

/// Nothing was precomputed; every reference lookup resolves lazily.
pub const SCIP_REFS_COVERAGE_LAZY: &str = "lazy";

/// Coverage stamp written by a PROJECT-SCOPED run (`RebuildScope::Files`
/// incrementals and `RebuildScope::Project` rebuilds both pass
/// `project=Some`, so their references are project-local and can never
/// claim solution-wide truth). Accepted as fresh: it is the steady state
/// between incrementals, and queries resolve any cache miss on demand.
/// Distinct from `lazy`, which marks a FULL-scope run that produced no
/// references at all (pre-2.1 helpers) and must rebuild once.
pub const SCIP_REFS_COVERAGE_INCREMENTAL: &str = "incremental";

/// LMDB table mapping `(file:line)` positions to `[symbol_keys]`.
/// Used for O(1) position-based symbol lookup.
pub const SCIP_POSITION_DB_NAME: &str = "scip_positions";

/// LMDB table mapping simple names (last segment of SCIP symbol)
/// to `[full_symbol_keys]`. Used for O(1) fuzzy symbol lookup.
pub const SCIP_SIMPLE_NAMES_DB_NAME: &str = "scip_simple_names";

/// LMDB table caching on-demand reference results from `scip-csharp find-refs`.
/// Key: full SCIP symbol key. Value: `[v1, bincode(Vec<StoredReference>)]` (same
/// format as `scip_symbols`). Populated on first `find_impact` call for a symbol;
/// cleared when the definition index is rebuilt. Gives O(1) lookup on 2nd+ calls.
pub const SCIP_REF_CACHE_DB_NAME: &str = "scip_ref_cache";

/// LMDB table caching per-symbol completeness warnings from on-demand
/// reference resolution (`scip-csharp find-refs`).
/// Key: full SCIP symbol key. Value: `[v1, bincode(Vec<String>)]` (same wire
/// format as the key lists). Non-empty means the cached references may be
/// INCOMPLETE — a helper failure was survived rather than fatal. Empty
/// warnings are REMOVED rather than stored, so absence means "complete" and
/// a later clean re-resolution clears a stale warning.
pub const SCIP_REF_WARNINGS_DB_NAME: &str = "scip_ref_warnings";

/// Per-symbol record of the resident rust-analyzer's part in the last
/// find_impact answer for that key (`live`/`not_loaded`/`unavailable` —
/// the persisted states; `disabled` is derived from the env var at read
/// time and never stored). Key: full SCIP symbol key. Value: the state
/// string. Written by the Rust merge path on every exit so the answer
/// envelope (and a warm retry) can report it beside `index_stale`.
pub const SCIP_RESIDENT_STATE_DB_NAME: &str = "scip_resident_state";

/// Resident rust-analyzer answered live — the answer merged the current
/// working tree, so `index_stale` alone does not require a refresh.
pub const RESIDENT_STATE_LIVE: &str = "live";
/// workspace/symbol search kind for the resident rust-analyzer: the
/// default `only_types` hides plain functions added after the rebuild.
pub const SCIP_RUST_WS_SYMBOL_KIND: &str = "all_symbols";
/// workspace/symbol result limit for the resident rust-analyzer — the
/// protocol default (128) is low for a workspace-wide name query.
pub const DEFAULT_SCIP_RUST_WS_SYMBOL_LIMIT: u64 = 512;

/// No resident was loaded when the query ran; a background load was
/// kicked off and later queries get live answers.
pub const RESIDENT_STATE_NOT_LOADED: &str = "not_loaded";
/// The resident exists but did not contribute: still indexing, dead,
/// sync failed, crate graph stale, or no usable definition anchor.
pub const RESIDENT_STATE_UNAVAILABLE: &str = "unavailable";
/// The resident layer is switched off (`CODESEARCH_SCIP_RUST_RESIDENT=0`).
pub const RESIDENT_STATE_DISABLED: &str = "disabled";

/// Language identifier for the C# symbol indexer.
/// Used as a key in `SymbolIndexerRegistry` lookups and TUI status maps.
pub const LANG_CSHARP: &str = "csharp";

/// Language identifier for the TypeScript symbol indexer.
/// Used as a key in `SymbolIndexerRegistry` lookups and TUI status maps.
pub const LANG_TYPESCRIPT: &str = "typescript";

/// Leading SCIP scheme token of every canonical C# symbol key
/// (`csharp . . . Type#Member().`).
pub const SCIP_SCHEME_CSHARP: &str = "csharp";

/// Leading SCIP scheme token of every canonical TypeScript symbol key, as
/// `scip-typescript` emits it (`scip-typescript npm pkg 1.0.0 ...`).
pub const SCIP_SCHEME_TYPESCRIPT: &str = "scip-typescript";

/// Environment variable override for the `scip-typescript` helper/CLI path.
/// When unset, the indexer falls back to `npx scip-typescript`.
pub const SCIP_TYPESCRIPT_HELPER_ENV: &str = "CODESEARCH_SCIP_TYPESCRIPT";

/// LMDB metadata key for the TypeScript indexer's last rebuild timestamp.
/// Namespaced per-language (unlike C#'s un-namespaced `SCIP_REBUILD_TIMESTAMP_KEY`)
/// so both adapters can safely share the same `scip_meta` table if ever merged.
pub const SCIP_TYPESCRIPT_REBUILD_TIMESTAMP_KEY: &str = "last_rebuild_ts:typescript";

/// TypeScript-specific key for `SCIP_HEAD_SHA_KEY` (the C# and TypeScript
/// adapters share one `scip_meta` table, so keys are language-prefixed).
pub const SCIP_TYPESCRIPT_HEAD_SHA_KEY: &str = "head_sha:typescript";

/// TypeScript-specific key for the index-warnings entry: a JSON array of
/// warnings from the LAST `scip-typescript` run. Non-empty means the index
/// may be incomplete (the run exited non-zero and partial output was kept);
/// an empty array is written on every clean rebuild so a successful reindex
/// clears stale warnings. Absence (indexes written before this key existed)
/// is read as complete — there is nothing to claim otherwise.
pub const SCIP_TYPESCRIPT_INDEX_WARNINGS_KEY: &str = "index_warnings:typescript";

/// TypeScript install-gate meta key (shared `scip_meta` table, language-
/// prefixed like every other TS key). `installing` while a proactive
/// dependency install runs, `failed` after one failed attempt, `ready`
/// after a successful one; the rebuild gate reconciles a leftover
/// `installing` from a crashed run at the next rebuild entry.
pub const SCIP_TYPESCRIPT_INSTALL_STATE_KEY: &str = "install_state:typescript";

/// TypeScript failed-install record meta key (shared `scip_meta` table).
/// Written after ONE failed package-manager run: JSON with the failure
/// time, the newest lockfile mtime at the failure and the `node_modules`
/// mtime after it (or absent). The next rebuild consults it before
/// starting the package manager again: unchanged inputs skip the retry,
/// a changed lockfile re-runs it, a newer `node_modules` (a manual
/// install) is never overwritten. Cleared on a successful install.
pub const SCIP_TYPESCRIPT_INSTALL_FAILED_KEY: &str = "install_failed:typescript";

/// Debounce window (ms) for the TypeScript file-watcher symbol rebuild.
/// Mirrors `SCIP_CSHARP_DEBOUNCE_MS` — a single quiet-period flush avoids
/// spawning `scip-typescript` once per saved file during a burst of edits.
pub const SCIP_TYPESCRIPT_DEBOUNCE_MS: u64 = 60_000; // 60 seconds

/// Debounce window (ms) for the Rust file-watcher leg (todo #339 Part 3).
/// Same quiet-gate shape as the C#/TS debounces; the flush forwards the
/// buffered `.rs` changes to a resident rust-analyzer (`didChangeWatched
/// Files`) or records index staleness when nothing is resident — it never
/// runs a batch rebuild (Rust has no incremental batch).
pub const SCIP_RUST_DEBOUNCE_MS: u64 = 60_000; // 60 seconds

/// Language identifier for the Rust symbol indexer (`rust-analyzer scip`).
pub const LANG_RUST: &str = "rust";

/// Language identifier for the Python symbol indexer (`scip-python`).
pub const LANG_PYTHON: &str = "python";

/// Leading SCIP scheme token of every canonical Rust symbol key, as
/// `rust-analyzer scip` emits it (`rust-analyzer cargo ...`).
pub const SCIP_SCHEME_RUST: &str = "rust-analyzer";

/// Leading SCIP scheme token of every canonical Python symbol key, as
/// `scip-python` emits it (`scip-python python ...`).
pub const SCIP_SCHEME_PYTHON: &str = "scip-python";

/// Environment variable override for the `rust-analyzer` helper path.
/// When unset, the indexer looks for `rust-analyzer` on `$PATH`.
pub const SCIP_RUST_HELPER_ENV: &str = "CODESEARCH_SCIP_RUST_ANALYZER";

/// Environment variable override for the `scip-python` helper path.
/// When unset, the indexer looks for `scip-python` on `$PATH`.
pub const SCIP_PYTHON_HELPER_ENV: &str = "CODESEARCH_SCIP_PYTHON";

/// Wall-clock budget for one batch helper run (`rust-analyzer scip`,
/// `scip-python index`): on overrun the child is killed and no index is
/// written — a hung helper must not block a rebuild forever.
pub const SCIP_CLI_HELPER_TIMEOUT_SECS_ENV: &str = "CODESEARCH_SCIP_HELPER_TIMEOUT_SECS";

/// Default batch-helper wall-clock budget in seconds. Provisional until the
/// todo #339 measurements land (codesearch ~250 files, zed ~3,200 files).
pub const DEFAULT_SCIP_CLI_HELPER_TIMEOUT_SECS: u64 = 900;

/// Above this many source files the batch adapters refuse the repo with
/// "not indexed, too large" instead of running the helper.
pub const SCIP_CLI_MAX_SOURCE_FILES_ENV: &str = "CODESEARCH_SCIP_MAX_SOURCE_FILES";

/// Default source-file ceiling for the batch adapters. Provisional until the
/// todo #339 measurements land; zed (~3,200 files) must stay under it.
pub const DEFAULT_SCIP_CLI_MAX_SOURCE_FILES: usize = 20_000;

/// Resolve an integer env override, falling back to the default on absence
/// or an unparseable value (same semantics as the pool's private resolver).
pub fn env_resolved<T: std::str::FromStr>(env: &str, default: T) -> T {
    match std::env::var(env) {
        Ok(raw) => raw.trim().parse().unwrap_or(default),
        Err(_) => default,
    }
}

/// Batch-helper wall-clock budget in seconds (env-overridable).
pub fn scip_helper_timeout_secs() -> u64 {
    env_resolved(
        SCIP_CLI_HELPER_TIMEOUT_SECS_ENV,
        DEFAULT_SCIP_CLI_HELPER_TIMEOUT_SECS,
    )
}

/// Batch-helper source-file ceiling for the batch adapters (env-overridable).
pub fn scip_max_source_files() -> usize {
    env_resolved(
        SCIP_CLI_MAX_SOURCE_FILES_ENV,
        DEFAULT_SCIP_CLI_MAX_SOURCE_FILES,
    )
}

/// Env override for the `refresh_symbol_index` tool's default wait budget.
pub const SYMBOL_REFRESH_TIMEOUT_SECS_ENV: &str = "CODESEARCH_SYMBOL_REFRESH_TIMEOUT_SECS";

/// Default wait budget (seconds) for a `refresh_symbol_index` call, per
/// language. Sized to one batch-helper budget; `0` waits indefinitely.
pub const DEFAULT_SYMBOL_REFRESH_TIMEOUT_SECS: u64 = 900;

/// Refresh-tool wait budget in seconds (env-overridable; `0` = no timeout).
pub fn symbol_refresh_timeout_secs() -> u64 {
    env_resolved(
        SYMBOL_REFRESH_TIMEOUT_SECS_ENV,
        DEFAULT_SYMBOL_REFRESH_TIMEOUT_SECS,
    )
}

/// LMDB metadata key for the Rust indexer's last rebuild timestamp
/// (shared `scip_meta` table, language-prefixed like every TS key).
pub const SCIP_RUST_REBUILD_TIMESTAMP_KEY: &str = "last_rebuild_ts:rust";

/// LMDB metadata key for the wall-clock START of the last Rust batch
/// rebuild (whole seconds), written in the same transaction as
/// [`SCIP_RUST_REBUILD_TIMESTAMP_KEY`] (which records the END). The
/// resident sync layer diffs the working tree against this instant: a
/// file with `mtime >= start - slack` changed since the rebuild and must
/// be forwarded to a resident rust-analyzer before it is trusted.
pub const SCIP_RUST_REBUILD_START_KEY: &str = "rebuild_start_ts:rust";

/// Slack subtracted from the rebuild-start timestamp when judging a
/// file's mtime: whole-second timestamps plus filesystem mtime
/// granularity can otherwise miss a file edited in the same second the
/// rebuild started.
pub const SCIP_RUST_SYNC_SLACK_SECS: u64 = 2;

/// Minimum interval between full `.rs` tree scans of one repo on the
/// resident-sync path (env `CODESEARCH_SCIP_RUST_SYNC_SCAN_MIN_MS`).
/// Bounds the scan cost when queries arrive in bursts; a shorter
/// interval only buys back files whose mtime is not yet visible.
pub const SCIP_RUST_SYNC_SCAN_MIN_MS: u64 = 2_000;
pub const SCIP_RUST_SYNC_SCAN_MIN_MS_ENV: &str = "CODESEARCH_SCIP_RUST_SYNC_SCAN_MIN_MS";

/// Set to `1` to render the TUI's language indicators as the plain-text
/// tags (`C#·`) instead of Nerd Font glyphs — for terminals whose font
/// cannot show the private-use-area codepoints (tofu blocks).
pub const TUI_ASCII_ICONS_ENV: &str = "CODESEARCH_TUI_ASCII_ICONS";

/// LMDB metadata key for the Python indexer's last rebuild timestamp.
pub const SCIP_PYTHON_REBUILD_TIMESTAMP_KEY: &str = "last_rebuild_ts:python";

/// Rust-specific key for the index HEAD sha (shared `scip_meta` table).
pub const SCIP_RUST_HEAD_SHA_KEY: &str = "head_sha:rust";

/// Python-specific key for the index HEAD sha (shared `scip_meta` table).
pub const SCIP_PYTHON_HEAD_SHA_KEY: &str = "head_sha:python";

/// Rust-specific key for the index-warnings entry: a JSON array of warnings
/// from the LAST `rust-analyzer scip` run; an empty array is written on every
/// clean rebuild. Absence is read as complete.
pub const SCIP_RUST_INDEX_WARNINGS_KEY: &str = "index_warnings:rust";

/// Python-specific key for the index-warnings entry (same contract as Rust's).
pub const SCIP_PYTHON_INDEX_WARNINGS_KEY: &str = "index_warnings:python";

/// LMDB metadata key for the Rust indexer's indexed-symbol count.
pub const SCIP_RUST_SYMBOL_COUNT_KEY: &str = "symbol_count:rust";

/// LMDB metadata key for the Python indexer's indexed-symbol count.
pub const SCIP_PYTHON_SYMBOL_COUNT_KEY: &str = "symbol_count:python";

/// Named LMDB database holding one key per indexed file, `<scheme> <path>`
/// (the same scheme token that prefixes the language's symbol keys). Written
/// at every rebuild from the parsed index's definition-file set; readers use
/// prefix scans for per-language scoped deletes and per-file coverage answers.
pub const SCIP_FILES_DB_NAME: &str = "scip_files";

/// Named LMDB database mapping a canonical SCIP symbol to the 0-based
/// file/line/column of its FIRST definition occurrence (LSP `Position`
/// semantics). Written at every batch rebuild; the consumer is the
/// rust-analyzer resident client, which must re-anchor a symbol key to a
/// live `textDocument/references` query. Rust/Python only — C#/TS resolve
/// through their own paths.
pub const SCIP_DEF_POSITIONS_DB_NAME: &str = "scip_def_positions";

/// Separator between a language's scheme token and the simple name inside a
/// `scip_simple_names` key (`<scheme>|<name>`), so two languages that share a
/// simple name never overwrite each other's candidate lists.
pub const SCIP_SIMPLE_NAME_SEP: &str = "|";

/// Environment variable bounding concurrent heavy scip-csharp work: the
/// serve phase-2 rebuild semaphore and the process-wide helper gate
/// (`symbols::helper_gate`). Parsed by [`parse_csharp_scip_concurrency`].
pub const CSHARP_SCIP_CONCURRENCY_ENV: &str = "CSHARP_SCIP_CONCURRENCY";

/// Default value for `CSHARP_SCIP_CONCURRENCY` when the env var is unset
/// or unparseable. 2: the helper gate runs at most one job per worktree
/// root, so a second slot can only ever parallelise work across different
/// worktrees — card #291's two-compiles-of-one-solution starvation cannot
/// recur (the per-root lock precedes the global slot).
pub const CSHARP_SCIP_CONCURRENCY_DEFAULT: usize = 2;

/// Upper clamp for `CSHARP_SCIP_CONCURRENCY`.
pub const CSHARP_SCIP_CONCURRENCY_MAX: usize = 4;

/// A helper-gate wait longer than this is logged at info level.
pub const CSHARP_HELPER_GATE_SLOW_WAIT_MS: u64 = 1_000;

/// A find_impact call slower than this counts as `slow` in the per-alias
/// latency tripwire the serve surfaces in `/status` (todo #317): gate
/// starvation and cold-open storms read as a rising slow-call count instead
/// of only as a hung audit.
pub const FIND_IMPACT_SLOW_MS: u64 = 2_000;

/// Parse a raw `CSHARP_SCIP_CONCURRENCY` value: unset or unparseable falls
/// back to the default; the result is clamped to
/// `[1, CSHARP_SCIP_CONCURRENCY_MAX]`.
pub fn parse_csharp_scip_concurrency(raw: Option<&str>) -> usize {
    raw.and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(CSHARP_SCIP_CONCURRENCY_DEFAULT)
        .clamp(1, CSHARP_SCIP_CONCURRENCY_MAX)
}

/// `CSHARP_SCIP_CONCURRENCY` from the environment, parsed by
/// [`parse_csharp_scip_concurrency`].
pub fn csharp_scip_concurrency() -> usize {
    parse_csharp_scip_concurrency(std::env::var(CSHARP_SCIP_CONCURRENCY_ENV).ok().as_deref())
}

/// Language-agnostic override for the process-wide helper gate capacity
/// (`symbols::helper_gate`): bounds ALL heavy helper spawns — scip-csharp
/// rebuilds/find-refs/resident loads, rust-analyzer batch + resident,
/// scip-python batch. Unset falls back to [`csharp_scip_concurrency`] so
/// existing `CSHARP_SCIP_CONCURRENCY` deployments keep their behaviour.
pub const SCIP_HELPER_CONCURRENCY_ENV: &str = "CODESEARCH_SCIP_HELPER_CONCURRENCY";

/// Gate capacity: `CODESEARCH_SCIP_HELPER_CONCURRENCY` when set and
/// parseable, else [`csharp_scip_concurrency`]. Same clamp as the C# knob.
pub fn scip_helper_concurrency() -> usize {
    match std::env::var(SCIP_HELPER_CONCURRENCY_ENV) {
        Ok(raw) => parse_csharp_scip_concurrency(Some(raw.trim())),
        Err(_) => csharp_scip_concurrency(),
    }
}

/// Maximum number of changed files chunked + embedded in a single in-memory
/// batch during `IndexManager::perform_incremental_refresh_with_stores`.
///
/// Without this cap, a single incremental refresh pass would read, chunk, and
/// embed the ENTIRE delta (every changed/new file since the last refresh) in
/// one unbounded `Vec`, before writing anything to the stores. This is safe
/// for normal incremental deltas (tens of files) but OOM'd a 1 vCPU / 2 GiB
/// `codesearch-serve` container when a vendor `docs` corpus roughly doubled in
/// one sync (2509 -> 5666 files): the in-process warmup tried to chunk+embed
/// thousands of files at once, exceeded available memory, and crash-looped.
///
/// Batching bounds peak memory to O(batch), not O(total delta), so a corpus
/// delta of any size can no longer OOM the process — it just takes longer,
/// spread across sequential batches.
///
/// Override at runtime with `CODESEARCH_INCREMENTAL_BATCH_SIZE`.
pub const INCREMENTAL_REFRESH_BATCH_SIZE: usize = 200;

/// Environment variable to override `INCREMENTAL_REFRESH_BATCH_SIZE`.
pub const INCREMENTAL_REFRESH_BATCH_SIZE_ENV: &str = "CODESEARCH_INCREMENTAL_BATCH_SIZE";

/// A single source line longer than this marks machine-generated minified or
/// bundled output (no `.min` suffix needed): measured in the field on a
/// customer repo — `pdf.worker.js` (one ~1 MB line) chunked into 8491
/// chunks, hundreds of MB of vector + text + FTS for content no search
/// should index. Such files are tracked with 0 chunks, like other
/// non-source assets.
pub const CHUNK_MINIFIED_LINE_CHARS: usize = 20_000;

/// Safety cap on chunks produced by ONE file: a file yielding more than this
/// floods the index regardless of origin (splitter pathology, generated
/// tables). The file is skipped whole — warn + 0 chunks — rather than
/// truncated, so it never re-appears as a partial ghost.
pub const CHUNK_MAX_CHUNKS_PER_FILE: usize = 2000;

/// Default LMDB map size (MB) for the SCIP symbol index per repo.
///
/// This is virtual address space, not physical memory. On POSIX and Windows the
/// OS only faults in pages that are actually written, so 512 MB has no RAM cost
/// on typical repos. Enterprise C# repos with thousands of symbols and their
/// reference caches can push past the old 64 MB limit.
///
/// Override at runtime with `CODESEARCH_SCIP_LMDB_MAP_MB` (integer, in MB).
pub const SCIP_LMDB_DEFAULT_MAP_SIZE_MB: usize = 512;

/// Environment variable to override the SCIP LMDB map size in megabytes.
/// When set, takes precedence over `SCIP_LMDB_DEFAULT_MAP_SIZE_MB`.
pub const SCIP_LMDB_MAP_SIZE_MB_ENV: &str = "CODESEARCH_SCIP_LMDB_MAP_MB";

/// Internal wall-clock budget (seconds) for a single `find_impact` reference
/// lookup.
///
/// A cold reference-cache miss makes the `find_impact` handler invoke the
/// external SCIP helper (`scip-csharp find-refs`), which can take several
/// minutes on a large solution. Without an internal deadline the MCP client
/// is the timeout mechanism: it aborts with an opaque `-32001 Request timed
/// out` and the calling agent falls back to plain-text search exactly when
/// the precise SCIP call graph is most useful. This budget makes the server
/// answer first with a structured busy envelope
/// (`{"busy": true, "state": ..., "waited_ms": ..., "advice": ...}`) while
/// the lookup continues in the background, so a retry is served warm from
/// the reference cache instead of cold again.
///
/// Override at runtime with `CODESEARCH_FIND_IMPACT_BUDGET_SECS` (integer
/// seconds). `0` disables the budget entirely, restoring the previous
/// unbounded-blocking behaviour. Unparseable values fall back to the default.
///
/// The default is deliberately BELOW typical MCP client timeouts (observed
/// live: an MCP client gave up at ~60s with `-32001` while the busy answer
/// was still being prepared at the 60s budget) — the structured busy answer
/// is only useful if it arrives before the client stops listening.
pub const DEFAULT_FIND_IMPACT_BUDGET_SECS: u64 = 45;

/// Environment variable to override `DEFAULT_FIND_IMPACT_BUDGET_SECS`.
pub const FIND_IMPACT_BUDGET_SECS_ENV: &str = "CODESEARCH_FIND_IMPACT_BUDGET_SECS";

/// Maximum number of resident SCIP helper workspaces (todo #115).
///
/// Admission control IS the memory governor: each resident workspace holds a
/// fully loaded Roslyn solution (1-2 GB on large solutions), so the pool cap
/// bounds total helper memory to `MAX_RESIDENT x heap cap`. A third repo's
/// lookup evicts the least-recently-used workspace — eviction is safe because
/// resolved references persist in the LMDB ref cache, so only latency is
/// lost, never data.
pub const DEFAULT_SCIP_MAX_RESIDENT_WORKSPACES: usize = 2;
pub const SCIP_MAX_RESIDENT_WORKSPACES_ENV: &str = "CODESEARCH_SCIP_MAX_RESIDENT";

/// Set to `0` to skip the phase-3 startup prewarm of resident workspaces.
/// Default on: after the symbol wave, serve loads the Roslyn workspace of the
/// most recently used C# repos (up to `CODESEARCH_SCIP_MAX_RESIDENT`) so the
/// first `find_impact` after a restart is warm.
pub const SCIP_RESIDENT_PREWARM_ENV: &str = "CODESEARCH_SCIP_RESIDENT_PREWARM";
pub const DEFAULT_SCIP_RESIDENT_PREWARM: bool = true;

/// Per-workspace managed-heap cap passed to the helper as
/// `DOTNET_GCHeapHardLimit` (bytes; the env var is interpreted as hex by the
/// .NET runtime, so the Rust side formats it without a prefix). A runaway
/// workspace fails fast at the cap instead of taking the machine with it —
/// the typed `failed` path turns that into an agent-actionable answer.
pub const DEFAULT_SCIP_WORKSPACE_HEAP_CAP: u64 = 1_610_612_736; // 1.5 GiB
pub const SCIP_WORKSPACE_HEAP_CAP_ENV: &str = "CODESEARCH_SCIP_WORKSPACE_HEAP_CAP";

/// Resident workspaces idle longer than this are torn down by lazy reaping
/// (checked on pool access). Restarting a workspace costs one solution load —
/// acceptable for an idle repo, which is exactly what the TTL measures.
pub const DEFAULT_SCIP_WORKSPACE_IDLE_SECS: u64 = 3600;
pub const SCIP_WORKSPACE_IDLE_SECS_ENV: &str = "CODESEARCH_SCIP_WORKSPACE_IDLE_SECS";

/// Bound on one in-place resident workspace update after a `Files` rebuild
/// (spawn-lock wait plus helper reply); on expiry the rebuild evicts instead.
pub const SCIP_RESIDENT_UPDATE_TIMEOUT_SECS: u64 = 30;
pub const SCIP_RESIDENT_UPDATE_TIMEOUT_SECS_ENV: &str =
    "CODESEARCH_SCIP_RESIDENT_UPDATE_TIMEOUT_SECS";

// ── Rust resident workspace pool (todo #339 Part 3) ────────────────────

/// Set to `0`/`false` to switch the whole Rust resident layer off: queries
/// never kick a background rust-analyzer load and always answer from the
/// stored batch index. Default on.
pub const DEFAULT_SCIP_RUST_RESIDENT: bool = true;
pub const SCIP_RUST_RESIDENT_ENV: &str = "CODESEARCH_SCIP_RUST_RESIDENT";

/// Max resident rust-analyzer workspaces, separate from the C# pool so the
/// two languages never evict each other's workspaces. One: a second
/// resident doubles peak memory for a workload that almost always
/// targets one repo, and the pool is LRU anyway.
pub const DEFAULT_SCIP_RUST_MAX_RESIDENT_WORKSPACES: usize = 1;
pub const SCIP_RUST_MAX_RESIDENT_WORKSPACES_ENV: &str = "CODESEARCH_SCIP_RUST_MAX_RESIDENT";

/// Concurrent Rust batch rebuilds (rust-analyzer scip), separate from
/// the C# helpers' budget: each run holds a full crate graph, and a
/// queued Rust rebuild must not consume the C# helpers' slots.
pub const DEFAULT_SCIP_RUST_BATCH_CONCURRENCY: usize = 1;
pub const SCIP_RUST_BATCH_CONCURRENCY_ENV: &str = "CODESEARCH_SCIP_RUST_BATCH_CONCURRENCY";

/// Resident rust-analyzer workspaces idle longer than this are torn down by
/// the same lazy reaping rule as the C# pool.
pub const DEFAULT_SCIP_RUST_WORKSPACE_IDLE_SECS: u64 = 3600;
pub const SCIP_RUST_WORKSPACE_IDLE_SECS_ENV: &str = "CODESEARCH_SCIP_RUST_WORKSPACE_IDLE_SECS";

/// Windows Job Object / RLIMIT_AS per-process memory cap for a resident
/// rust-analyzer (bytes). rust-analyzer has no built-in memory flag; the
/// enforced cap turns a runaway workspace into an allocation failure (process
/// dies → pool evicts → index labelled stale) instead of an OOM machine.
/// 3 GiB: 2 GiB proved too tight for the largest workspace (rust-analyzer
/// fast-failed mid-rebuild on this very repo); 25% under the old 4 GiB,
/// with the helper gate bounding concurrency.
pub const DEFAULT_SCIP_RUST_WORKSPACE_HEAP_CAP: u64 = 3_221_225_216; // 3 GiB
pub const SCIP_RUST_WORKSPACE_HEAP_CAP_ENV: &str = "CODESEARCH_SCIP_RUST_WORKSPACE_HEAP_CAP";

/// Memory cap for one-shot batch scip CLI runs (`rust-analyzer scip`,
/// `scip-python index`) — the heaviest helpers, previously spawned uncapped
/// on every platform. Same failure semantics as the resident cap: the
/// process dies at the cap and the rebuild reports a typed failure instead
/// of taking the machine down. 0 disables the cap. 4 GiB: 2 and 3 GiB both
/// fast-failed rust-analyzer on the largest indexed workspace (this repo,
/// ~262k refs) on a healthy machine — a cap below the workspace's real
/// need yields no index at all, which is worse than slow; the machine-level
/// bound is the helper gate's concurrency plus the CODESEARCH_MIN_FREE_MB
/// admission floor, not this number.
pub const DEFAULT_SCIP_CLI_BATCH_HEAP_CAP: u64 = 4_294_967_296; // 4 GiB
pub const SCIP_CLI_BATCH_HEAP_CAP_ENV: &str = "CODESEARCH_SCIP_CLI_BATCH_HEAP_CAP";

/// [`DEFAULT_SCIP_CLI_BATCH_HEAP_CAP`] from the environment, 0 = uncapped.
pub fn scip_cli_batch_heap_cap() -> u64 {
    env_resolved(SCIP_CLI_BATCH_HEAP_CAP_ENV, DEFAULT_SCIP_CLI_BATCH_HEAP_CAP)
}

/// Per-request wait budget for an LSP round-trip once the server is
/// quiescent. Generous: a cold `textDocument/references` on a large
/// workspace can take seconds, but a hung server must never pin a query
/// forever; the caller falls back to the stored index on error.
pub const SCIP_RESIDENT_REQUEST_TIMEOUT_SECS: u64 = 60;

/// Wait budget for the resident `initialize` handshake response.
pub const SCIP_RESIDENT_INIT_TIMEOUT_SECS: u64 = 30;

/// Grace period the resident kill path grants the LSP `shutdown` request
/// before the hard process kill.
pub const SCIP_RESIDENT_KILL_SHUTDOWN_SECS: u64 = 2;

/// Poll interval while waiting on a helper or server state flip (resident
/// quiescent flag, batch helper exit).
pub const SCIP_HELPER_WAIT_POLL_MS: u64 = 250;

/// How long a resident rust-analyzer reference query waits for the server
/// to report quiescent (workspace indexing done) before falling back to the
/// stored index labelled stale. Kept well under the find_impact budget.
pub const DEFAULT_SCIP_RUST_INDEXING_TIMEOUT_SECS: u64 = 30;
pub const SCIP_RUST_INDEXING_TIMEOUT_SECS_ENV: &str = "CODESEARCH_SCIP_RUST_INDEXING_TIMEOUT_SECS";

/// Poll interval while a resident update waits for the solution's spawn lock.
pub const SCIP_RESIDENT_UPDATE_LOCK_POLL_MS: u64 = 10;

/// Error prefix of a resident `update` reply whose edit needs a full
/// workspace reload.
pub const SCIP_SERVE_NEEDS_RELOAD_PREFIX: &str = "needs-reload";

/// Lowercase file-name suffixes of changes the resident workspace applies in
/// place through the helper's `update`.
pub const CSHARP_RESIDENT_SEND_SUFFIXES: &[&str] = &[
    ".cs",
    ".razor",
    ".cshtml",
    ".editorconfig",
    ".globalconfig",
    ".resx",
];

/// Lowercase file-name suffixes of project-graph files; only a workspace
/// reload absorbs a change to one.
pub const CSHARP_RESIDENT_RELOAD_SUFFIXES: &[&str] =
    &[".csproj", ".sln", ".slnx", ".props", ".targets"];

/// Lowercase whole file names of project-graph files, matched against the
/// lowercased file name.
pub const CSHARP_RESIDENT_RELOAD_FILES: &[&str] = &[
    "directory.packages.props",
    "packages.lock.json",
    "global.json",
];

/// How long (seconds) a budget-overrun `find_impact` lookup stays tracked
/// for retry observation. Must comfortably exceed the slowest legitimate
/// `scip-csharp find-refs` run (several minutes on a large solution): an
/// entry dropped while its lookup is still running would turn a retry into
/// a cold restart, voiding the dedupe the busy advice promises. Finished
/// entries are removed on their first retry read, so this cap only bounds
/// abandoned lookups.
pub const FIND_IMPACT_TRACK_TTL_SECS: u64 = 1800;

/// Debounce window (seconds) for persisting repos.json metadata updates.
/// Coalesces bursts of file changes into a single write.
pub const PERSIST_DEBOUNCE_SECS: u64 = 10;

/// File extensions that should never be indexed, regardless of content.
/// These are generated/compiled/binary-adjacent files with no semantic code value.
pub const ALWAYS_SKIP_EXTENSIONS: &[&str] = &[
    // Temporary / scratch files
    "tmp", "temp", "bak", "swp", "swo",  // Source maps (large, machine-generated)
    "map",  // Lock files
    "lock", // Package manifest locks
    "sum",  // go.sum
    // Compiled / bytecode output
    "pyc", "pyo", "pyd", "class", "o", "obj", "a", "lib", "so", "dll", "exe", "pdb", "ilk",
    // Archives
    "zip", "tar", "gz", "bz2", "xz", "7z", "rar", // Images / media
    "png", "jpg", "jpeg", "gif", "bmp", "ico", "svg", "webp", "tiff", "mp3", "mp4", "wav", "ogg",
    "avi", "mov", "mkv", // Fonts
    "woff", "woff2", "ttf", "otf", "eot", // Database / binary data
    "db", "sqlite", "sqlite3", "mdb", "ldb", // Document formats (not source code)
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", // Certificates / keys
    "pem", "crt", "cer", "key", "p12", "pfx", // Generated protobuf / IDL
    "pb",
];

/// Filename suffix patterns that should never be indexed.
/// Matched against the full filename (case-insensitive).
/// Handles compound extensions like `.min.js` that the extension check cannot catch.
pub const ALWAYS_SKIP_FILENAME_SUFFIXES: &[&str] = &[
    // Minified web assets
    ".min.js",
    ".min.css",
    ".min.mjs",
    // Bundled / compiled JS
    ".bundle.js",
    ".chunk.js",
    ".esm.js",
    // TypeScript declaration files (generated, not source)
    ".d.ts",
    ".d.mts",
    ".d.cts",
    // Generated protobuf
    ".pb.go",
    ".pb.cc",
    ".pb.h",
    "_pb2.py",
    // Generated gRPC
    "_grpc.pb.go",
    "_grpc_pb.js",
    // Generated GraphQL
    ".generated.ts",
    ".generated.graphql",
    // Generated C# (Razor gen, WPF/WinForms designers, source generators).
    // The watch-layer comment historically claimed .designer.cs was skipped;
    // it never was until now.
    ".g.cs",
    ".designer.cs",
    // Snapshot test output
    ".snap",
    // Editor swap / backup
    ".orig",
];

/// Directories and files that should always be excluded from indexing.
///
/// This list is applied purely in memory: the file walker filters these names
/// during traversal and the watcher skips paths containing them. Nothing is
/// written to `.gitignore` or `.codesearchignore`, and previously indexed
/// content keeps appearing in search results until the next reindex.
pub const ALWAYS_EXCLUDED: &[&str] = &[
    // Codesearch databases
    ".codesearch",
    ".codesearch.db",
    ".codesearch.dbs",
    // Fastembed cache
    "fastembed_cache",
    // Version control
    ".git",
    ".svn",
    ".hg",
    // Build artifacts
    "node_modules",
    "target",
    "dist",
    "build",
    "out",
    // .NET build output — always generated (project.assets.json, generated
    // sources like *_razor.g.cs). Excluded by NAME so a repo whose
    // .gitignore misses obj/ still cannot leak generated code into the
    // index. `bin` is deliberately NOT here: several ecosystems keep real
    // scripts in a bin/ directory.
    "obj",
    // Python
    "__pycache__",
    ".pytest_cache",
    ".tox",
    "venv",
    ".venv",
    // Ruby
    "vendor",
    ".bundle",
    // Java
    ".gradle",
    ".m2",
    // IDE
    ".idea",
    ".vscode",
    ".vs",
    // Other
    "coverage",
    ".nyc_output",
    ".cache",
    // Dependency lock files — generated by package managers, never source.
    // Matched by exact filename so the walker and watcher exclude them even
    // when the extension alone is not skipped (pnpm-lock.yaml,
    // package-lock.json, npm-shrinkwrap.json, bun.lockb).
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lock",
    "bun.lockb",
    "deno.lock",
    "Cargo.lock",
    "go.sum",
    "poetry.lock",
    "Pipfile.lock",
    "uv.lock",
    "pdm.lock",
    "composer.lock",
    "Gemfile.lock",
    "flake.lock",
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Ensure DEFAULT_SERVE_URL embeds the same port as DEFAULT_SERVE_PORT.
    /// If you bump DEFAULT_SERVE_PORT, you must also update DEFAULT_SERVE_URL.
    #[test]
    fn default_serve_url_matches_default_serve_port() {
        let port_str = DEFAULT_SERVE_PORT.to_string();
        assert!(
            DEFAULT_SERVE_URL.contains(&port_str),
            "DEFAULT_SERVE_URL ({DEFAULT_SERVE_URL}) does not contain DEFAULT_SERVE_PORT ({DEFAULT_SERVE_PORT}). \
             Update DEFAULT_SERVE_URL to match.",
        );
    }

    #[test]
    // Reads global-path accessors that resolve via CODESEARCH_HOME: must not
    // overlap the serial tests that set/clear that env var in this binary.
    #[serial_test::serial]
    fn global_codesearchignore_path_returns_home_codesearch_dir() {
        let path = global_codesearchignore_path();
        assert!(path.is_some(), "Should return Some when home dir exists");
        let path = path.unwrap();
        assert!(
            path.to_string_lossy().contains(".codesearch"),
            "Path should contain .codesearch directory: {:?}",
            path
        );
        assert_eq!(
            path.file_name().unwrap(),
            GLOBAL_CODESEARCHIGNORE_FILE,
            "Filename should match GLOBAL_CODESEARCHIGNORE_FILE constant"
        );
    }

    #[test]
    #[serial_test::serial]
    fn codesearch_home_relocates_all_global_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        // A developer machine with either per-file override exported would
        // otherwise win over CODESEARCH_HOME and fail this test spuriously.
        let _clear_specific =
            crate::testing::EnvRestore::remove(&[REPOS_CONFIG_ENV, EXTENSION_MAP_ENV]);
        let _set =
            crate::testing::EnvRestore::set(&[(CODESEARCH_HOME_ENV, root.to_str().unwrap())]);

        assert_eq!(codesearch_home().unwrap(), root);
        assert_eq!(
            get_global_models_cache_dir().unwrap(),
            root.join(MODELS_SUBDIR),
            "models cache must live under CODESEARCH_HOME"
        );
        assert!(root.join(MODELS_SUBDIR).exists());
        assert_eq!(get_global_cache_dir(), root);
        assert_eq!(
            global_codesearchignore_path(),
            Some(root.join(GLOBAL_CODESEARCHIGNORE_FILE))
        );
        assert_eq!(
            global_extension_map_path(),
            Some(root.join(GLOBAL_EXTENSION_MAP_FILE))
        );
        assert_eq!(
            crate::db_discovery::repos::config_path().unwrap(),
            root.join(REPOS_CONFIG_FILE),
            "repos.json default must follow CODESEARCH_HOME"
        );
    }

    #[test]
    #[serial_test::serial]
    fn relative_codesearch_home_is_rejected() {
        let _set = crate::testing::EnvRestore::set(&[(CODESEARCH_HOME_ENV, "relative/dir")]);

        let err = codesearch_home().unwrap_err();
        assert!(
            err.to_string().contains("absolute"),
            "error must mention the absolute-path requirement, got: {err}"
        );
        assert!(
            get_global_models_cache_dir().is_err(),
            "a bad root must not silently fall back to the default models dir"
        );
        assert_eq!(
            global_codesearchignore_path(),
            None,
            "a bad root must not silently resolve the global ignore file"
        );
    }

    #[test]
    #[serial_test::serial]
    fn empty_or_unset_codesearch_home_falls_back_to_default() {
        let expected = dirs::home_dir().unwrap().join(CONFIG_DIR_NAME);

        let _empty = crate::testing::EnvRestore::set(&[(CODESEARCH_HOME_ENV, "")]);
        assert_eq!(
            codesearch_home().unwrap(),
            expected,
            "an empty override must fall back to ~/.codesearch"
        );

        let _unset = crate::testing::EnvRestore::remove(&[CODESEARCH_HOME_ENV]);
        assert_eq!(codesearch_home().unwrap(), expected);
    }

    #[test]
    #[serial_test::serial]
    fn specific_overrides_win_over_codesearch_home() {
        let tmp = tempfile::tempdir().unwrap();
        let map_path = tmp.path().join("my-extensions.json");
        let repos_path = tmp.path().join("my-repos.json");
        let _set = crate::testing::EnvRestore::set(&[
            (CODESEARCH_HOME_ENV, tmp.path().to_str().unwrap()),
            (EXTENSION_MAP_ENV, map_path.to_str().unwrap()),
            (REPOS_CONFIG_ENV, repos_path.to_str().unwrap()),
        ]);

        assert_eq!(global_extension_map_path(), Some(map_path));
        assert_eq!(
            crate::db_discovery::repos::config_path().unwrap(),
            repos_path,
            "CODESEARCH_REPOS_CONFIG must win over CODESEARCH_HOME"
        );
    }

    /// Razor markup must ride the text fallback (Html variant), never the
    /// C# parser, and generated C# must not leak into the index — the
    /// *_razor.g.cs coverage that once made component refs findable was an
    /// accident of obj/ not being excluded, not a feature.
    #[test]
    fn razor_indexable_and_generated_csharp_excluded() {
        assert!(ALWAYS_EXCLUDED.contains(&"obj"));
        assert!(!ALWAYS_EXCLUDED.contains(&"bin"));

        for name in ["Counter.razor.g.cs", "Index.cshtml.g.cs", "Foo.designer.cs"] {
            let lower = name.to_ascii_lowercase();
            assert!(
                ALWAYS_SKIP_FILENAME_SUFFIXES
                    .iter()
                    .any(|s| lower.ends_with(s)),
                "{name} must be skipped as generated"
            );
        }

        // Real source must not match the suffix patterns.
        assert!(!ALWAYS_SKIP_FILENAME_SUFFIXES
            .iter()
            .any(|s| "program.cs".ends_with(s)));
    }

    /// The hermetic redirect (see `crate::testing::redirect_test_scratch`)
    /// writes env vars under LITERAL names because its file is dual-compiled;
    /// this pins those literals to the constants here. If a constant is
    /// renamed, this test fails instead of every integration binary silently
    /// losing its isolation (the wt*-registry-leak class).
    #[test]
    #[serial_test::serial]
    fn redirect_test_scratch_targets_the_env_constants() {
        crate::testing::redirect_test_scratch();
        let cfg = std::env::var(REPOS_CONFIG_ENV)
            .expect("CODESEARCH_REPOS_CONFIG must be set by the test redirect");
        assert!(
            cfg.ends_with("repos.json"),
            "the redirect must isolate the registry, got {cfg}"
        );
        assert_eq!(
            std::env::var(SERVE_PORT_ENV).as_deref(),
            Ok("1"),
            "the redirect must point delegation at a dead port"
        );
    }
}
