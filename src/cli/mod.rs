use anyhow::Result;
use clap::{
    builder::BoolishValueParser, ArgAction, CommandFactory, FromArgMatches, Parser, Subcommand,
};
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

mod mcp_runtime;

use mcp_runtime::{run_mcp_server, run_mcp_server_with_options, McpStartupOptions};

use crate::constants::{
    DEFAULT_SERVE_URL, HEALTHZ_PATH, REPO_REINDEX_PATH_PREFIX, REPO_REINDEX_PATH_SUFFIX,
    SERVE_API_KEY_ENV, SERVE_PORT_ENV, SERVE_URL_FILE, SHUTDOWN_PATH,
};
use crate::embed::EmbeddingModel;
use crate::search::SearchOptions;

/// Index subcommands
#[derive(Subcommand, Debug)]
pub enum IndexCommands {
    /// Add a repository to the index (creates local or global index)
    Add {
        /// Path to add (defaults to current directory).
        /// With --remote: a path on the remote peer's filesystem.
        path: Option<PathBuf>,

        /// Create global index instead of local
        #[arg(short = 'g', long)]
        global: bool,

        /// Embedding model (overrides global --model for this repo)
        #[arg(long)]
        model: Option<String>,

        /// Build locally even if a serve instance is running
        #[arg(long)]
        local: bool,

        /// Write a clean build log to this path (default: <db>/.codesearch.db/build.log when stdout is not a TTY)
        #[arg(long)]
        log_file: Option<PathBuf>,

        /// Register the repo on a remote peer (name from `codesearch remote list`).
        /// When set, <path> is a path on the remote's filesystem.
        #[arg(long)]
        remote: Option<String>,

        /// Override a `--forget` tombstone on this alias (clears it on success).
        #[arg(short = 'f', long)]
        force: bool,
    },

    /// Remove the index (local or global, auto-detected)
    #[command(visible_alias = "rm")]
    Remove {
        /// Path to remove (defaults to current directory).
        /// With --remote: the remote **alias** to unregister (not a local path).
        path: Option<PathBuf>,

        /// Delete the DB only, preserve the config entry
        #[arg(long)]
        keep_config: bool,

        /// Remove a repo from a remote peer. The positional arg is a remote alias.
        #[arg(long)]
        remote: Option<String>,

        /// Record a tombstone: future `index add` re-registration of this
        /// alias is refused until cleared with `index add --force`.
        #[arg(long)]
        forget: bool,
    },

    /// Show index status (local, global, or on a remote peer)
    #[command(visible_alias = "ls")]
    List {
        /// List indexes on a remote peer.
        #[arg(long)]
        remote: Option<String>,

        /// Output JSON (requires --remote; agent-friendly).
        #[arg(long)]
        json: bool,
    },

    /// Show live indexing progress for a repository (from a running serve;
    /// falls back to on-disk stats without one)
    Status {
        /// Repository alias (required — use "index list" to see aliases)
        alias: String,
    },

    /// Rebuild the repository's symbol indexes (every installed language's helper)
    Symbol {
        /// Repository alias (required — use "index list" to see aliases)
        alias: String,

        /// Force full symbol rebuild (ignores cached state)
        #[arg(short = 'f', long)]
        force: bool,
    },

    /// Reindex a repository (incremental, or full rebuild with --force)
    Reindex {
        /// Repository alias (required — use "index list" to see aliases)
        alias: String,

        /// Force full re-index (ignore incremental state)
        #[arg(short = 'f', long)]
        force: bool,

        /// Reindex on a remote peer.
        #[arg(long)]
        remote: Option<String>,

        /// Output JSON (requires --remote; agent-friendly).
        #[arg(long)]
        json: bool,
    },

    /// Free LMDB dead pages (VACUUM) for a repository's index
    Compact {
        /// Repository alias (required — use "index list" to see aliases)
        alias: String,
    },

    /// Remove stale entries from repos.json (relocates moved repos first)
    Prune,
}

/// Cache subcommands
#[derive(Subcommand, Debug)]
pub enum CacheCommands {
    /// Show persistent cache statistics
    Stats {
        /// Model name (e.g., minilm-l6-q, bge-small)
        model: Option<String>,
    },

    /// Clear persistent cache
    Clear {
        /// Model name (e.g., minilm-l6-q, bge-small)
        model: Option<String>,

        /// Skip confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

/// Groups subcommands
#[derive(Subcommand, Debug)]
pub enum GroupsCommands {
    /// List all groups
    #[command(visible_alias = "ls")]
    List,

    /// Create or update a group
    Add {
        /// Group name
        name: String,

        /// Aliases to include in the group (space-separated)
        #[arg(short, long, num_args = 1..)]
        aliases: Vec<String>,

        /// Do NOT expand this group with linked worktrees of its members
        /// (default: expansion is on — every registered repo sharing a
        /// member's git identity joins the group's queries).
        #[arg(long, default_value_t = false)]
        no_worktrees: bool,
    },

    /// Remove a group
    #[command(visible_alias = "rm")]
    Remove {
        /// Group name
        name: String,
    },
}

/// Remote federation-peer subcommands
#[derive(Subcommand, Debug)]
pub enum RemoteCommands {
    /// List configured remote peers
    #[command(visible_alias = "ls")]
    List,

    /// Add (or overwrite) a remote `codesearch serve` peer for federation
    Add {
        /// Peer name (referenced from groups as "@<name>")
        name: String,

        /// Base URL of the remote serve instance (e.g. https://codesearch.example.com)
        #[arg(long, visible_alias = "base-url")]
        url: String,

        /// Bearer / X-API-Key secret accepted by the remote (required when the
        /// remote binds a non-localhost address)
        #[arg(long)]
        api_key: Option<String>,

        /// Name of an environment variable holding the secret, instead of a
        /// plaintext `api_key` in repos.json (resolved at request time;
        /// mutually exclusive with --api-key)
        #[arg(long)]
        api_key_env: Option<String>,

        /// Group to query on the remote (in the remote's own repos.json);
        /// defaults to the remote's virtual "all" group when omitted
        #[arg(long)]
        group: Option<String>,

        /// Per-peer request timeout in seconds (default 15)
        #[arg(long)]
        timeout_secs: Option<u64>,

        /// Also add "@<name>" to this LOCAL group (created if needed) so the
        /// peer is actually queryable via that group
        #[arg(long)]
        into_group: Option<String>,
    },

    /// Remove a remote peer (and prune "@<name>" from any groups)
    #[command(visible_alias = "rm")]
    Remove {
        /// Peer name
        name: String,
    },

    /// List the individual projects a peer exposes, marking which are mounted
    #[command(visible_alias = "avail")]
    Available {
        /// Peer name (as configured with `remote add`)
        peer: String,
    },

    /// Mount an individual remote project locally (opt-in), by "<peer>/<alias>"
    Mount {
        /// Canonical name "<peer>/<alias>" (see `remote available`)
        name: String,
    },

    /// Unmount a previously mounted remote project, by "<peer>/<alias>"
    #[command(visible_alias = "umount")]
    Unmount {
        /// Canonical name "<peer>/<alias>"
        name: String,
    },

    /// List the remote projects currently mounted locally
    Mounts,
}

/// `hooks` subcommands — grouped by integration target.
#[derive(Subcommand, Debug)]
pub enum HookCommands {
    /// Manage the git hooks (post-checkout worktree auto-registration)
    Git {
        #[command(subcommand)]
        command: HookGitCommands,
    },
    /// Manage the Claude Code integration hooks (codesearch-first guards)
    Claude {
        #[command(subcommand)]
        command: HookClaudeCommands,
    },
    /// Manage the OpenCode integration (the auto-loaded TS plugin)
    #[command(name = "opencode")]
    OpenCode {
        #[command(subcommand)]
        command: HookOpenCodeCommands,
    },
    /// Native edit-guard PreToolUse hook: read the Claude Code event JSON
    /// on stdin, emit the deny decision when the edit needs a codesearch
    /// consultation (silent allow otherwise; always exits 0 — fail-open).
    /// Runs in-process: one process per call, no shell, no script files.
    #[command(name = "edit-guard")]
    EditGuard,

    /// Native edit-guard-post PostToolUse companion: record the
    /// "codesearch consulted" markers the edit-guard reads. Emits nothing;
    /// always exits 0.
    #[command(name = "edit-guard-post")]
    EditGuardPost,

    /// Native grep-guard PreToolUse hook: deny Grep/Bash-grep against a
    /// covered, LIVE repo (codesearch-first); auto-allow when the serve hub
    /// is down or the index is mid-rebuild past the wait cap.
    #[command(name = "grep-guard")]
    GrepGuard,

    /// Native web-guard PreToolUse hook: steer the first WebSearch/WebFetch
    /// about a mounted product to the codesearch doc mount; one steer per
    /// mount per 5-minute window.
    #[command(name = "web-guard")]
    WebGuard,

    /// Native subagent-preamble PreToolUse hook: inject a codesearch-first
    /// preamble into Agent prompts (never blocks, only rewrites).
    #[command(name = "subagent-preamble")]
    SubagentPreamble,
}

/// `hooks git` subcommands.
#[derive(Subcommand, Debug)]
pub enum HookGitCommands {
    /// Install a post-checkout hook that auto-registers new git worktrees with codesearch serve
    Install {
        /// Path to the git repository (defaults to current directory)
        #[arg(long)]
        path: Option<PathBuf>,
    },
}

/// `hooks claude` subcommands.
#[derive(Subcommand, Debug)]
pub enum HookClaudeCommands {
    /// Install the Claude Code PreToolUse guard hooks (codesearch-first) into settings.json
    Install {
        /// Install into the project's ./.claude instead of the user-level ~/.claude
        #[arg(long)]
        project: bool,
    },
}

/// `hooks opencode` subcommands.
#[derive(Subcommand, Debug)]
pub enum HookOpenCodeCommands {
    /// Install the OpenCode plugin (codesearch.ts) into the auto-loaded plugins dir
    Install {
        /// Install into the project's ./.opencode instead of the user-level ~/.config/opencode
        #[arg(long)]
        project: bool,
    },
}

/// Fast, local semantic code search powered by Rust
#[derive(Parser, Debug)]
#[command(name = "codesearch")]
#[command(author, version = env!("CARGO_PKG_VERSION_FULL"), about, long_about = None)]
pub struct Cli {
    #[command(flatten)]
    pub embedding: crate::embed::EmbedConfig,
    #[command(subcommand)]
    pub command: Commands,

    /// Set log level (error, warn, info, debug, trace)
    #[arg(short = 'l', long, global = true, default_value = "info")]
    pub loglevel: String,

    /// Suppress informational output (only show results/errors)
    #[arg(short, long, global = true)]
    pub quiet: bool,

    /// Override default store name
    #[arg(long, global = true)]
    pub store: Option<String>,

    /// Embedding model to use (e.g., bge-small, jina-code, embeddinggemma-q4).
    /// On `serve`, this is the default for newly created indexes; each repo's
    /// existing index keeps the model recorded in its own metadata.
    #[arg(long, global = true)]
    pub model: Option<String>,
}

/// Action for the `serve` command.
#[derive(clap::ValueEnum, Clone, Debug, Default)]
pub enum ServeAction {
    /// Start the serve process (default)
    #[default]
    Start,
    /// Open a standalone TUI connected to a running serve instance
    Tui,
    /// Stop a running serve instance gracefully (the TUI `q` path)
    Stop,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Search the codebase using natural language
    Search {
        /// Search query (e.g., "where do we handle authentication?")
        query: String,

        /// Maximum total results to return
        #[arg(short = 'm', long, default_value = "25")]
        max_results: usize,

        /// Maximum matches to show per file (0 = no limit)
        #[arg(long, default_value = "0")]
        per_file: usize,

        /// Show full chunk content instead of snippets
        #[arg(short, long)]
        content: bool,

        /// Show relevance scores
        #[arg(long)]
        scores: bool,

        /// Show file paths only (like grep -l)
        #[arg(long)]
        compact: bool,

        /// Force re-index changed files before searching
        #[arg(short, long)]
        sync: bool,

        /// Output JSON for agents
        #[arg(long)]
        json: bool,

        /// Path to search in (defaults to current directory)
        #[arg(long)]
        path: Option<PathBuf>,

        /// Use vector-only search (disable hybrid FTS)
        #[arg(long)]
        vector_only: bool,

        /// Literal FTS-only search: no embeddings, no fusion, no model load
        #[arg(long)]
        literal: bool,

        /// Phrase search over the analyzed tokens (implies --literal)
        #[arg(long)]
        phrase: bool,

        /// Regex over the analyzed tokens — never raw text; punctuation does
        /// not exist in the token index (implies --literal)
        #[arg(long)]
        regex: bool,

        /// RRF k parameter for score fusion (default 20)
        #[arg(long, default_value = "20")]
        rrf_k: f32,

        /// Enable neural reranking for better accuracy (uses Jina Reranker)
        #[arg(long)]
        rerank: bool,

        /// Number of top results to rerank (default 50)
        #[arg(long, default_value = "50")]
        rerank_top: usize,

        /// Filter results to files under this path (e.g., "src/")
        #[arg(long)]
        filter_path: Option<String>,

        /// Automatically create index if it doesn't exist (default: true)
        #[arg(
            long,
            default_value_t = true,
            action = ArgAction::Set,
            value_parser = BoolishValueParser::new(),
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "true"
        )]
        create_index: bool,
    },

    /// Index the repository or manage global index registry
    Index {
        /// Subcommand: add, rm, list (preferred)
        #[command(subcommand)]
        command: Option<IndexCommands>,

        /// Path to index (defaults to current directory) — used when no subcommand given
        path: Option<PathBuf>,

        /// Show what would be indexed without actually indexing
        #[arg(long)]
        dry_run: bool,

        /// Force full re-index
        #[arg(short = 'f', long, alias = "full")]
        force: bool,

        /// Also rebuild symbol index (C# via scip-csharp) after text reindex
        #[arg(long)]
        symbols: bool,

        /// Write a clean build log to this path (default: <db>/.codesearch.db/build.log when stdout is not a TTY)
        #[arg(long)]
        log_file: Option<PathBuf>,

        // Backward-compat flags (predate subcommands)
        /// Add a repository to the index (creates local or global index)
        #[arg(long)]
        add: bool,

        /// Create global index instead of local (only with --add)
        #[arg(short = 'g', long)]
        global: bool,

        /// Remove the index (local or global, auto-detected)
        #[arg(long, visible_alias = "rm")]
        remove: bool,

        /// Delete the DB only, preserve the config entry (only with --remove)
        #[arg(long)]
        keep_config: bool,

        /// Show index status (local or global)
        #[arg(long)]
        list: bool,
    },

    /// Run a background MCP server with live file watching and multi-repo support
    Serve {
        /// Action: `start` (default), `tui` or `stop`
        #[arg(default_value = "start")]
        action: ServeAction,

        /// Host to bind to (default: 127.0.0.1, override with CODESEARCH_SERVE_HOST; use 0.0.0.0 for containers)
        #[arg(long)]
        host: Option<String>,

        /// Port to listen on (default: 39725, override with CODESEARCH_SERVE_PORT)
        #[arg(short, long)]
        port: Option<u16>,

        /// Register one or more repo paths at startup (can be repeated)
        #[arg(short, long, action = ArgAction::Append)]
        register: Vec<PathBuf>,

        /// Log to file only, not to console (use for daemon/background mode)
        #[arg(short, long, default_value = "false", action = ArgAction::Set, value_parser = BoolishValueParser::new())]
        quiet: bool,

        /// Show verbose output on console (overrides --quiet for debugging)
        #[arg(long, visible_alias = "no-quiet")]
        verbose: bool,

        /// Automatically create index if it doesn't exist (default: true)
        #[arg(
            short = 'c',
            long,
            default_value_t = true,
            action = ArgAction::Set,
            value_parser = BoolishValueParser::new(),
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "true"
        )]
        create_index: bool,

        /// Disable the embedded TUI even when a TTY is available
        #[arg(long)]
        no_tui: bool,

        /// Cloud keep-warm: self-ping this ingress URL (e.g. the app's public
        /// FQDN) to stay warm on a scale-to-zero host while recently active.
        /// Overrides CODESEARCH_KEEP_WARM_URL.
        #[arg(long)]
        keep_warm_url: Option<String>,

        /// Idle window (seconds) before keep-warm stops and the host may
        /// suspend the replica (default 7200 = 2h). Overrides
        /// CODESEARCH_IDLE_SUSPEND_SECS.
        #[arg(long)]
        idle_suspend_secs: Option<u64>,

        /// Max concurrent repo indexing jobs (refresh / reindex / HNSW build)
        /// this serve runs. Overrides CODESEARCH_INDEX_JOBS (default 1).
        #[arg(long)]
        index_jobs: Option<usize>,

        /// ONNX intra-op threads per embedding session. Overrides
        /// CODESEARCH_EMBED_THREADS (unset = ONNX default, all cores).
        #[arg(long)]
        embed_threads: Option<usize>,

        /// Milliseconds to pause between background embedding mini-batches.
        /// Overrides CODESEARCH_EMBED_PAUSE_MS (default 0).
        #[arg(long)]
        embed_pause_ms: Option<u64>,

        /// Minimum free memory (MB) before a heavy indexing job may start.
        /// Overrides CODESEARCH_MIN_FREE_MB (default 0 = disabled).
        #[arg(long)]
        min_free_mb: Option<u64>,

        /// For `tui` action: serve URL to connect to
        #[arg(long, default_value = DEFAULT_SERVE_URL)]
        url: String,

        /// For `tui` action: API key for an authenticated remote serve. When
        /// omitted, the key is looked up in `~/.codesearch/repos.json` by
        /// matching `--url` against a configured remote peer's URL.
        #[arg(long)]
        api_key: Option<String>,
    },

    /// Show statistics about the vector database
    Stats {
        /// Path to show stats for (defaults to current directory)
        path: Option<PathBuf>,
    },

    /// Clear the vector database
    Clear {
        /// Path to clear (defaults to current directory)
        path: Option<PathBuf>,

        /// Skip confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// Check installation health
    Doctor {
        /// Auto-repair stale/missing files by running incremental refresh
        #[arg(long)]
        fix: bool,

        /// Output as JSON for scripting/CI
        #[arg(long)]
        json: bool,

        /// Run diagnostics on all registered repositories (from repos.json)
        #[arg(long)]
        all: bool,

        /// Run diagnostics on a specific registered alias (e.g. --repo example-org)
        #[arg(long, value_name = "ALIAS")]
        repo: Option<String>,
    },

    /// Download embedding models
    Setup {
        /// Model to download (defaults to minilm-l6-q)
        #[arg(long)]
        model: Option<String>,
    },

    /// Start MCP server for Claude Code integration
    Mcp {
        /// Path to project (defaults to current directory)
        path: Option<PathBuf>,

        /// Automatically create index if it doesn't exist (default: true)
        #[arg(
            short = 'c',
            long,
            default_value_t = true,
            action = ArgAction::Set,
            value_parser = BoolishValueParser::new(),
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "true"
        )]
        create_index: bool,

        /// Serve a caller-owned local index without writing to it.
        ///
        /// Opens the database read-only and never runs incremental refresh or
        /// file watching. On its own this still serves an index another process
        /// is building; pair it with --require-ready to reject that case.
        /// Requires --mode local.
        #[arg(long)]
        readonly: bool,

        /// Refuse to start unless the existing local index is complete.
        ///
        /// Verifies the vector and full-text stores hold data before the MCP
        /// transport opens, so an incomplete index fails startup instead of
        /// answering `status` with "building" and `search` with no results.
        /// Requires --mode local.
        #[arg(long)]
        require_ready: bool,

        /// MCP connection mode (default: auto, override with CODESEARCH_MCP_MODE)
        ///
        /// - auto:   Connect to serve if running, otherwise use local DB
        /// - client: Always connect to serve; fail if not running
        /// - local:  Always use local DB (classic stdio behavior)
        ///
        /// In auto/client mode the connection to serve is closed after 60s
        /// without traffic (so a scale-to-zero remote can suspend) and reopened
        /// on the next request. Tune with
        /// CODESEARCH_MCP_PROXY_IDLE_DISCONNECT_SECS; 0 keeps it always open.
        #[arg(short, long, env = crate::constants::MCP_MODE_ENV, default_value = "auto")]
        mode: crate::mcp::McpMode,
    },

    /// Manage repository groups
    Groups {
        #[command(subcommand)]
        command: GroupsCommands,
    },

    /// Manage remote federation peers (other `codesearch serve` instances)
    Remote {
        #[command(subcommand)]
        command: RemoteCommands,
    },

    /// Manage persistent embedding cache
    Cache {
        #[command(subcommand)]
        command: CacheCommands,
    },

    /// Manage codesearch integration hooks (git worktree auto-index, Claude Code guards)
    #[command(name = "hooks", alias = "hook")]
    Hook {
        #[command(subcommand)]
        command: HookCommands,
    },
}

// ---------------------------------------------------------------------------
// Symbol reindex via HTTP API
// ---------------------------------------------------------------------------

/// Base URL for the codesearch serve instance.
/// Override via `CODESEARCH_SERVE_HOST` and `CODESEARCH_SERVE_PORT` env vars.
pub(crate) fn serve_base_url() -> String {
    use crate::constants::{resolve_serve_host, DEFAULT_SERVE_PORT};
    let host = resolve_serve_host();
    let port = std::env::var(SERVE_PORT_ENV)
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(DEFAULT_SERVE_PORT);
    format!("http://{host}:{port}")
}

/// Trigger a symbol reindex by calling the running serve instance's HTTP API.
async fn trigger_symbol_reindex_via_api(alias: &str, force: bool) -> Result<()> {
    use colored::Colorize;

    let base = serve_base_url();
    let url = if force {
        format!(
            "{base}{REPO_REINDEX_PATH_PREFIX}{alias}{REPO_REINDEX_PATH_SUFFIX}?force=true&symbols=true"
        )
    } else {
        format!("{base}{REPO_REINDEX_PATH_PREFIX}{alias}{REPO_REINDEX_PATH_SUFFIX}?symbols=true")
    };

    println!(
        "  {} symbol reindex for '{}' via {url}",
        "⟳".yellow(),
        alias.bright_green()
    );

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()?;

    let resp = with_serve_api_key(client.post(&url)).send().await;

    match resp {
        Ok(r) => {
            let status = r.status();
            let body = r.text().await.unwrap_or_default();
            if status.as_u16() == 202 {
                println!(
                    "  {} symbol reindex accepted — rebuilding in background",
                    "✓".green()
                );
                Ok(())
            } else if status.as_u16() == 404 {
                anyhow::bail!(
                    "Unknown alias '{}' — use `codesearch index list` to see registered repos",
                    alias
                );
            } else if status.as_u16() == 409 {
                anyhow::bail!("Reindex already in progress for '{}'", alias);
            } else {
                anyhow::bail!("Serve returned HTTP {}: {}", status.as_u16(), body.trim());
            }
        }
        Err(e) => {
            if e.is_connect() {
                anyhow::bail!(
                    "Cannot connect to codesearch serve at {}.\n  Is `codesearch serve` running?",
                    base
                );
            } else {
                anyhow::bail!("HTTP request failed: {}", e);
            }
        }
    }
}

/// Shutdown poll cadence: the graceful drain deadline is 3 s, so 40 × 250 ms
/// (10 s) is generous before declaring the serve stuck.
const SHUTDOWN_POLL_ATTEMPTS: u64 = 40;
const SHUTDOWN_POLL_INTERVAL_MS: u64 = 250;

/// Attach the serve admin key to a CLI-to-serve request when the environment
/// carries one — a keyed serve rejects unauthenticated management calls
/// (localhost included), so `serve stop` and the reindex triggers must send
/// `CODESEARCH_SERVE_API_KEY` when it is set.
fn with_serve_api_key(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    if let Ok(key) = std::env::var(SERVE_API_KEY_ENV) {
        if !key.is_empty() {
            return req.header("X-API-Key", key);
        }
    }
    req
}

/// Stop a running serve instance gracefully over its HTTP API — the same
/// cancellation the TUI's `q` key triggers. Discovery: the explicit `--port`
/// when given, else the `~/.codesearch/serve_url` record of the last boot,
/// else the default host/port. Idempotent: nothing running is a success.
async fn stop_running_serve(port: Option<u16>) -> Result<()> {
    use colored::Colorize;

    let mut candidates: Vec<String> = Vec::new();
    match port {
        Some(p) => {
            let host = crate::constants::resolve_serve_host();
            candidates.push(format!("http://{host}:{p}"));
        }
        None => {
            if let Ok(dir) = codesearch_core::db_discovery::repos::config_dir() {
                if let Ok(url) = std::fs::read_to_string(dir.join(SERVE_URL_FILE)) {
                    let url = url.trim().to_string();
                    if url.starts_with("http://") || url.starts_with("https://") {
                        candidates.push(url);
                    }
                }
            }
            candidates.push(serve_base_url());
        }
    }
    candidates.dedup();

    let probe = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()?;

    // Find the live instance: /healthz is the always-unauthenticated probe,
    // so a stale serve_url record cannot produce a false positive.
    let mut live: Option<String> = None;
    for base in &candidates {
        if probe
            .get(format!("{base}{HEALTHZ_PATH}"))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            live = Some(base.clone());
            break;
        }
    }
    let Some(base) = live else {
        println!(
            "  {} no running serve found (checked {})",
            "○".yellow(),
            candidates.join(", ")
        );
        return Ok(());
    };

    println!("  {} stopping serve at {base}", "■".yellow());
    let resp = with_serve_api_key(probe.post(format!("{base}{SHUTDOWN_PATH}")))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("shutdown request to {base} failed: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("Serve returned HTTP {}: {}", status.as_u16(), body.trim());
    }

    // The handler cancels the token and returns immediately; wait until the
    // listener is actually gone so a following `serve start` cannot race it.
    // The graceful drain deadline is 3 s, so 10 s is generous.
    for _ in 0..SHUTDOWN_POLL_ATTEMPTS {
        tokio::time::sleep(std::time::Duration::from_millis(SHUTDOWN_POLL_INTERVAL_MS)).await;
        if probe
            .get(format!("{base}{HEALTHZ_PATH}"))
            .send()
            .await
            .is_err()
        {
            println!("  {} serve stopped", "✓".green());
            return Ok(());
        }
    }
    anyhow::bail!(
        "serve at {base} still responding after {}s — check ~/.codesearch/logs",
        SHUTDOWN_POLL_ATTEMPTS * SHUTDOWN_POLL_INTERVAL_MS / 1000
    )
}

/// Trigger a text reindex by calling the running serve instance's HTTP API.
/// Like [`trigger_symbol_reindex_via_api`] but without `symbols=true`.
async fn trigger_reindex_via_api(alias: &str, force: bool) -> Result<()> {
    use colored::Colorize;

    let base = serve_base_url();
    let url = if force {
        format!("{base}{REPO_REINDEX_PATH_PREFIX}{alias}{REPO_REINDEX_PATH_SUFFIX}?force=true")
    } else {
        format!("{base}{REPO_REINDEX_PATH_PREFIX}{alias}{REPO_REINDEX_PATH_SUFFIX}")
    };

    println!(
        "  {} reindex for '{}' via {url}",
        "⟳".yellow(),
        alias.bright_green()
    );

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()?;

    let resp = with_serve_api_key(client.post(&url)).send().await;

    match resp {
        Ok(r) => {
            let status = r.status();
            let body = r.text().await.unwrap_or_default();
            if status.as_u16() == 202 {
                println!(
                    "  {} reindex accepted — rebuilding in background",
                    "✓".green()
                );
                Ok(())
            } else if status.as_u16() == 404 {
                anyhow::bail!(
                    "Unknown alias '{}' — use `codesearch index list` to see registered repos",
                    alias
                );
            } else if status.as_u16() == 409 {
                anyhow::bail!("Reindex already in progress for '{}'", alias);
            } else {
                anyhow::bail!("Serve returned HTTP {}: {}", status.as_u16(), body.trim());
            }
        }
        Err(e) => {
            if e.is_connect() {
                anyhow::bail!(
                    "Cannot connect to codesearch serve at {}.\n  Is `codesearch serve` running?",
                    base
                );
            } else {
                anyhow::bail!("HTTP request failed: {}", e);
            }
        }
    }
}

/// Compact a repo's LMDB index via the serve API; without a running serve,
/// compact the on-disk index locally (a CLI process holds no LMDB handles,
/// so a direct disk compact is safe).
async fn compact_via_api(alias: &str) -> Result<()> {
    use colored::Colorize;

    let base = serve_base_url();
    let url = format!("{base}/repos/{alias}/compact");

    println!(
        "  {} compacting '{}' via {url}",
        "🧹".yellow(),
        alias.bright_green()
    );

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(1800))
        .build()?;

    match with_serve_api_key(client.post(&url)).send().await {
        Ok(r) => {
            let status = r.status();
            let body = r.text().await.unwrap_or_default();
            if status.as_u16() == 200 {
                let freed = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| v.get("freed_bytes").and_then(|f| f.as_u64()))
                    .unwrap_or(0);
                println!(
                    "  {} compacted '{}' — {:.1} MB freed and re-stamped for the auto-compact clock",
                    "✓".green(),
                    alias,
                    freed as f64 / (1024.0 * 1024.0)
                );
                Ok(())
            } else if status.as_u16() == 404 {
                anyhow::bail!(
                    "Unknown alias '{}' — use `codesearch index list` to see registered repos",
                    alias
                );
            } else if status.as_u16() == 409 {
                anyhow::bail!(
                    "'{}' is currently indexing — compact after it finishes",
                    alias
                );
            } else {
                anyhow::bail!("Serve returned HTTP {}: {}", status.as_u16(), body.trim());
            }
        }
        Err(e) if e.is_connect() => {
            // No serve: compact this machine's local path directly.
            let config = crate::db_discovery::load_repos_config()?;
            let path = config
                .resolve(alias)
                .ok_or_else(|| anyhow::anyhow!("Unknown alias '{alias}' (local fallback)"))?;
            let outcome =
                codesearch_core::vectordb::compact::compact_db_dir(&path.join(".codesearch.db"))?;
            println!(
                "  {} compacted '{}' locally — {:.1} MB freed",
                "✓".green(),
                alias,
                outcome.freed_bytes() as f64 / (1024.0 * 1024.0)
            );
            Ok(())
        }
        Err(e) => {
            anyhow::bail!("HTTP request failed: {}", e);
        }
    }
}

// ---------------------------------------------------------------------------
// Remote index management (--remote <peer>)
// ---------------------------------------------------------------------------

/// Resolve a peer name (from `codesearch remote list`) into a [`RemotePeer`].
fn resolve_remote_peer(name: &str) -> Result<crate::db_discovery::repos::RemotePeer> {
    let config = crate::db_discovery::load_repos_config()?;
    match config.remotes.get(name) {
        Some(peer) => Ok(peer.clone()),
        None => {
            let mut known: Vec<&String> = config.remotes.keys().collect();
            known.sort();
            anyhow::bail!(
                "Unknown remote '{}'.{}",
                name,
                if known.is_empty() {
                    " No remotes configured — add one with `codesearch remote add <name> --url <URL>`.".to_string()
                } else {
                    format!(
                        " Configured remotes: {}.",
                        known
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            )
        }
    }
}

/// Unwrap a [`ManagementOutcome`] into a [`Result`], producing a clear error
/// that names the peer and distinguishes "peer rejected" from "peer unreachable".
fn unwrap_management<T>(
    peer_name: &str,
    outcome: crate::federation::ManagementOutcome<T>,
) -> Result<T> {
    match outcome {
        crate::federation::ManagementOutcome::Ok(v) => Ok(v),
        crate::federation::ManagementOutcome::HttpError { status, reason } => {
            anyhow::bail!("Peer '{}' returned HTTP {}: {}", peer_name, status, reason);
        }
        crate::federation::ManagementOutcome::Unreachable(msg) => {
            anyhow::bail!("Cannot reach peer '{}': {}", peer_name, msg);
        }
    }
}

/// Print one `<peer>/<alias>` project row for `codesearch remote available`
/// and `codesearch index list --remote`, marking whether it's mounted.
/// `tag` is the live peer status (e.g. "warm") or "cached" for an offline
/// fallback row.
fn print_remote_project_row(canonical: &str, mounted: bool, tag: &str) {
    let mark = if mounted { "✓ mounted" } else { "  -      " };
    println!("  {mark}  {canonical}  [{tag}]");
}

/// `codesearch index list --remote <peer>` — list repos registered on a peer.
async fn run_remote_list(peer_name: &str, json: bool) -> Result<()> {
    use crate::federation::ManagementOutcome;
    use colored::Colorize;

    let peer = resolve_remote_peer(peer_name)?;
    let mut config = crate::db_discovery::load_repos_config()?;
    let client = crate::federation::FederationClient::new().map_err(anyhow::Error::msg)?;

    let status = match client.list_repos(&peer).await {
        ManagementOutcome::Ok(status) => {
            // Write-through: remember this peer's alias list so a later call
            // can fall back to it if the peer is temporarily unreachable.
            let aliases: Vec<String> = status.repos.iter().map(|r| r.alias.clone()).collect();
            config.cache_remote_projects(peer_name, aliases);
            if let Err(e) = config.save() {
                tracing::warn!("failed to persist remote_project_cache: {e}");
            }
            status
        }
        ManagementOutcome::Unreachable(reason) => {
            // Offline fallback: we only ever cached bare aliases (no live
            // status/lock/changes), so this degrades to an alias-only listing
            // rather than the full table below.
            match config.cached_remote_project_aliases(peer_name) {
                Some(aliases) if !aliases.is_empty() => {
                    if json {
                        let cached = serde_json::json!({
                            "peer": peer_name,
                            "unreachable": true,
                            "reason": reason,
                            "cached_aliases": aliases,
                        });
                        println!("{}", serde_json::to_string_pretty(&cached)?);
                        return Ok(());
                    }
                    println!(
                        "Remote '{}' ({}) is unreachable ({}) — showing last known projects:",
                        peer_name.bright_cyan(),
                        peer.url,
                        reason
                    );
                    let mounted: std::collections::HashSet<&String> =
                        config.remote_mounts.iter().collect();
                    for alias in aliases {
                        let canonical =
                            crate::db_discovery::repos::remote_project_name(peer_name, alias);
                        print_remote_project_row(
                            &canonical,
                            mounted.contains(&canonical),
                            "cached",
                        );
                    }
                    return Ok(());
                }
                _ => anyhow::bail!("Cannot reach peer '{}': {}", peer_name, reason),
            }
        }
        outcome @ ManagementOutcome::HttpError { .. } => unwrap_management(peer_name, outcome)?,
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }

    println!("Remote '{}' ({}):", peer_name.bright_cyan(), peer.url);
    if status.repos.is_empty() {
        println!("  No repositories registered on this peer.");
    } else {
        // Aligned table: alias | status | lock | changes | last_tool_call
        for repo in &status.repos {
            let last = repo.last_tool_call.as_deref().unwrap_or("—");
            println!(
                "  {:<18} {:<10} {:<6} {:>6} changes   last: {}",
                repo.alias, repo.status, repo.lock_mode, repo.changes, last
            );
        }
    }
    let mut meta = Vec::new();
    if let Some(v) = status.version {
        meta.push(format!("version: {}", v));
    }
    if let Some(u) = status.uptime_secs {
        meta.push(format!("uptime: {}", format_duration(u)));
    }
    if let Some(s) = status.active_sessions {
        meta.push(format!("sessions: {}", s));
    }
    if !meta.is_empty() {
        println!("  {}", meta.join("  |  "));
    }
    Ok(())
}

/// Format a duration in seconds as a human-readable string (e.g. "3h 24m").
fn format_duration(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

/// `codesearch index add <path> --remote <peer>` — register a repo on a peer.
async fn run_remote_add(peer_name: &str, path: Option<PathBuf>) -> Result<()> {
    use colored::Colorize;

    let remote_path = path
        .as_ref()
        .and_then(|p| p.to_str())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Path required: `codesearch index add <path> --remote <peer>` (path on the remote's filesystem)"
            )
        })?;

    let peer = resolve_remote_peer(peer_name)?;
    let client = crate::federation::FederationClient::new().map_err(anyhow::Error::msg)?;
    let added = unwrap_management(peer_name, client.add_repo(&peer, remote_path).await)?;

    println!(
        "{} Added '{}' on peer '{}' (path: {})",
        "✓".green(),
        added.alias.bright_green(),
        peer_name.bright_cyan(),
        added.path
    );
    if let Some(msg) = added.message {
        println!("  {}", msg);
    }
    Ok(())
}

/// `codesearch index rm <alias> --remote <peer>` — unregister a repo on a peer.
async fn run_remote_remove(peer_name: &str, alias: Option<PathBuf>) -> Result<()> {
    use colored::Colorize;

    let alias_str = alias
        .as_ref()
        .and_then(|p| p.to_str())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Alias required: `codesearch index rm <alias> --remote <peer>` (remote alias, not a local path)"
            )
        })?;

    let peer = resolve_remote_peer(peer_name)?;
    let client = crate::federation::FederationClient::new().map_err(anyhow::Error::msg)?;
    let removed = unwrap_management(peer_name, client.remove_repo(&peer, alias_str).await)?;

    println!(
        "{} Removed '{}' from peer '{}'",
        "✓".green(),
        removed.alias.bright_green(),
        peer_name.bright_cyan()
    );
    if let Some(msg) = removed.message {
        println!("  {}", msg);
    }
    Ok(())
}

/// `codesearch index reindex <alias> --remote <peer>` — trigger reindex on a peer.
async fn run_remote_reindex(peer_name: &str, alias: &str, force: bool, json: bool) -> Result<()> {
    use colored::Colorize;

    let peer = resolve_remote_peer(peer_name)?;
    let client = crate::federation::FederationClient::new().map_err(anyhow::Error::msg)?;
    let result = unwrap_management(peer_name, client.reindex(&peer, alias, force).await)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }

    let mode = if force { "force " } else { "" };
    println!(
        "{} {}reindex started for '{}' on peer '{}'",
        "⟳".yellow(),
        mode,
        alias.bright_green(),
        peer_name.bright_cyan()
    );
    if let Some(msg) = result.message {
        println!("  {}", msg);
    }
    Ok(())
}

fn warn_if_heavier_model(model_type: EmbeddingModel) {
    if model_type.is_heavier_than_default() {
        crate::warn_print!(
            "Warning: model '{}' produces {}-dimensional vectors (default: {}). \
             Expect higher vector-index RAM and disk usage.",
            model_type.short_name(),
            model_type.dimensions(),
            EmbeddingModel::default().dimensions()
        );
    }
}

/// Resolve a CLI `--model` flag to an optional [`EmbeddingModel`].
///
/// `None` (flag absent) stays `None` so runtime paths keep their per-query
/// model resolution; an unknown name is rejected with the full valid-model
/// list. Shared by every command that takes `--model`.
pub(crate) fn parse_model_arg(model: Option<&str>) -> Result<Option<EmbeddingModel>> {
    match model {
        Some(name) => EmbeddingModel::parse(name).map(Some).ok_or_else(|| {
            anyhow::anyhow!(
                "Unknown model '{name}' (valid models: {})",
                EmbeddingModel::valid_short_names()
            )
        }),
        None => Ok(None),
    }
}

pub async fn run(cancel_token: CancellationToken) -> Result<()> {
    let matches = Cli::command().get_matches();
    let explicit: Vec<String> = matches
        .ids()
        .filter(|id| {
            id.as_str().starts_with("embed_")
                && matches.value_source(id.as_str())
                    != Some(clap::parser::ValueSource::DefaultValue)
        })
        .map(|id| id.as_str().to_owned())
        .collect();
    let cli = Cli::from_arg_matches(&matches)?;
    let active_model = match &cli.command {
        Commands::Setup { model } => model.as_deref().or(cli.model.as_deref()),
        _ => cli.model.as_deref(),
    };
    crate::embed::configure(cli.embedding.clone(), active_model, &explicit)?;

    // Parse model from CLI flag
    let model_type = parse_model_arg(cli.model.as_deref())?;

    // Set quiet mode if requested
    if cli.quiet {
        crate::output::set_quiet(true);
    }

    // Parse loglevel from CLI
    let log_level =
        crate::logger::LogLevel::parse(&cli.loglevel).unwrap_or(crate::logger::LogLevel::Info);

    match cli.command {
        Commands::Search {
            query,
            max_results,
            per_file,
            content,
            scores,
            compact,
            sync,
            json,
            path,
            vector_only,
            literal,
            phrase,
            regex,
            rrf_k,
            rerank,
            rerank_top,
            filter_path,
            create_index,
        } => {
            // Auto-enable quiet mode for JSON output
            if json {
                crate::output::set_quiet(true);
            }
            if let Some(mt) = model_type {
                warn_if_heavier_model(mt);
            }
            let options = SearchOptions {
                max_results,
                per_file: if per_file == 0 { None } else { Some(per_file) },
                content_lines: if content { 3 } else { 0 },
                show_scores: scores,
                compact,
                sync,
                json,
                filter_path,
                model_override: model_type.map(|mt| mt.short_name().to_string()),
                vector_only,
                literal: literal || phrase || regex,
                phrase,
                regex,
                rrf_k: if rrf_k == 60.0 {
                    None
                } else {
                    Some(rrf_k as usize)
                },
                rerank,
                rerank_top: if rerank_top == 50 {
                    None
                } else {
                    Some(rerank_top)
                },
                create_index,
            };

            crate::search::search(&query, path, options).await
        }
        Commands::Index {
            command,
            path,
            dry_run,
            force,
            symbols,
            add,
            global,
            remove,
            keep_config,
            list,
            log_file,
        } => {
            // Subcommand path (preferred)
            if let Some(cmd) = command {
                match cmd {
                    IndexCommands::Add {
                        path: add_path,
                        global,
                        model,
                        local,
                        log_file: add_log_file,
                        remote,
                        force: add_force,
                    } => {
                        if let Some(peer_name) = &remote {
                            run_remote_add(peer_name, add_path).await
                        } else {
                            let mt = parse_model_arg(model.as_deref())?.or(model_type);
                            if let Some(mt) = mt {
                                warn_if_heavier_model(mt);
                            }
                            crate::index::add_to_index(
                                add_path,
                                global,
                                local,
                                add_log_file,
                                mt,
                                add_force,
                                cancel_token.clone(),
                            )
                            .await
                        }
                    }
                    IndexCommands::Remove {
                        path: rm_path,
                        keep_config,
                        remote,
                        forget,
                    } => {
                        if let Some(peer_name) = &remote {
                            run_remote_remove(peer_name, rm_path).await
                        } else {
                            crate::index::remove_from_index(rm_path, keep_config, forget).await
                        }
                    }
                    IndexCommands::List { remote, json } => {
                        if let Some(peer_name) = &remote {
                            run_remote_list(peer_name, json).await
                        } else if json {
                            anyhow::bail!(
                                "--json is only supported with --remote (local list is always a table)"
                            )
                        } else {
                            crate::index::list_index_status().await
                        }
                    }
                    IndexCommands::Symbol { alias, force } => {
                        trigger_symbol_reindex_via_api(&alias, force).await
                    }
                    IndexCommands::Status { alias } => crate::index::index_status(&alias).await,
                    IndexCommands::Reindex {
                        alias,
                        force,
                        remote,
                        json,
                    } => {
                        if let Some(peer_name) = &remote {
                            run_remote_reindex(peer_name, &alias, force, json).await
                        } else if json {
                            anyhow::bail!(
                                "--json is only supported with --remote (local reindex prints a status line)"
                            )
                        } else {
                            trigger_reindex_via_api(&alias, force).await
                        }
                    }
                    IndexCommands::Compact { alias } => compact_via_api(&alias).await,
                    IndexCommands::Prune => crate::index::prune_index().await,
                }
            } else {
                // Flag-based backward-compat path
                // Check if path is "list", "add", or "rm"/"remove" as special cases
                let path_str = path.as_ref().and_then(|p| p.to_str());
                let is_list_cmd = path_str.map(|s| s == "list").unwrap_or(false);
                let is_add_cmd = path_str.map(|s| s == "add").unwrap_or(false);
                let is_rm_cmd = path_str
                    .map(|s| s == "rm" || s == "remove")
                    .unwrap_or(false);

                if add || is_add_cmd {
                    let effective_path = if is_add_cmd { None } else { path };
                    if let Some(mt) = model_type {
                        warn_if_heavier_model(mt);
                    }
                    crate::index::add_to_index(
                        effective_path,
                        global,
                        false,
                        log_file,
                        model_type,
                        false,
                        cancel_token.clone(),
                    )
                    .await
                } else if remove || is_rm_cmd {
                    let effective_path = if is_rm_cmd { None } else { path };
                    crate::index::remove_from_index(effective_path, keep_config, false).await
                } else if list || is_list_cmd {
                    crate::index::list_index_status().await
                } else if symbols {
                    // --symbols without subcommand: resolve path to alias, use HTTP API
                    use crate::db_discovery::repos::ReposConfig;
                    let config = ReposConfig::load().unwrap_or_default();
                    let target_path = path.as_deref().unwrap_or_else(|| std::path::Path::new("."));
                    let resolved_alias = config.alias_for_path(target_path).or_else(|| {
                        // Try the directory name as alias fallback
                        target_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(|s| s.to_string())
                    });
                    match resolved_alias {
                        Some(a) => trigger_symbol_reindex_via_api(&a, force).await,
                        None => anyhow::bail!(
                            "Cannot resolve alias for path '{}'. Use `codesearch index symbol <alias>` instead.",
                            target_path.display()
                        ),
                    }
                } else {
                    if let Some(mt) = model_type {
                        warn_if_heavier_model(mt);
                    }
                    crate::index::index(
                        path,
                        dry_run,
                        force,
                        false,
                        model_type,
                        false,
                        log_file,
                        cancel_token.clone(),
                    )
                    .await
                }
            }
        }
        Commands::Stats { path } => crate::index::stats(path).await,
        Commands::Serve {
            action,
            host,
            port,
            register,
            quiet,
            verbose,
            create_index: _,
            no_tui,
            keep_warm_url,
            idle_suspend_secs,
            index_jobs,
            embed_threads,
            embed_pause_ms,
            min_free_mb,
            url,
            api_key,
        } => {
            match action {
                crate::cli::ServeAction::Tui => {
                    crate::serve::run_tui_standalone(url, api_key).await
                }
                crate::cli::ServeAction::Stop => stop_running_serve(port).await,
                crate::cli::ServeAction::Start => {
                    if crate::embed::active_config().remote() {
                        EmbeddingModel::ActiveRemote.try_dimensions()?;
                    }
                    // Initialize serve logger — always logs to ~/.codesearch/logs/serve.log.YYYY-MM-DD
                    // regardless of whether a database exists in the current directory.
                    // This is a central log for the multi-repo serve process, separate from
                    // per-database logs written by the MCP client (codesearch.log.YYYY-MM-DD).
                    let effective_quiet = (cli.quiet || quiet) && !verbose;
                    if let Err(e) = crate::logger::init_serve_logger(log_level, effective_quiet) {
                        eprintln!("Warning: failed to initialize serve logger: {}", e);
                    }
                    // `--model` is a global flag inherited by every subcommand. On
                    // `serve` it sets the serve-wide default for newly created
                    // indexes — each repo's queries still use the model recorded
                    // in its own index metadata (a hub may mix models), so this
                    // never overrides an existing index.
                    if let Some(mt) = model_type {
                        warn_if_heavier_model(mt);
                    }
                    // CLI overrides for the heavy-work limits. Serve is a single
                    // long-lived process, so exporting the overrides here keeps a
                    // single source of truth (the environment) for every
                    // component that reads them (job gate, embedder, refresh
                    // batching) without threading a config struct through each
                    // constructor. Unset flags change nothing.
                    if let Some(n) = index_jobs {
                        std::env::set_var(crate::limits::INDEX_JOBS_ENV, n.to_string());
                    }
                    if let Some(n) = embed_threads {
                        std::env::set_var(crate::limits::EMBED_THREADS_ENV, n.to_string());
                    }
                    if let Some(ms) = embed_pause_ms {
                        std::env::set_var(crate::limits::EMBED_PAUSE_MS_ENV, ms.to_string());
                    }
                    if let Some(mb) = min_free_mb {
                        std::env::set_var(crate::limits::MIN_FREE_MB_ENV, mb.to_string());
                    }
                    crate::serve::run_serve(
                        host,
                        port,
                        register,
                        model_type,
                        no_tui,
                        keep_warm_url,
                        idle_suspend_secs,
                        cancel_token.clone(),
                    )
                    .await
                }
            }
        }
        Commands::Clear { path, yes } => crate::index::clear(path, yes).await,
        Commands::Doctor {
            fix,
            json,
            all,
            repo,
        } => crate::cli::doctor::run(fix, json, all, repo).await,
        Commands::Setup { model } => crate::cli::setup::run(model).await,
        Commands::Mcp {
            path,
            create_index,
            readonly,
            require_ready,
            mode,
        } => {
            // Logger is initialized inside run_mcp_server() once db_path is known.
            // This handles both the "DB already exists" and "auto-create DB" paths correctly.
            //
            // MCP stdio transport uses stdout for JSON-RPC — always force file-only
            // logging to keep the channel clean, regardless of the global --quiet flag.
            if readonly || require_ready {
                run_mcp_server_with_options(
                    path,
                    McpStartupOptions {
                        create_index,
                        readonly,
                        require_ready,
                    },
                    log_level,
                    true,
                    mode,
                    cancel_token,
                )
                .await
            } else {
                run_mcp_server(path, create_index, log_level, true, mode, cancel_token).await
            }
        }
        Commands::Cache { command } => match command {
            CacheCommands::Stats { model } => run_cache_stats(model).await,
            CacheCommands::Clear { model, yes } => run_cache_clear(model, yes).await,
        },
        Commands::Groups { command } => run_groups_command(command).await,
        Commands::Remote { command } => run_remote_command(command).await,
        Commands::Hook { command } => match command {
            HookCommands::Git { command } => match command {
                HookGitCommands::Install { path } => run_hook_git_install(path).await,
            },
            HookCommands::Claude { command } => match command {
                HookClaudeCommands::Install { project } => {
                    claude_hooks::run_claude_install(project)
                }
            },
            HookCommands::OpenCode { command } => match command {
                HookOpenCodeCommands::Install { project } => {
                    opencode_hooks::run_opencode_install(project)
                }
            },
            // Native guard hooks: never exit non-zero, so the arms swallow
            // everything and return Ok.
            HookCommands::EditGuard => {
                crate::cli::hook_guard::run_edit_guard();
                Ok(())
            }
            HookCommands::EditGuardPost => {
                crate::cli::hook_guard::run_edit_guard_post();
                Ok(())
            }
            HookCommands::GrepGuard => {
                crate::cli::hook_guard::run_grep_guard().await;
                Ok(())
            }
            HookCommands::WebGuard => {
                crate::cli::hook_guard::run_web_guard();
                Ok(())
            }
            HookCommands::SubagentPreamble => {
                crate::cli::hook_guard::run_subagent_preamble();
                Ok(())
            }
        },
    }
}

/// Show persistent cache statistics
async fn run_cache_stats(model: Option<String>) -> Result<()> {
    // Parse model name
    let model_name = model
        .as_deref()
        .map(|m| EmbeddingModel::parse(m).map(|mt| mt.short_name().to_owned()))
        .ok_or_else(|| anyhow::anyhow!("Failed to parse model name"))?;

    if model_name.is_none() {
        eprintln!("Cache statistics for all models:");
    }

    // Get cache directory
    let cache_dir = crate::constants::get_global_models_cache_dir()
        .unwrap_or_default()
        .join("embedding_cache");

    if !cache_dir.exists() {
        if let Some(name) = model_name {
            eprintln!("No cache found for model: {}", name);
        } else {
            eprintln!("No cache directory found: {}", cache_dir.display());
        }
        return Ok(());
    }

    // Show stats for specific model or all models
    if let Some(name) = model_name {
        let model_cache_dir = cache_dir.join(&name);
        if !model_cache_dir.exists() {
            eprintln!("No cache found for model: {}", name);
            return Ok(());
        }

        let cache = crate::embed::PersistentEmbeddingCache::open(&name)?;
        let stats = cache.stats()?;

        println!("Persistent Cache Statistics ({})", name);
        println!("  Cache Directory: {}", model_cache_dir.display());
        println!("  Total Entries: {}", stats.entries);
        println!("  Database Size: {} bytes", stats.file_size_bytes);
        println!(
            "    Last Access: {}",
            stats
                .last_access
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_else(|| "N/A".to_string())
        );
    } else {
        // Show stats for all models
        let dir_entries = std::fs::read_dir(&cache_dir)?;
        let mut model_count = 0;
        let mut total_size = 0;

        println!("Persistent Cache Statistics (All Models)");
        for entry in dir_entries {
            let entry = entry?;
            if entry.path().is_dir() {
                let model_name = entry.file_name().to_string_lossy().to_string();
                let cache = crate::embed::PersistentEmbeddingCache::open(&model_name)?;
                let stats = cache.stats()?;
                model_count += stats.entries;
                total_size += stats.file_size_bytes;

                println!("  {}:", model_name);
                println!("    Entries: {}", stats.entries);
                println!("    Size: {} bytes", stats.file_size_bytes);
                println!(
                    "    Last Access: {}",
                    stats
                        .last_access
                        .map(|dt| dt.to_rfc3339())
                        .unwrap_or_else(|| "N/A".to_string())
                );
            }
        }
        println!("Total: {} models, {} bytes", model_count, total_size);
    }

    Ok(())
}

/// Clear persistent cache
async fn run_cache_clear(model: Option<String>, yes: bool) -> Result<()> {
    // Parse model name
    let model_name = model
        .as_deref()
        .map(|m| EmbeddingModel::parse(m).map(|mt| mt.short_name().to_owned()))
        .ok_or_else(|| anyhow::anyhow!("Failed to parse model name"))?;

    // Get cache directory
    let cache_dir = crate::constants::get_global_models_cache_dir()
        .unwrap_or_default()
        .join("embedding_cache");

    if !cache_dir.exists() {
        eprintln!("No cache directory found: {}", cache_dir.display());
        return Ok(());
    }

    // Confirm unless --yes flag is set
    if !yes {
        if let Some(name) = &model_name {
            eprint!(
                "Are you sure you want to clear the cache for model '{}'? [y/N]: ",
                name
            );
        } else {
            eprint!("Are you sure you want to clear the cache for ALL models? [y/N]: ");
        }
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !input.trim().to_lowercase().starts_with('y') {
            eprintln!("Aborted.");
            return Ok(());
        }
    }

    // Clear cache for specific model or all models
    if let Some(name) = model_name {
        let model_cache_dir = cache_dir.join(&name);
        if !model_cache_dir.exists() {
            eprintln!("No cache found for model: {}", name);
            return Ok(());
        }

        let cache = crate::embed::PersistentEmbeddingCache::open(&name)?;
        let stats_before = cache.stats()?;
        cache.clear()?;
        eprintln!(
            "Cleared {} entries from cache for model '{}'",
            stats_before.entries, name
        );
    } else {
        // Clear all caches
        let entries = std::fs::read_dir(&cache_dir)?;
        let mut total_cleared = 0;

        for entry in entries {
            let entry = entry?;
            if entry.path().is_dir() {
                let model_name = entry.file_name().to_string_lossy().to_string();
                let cache = crate::embed::PersistentEmbeddingCache::open(&model_name)?;
                let stats_before = cache.stats()?;
                cache.clear()?;
                total_cleared += stats_before.entries;
                eprintln!(
                    "Cleared {} entries from cache for model '{}'",
                    stats_before.entries, model_name
                );
            }
        }
        eprintln!("Total: {} entries cleared", total_cleared);
    }

    Ok(())
}

/// Human-facing grouped rendering for `groups list`: a member that is a
/// worktree of another member is annotated `"(<main>)"`, and a
/// family's main tree in the list gets `"+ N"` (counted within the
/// group). The alias list itself stays flat — display only.
fn render_group_members(
    family_map: &std::collections::HashMap<String, String>,
    aliases: &[String],
) -> Vec<String> {
    // Counting scope: within the group (display only).
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for alias in aliases {
        if let Some(main) = family_map.get(alias.as_str()) {
            *counts.entry(main.clone()).or_insert(0) += 1;
        }
    }
    aliases
        .iter()
        .map(
            |alias| match crate::db_discovery::repos::family_note(family_map, &counts, alias) {
                Some(note) => format!("{alias} ({note})"),
                None => alias.clone(),
            },
        )
        .collect()
}

/// Handle groups subcommands
async fn run_groups_command(command: GroupsCommands) -> Result<()> {
    use crate::constants::ALL_GROUP_NAME;
    match command {
        GroupsCommands::List => {
            let config = crate::db_discovery::load_repos_config()?;
            // The virtual "all" group is always present when repos are registered.
            let has_all = !config.repos.is_empty();
            if config.groups.is_empty() && !has_all {
                println!("No groups defined.");
                return Ok(());
            }
            println!("Groups:");
            if has_all {
                let count = config.repos.len();
                println!("  {} (virtual): {} repos", ALL_GROUP_NAME, count);
            }
            // Human-facing grouped rendering (display only — the alias list
            // itself stays flat).
            let family_map = config.worktree_family_map();
            for (name, aliases) in &config.groups {
                let rendered = render_group_members(&family_map, aliases);
                println!("  {}: {}", name, rendered.join(", "));
            }
        }
        GroupsCommands::Add {
            name,
            aliases,
            no_worktrees,
        } => {
            if name == ALL_GROUP_NAME {
                return Err(anyhow::anyhow!(
                    "Group name '{}' is reserved — it always resolves to all registered repos automatically.",
                    name
                ));
            }
            if aliases.is_empty() {
                return Err(anyhow::anyhow!(
                    "--aliases is required and must specify at least one alias."
                ));
            }
            let mut config = crate::db_discovery::load_repos_config()?;
            // Validate that all aliases exist
            for alias in &aliases {
                if !config.repos.contains_key(alias) {
                    return Err(anyhow::anyhow!(
                        "alias '{}' is not registered. Use 'codesearch index add' first.",
                        alias
                    ));
                }
            }
            config.add_group(name.clone(), aliases)?;
            if no_worktrees {
                config.groups_meta.insert(
                    name.clone(),
                    crate::db_discovery::repos::GroupMeta {
                        expand_worktrees: false,
                    },
                );
            } else {
                // Re-adding without the flag clears a previous opt-out.
                config.groups_meta.remove(name.as_str());
            }
            config.save()?;
            println!("Group '{}' created/updated.", name);
        }
        GroupsCommands::Remove { name } => {
            if name == ALL_GROUP_NAME {
                return Err(anyhow::anyhow!(
                    "Group '{}' is reserved and cannot be removed.",
                    name
                ));
            }
            let mut config = crate::db_discovery::load_repos_config()?;
            if config.remove_group(&name) {
                config.save()?;
                println!("Group '{}' removed.", name);
            } else {
                eprintln!("Group '{}' not found.", name);
            }
        }
    }
    Ok(())
}

/// Handle remote federation-peer subcommands
async fn run_remote_command(command: RemoteCommands) -> Result<()> {
    use crate::constants::DEFAULT_REMOTE_TIMEOUT_SECS;
    use crate::db_discovery::repos::RemotePeer;

    match command {
        RemoteCommands::List => {
            let config = crate::db_discovery::load_repos_config()?;
            if config.remotes.is_empty() {
                println!("No remote peers configured.");
                return Ok(());
            }
            println!("Remote peers:");
            let mut names: Vec<&String> = config.remotes.keys().collect();
            names.sort();
            for name in names {
                let peer = &config.remotes[name];
                let group = peer.group.as_deref().unwrap_or("(remote's \"all\")");
                let timeout = peer.timeout_secs.unwrap_or(DEFAULT_REMOTE_TIMEOUT_SECS);
                let auth = if !peer.api_key.is_empty() {
                    "api-key set"
                } else if let Some(var) = &peer.api_key_env {
                    // Never print the value — only that a var is configured.
                    if std::env::var(var).map(|v| !v.is_empty()).unwrap_or(false) {
                        "api-key from env"
                    } else {
                        "api-key env UNSET"
                    }
                } else {
                    "no api-key"
                };
                let refs = config.groups_referencing_remote(name);
                let wired = if refs.is_empty() {
                    "not in any group — add with --into-group or `codesearch groups`".to_string()
                } else {
                    format!("groups: {}", refs.join(", "))
                };
                println!(
                    "  @{name}: {url} [remote-group={group}, timeout={timeout}s, {auth}]\n      {wired}",
                    url = peer.url
                );
            }
        }
        RemoteCommands::Add {
            name,
            url,
            api_key,
            api_key_env,
            group,
            timeout_secs,
            into_group,
        } => {
            if api_key.is_some() && api_key_env.is_some() {
                anyhow::bail!("--api-key and --api-key-env are mutually exclusive");
            }
            let mut config = crate::db_discovery::load_repos_config()?;
            let peer = RemotePeer {
                url,
                api_key: api_key.unwrap_or_default(),
                api_key_env,
                group,
                timeout_secs,
            };
            config.add_remote(name.clone(), peer)?;
            if let Some(g) = &into_group {
                config.add_remote_to_group(g.clone(), name.trim())?;
            }
            config.save()?;
            println!("Remote peer '{}' added/updated.", name.trim());
            if let Some(g) = into_group {
                println!("  wired into group '{}' as \"@{}\".", g, name.trim());
            } else {
                println!(
                    "  note: add it to a group to query it, e.g. `codesearch remote add {} --url ... --into-group docs`",
                    name.trim()
                );
            }
        }
        RemoteCommands::Remove { name } => {
            let name = name.trim();
            let mut config = crate::db_discovery::load_repos_config()?;
            if config.remove_remote(name) {
                config.save()?;
                println!("Remote peer '{}' removed.", name);
            } else {
                eprintln!("Remote peer '{}' not found.", name);
            }
        }
        RemoteCommands::Available { peer } => {
            use crate::db_discovery::repos::remote_project_name;
            use crate::federation::{FederationClient, ManagementOutcome};

            let peer_name = peer.trim();
            let mut config = crate::db_discovery::load_repos_config()?;
            let Some(peer_cfg) = config.remotes.get(peer_name).cloned() else {
                anyhow::bail!(
                    "Unknown remote peer '{}'. Add it first with `codesearch remote add`.",
                    peer_name
                );
            };
            let client = FederationClient::new()
                .map_err(|e| anyhow::anyhow!("failed to init HTTP client: {e}"))?;
            match client.list_repos(&peer_cfg).await {
                ManagementOutcome::Ok(status) => {
                    // Write-through: remember this peer's alias list so a later
                    // call can fall back to it if the peer is temporarily down.
                    let aliases: Vec<String> =
                        status.repos.iter().map(|r| r.alias.clone()).collect();
                    config.cache_remote_projects(peer_name, aliases);
                    if let Err(e) = config.save() {
                        tracing::warn!("failed to persist remote_project_cache: {e}");
                    }

                    if status.repos.is_empty() {
                        println!("Peer '{}' exposes no projects.", peer_name);
                        return Ok(());
                    }
                    let mounted: std::collections::HashSet<&String> =
                        config.remote_mounts.iter().collect();
                    let mut repos = status.repos;
                    repos.sort_by(|a, b| a.alias.cmp(&b.alias));
                    println!("Projects on '{}':", peer_name);
                    for r in &repos {
                        let canonical = remote_project_name(peer_name, &r.alias);
                        print_remote_project_row(
                            &canonical,
                            mounted.contains(&canonical),
                            &r.status,
                        );
                    }
                    println!("\nMount one with: codesearch remote mount <peer>/<alias>");
                }
                ManagementOutcome::HttpError { status, reason } => {
                    anyhow::bail!("Peer '{}' returned HTTP {}: {}", peer_name, status, reason);
                }
                ManagementOutcome::Unreachable(reason) => {
                    // Offline fallback: serve the last-known alias list (if any)
                    // instead of hard-failing on a transient peer blip.
                    match config.cached_remote_project_aliases(peer_name) {
                        Some(aliases) if !aliases.is_empty() => {
                            let mounted: std::collections::HashSet<&String> =
                                config.remote_mounts.iter().collect();
                            println!(
                                "Peer '{}' unreachable ({}) — showing last known projects:",
                                peer_name, reason
                            );
                            for alias in aliases {
                                let canonical = remote_project_name(peer_name, alias);
                                print_remote_project_row(
                                    &canonical,
                                    mounted.contains(&canonical),
                                    "cached",
                                );
                            }
                            println!("\nMount one with: codesearch remote mount <peer>/<alias>");
                        }
                        _ => {
                            anyhow::bail!("Peer '{}' unreachable: {}", peer_name, reason);
                        }
                    }
                }
            }
        }
        RemoteCommands::Mount { name } => {
            let name = name.trim();
            let mut config = crate::db_discovery::load_repos_config()?;
            config.mount_remote_project(name)?;
            config.save()?;
            println!(
                "Mounted remote project '{}'. Query it with `project={}`.",
                name, name
            );
            println!("  (If `codesearch serve` is running, press 'l' in its TUI to reload.)");
        }
        RemoteCommands::Unmount { name } => {
            let name = name.trim();
            let mut config = crate::db_discovery::load_repos_config()?;
            if config.unmount_remote_project(name) {
                config.save()?;
                println!("Unmounted remote project '{}'.", name);
            } else {
                eprintln!("Remote project '{}' was not mounted.", name);
            }
        }
        RemoteCommands::Mounts => {
            use crate::db_discovery::repos::{remote_project_name, Target};

            let config = crate::db_discovery::load_repos_config()?;
            if config.remote_mounts.is_empty() {
                println!("No remote projects mounted. See `codesearch remote available <peer>`.");
                return Ok(());
            }
            println!("Mounted remote projects:");
            for (name, target) in config.mounted_remote_projects() {
                if let Target::RemoteProject {
                    peer_name,
                    peer,
                    remote_alias,
                } = target
                {
                    let canonical = remote_project_name(&peer_name, &remote_alias);
                    if name == canonical {
                        println!("  {name}  ({})", peer.url);
                    } else {
                        // A local rename override is in effect.
                        println!("  {name}  → {canonical}  ({})", peer.url);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Delimiters marking the codesearch-managed region inside a `post-checkout`
/// hook. Kept as constants so install/upgrade can locate the block precisely
/// and re-runs stay idempotent. The begin line intentionally contains the
/// phrase "codesearch post-checkout hook" so hooks written by older codesearch
/// versions (which used that comment) are still recognised as ours.
const HOOK_BEGIN: &str = "# >>> codesearch post-checkout hook >>>";
const HOOK_END: &str = "# <<< codesearch post-checkout hook <<<";

/// The codesearch-managed block that registers the checked-out worktree with
/// `codesearch serve`. Written in POSIX `sh` (not bash) so it stays valid when
/// chained into a foreign `#!/bin/sh` hook, and uses `pwd -W` so Git Bash sends
/// a native `C:/…` path instead of an msys `/c/…` path that serve rejects.
fn codesearch_hook_block() -> String {
    let mut s = String::new();
    s.push_str(HOOK_BEGIN);
    s.push('\n');
    s.push_str(
        r#"# Auto-registers the checked-out worktree with codesearch serve.
# Installed by: codesearch hooks git install
# $1 = prev_ref, $2 = new_ref, $3 = flag (1 = branch checkout)
# Only react to branch/worktree checkouts ($3 = 1). `git worktree add` fires
# post-checkout with flag 1; a file checkout (`git checkout -- path`) fires with
# flag 0 and must not re-register (it changes no repo location, just wastes a POST).
# Throwaway checkouts under the OS temp dir are skipped entirely: they are test
# fixtures / scratch worktrees of unrelated suites, and registering them fills
# repos.json with aliases whose directory dies with the run. Hidden-folder path
# segments (.opencode/… agent worktrees, CI scratch) are skipped for the same
# reason: a dotted component is never a repo root the user wants indexed.
__cs_home="${CODESEARCH_HOME:-$HOME/.codesearch}"
if [ "$3" = "1" ] && [ -f "$__cs_home/serve_url" ]; then
    __cs_url=$(cat "$__cs_home/serve_url")
    if [ -n "$__cs_url" ]; then
        # Git Bash `pwd` yields an msys path (/c/...) that codesearch serve
        # cannot canonicalize (HTTP 400); `pwd -W` yields a native C:/ path.
        # Fall back to plain `pwd` on Linux/macOS where -W is unsupported.
        __cs_path=$(pwd -W 2>/dev/null || pwd)
        __cs_tmp_hit=0
        __cs_p_lc=$(printf '%s' "$__cs_path" | tr '[:upper:]' '[:lower:]' | sed 's|\\|/|g; s|/*$||')
        # Hidden-folder segment anywhere in the path: throwaway tree, skip.
        # `.` is case-insensitive so the lowercased path suffices; the 8.3
        # short form cannot preserve a leading dot — the long form is exact.
        __cs_hidden=0
        case "$__cs_p_lc" in
            */.*|.*) __cs_hidden=1 ;;
        esac
        # Native-spawned git hands us an 8.3 short TEMP (C:\...\DEVELT~1\...) that
        # can never prefix-match the long checkout path, so a second comparison
        # in 8.3 short form (cygpath -m -d) closes that gap. cygpath is absent
        # on Linux/macOS: the guarded empty check only runs the long compare.
        __cs_p_83=$(cygpath -m -d "$__cs_path" 2>/dev/null | tr '[:upper:]' '[:lower:]')
        for __cs_dir in "${TMPDIR:-}" "${TMP:-}" "${TEMP:-}" "/tmp"; do
            [ -n "$__cs_dir" ] || continue
            __cs_d=$(printf '%s' "$__cs_dir" | tr '[:upper:]' '[:lower:]' | sed 's|\\|/|g; s|/*$||')
            case "$__cs_p_lc" in
                "$__cs_d" | "$__cs_d"/*) __cs_tmp_hit=1; break ;;
            esac
            __cs_t_83=$(cygpath -m -d "$__cs_dir" 2>/dev/null | tr '[:upper:]' '[:lower:]')
            if [ -n "$__cs_p_83" ] && [ -n "$__cs_t_83" ]; then
                case "$__cs_p_83" in
                    "$__cs_t_83" | "$__cs_t_83"/*) __cs_tmp_hit=1; break ;;
                esac
            fi
        done
        if [ "$__cs_tmp_hit" = "0" ] && [ -n "${LOCALAPPDATA:-}" ]; then
            # Windows fallback for setups where TMP/TEMP are unset.
            __cs_d=$(printf '%s/Temp' "$LOCALAPPDATA" | tr '[:upper:]' '[:lower:]' | sed 's|\\|/|g; s|/*$||')
            case "$__cs_p_lc" in
                "$__cs_d" | "$__cs_d"/*) __cs_tmp_hit=1 ;;
            esac
        fi
        if [ "$__cs_tmp_hit" = "0" ] && [ "$__cs_hidden" = "0" ]; then
            # JSON-escape backslashes, then double quotes (POSIX sed: sh + bash).
            __cs_path=$(printf '%s' "$__cs_path" | sed 's/\\/\\\\/g; s/"/\\"/g')
            curl -s -X POST "$__cs_url/repos" \
                -H "Content-Type: application/json" \
                -d "{\"path\":\"$__cs_path\"}" >/dev/null 2>&1 &
        fi
    fi
fi
"#,
    );
    s.push_str(HOOK_END);
    s
}

/// A complete standalone `post-checkout` hook (shebang + managed block).
fn codesearch_full_hook() -> String {
    format!("#!/bin/sh\n{}\n", codesearch_hook_block())
}

/// Replace the codesearch-managed region (BEGIN..=END, including the line the
/// END marker sits on) with `block`, preserving everything around it. Returns
/// `None` if the markers are not both present.
fn replace_hook_block(existing: &str, block: &str) -> Option<String> {
    let begin = existing.find(HOOK_BEGIN)?;
    let end_marker = existing[begin..].find(HOOK_END)? + begin;
    let after_end = end_marker + HOOK_END.len();
    // Extend the removed region to include the rest of the END marker's line.
    let line_end = existing[after_end..]
        .find('\n')
        .map(|n| after_end + n)
        .unwrap_or(existing.len());
    let mut out = String::with_capacity(existing.len() + block.len());
    out.push_str(&existing[..begin]);
    out.push_str(block);
    out.push_str(&existing[line_end..]);
    Some(out)
}

/// Chain the managed `block` into a foreign hook without clobbering it. If the
/// hook ends with a standalone `exit 0`, insert the block just before it so it
/// still runs; otherwise append at the end.
fn chain_hook_block(existing: &str, block: &str) -> String {
    let lines: Vec<&str> = existing.lines().collect();
    let last_nonempty = lines.iter().rposition(|l| !l.trim().is_empty());
    if let Some(idx) = last_nonempty {
        // Assumes a standalone/top-level trailing `exit 0`. A well-formed nested
        // `exit 0` (inside an if/function) is followed by its `fi`/`}`, which
        // becomes the last non-empty line instead — so this won't match it.
        if lines[idx].trim() == "exit 0" {
            let head = lines[..idx].join("\n");
            let tail = lines[idx..].join("\n");
            let mut out = String::new();
            out.push_str(head.trim_end());
            out.push_str("\n\n");
            out.push_str(block);
            out.push_str("\n\n");
            out.push_str(&tail);
            out.push('\n');
            return out;
        }
    }
    let mut out = existing.trim_end().to_string();
    out.push_str("\n\n");
    out.push_str(block);
    out.push('\n');
    out
}

/// Resolve the directory git actually reads hooks from for `repo_path`. Uses
/// `git rev-parse --git-path hooks`, which honours `core.hooksPath` AND, when
/// run inside a linked worktree, returns the shared common-dir hooks (git never
/// runs hooks from a per-worktree gitdir). Falls back to manual `.git`
/// resolution only if the git binary is unavailable.
fn resolve_hooks_dir(repo_path: &std::path::Path) -> Result<PathBuf> {
    if let Some(dir) = git_hooks_dir(repo_path) {
        return Ok(dir);
    }
    resolve_hooks_dir_manual(repo_path)
}

fn git_hooks_dir(repo_path: &std::path::Path) -> Option<PathBuf> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo_path)
        .args(["rev-parse", "--path-format=absolute", "--git-path", "hooks"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    Some(PathBuf::from(line))
}

/// Fallback used only when the git binary cannot be spawned: resolve the hooks
/// dir from the `.git` entry, climbing to the common dir for a linked worktree.
fn resolve_hooks_dir_manual(repo_path: &std::path::Path) -> Result<PathBuf> {
    let dot_git = repo_path.join(".git");
    let git_dir = if dot_git.is_file() {
        let content = std::fs::read_to_string(&dot_git)?;
        let first_line = content.lines().next().unwrap_or("");
        let rel = first_line.strip_prefix("gitdir: ").ok_or_else(|| {
            anyhow::anyhow!("Unexpected .git file format (expected 'gitdir: ...')")
        })?;
        let resolved = repo_path.join(rel.trim());
        if !resolved.exists() {
            anyhow::bail!("Could not resolve git dir from worktree .git file");
        }
        // A linked worktree's gitdir holds a `commondir` file pointing at the
        // shared .git; hooks live there, not in the per-worktree dir.
        match std::fs::read_to_string(resolved.join("commondir")) {
            Ok(cd) => {
                let common = resolved.join(cd.trim());
                common.canonicalize().unwrap_or(common)
            }
            Err(_) => resolved,
        }
    } else if dot_git.is_dir() {
        dot_git
    } else {
        anyhow::bail!("Not a git repository: {}", repo_path.display());
    };
    Ok(git_dir.join("hooks"))
}

#[cfg(unix)]
fn make_executable(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms)?;
    Ok(())
}

#[cfg(not(unix))]
fn make_executable(_path: &std::path::Path) -> Result<()> {
    // On Windows Git Bash executes hooks by shebang; no mode bit to set.
    Ok(())
}

/// Install the post-checkout git hook for codesearch worktree auto-indexing
/// (`codesearch hooks git install`).
async fn run_hook_git_install(path: Option<PathBuf>) -> Result<()> {
    use colored::Colorize;

    let repo_path = path.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let hooks_dir = resolve_hooks_dir(&repo_path)?;
    std::fs::create_dir_all(&hooks_dir)?;

    let hook_path = hooks_dir.join("post-checkout");
    let block = codesearch_hook_block();

    let action;
    if hook_path.exists() {
        let existing = std::fs::read_to_string(&hook_path)?;
        if existing.contains(HOOK_BEGIN) && existing.contains(HOOK_END) {
            // Our managed block is present — upgrade it in place (idempotent).
            let updated = replace_hook_block(&existing, &block)
                .ok_or_else(|| anyhow::anyhow!("Failed to locate codesearch hook block"))?;
            if updated == existing {
                eprintln!(
                    "{}",
                    "✓ codesearch post-checkout hook already up to date.".green()
                );
                return Ok(());
            }
            std::fs::write(&hook_path, updated)?;
            action = "upgraded";
        } else {
            // Foreign post-checkout hook — chain our block in, don't clobber it.
            let chained = chain_hook_block(&existing, &block);
            std::fs::write(&hook_path, chained)?;
            action = "chained into existing";
        }
    } else {
        std::fs::write(&hook_path, codesearch_full_hook())?;
        action = "installed";
    }

    make_executable(&hook_path)?;

    eprintln!(
        "{}",
        format!(
            "✓ codesearch post-checkout hook {} at {}",
            action,
            hook_path.display()
        )
        .green()
    );
    eprintln!("  New worktrees will be auto-registered with codesearch serve.");

    Ok(())
}

/// Outcome of [`refresh_codesearch_post_checkout_hook`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HookRefreshOutcome {
    /// A codesearch-managed block was present and already current.
    UpToDate,
    /// An outdated codesearch-managed block was rewritten with this build's
    /// version (e.g. the `pwd -W` fix or the CODESEARCH_HOME serve_url path).
    Upgraded,
    /// No post-checkout hook exists — never installed or removed by hand.
    NotInstalled,
    /// A post-checkout hook exists but carries no codesearch-managed block.
    Foreign,
    /// The hooks dir could not be resolved or the rewrite failed.
    Failed(String),
}

/// Upgrade a codesearch-managed `post-checkout` block written by an OLDER
/// binary to the current block, without touching anything else.
///
/// The pilot kept 515 repos whose hooks were installed once and then left
/// behind as new binaries fixed the block (`pwd -W`, `$CODESEARCH_HOME`
/// serve_url lookup) — the only upgrade path was re-running
/// `codesearch hooks git install` per repo by hand. serve now calls this for
/// every registered repo at startup so a new binary regenerates its own
/// blocks automatically.
///
/// Deliberately conservative: a repo with NO hook or a foreign hook is left
/// untouched — automatic installation into user repos is too invasive to do
/// from a background pass; only OUR region is rewritten, foreign content in
/// the same file is preserved byte-for-byte.
pub(crate) fn refresh_codesearch_post_checkout_hook(
    repo_path: &std::path::Path,
) -> HookRefreshOutcome {
    let hooks_dir = match resolve_hooks_dir(repo_path) {
        Ok(dir) => dir,
        Err(e) => return HookRefreshOutcome::Failed(format!("{e:#}")),
    };
    let hook_path = hooks_dir.join("post-checkout");
    let Ok(existing) = std::fs::read_to_string(&hook_path) else {
        return HookRefreshOutcome::NotInstalled;
    };
    if !existing.contains(HOOK_BEGIN) || !existing.contains(HOOK_END) {
        return HookRefreshOutcome::Foreign;
    }
    let updated = match replace_hook_block(&existing, &codesearch_hook_block()) {
        Some(updated) => updated,
        None => {
            return HookRefreshOutcome::Failed(
                "managed markers present but the region could not be located".to_string(),
            );
        }
    };
    if updated == existing {
        return HookRefreshOutcome::UpToDate;
    }
    if let Err(e) = std::fs::write(&hook_path, &updated) {
        return HookRefreshOutcome::Failed(format!("{e:#}"));
    }
    let _ = make_executable(&hook_path);
    HookRefreshOutcome::Upgraded
}

pub mod claude_hooks;
pub mod doctor;
pub mod hook_guard;
pub mod opencode_hooks;
pub mod setup;

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    // --- post-checkout hook generation / install ---------------------------

    #[test]
    fn test_hook_block_uses_pwd_dash_w_not_bare_pwd() {
        let block = codesearch_hook_block();
        // The whole point of the fix: send a native path on Git Bash.
        assert!(
            block.contains("pwd -W 2>/dev/null || pwd"),
            "hook must use `pwd -W` with a POSIX fallback"
        );
        // The old buggy form must be gone.
        assert!(
            !block.contains("REPO_PATH=\"$(pwd)\""),
            "hook must not use the bare msys `$(pwd)` form"
        );
        // Delimited so it can be found again for idempotent upgrades/chaining.
        assert!(block.starts_with(HOOK_BEGIN));
        assert!(block.trim_end().ends_with(HOOK_END));
        // Only reacts to branch/worktree checkouts (flag 1), not file checkouts.
        assert!(
            block.contains("[ \"$3\" = \"1\" ]"),
            "hook must gate on the branch-checkout flag"
        );
    }

    #[test]
    fn test_hook_block_skips_temp_dir_checkouts() {
        let block = codesearch_hook_block();
        // A checkout under the OS temp dir (test fixture, scratch worktree)
        // must never reach the POST: it pollutes the global repos.json with
        // an alias whose directory dies with the run.
        assert!(
            block.contains("__cs_tmp_hit"),
            "hook must compute a temp-dir hit flag"
        );
        assert!(
            block.contains("\"${TMPDIR:-}\"") && block.contains("\"${TMP:-}\""),
            "hook must test the TMPDIR/TMP temp candidates"
        );
        assert!(
            block.contains("cygpath -m -d"),
            "the 8.3 short-form comparison must be present (native TEMP is DEVELT~1-style)"
        );
        // The POST must be gated on the temp check having missed.
        assert!(
            block.contains("if [ \"$__cs_tmp_hit\" = \"0\" ]"),
            "the POST must be gated on the temp-dir check"
        );
        // And the check must run before the POST it gates.
        let guard_pos = block.find("__cs_tmp_hit").expect("guard present");
        let curl_pos = block.find("curl -s -X POST").expect("POST present");
        assert!(
            guard_pos < curl_pos,
            "temp-dir check must run before the POST"
        );
    }

    #[test]
    fn test_hook_block_skips_hidden_folder_checkouts() {
        let block = codesearch_hook_block();
        // A checkout under a hidden folder (.opencode/worktrees/…, CI scratch)
        // is a throwaway tree: it must never reach the POST.
        assert!(
            block.contains("__cs_hidden"),
            "hook must compute a hidden-folder hit flag"
        );
        assert!(
            block.contains("*/.*"),
            "the pattern must match a dotted path component anywhere"
        );
        assert!(
            block.contains("[ \"$__cs_hidden\" = \"0\" ]"),
            "the POST must be gated on the hidden-folder check"
        );
        // The check must run before the POST it gates.
        let guard_pos = block.find("__cs_hidden").expect("guard present");
        let curl_pos = block.find("curl -s -X POST").expect("POST present");
        assert!(
            guard_pos < curl_pos,
            "hidden-folder check must run before the POST"
        );
    }

    #[test]
    fn test_hook_block_resolves_serve_url_via_codesearch_home() {
        let block = codesearch_hook_block();
        // serve_url lives under the relocatable global root: the hook must
        // fall back through CODESEARCH_HOME, mirroring codesearch_home().
        assert!(
            block.contains("${CODESEARCH_HOME:-$HOME/.codesearch}"),
            "hook must honour CODESEARCH_HOME before ~/.codesearch"
        );
        assert!(
            !block.contains("$HOME/.codesearch/serve_url"),
            "no direct ~/.codesearch/serve_url path may remain"
        );
    }

    #[test]
    fn test_full_hook_has_posix_shebang() {
        let hook = codesearch_full_hook();
        assert!(hook.starts_with("#!/bin/sh\n"));
        assert!(hook.contains(HOOK_BEGIN) && hook.contains(HOOK_END));
    }

    #[test]
    fn test_replace_hook_block_upgrades_in_place() {
        let block = codesearch_hook_block();
        // A foreign hook that already embeds a (stale) managed block.
        let stale = format!(
            "#!/bin/sh\n# user's own logic\necho hi\n{}\n{}\n{}\necho bye\n",
            HOOK_BEGIN, "old body line", HOOK_END
        );
        let updated = replace_hook_block(&stale, &block).expect("markers present");
        // Foreign lines preserved on both sides.
        assert!(updated.contains("# user's own logic"));
        assert!(updated.contains("echo hi"));
        assert!(updated.contains("echo bye"));
        // Fresh body swapped in, stale body gone.
        assert!(updated.contains("pwd -W 2>/dev/null || pwd"));
        assert!(!updated.contains("old body line"));
        // Exactly one managed block remains.
        assert_eq!(updated.matches(HOOK_BEGIN).count(), 1);
        assert_eq!(updated.matches(HOOK_END).count(), 1);
    }

    #[test]
    fn test_replace_hook_block_returns_none_without_markers() {
        assert!(replace_hook_block("#!/bin/sh\necho hi\n", &codesearch_hook_block()).is_none());
    }

    // --- startup hook self-heal (serve refreshes blocks written by older binaries)

    /// Fixture: a temp "repo" whose hooks dir resolves without a real git
    /// binary — `git rev-parse` fails in a bare tempdir, so the manual
    /// `.git/hooks` fallback kicks in (a plain `.git` directory is enough).
    fn hook_refresh_fixture() -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let hooks = tmp.path().join(".git").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        (tmp, hooks.join("post-checkout"))
    }

    #[test]
    #[serial]
    fn refresh_upgrades_an_outdated_managed_block_idempotently() {
        // resolve_hooks_dir shells out to git: clear the hook context this
        // process inherits under the pre-push QC gate, or `git rev-parse`
        // resolves the outer repo instead of the fixture.
        crate::db_discovery::repos::test_support::with_hook_git_env_cleared(|| {
            let (tmp, hook_path) = hook_refresh_fixture();
            let repo = tmp.path();
            // A hook written by an OLDER binary: our markers, stale body.
            let stale = format!(
                "#!/bin/sh\n# foreign header\necho mine\n{}\nREPO_PATH=\"$(pwd)\"\n{}\necho bye\n",
                HOOK_BEGIN, HOOK_END
            );
            std::fs::write(&hook_path, stale).unwrap();

            assert_eq!(
                refresh_codesearch_post_checkout_hook(repo),
                HookRefreshOutcome::Upgraded
            );
            let updated = std::fs::read_to_string(&hook_path).unwrap();
            // Foreign lines preserved, fresh body swapped in, stale body gone.
            assert!(updated.contains("echo mine"));
            assert!(updated.contains("echo bye"));
            assert!(updated.contains("pwd -W 2>/dev/null || pwd"));
            assert!(!updated.contains("REPO_PATH=\"$(pwd)\""));

            // Second pass over the same file must be a no-op.
            assert_eq!(
                refresh_codesearch_post_checkout_hook(repo),
                HookRefreshOutcome::UpToDate
            );
        });
    }

    #[test]
    #[serial]
    fn refresh_never_touches_foreign_or_missing_hooks() {
        crate::db_discovery::repos::test_support::with_hook_git_env_cleared(|| {
            let (tmp, hook_path) = hook_refresh_fixture();
            let repo = tmp.path();

            // No hook at all → nothing to upgrade, nothing created.
            assert_eq!(
                refresh_codesearch_post_checkout_hook(repo),
                HookRefreshOutcome::NotInstalled
            );
            assert!(!hook_path.exists(), "refresh must not install hooks");

            // A purely foreign hook → left byte-for-byte alone.
            let foreign = "#!/bin/sh\necho untouched\n";
            std::fs::write(&hook_path, foreign).unwrap();
            assert_eq!(
                refresh_codesearch_post_checkout_hook(repo),
                HookRefreshOutcome::Foreign
            );
            assert_eq!(std::fs::read_to_string(&hook_path).unwrap(), foreign);
        });
    }

    #[test]
    #[serial]
    fn refresh_reports_failure_for_a_non_repository() {
        crate::db_discovery::repos::test_support::with_hook_git_env_cleared(|| {
            let tmp = tempfile::tempdir().unwrap();
            // Neither `git rev-parse` nor the manual `.git` fallback can resolve
            // a hooks dir here — must degrade to Failed, never panic.
            assert!(matches!(
                refresh_codesearch_post_checkout_hook(tmp.path()),
                HookRefreshOutcome::Failed(_)
            ));
        });
    }

    #[test]
    fn test_chain_inserts_before_trailing_exit_0() {
        let block = codesearch_hook_block();
        let foreign = "#!/bin/sh\n# copy config into worktree\ncp .env \"$1\"\nexit 0\n";
        let chained = chain_hook_block(foreign, &block);
        // Foreign logic kept.
        assert!(chained.contains("cp .env"));
        // Our block landed before the terminating exit 0.
        let block_pos = chained.find(HOOK_BEGIN).unwrap();
        let exit_pos = chained.rfind("exit 0").unwrap();
        assert!(block_pos < exit_pos, "block must precede the final exit 0");
        // exit 0 is still the last non-empty line.
        let last = chained
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap();
        assert_eq!(last.trim(), "exit 0");
    }

    #[test]
    fn test_chain_appends_when_no_exit_0() {
        let block = codesearch_hook_block();
        let foreign = "#!/bin/sh\necho hello\n";
        let chained = chain_hook_block(foreign, &block);
        assert!(chained.contains("echo hello"));
        assert!(chained.trim_end().ends_with(HOOK_END));
    }

    #[test]
    fn test_chain_then_replace_is_idempotent() {
        // Simulate: first run chains into a foreign hook, second run upgrades.
        let block = codesearch_hook_block();
        let foreign = "#!/bin/sh\ncp .env \"$1\"\nexit 0\n";
        let after_first = chain_hook_block(foreign, &block);
        // A re-run detects the markers and replaces the block in place.
        let after_second = replace_hook_block(&after_first, &block).expect("markers present");
        assert_eq!(
            after_first, after_second,
            "re-running install must be a no-op once the block is present"
        );
        assert_eq!(after_second.matches(HOOK_BEGIN).count(), 1);
    }

    #[test]
    fn test_serve_heavy_work_limit_flags_parse() {
        let cli = Cli::try_parse_from([
            "codesearch",
            "serve",
            "--index-jobs",
            "2",
            "--embed-threads",
            "4",
            "--embed-pause-ms",
            "25",
            "--min-free-mb",
            "4096",
        ])
        .expect("cli parse should succeed");
        match cli.command {
            Commands::Serve {
                index_jobs,
                embed_threads,
                embed_pause_ms,
                min_free_mb,
                ..
            } => {
                assert_eq!(index_jobs, Some(2));
                assert_eq!(embed_threads, Some(4));
                assert_eq!(embed_pause_ms, Some(25));
                assert_eq!(min_free_mb, Some(4096));
            }
            _ => panic!("expected Serve command"),
        }
    }

    #[test]
    fn test_serve_heavy_work_limit_flags_default_to_none() {
        let cli = Cli::try_parse_from(["codesearch", "serve"]).expect("cli parse should succeed");
        match cli.command {
            Commands::Serve {
                index_jobs,
                embed_threads,
                embed_pause_ms,
                min_free_mb,
                ..
            } => {
                assert_eq!(index_jobs, None, "unset flags must leave env/defaults");
                assert_eq!(embed_threads, None);
                assert_eq!(embed_pause_ms, None);
                assert_eq!(min_free_mb, None);
            }
            _ => panic!("expected Serve command"),
        }
    }

    #[test]
    fn test_mcp_create_index_defaults_to_true() {
        let cli = Cli::try_parse_from(["codesearch", "mcp"]).expect("cli parse should succeed");
        match cli.command {
            Commands::Mcp { create_index, .. } => assert!(create_index),
            _ => panic!("expected Mcp command"),
        }
    }

    #[test]
    fn test_mcp_create_index_false_via_equals() {
        let cli = Cli::try_parse_from(["codesearch", "mcp", "--create-index=false"])
            .expect("cli parse should succeed");
        match cli.command {
            Commands::Mcp { create_index, .. } => assert!(!create_index),
            _ => panic!("expected Mcp command"),
        }
    }

    #[test]
    fn test_mcp_create_index_true_via_flag() {
        let cli = Cli::try_parse_from(["codesearch", "mcp", "--create-index"])
            .expect("cli parse should succeed");
        match cli.command {
            Commands::Mcp { create_index, .. } => assert!(create_index),
            _ => panic!("expected Mcp command"),
        }
    }

    #[test]
    fn test_mcp_readonly_and_require_ready_default_to_false() {
        let cli = Cli::try_parse_from(["codesearch", "mcp"]).expect("cli parse should succeed");
        match cli.command {
            Commands::Mcp {
                readonly,
                require_ready,
                ..
            } => {
                assert!(!readonly);
                assert!(!require_ready);
            }
            _ => panic!("expected Mcp command"),
        }
    }

    #[test]
    fn test_mcp_readonly_does_not_imply_other_flags() {
        let cli = Cli::try_parse_from(["codesearch", "mcp", "--readonly"])
            .expect("cli parse should succeed");
        match cli.command {
            Commands::Mcp {
                readonly,
                require_ready,
                create_index,
                ..
            } => {
                assert!(readonly);
                assert!(!require_ready, "--readonly must not imply --require-ready");
                assert!(
                    create_index,
                    "--readonly must not imply --create-index=false"
                );
            }
            _ => panic!("expected Mcp command"),
        }
    }

    #[test]
    fn test_mcp_require_ready_does_not_imply_readonly() {
        let cli = Cli::try_parse_from(["codesearch", "mcp", "--require-ready"])
            .expect("cli parse should succeed");
        match cli.command {
            Commands::Mcp {
                require_ready,
                readonly,
                ..
            } => {
                assert!(require_ready);
                assert!(!readonly, "--require-ready must not imply --readonly");
            }
            _ => panic!("expected Mcp command"),
        }
    }

    #[test]
    fn test_cli_no_repos_subcommand() {
        let result = Cli::try_parse_from(["codesearch", "repos", "--help"]);
        assert!(result.is_err(), "'repos' subcommand should no longer exist");
    }

    #[test]
    fn test_cli_index_add_rejects_alias_flag() {
        // The user-settable alias was removed; the flag must no longer parse.
        let result = Cli::try_parse_from([
            "codesearch",
            "index",
            "add",
            "/tmp/foo",
            "--alias",
            "myrepo",
        ]);
        assert!(
            result.is_err(),
            "'--alias' flag should no longer be accepted on `index add`"
        );
    }

    #[test]
    fn test_cli_index_add_parses_without_alias() {
        let cli = Cli::try_parse_from(["codesearch", "index", "add", "/tmp/foo"])
            .expect("cli parse should succeed");
        match cli.command {
            Commands::Index {
                command: Some(IndexCommands::Add { path: Some(p), .. }),
                ..
            } => assert_eq!(p, std::path::PathBuf::from("/tmp/foo")),
            _ => panic!("expected Index::Add subcommand"),
        }
    }

    #[test]
    fn test_cli_index_rm_accepts_keep_config_flag() {
        let cli = Cli::try_parse_from(["codesearch", "index", "rm", "/tmp/foo", "--keep-config"])
            .expect("cli parse should succeed");
        match cli.command {
            Commands::Index {
                command:
                    Some(IndexCommands::Remove {
                        keep_config: true, ..
                    }),
                ..
            } => (),
            _ => panic!("expected Index::Remove subcommand with keep_config"),
        }
    }

    // --- --remote flag tests ---

    #[test]
    fn test_cli_index_add_with_remote() {
        let cli = Cli::try_parse_from([
            "codesearch",
            "index",
            "add",
            "/app/docs",
            "--remote",
            "peer-a",
        ])
        .expect("cli parse should succeed");
        match cli.command {
            Commands::Index {
                command:
                    Some(IndexCommands::Add {
                        path,
                        remote: Some(peer),
                        ..
                    }),
                ..
            } => {
                assert_eq!(path.as_deref(), Some(std::path::Path::new("/app/docs")));
                assert_eq!(peer, "peer-a");
            }
            _ => panic!("expected Index::Add with --remote"),
        }
    }

    #[test]
    fn test_cli_index_rm_with_remote() {
        let cli =
            Cli::try_parse_from(["codesearch", "index", "rm", "inriver", "--remote", "peer-a"])
                .expect("cli parse should succeed");
        match cli.command {
            Commands::Index {
                command:
                    Some(IndexCommands::Remove {
                        remote: Some(peer), ..
                    }),
                ..
            } => assert_eq!(peer, "peer-a"),
            _ => panic!("expected Index::Remove with --remote"),
        }
    }

    #[test]
    fn test_cli_index_list_with_remote() {
        let cli = Cli::try_parse_from([
            "codesearch",
            "index",
            "list",
            "--remote",
            "peer-a",
            "--json",
        ])
        .expect("cli parse should succeed");
        match cli.command {
            Commands::Index {
                command:
                    Some(IndexCommands::List {
                        remote: Some(peer),
                        json: true,
                    }),
                ..
            } => assert_eq!(peer, "peer-a"),
            _ => panic!("expected Index::List with --remote and --json"),
        }
    }

    #[test]
    fn test_cli_index_reindex_local() {
        let cli = Cli::try_parse_from(["codesearch", "index", "reindex", "docs"])
            .expect("cli parse should succeed");
        match cli.command {
            Commands::Index {
                command:
                    Some(IndexCommands::Reindex {
                        alias,
                        force: false,
                        remote: None,
                        json: false,
                    }),
                ..
            } => assert_eq!(alias, "docs"),
            _ => panic!("expected Index::Reindex (local)"),
        }
    }

    #[test]
    fn test_cli_index_reindex_with_remote_and_force() {
        let cli = Cli::try_parse_from([
            "codesearch",
            "index",
            "reindex",
            "inriver",
            "--force",
            "--remote",
            "peer-a",
        ])
        .expect("cli parse should succeed");
        match cli.command {
            Commands::Index {
                command:
                    Some(IndexCommands::Reindex {
                        alias,
                        force: true,
                        remote: Some(peer),
                        ..
                    }),
                ..
            } => {
                assert_eq!(alias, "inriver");
                assert_eq!(peer, "peer-a");
            }
            _ => panic!("expected Index::Reindex with --remote and --force"),
        }
    }

    /// `groups add --no-worktrees` records the expansion opt-out in
    /// groups_meta; re-adding the group without the flag clears it
    /// (card #261 TODO 2). Drives run_groups_command against a hermetic
    /// config via CODESEARCH_REPOS_CONFIG.
    #[tokio::test]
    #[serial_test::serial]
    async fn groups_add_no_worktrees_records_and_clears_opt_out() {
        let tmp = tempfile::tempdir().unwrap();
        let config_file = tmp.path().join("repos.json");
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let mut seed = crate::db_discovery::repos::ReposConfig::default();
        seed.register_with_alias(repo, Some("alpha".to_string()))
            .unwrap();
        seed.save_to(&config_file).unwrap();

        let _env = crate::testing::EnvRestore::set(&[(
            crate::constants::REPOS_CONFIG_ENV,
            config_file.to_str().unwrap(),
        )]);

        run_groups_command(GroupsCommands::Add {
            name: "g".to_string(),
            aliases: vec!["alpha".to_string()],
            no_worktrees: true,
        })
        .await
        .unwrap();
        let cfg = crate::db_discovery::load_repos_config().unwrap();
        assert!(
            !cfg.group_expands_worktrees("g"),
            "--no-worktrees must record the opt-out"
        );

        // Re-adding without the flag clears a previous opt-out.
        run_groups_command(GroupsCommands::Add {
            name: "g".to_string(),
            aliases: vec!["alpha".to_string()],
            no_worktrees: false,
        })
        .await
        .unwrap();
        let cfg = crate::db_discovery::load_repos_config().unwrap();
        assert!(
            cfg.group_expands_worktrees("g"),
            "re-add without the flag must clear the opt-out"
        );
    }

    /// `groups list` grouped rendering is display-only: worktree members get
    /// the "(<main>)" annotation, the family's main tree gets
    /// "+ N" counted within the group, others stay bare.
    #[test]
    fn groups_list_renders_family_annotations() {
        let mut family_map = std::collections::HashMap::new();
        family_map.insert("wt1".to_string(), "main".to_string());
        family_map.insert("wt2".to_string(), "main".to_string());
        let aliases: Vec<String> = ["main", "wt1", "wt2", "solo"]
            .iter()
            .map(|a| a.to_string())
            .collect();
        let rendered = render_group_members(&family_map, &aliases);
        assert_eq!(
            rendered,
            vec![
                "main (+ 2)".to_string(),
                "wt1 (main)".to_string(),
                "wt2 (main)".to_string(),
                "solo".to_string(),
            ]
        );
    }

    /// `serve stop` must find the live instance via /healthz, POST /shutdown,
    /// and only report success once the listener is really gone; a second
    /// call against the dead port is an idempotent success, not an error.
    #[tokio::test]
    async fn stop_running_serve_stops_a_live_instance_then_reports_none() {
        use axum::routing::post as post_route;

        let cancel_token = tokio_util::sync::CancellationToken::new();
        let handler_token = cancel_token.clone();
        let app = axum::Router::new()
            .route(HEALTHZ_PATH, axum::routing::get(|| async { "ok" }))
            .route(
                SHUTDOWN_PATH,
                post_route(move || async move {
                    handler_token.cancel();
                    axum::Json(serde_json::json!({"status": "stopping"}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shutdown_token = cancel_token.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move { shutdown_token.cancelled().await })
                .await;
        });

        stop_running_serve(Some(port)).await.unwrap();
        assert!(
            cancel_token.is_cancelled(),
            "stop must have triggered the shutdown path"
        );

        // The listener drained; a second stop is an idempotent success.
        stop_running_serve(Some(port)).await.unwrap();
    }

    /// A rejected shutdown (non-success POST status) must fail fast with the
    /// HTTP status — not burn the 10 s poll loop and misdiagnose as "still
    /// responding".
    #[tokio::test]
    async fn stop_running_serve_reports_a_rejected_shutdown() {
        use axum::http::StatusCode;
        use axum::routing::post as post_route;

        let app = axum::Router::new()
            .route(HEALTHZ_PATH, axum::routing::get(|| async { "ok" }))
            .route(
                SHUTDOWN_PATH,
                post_route(|| async {
                    (
                        StatusCode::UNAUTHORIZED,
                        axum::Json(serde_json::json!({
                            "error": "Unauthorized: valid API key required"
                        })),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let err = stop_running_serve(Some(port)).await.unwrap_err();
        assert!(
            err.to_string().contains("401"),
            "the bail must carry the HTTP status, got: {err}"
        );
    }

    /// The `serve_url`-file discovery branch: a valid record must reach the
    /// recorded instance even when the default host/port points elsewhere,
    /// and a garbage record must be skipped (no false positive, idempotent
    /// Ok). CODESEARCH_HOME relocates the config dir so the test never
    /// touches the developer's real record.
    #[tokio::test]
    #[serial]
    async fn serve_url_file_discovery_reaches_the_recorded_instance() {
        let tmp = tempfile::tempdir().unwrap();
        let _home = codesearch_core::testing::EnvRestore::set(&[(
            codesearch_core::constants::CODESEARCH_HOME_ENV,
            tmp.path().to_str().unwrap(),
        )]);
        // The fallback candidate must NOT be the live server: point the
        // default resolution at a dead port so only the file record can win.
        let _dead = codesearch_core::testing::EnvRestore::set(&[
            (codesearch_core::constants::SERVE_HOST_ENV, "127.0.0.1"),
            (codesearch_core::constants::SERVE_PORT_ENV, "1"),
        ]);

        // Live mini serve on an ephemeral port, recorded in serve_url.
        let cancel_token = tokio_util::sync::CancellationToken::new();
        let handler_token = cancel_token.clone();
        let app = axum::Router::new()
            .route(HEALTHZ_PATH, axum::routing::get(|| async { "ok" }))
            .route(
                SHUTDOWN_PATH,
                axum::routing::post(move || async move {
                    handler_token.cancel();
                    axum::Json(serde_json::json!({"status": "stopping"}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shutdown_token = cancel_token.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move { shutdown_token.cancelled().await })
                .await;
        });
        std::fs::write(
            tmp.path().join(SERVE_URL_FILE),
            format!("http://127.0.0.1:{port}"),
        )
        .unwrap();

        stop_running_serve(None).await.unwrap();
        assert!(
            cancel_token.is_cancelled(),
            "the file record must have led the stop to the live instance"
        );

        // Garbage record + dead fallback: skipped, idempotent Ok.
        std::fs::write(tmp.path().join(SERVE_URL_FILE), "not a url").unwrap();
        stop_running_serve(None).await.unwrap();
    }
}
