//! MCP (Model Context Protocol) server for Claude Code integration
//!
//! Exposes codesearch's semantic search capabilities via the MCP protocol,
//! allowing AI assistants like Claude to search codebases during conversations.
//!
//! # Important: No Stdout Output
//!
//! The MCP module MUST NOT use `print!` or `println!` macros anywhere in its code.
//! All non-JSON output must go to stderr via `info_print!`, `warn_print!`, or `eprintln!`.
//! This is critical because the MCP protocol communicates over stdout via JSON-RPC,
//! and any stdout pollution will break the protocol.

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[cfg(test)]
#[path = "property_tests.rs"]
mod property_tests;

pub mod serve_handle;
pub use serve_handle::ServeHandle;
pub use serve_handle::SymbolRefreshOutcome;
pub mod status_snapshot;

pub mod types;

/// Resolve the serve base URL from env or default host/port.
pub fn serve_url_from_env() -> String {
    use crate::constants::resolve_serve_host;
    let host = resolve_serve_host();
    let port = std::env::var(crate::constants::SERVE_PORT_ENV)
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(crate::constants::DEFAULT_SERVE_PORT);
    format!("http://{}:{}", host, port)
}

/// Build a `file://` URI from an absolute path (`C:\repo` → `file:///C:/repo`).
pub fn file_uri_from_path(path: &Path) -> String {
    let normalized = crate::cache::normalize_path(path);
    if normalized.starts_with('/') {
        format!("file://{normalized}")
    } else {
        format!("file:///{normalized}")
    }
}

/// MCP server mode: how `codesearch mcp` connects to the index backend.
///
/// - **Auto** — If `codesearch serve` is running, connect as an HTTP client;
///   otherwise fall back to local stdio mode.
/// - **Client** — Always connect to `codesearch serve` via HTTP; fail if not running.
/// - **Local** — Always use local DB in stdio mode (classic behavior).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpMode {
    /// Connect to serve if available, otherwise local.
    #[default]
    Auto,
    /// Always connect to serve; fail if unreachable.
    Client,
    /// Always use local DB (stdio).
    Local,
}

impl std::fmt::Display for McpMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            McpMode::Auto => write!(f, "auto"),
            McpMode::Client => write!(f, "client"),
            McpMode::Local => write!(f, "local"),
        }
    }
}

impl std::str::FromStr for McpMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "auto" => Ok(McpMode::Auto),
            "client" => Ok(McpMode::Client),
            "local" => Ok(McpMode::Local),
            other => Err(format!(
                "invalid MCP mode '{}': must be 'auto', 'client', or 'local'",
                other
            )),
        }
    }
}

/// Configured vector-store lock wait for MCP handlers.
fn store_lock_wait() -> std::time::Duration {
    std::env::var(crate::constants::STORE_LOCK_WAIT_SECS_ENV)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&s| s > 0)
        .map(std::time::Duration::from_secs)
        .unwrap_or_else(|| std::time::Duration::from_secs(crate::constants::STORE_LOCK_WAIT_SECS))
}

/// Acquire the vector-store read lock with a bounded wait.
///
/// A handler queued on this lock keeps its `Arc<SharedStores>` — and with it
/// the repo's LMDB env and `.writer.lock` — alive for the whole wait, and a
/// cancelled rmcp request does not reliably drop its handler future. An
/// unbounded wait therefore pinned stores open long after the client gave
/// up; the bound turns that into a retryable "store busy" error and lets
/// eviction proceed.
pub async fn bounded_vector_read(
    lock: &tokio::sync::RwLock<VectorStore>,
) -> Result<tokio::sync::RwLockReadGuard<'_, VectorStore>> {
    let wait = store_lock_wait();
    tokio::time::timeout(wait, lock.read()).await.map_err(|_| {
        anyhow::anyhow!(
            "vector store still busy after {}s (an indexing run holds the write \
                 lock) — retry shortly",
            wait.as_secs()
        )
    })
}

/// Acquire the FTS-store read lock with a bounded wait — the same rationale
/// as `bounded_vector_read`, mirrored for the other lock a live indexing
/// batch holds for its duration.
pub async fn bounded_fts_read(
    lock: &tokio::sync::RwLock<FtsStore>,
) -> Result<tokio::sync::RwLockReadGuard<'_, FtsStore>> {
    let wait = store_lock_wait();
    tokio::time::timeout(wait, lock.read()).await.map_err(|_| {
        anyhow::anyhow!(
            "full-text store still busy after {}s (an indexing run holds the write \
                 lock) — retry shortly",
            wait.as_secs()
        )
    })
}

/// Try-lock a vector store for an INTERACTIVE multi-repo fan-out, skipping
/// and reporting a busy repo instead of waiting for it.
///
/// Every interactive multi-store handler (find, graph, explore, get_chunk,
/// the literal metadata lookups) runs on an agent's request path: waits sum
/// per busy store — N repos held by an indexing run meant N×300 s — the
/// exact interactive wedge the search fan-outs already killed with try_read.
/// Single-store paths (`with_*_store_read_for`, project-scoped queries) keep
/// the bounded wait by design: one repo, no summation.
///
/// Returns `None` after appending the same "store busy" warning the search
/// fan-outs emit, so every skipped repo is named in the response.
pub(crate) fn try_vector_read_or_note<'a>(
    lock: &'a tokio::sync::RwLock<VectorStore>,
    aliases: &[String],
    idx: usize,
    warnings: &mut Vec<String>,
    what: &str,
) -> Option<tokio::sync::RwLockReadGuard<'a, VectorStore>> {
    match lock.try_read() {
        Ok(store) => Some(store),
        Err(_) => {
            note_store_failure(
                warnings,
                aliases,
                idx,
                what,
                &anyhow::anyhow!(
                    "store busy: active indexing holds the write lock — \
                     repo skipped in this fan-out, retry shortly"
                ),
            );
            None
        }
    }
}

/// Warning for a group whose answering repos embed with more than one model.
///
/// Cosine distance is only meaningful inside a single model's vector space,
/// yet the group merge ranks hits from different models side by side as if
/// one scale sorted them. Extracted so the contract — fire only when the
/// models are genuinely mixed, name every distinct model, explain that each
/// score is within-repo relevance only — is testable without standing up
/// two on-disk embedding models.
pub(crate) fn mixed_model_group_warning<I: IntoIterator<Item = EmbeddingModel>>(
    models: I,
) -> Option<String> {
    let distinct: std::collections::HashSet<EmbeddingModel> = models.into_iter().collect();
    if distinct.len() < 2 {
        return None;
    }
    let mut names: Vec<&str> = distinct.iter().map(|m| m.short_name()).collect();
    names.sort_unstable();
    Some(format!(
        "group mixes {} embedding models ({}) — scores are NOT comparable \
         across repos; read each hit's score as within-repo relevance only",
        names.len(),
        names.join(", ")
    ))
}

/// Intern a (repo, chunk_id) pair to a unique synthetic id for the group
/// RRF fusion call.
///
/// The pure fusion functions key on a single bare u32, but chunk ids are
/// per-repo counters and collide across a group — two repos' chunk id 0
/// fused into ONE entry. Every (alias, id) pair maps to its own synthetic
/// id; the fused ids map straight back through the same table. Extracted
/// so the collision contract is unit-testable without standing up stores.
pub(crate) fn intern_group_chunk_id(
    map: &mut std::collections::HashMap<(String, u32), u32>,
    key: (String, u32),
) -> u32 {
    let next = map.len() as u32;
    *map.entry(key).or_insert(next)
}

use crate::db_discovery::{find_best_database, load_repos_config};
use crate::embed::{EmbeddingModel, EmbeddingServicePool};
use crate::file::Language;
use crate::fts::FtsStore;
use crate::index::SharedStores;
use crate::rerank::{rrf_fusion, rrf_fusion_with_exact, vector_only, EXACT_MATCH_RRF_K};
use crate::search::{adapt_rrf_k, boost_kind, detect_identifiers, detect_structural_intent};
use crate::symbols::SymbolIndexerRegistry;
use crate::vectordb::VectorStore;
use anyhow::{Context, Result};
use regex::Regex;
pub use rmcp::ErrorData as McpError;
use rmcp::{
    handler::server::router::tool::ToolRouter,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    tool_handler, tool_router, ServerHandler,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

// Re-export types
pub use types::*;

mod explore;
mod federation_helpers;
mod find;
mod find_impact;
mod get_chunk;
mod graph;
mod helpers;
mod instructions;
mod literal_search;
pub mod proxy;
mod refresh_symbols;
mod responses;
mod search;
mod status;

// Re-export the extracted modules' items so every existing path keeps working:
// `super::X` from sibling test files and `crate::mcp::X` from serve/cli.
pub(crate) use federation_helpers::*;
pub(crate) use helpers::*;
pub(crate) use instructions::*;
pub(crate) use responses::*;
/// The projects-measure pass for the serve status-snapshot background task
/// (serve calls it cross-crate via the facade).
pub use status::compute_projects_snapshot;

/// Re-order lexical `usages` hits so source-code paths come before everything
/// else (docs, configs, markdown). Stable: score order is preserved within
/// each group, so this only demotes non-code noise, it never re-ranks code.
fn rank_code_first(items: &mut [ReferenceItem]) {
    items.sort_by_key(|item| !is_source_path(&item.path));
}

/// True when the path looks like source code rather than docs/config. Used
/// only to re-order lexical `find(kind="usages")` hits code-first — never to
/// filter them: a markdown hit is noise the agent can discard, a missing hit
/// would be a silent false negative.
fn is_source_path(path: &str) -> bool {
    const SOURCE_EXTS: &[&str] = &[
        "rs", "py", "go", "cs", "ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs", "java", "kt",
        "kts", "swift", "c", "h", "cpp", "hpp", "cc", "cxx", "hh", "rb", "php", "proto", "scala",
        "dart",
    ];
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| SOURCE_EXTS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// Agent-facing note for lexical `find(kind="usages")` results.
///
/// Returns `Some(note)` only when BOTH hold: the hits actually include
/// SCIP-backed source files (C#/TypeScript) AND a matching symbol indexer is
/// installed and available — precisely the case where the lexical list is a
/// lossy stand-in for `find_impact`'s precise references. Any other
/// combination returns `None`, keeping the legacy response shape
/// byte-identical (no nagging where the advice cannot be acted on).
fn scip_usages_note(
    registry: &SymbolIndexerRegistry,
    items: &[ReferenceItem],
    symbol: &str,
) -> Option<String> {
    const SCIP_BACKED_EXTS: &[&str] = &["cs", "ts", "tsx", "mts", "cts"];
    let has_backed_source = items.iter().any(|item| {
        Path::new(&item.path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| SCIP_BACKED_EXTS.contains(&e.to_lowercase().as_str()))
            .unwrap_or(false)
    });
    if !has_backed_source {
        return None;
    }
    let backend = [
        crate::constants::LANG_CSHARP,
        crate::constants::LANG_TYPESCRIPT,
    ]
    .into_iter()
    .find(|lang| {
        registry
            .get(lang)
            .is_some_and(|indexer| indexer.is_available())
    })?;
    Some(format!(
        "lexical text matching — hits may be docs/comments rather than code references; \
         for precise SCIP call-sites use find_impact (symbol_name='{symbol}', project=...) \
         (backend: {backend})"
    ))
}

/// Codesearch MCP service
pub struct CodesearchService {
    #[allow(dead_code)]
    tool_router: ToolRouter<CodesearchService>,
    db_path: PathBuf,
    project_path: PathBuf,
    model_type: EmbeddingModel,
    dimensions: usize,
    // Lazily initialized on first search. A per-model pool: serve mode is
    // multi-repo and each index records the model it was built with, so the
    // query model is resolved per target repo (see `query_model`).
    embedding_pool: Arc<EmbeddingServicePool>,
    // Shared stores for concurrent access (optional - only set when running with IndexManager)
    shared_stores: Option<Arc<SharedStores>>,
    // Serve-mode state (set when running inside `codesearch serve`)
    serve_state: Option<Arc<dyn ServeHandle>>,
    // Shared symbol indexer registry — reused across MCP sessions to preserve
    // helper-detection cache. In serve mode, cloned from ServeState; in
    // standalone mode, a locally owned Arc.
    symbol_registry: Arc<SymbolIndexerRegistry>,
    // True ONLY for services created by the serve-mode MCP session factory,
    // which pairs `session_connected()` (on create) with `session_disconnected()`
    // (in Drop). Per-request REST services built via `make_service` leave this
    // false so `Drop` does NOT decrement `active_sessions` — otherwise that
    // AtomicU64 underflows (0 - 1 wraps to u64::MAX) on every REST request,
    // corrupting the `/status` health signal.
    tracks_session: bool,
    // MCP roots the client advertised for this session (worktree-safe scoping,
    // todo #270). Fetched lazily on the first tool call — SEP-2260 requires a
    // server→client request to ride an originating client request, and rmcp
    // attaches that id automatically inside the `call_tool` scope. `None` =
    // not fetched yet; `Some` (possibly empty) = fetched, empty meaning the
    // client has no roots or no roots support.
    session_roots: RwLock<Option<Arc<Vec<PathBuf>>>>,
    // Bumped on every roots/list_changed invalidation. The fetcher snapshots
    // it before the round-trip and stores only if it is unchanged — a None
    // sentinel cannot record that an invalidation happened mid-fetch, an
    // epoch can.
    roots_epoch: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for CodesearchService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodesearchService")
            .field("db_path", &self.db_path)
            .field("model_type", &self.model_type)
            .field("dimensions", &self.dimensions)
            .field("has_shared_stores", &self.shared_stores.is_some())
            .field("serve_mode", &self.serve_state.is_some())
            .finish()
    }
}

impl Drop for CodesearchService {
    fn drop(&mut self) {
        // Only genuine MCP sessions (created by the serve factory, which calls
        // session_connected() + mark_session_tracked()) balance the counter.
        // Per-request REST services (make_service → new_for_serve) never
        // increment it, so must NOT decrement here — otherwise active_sessions
        // underflows (the AtomicU64 wraps to u64::MAX) on every REST request.
        if self.tracks_session {
            if let Some(ref serve_state) = self.serve_state {
                serve_state.session_disconnected();
            }
        }
    }
}

/// Outcome of resolving the embedding model for a query target.
///
/// See [`CodesearchService::resolve_query_model`].
pub struct QueryModel {
    /// The model the query must be embedded with.
    pub model: EmbeddingModel,
    /// A caller-facing warning, set when the target index records no model and
    /// the built-in default was assumed. `None` when the model was recorded or
    /// the query is scope-free.
    pub assumed_warning: Option<String>,
}

// v1: supports prefix/suffix patterns with `*` and `**` only.
/// Merge exact FTS results into the main result set, deduplicating by chunk_id
/// and keeping the max score for duplicates.
///
/// This is the pure logic extracted from `semantic_search_lexical` for testability.
fn merge_exact_into_fts(
    fts_results: &mut Vec<crate::fts::FtsResult>,
    exact: Vec<crate::fts::FtsResult>,
) {
    let mut positions: std::collections::HashMap<u32, usize> = fts_results
        .iter()
        .enumerate()
        .map(|(idx, r)| (r.chunk_id, idx))
        .collect();

    for r in exact {
        if let Some(&existing_idx) = positions.get(&r.chunk_id) {
            fts_results[existing_idx].score = fts_results[existing_idx].score.max(r.score);
        } else {
            positions.insert(r.chunk_id, fts_results.len());
            fts_results.push(r);
        }
    }
}

/// Group-fan-out sibling of [`merge_exact_into_fts`]: merge exact-identifier
/// hits into the lexical result set, deduplicating by `(alias, chunk_id)` —
/// a bare chunk_id is store-local and collides across repos, so keying on it
/// alone would fold one repo's chunk into another's entry.
fn merge_exact_into_fts_multi(
    fts_results: &mut Vec<SourcedResult<crate::fts::FtsResult>>,
    exact: Vec<SourcedResult<crate::fts::FtsResult>>,
) {
    let mut positions: std::collections::HashMap<(String, u32), usize> = fts_results
        .iter()
        .enumerate()
        .map(|(idx, r)| ((r.alias.clone(), r.result.chunk_id), idx))
        .collect();

    for r in exact {
        let key = (r.alias.clone(), r.result.chunk_id);
        if let Some(&existing_idx) = positions.get(&key) {
            let existing = &mut fts_results[existing_idx];
            existing.result.score = existing.result.score.max(r.result.score);
        } else {
            positions.insert(key, fts_results.len());
            fts_results.push(r);
        }
    }
}

/// Compute low-confidence signaling based on the top result's score.
///
/// Returns `(low_confidence, suggested_tool)` where both are `None` when
/// confidence is high (score >= threshold).
fn compute_low_confidence(
    top_score: Option<f32>,
    has_identifiers: bool,
) -> (Option<bool>, Option<String>) {
    match top_score {
        Some(score) if score < LOW_CONFIDENCE_THRESHOLD => {
            let suggestion = if has_identifiers {
                "find_definition"
            } else {
                "literal_search"
            };
            (Some(true), Some(suggestion.to_string()))
        }
        Some(_) => (None, None),
        None => (Some(true), Some("literal_search".to_string())),
    }
}

// Full glob syntax deferred to avoid adding new dependencies.

/// Match a file path against a simple glob pattern.
///
/// Supported patterns:
/// - `src/mcp/**` → any path starting with `src/mcp/`
/// - `**/*.rs` → any path ending with `.rs`
/// - `src/**/*.rs` → path starting with `src/` and ending with `.rs`
/// - `*.rs` → any path ending with `.rs` (single `*` within a segment)
/// - `foo.rs` → exact match
fn simple_glob_match(pattern: &str, path: &str) -> bool {
    let pattern = pattern.replace('\\', "/");
    let path = path.replace('\\', "/");

    if !pattern.contains('*') {
        // Exact match
        return path == pattern;
    }

    if pattern.contains("**") {
        // Split on first ** only
        let parts: Vec<&str> = pattern.splitn(2, "**").collect();
        let prefix = parts[0];
        // Strip leading / from suffix since ** already matches the separator
        let suffix = parts
            .get(1)
            .map(|s| s.strip_prefix('/').unwrap_or(s))
            .unwrap_or("");

        let mut p = path.as_str();
        if !prefix.is_empty() && !p.starts_with(prefix) {
            return false;
        }
        if !prefix.is_empty() {
            p = &p[prefix.len()..];
        }
        // Strip leading / from remaining path (since ** can match empty + /)
        if p.starts_with('/') {
            p = &p[1..];
        }
        if suffix.is_empty() {
            return true;
        }
        // The suffix may contain single * — match against the tail of the path.
        // After **, the suffix describes constraints on the end of the path.
        // For `**/*.rs`, the `*.rs` should match the last segment.
        if suffix.contains('*') {
            // Match suffix against the end of the path using segment-aware logic
            return match_suffix_with_star(suffix, p);
        }
        p.ends_with(suffix)
    } else {
        // Pure single-star pattern (no **)
        simple_glob_match_single_star(&pattern, &path)
    }
}

/// Match a suffix pattern (containing `*`) against the end of a path.
/// The `*` matches within a single segment only.
///
/// E.g., suffix `*.rs` matches `src/main.rs` because the last segment `main.rs` ends with `.rs`.
fn match_suffix_with_star(suffix: &str, path: &str) -> bool {
    // Find the segments in the suffix (split by /)
    let suffix_parts: Vec<&str> = suffix.split('/').collect();
    let path_segments: Vec<&str> = path.split('/').collect();

    // The suffix must match the last N segments of the path
    if suffix_parts.len() > path_segments.len() {
        return false;
    }

    let path_tail = &path_segments[path_segments.len() - suffix_parts.len()..];

    for (sp, pp) in suffix_parts.iter().zip(path_tail.iter()) {
        if sp.contains('*') {
            if !single_segment_match(sp, pp) {
                return false;
            }
        } else if *sp != *pp {
            return false;
        }
    }
    true
}

/// Match a single segment pattern against a single segment path part.
/// `*` matches any characters within the segment.
fn single_segment_match(pattern: &str, segment: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut s = segment;

    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            if !s.starts_with(part) {
                return false;
            }
            s = &s[part.len()..];
        } else if i == parts.len() - 1 {
            if !s.ends_with(part) {
                return false;
            }
        } else if let Some(pos) = s.find(part) {
            s = &s[pos + part.len()..];
        } else {
            return false;
        }
    }
    true
}

/// Match a single-star glob pattern where `*` matches any characters except `/`.
fn simple_glob_match_single_star(pattern: &str, path: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut p = path;

    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            // First part must be a prefix
            if !p.starts_with(part) {
                return false;
            }
            p = &p[part.len()..];
        } else if i == parts.len() - 1 {
            // Last part must be a suffix of the CURRENT segment (after *)
            // * does not cross /, so find the end of the current segment
            let seg_end = p.find('/').unwrap_or(p.len());
            let segment = &p[..seg_end];
            if !segment.ends_with(part) {
                return false;
            }
        } else {
            // Middle parts: find within remaining path but NOT across /
            if let Some(pos) = p.find(part) {
                let before = &p[..pos];
                if before.contains('/') {
                    return false;
                }
                p = &p[pos + part.len()..];
            } else {
                return false;
            }
        }
    }
    true
}

fn is_import_kind(kind: &str) -> bool {
    matches!(kind, "Import" | "Use" | "Require" | "Include" | "Imports")
}

/// Common import-keyword literals used by the FTS fallback when no import-kind
/// chunks are found via vector-store lookup.
const IMPORT_FTS_KEYWORDS: &[&str] = &["import", "use", "using", "from", "require", "include"];

fn match_line_for_literal(
    content: &str,
    query: &str,
    regex: Option<&Regex>,
) -> Option<(usize, String)> {
    crate::search::match_line_for_literal(content, query, regex)
}

/// Returns true when a regex pattern contains at least one run of three or more
/// alphanumerics-or-underscore characters. Such a run is enough for Tantivy's
/// analyzer to produce a real BM25 token, which means the BM25 candidate path
/// will work for this query.
///
/// When this returns false, the regex is "tokenless" — it consists only of
/// regex syntax (\b, \s, \w, ^, $, character classes, anchors). BM25 has
/// nothing to match on, so the caller must fall back to a full chunk scan.
///
/// Conservative direction: false positives ("looks anchorable, isn't really")
/// are safe because the BM25 path will return empty candidates and the regex
/// post-filter will return empty results — same outcome as the scan path
/// would on a corpus with no matches. False negatives ("looks tokenless,
/// actually has tokens") are unsafe because they trigger an unnecessary scan.
/// We bias toward false positives.
fn regex_has_anchorable_token(pattern: &str) -> bool {
    let mut run: usize = 0;
    let mut need_separator = false;
    let mut i = 0;
    let bytes = pattern.as_bytes();
    while i < bytes.len() {
        let c = bytes[i] as char;
        // Skip the next char after a backslash — it's an escape, not content.
        // This prevents \w, \s, \b, \d etc. from contributing to the run count.
        if c == '\\' && i + 1 < bytes.len() {
            run = 0;
            need_separator = true; // chars after escape are merged by BM25 tokenizer
            i += 2;
            continue;
        }
        // Character classes [abc] don't anchor BM25 either — the tokens inside
        // are alternatives, not a contiguous string. Skip the whole class.
        if c == '[' {
            run = 0;
            need_separator = true;
            // Find matching ]; tolerate \] inside.
            let mut j = i + 1;
            while j < bytes.len() {
                let cj = bytes[j] as char;
                if cj == '\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                if cj == ']' {
                    break;
                }
                j += 1;
            }
            i = j + 1;
            continue;
        }
        if c.is_alphanumeric() || c == '_' {
            if need_separator {
                // After \X or [...], BM25 merges the next alphanumeric run with
                // the escape/class content (e.g. \bimpl → "bimpl", not "impl").
                // So we skip these chars — they're not independent tokens.
                i += 1;
                continue;
            }
            run += 1;
            if run >= 3 {
                // Only peek when the run might be ending: check if the next byte
                // is NOT alphanumeric. If it IS, keep building the run.
                let next_idx = i + 1;
                let run_continues = next_idx < bytes.len() && {
                    let nc = bytes[next_idx] as char;
                    nc.is_alphanumeric() || nc == '_'
                };
                if !run_continues {
                    // Run has ended. Check if next byte merges (escape or class).
                    if next_idx < bytes.len() {
                        let next_c = bytes[next_idx] as char;
                        if next_c == '\\' || next_c == '[' {
                            run = 0;
                            need_separator = true;
                            i += 1;
                            continue;
                        }
                    }
                    // Run ended naturally (EOF or non-merge separator) → anchorable
                    return true;
                }
                // Run continues — keep building in next iteration
            }
        } else {
            run = 0;
            need_separator = false;
        }
        i += 1;
    }
    false
}

/// Extracts a clean BM25 query string from a regex pattern.
///
/// When `regex=true` and the BM25 path is used, we can't pass the raw regex
/// (e.g. `class \w+Cache\b`) to Tantivy — it tokenizes poorly on backslashes
/// and metacharacters, producing useless candidates. Instead, this function
/// extracts only the literal alphanumeric runs from the pattern and joins them
/// with spaces, producing a clean BM25 query (e.g. `class Cache`).
///
/// The regex post-filter (`match_line_for_literal`) then correctly filters
/// the BM25 candidates against the actual regex pattern.
fn extract_bm25_query_from_regex(pattern: &str) -> String {
    let mut tokens: Vec<&str> = Vec::new();
    let bytes = pattern.as_bytes();
    let mut i = 0;
    let mut run_start: Option<usize> = None;

    while i < bytes.len() {
        let c = bytes[i] as char;
        // Skip escaped characters (\w, \b, \d, etc.)
        if c == '\\' && i + 1 < bytes.len() {
            if run_start.is_some() {
                let token = &pattern[run_start.unwrap()..i];
                if token.len() >= 2 {
                    tokens.push(token);
                }
                run_start = None;
            }
            i += 2;
            continue;
        }
        // Skip character classes [abc]
        if c == '[' {
            if run_start.is_some() {
                let token = &pattern[run_start.unwrap()..i];
                if token.len() >= 2 {
                    tokens.push(token);
                }
                run_start = None;
            }
            let mut j = i + 1;
            while j < bytes.len() {
                let cj = bytes[j] as char;
                if cj == '\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                if cj == ']' {
                    break;
                }
                j += 1;
            }
            i = j + 1;
            continue;
        }
        if c.is_alphanumeric() || c == '_' {
            if run_start.is_none() {
                run_start = Some(i);
            }
        } else if run_start.is_some() {
            let token = &pattern[run_start.unwrap()..i];
            if token.len() >= 2 {
                tokens.push(token);
            }
            run_start = None;
        }
        i += 1;
    }
    // Flush trailing run
    if let Some(start) = run_start {
        let token = &pattern[start..];
        if token.len() >= 2 {
            tokens.push(token);
        }
    }
    tokens.join(" ")
}

/// Returns true when a regex pattern contains a top-level alternation (`|`)
/// that is NOT inside a group `(...)` or character class `[...]`.
///
/// BM25 treats a query like `TODO|FIXME|HACK` as a conjunction of all tokens
/// (`TODO AND FIXME AND HACK`), which returns 0 results because no single chunk
/// contains all three. The regex post-filter would then discard everything.
/// Detecting top-level `|` lets us fall back to the scan path, which applies the
/// regex correctly (matching any alternative per chunk).
///
/// Escaped pipes (`\|`) are ignored.
fn regex_has_disjunctive_or(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut depth_paren = 0u32; // nesting depth of (...)
    let mut in_bracket = false; // inside [...]
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        // Skip escaped char
        if c == '\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if in_bracket {
            if c == ']' {
                in_bracket = false;
            }
            i += 1;
            continue;
        }
        match c {
            '[' => {
                in_bracket = true;
            }
            '(' => {
                depth_paren += 1;
            }
            ')' => {
                depth_paren = depth_paren.saturating_sub(1);
            }
            '|' => return depth_paren == 0,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Returns true when a literal-search query looks like a code pattern whose
/// punctuation would be destroyed by BM25 tokenization.
///
/// Triggers on:
/// - Multi-char operators: ->, =>, ::, !=, ==, <=, >=, &&, ||, <<, >>
/// - Space-surrounded single operators: " = ", " < ", " > "
/// - Statement endings: trailing `;` or `{`
/// - ≥ 2 angle/square bracket characters: `Vec<T>`, `[0]`
///
/// Does NOT trigger on:
/// - Plain identifiers: "ActivitiesListModelResponse", "foo_bar"
/// - Dotted paths: "foo.bar", "System.Console"
/// - Single parens alone: "(error)" — parens are not in the bracket set
fn looks_like_code_pattern(query: &str) -> bool {
    const MULTI_OPS: &[&str] = &[
        "->", "=>", "::", "!=", "==", "<=", ">=", "&&", "||", "<<", ">>",
    ];
    if MULTI_OPS.iter().any(|op| query.contains(op)) {
        return true;
    }
    const SPACED_OPS: &[&str] = &[" = ", " < ", " > "];
    if SPACED_OPS.iter().any(|op| query.contains(op)) {
        return true;
    }
    let trimmed = query.trim();
    if trimmed.ends_with(';') || trimmed.ends_with('{') {
        return true;
    }
    let bracket_count = query
        .chars()
        .filter(|c| matches!(c, '<' | '>' | '[' | ']'))
        .count();
    bracket_count >= 2
}

/// BM25 score threshold for low-confidence signalling in literal search.
///
/// Scores **below** this threshold trigger `low_confidence: true` in the
/// response. Tantivy BM25 scores in the codesearch corpus typically range
/// from ~5 (weak match) to ~50+ (strong match), so 5.0 is a conservative
/// initial floor — below this, results are likely noise rather than real hits.
///
/// To recalibrate: enable `RUST_LOG=codesearch::literal_confidence=debug`,
/// collect query/score samples, set this to roughly the 25th percentile of
/// real query scores.
const LITERAL_LOW_CONFIDENCE_BM25: f32 = 5.0;

fn compute_literal_low_confidence(
    top_score: Option<f32>,
    query: &str,
) -> (Option<bool>, Option<String>) {
    let word_count = query.split_whitespace().count();
    let has_code_chars = query.chars().any(|c| "{}[]<>=|;:".contains(c));
    let is_natural_language = word_count >= 3 && !has_code_chars;
    // A single identifier with no spaces: trust results even when BM25 score is low.
    // BM25 scores are unreliable for identifiers that tokenise into common sub-words
    // (e.g. `regex_has_disjunctive_or` → `or` has near-zero IDF and drags the score
    // below the floor even when the match is correct).
    let is_single_identifier = word_count == 1 && !has_code_chars;

    let suggest_semantic = "search with mode='semantic'";
    let suggest_regex = "search with mode='literal' and regex=true";
    let suggest_find = "find with kind='definition' or kind='usages'";

    match top_score {
        Some(score) if score < LITERAL_LOW_CONFIDENCE_BM25 => {
            if is_single_identifier {
                // Results exist for a single-word identifier: low BM25 score is an
                // IDF artefact, not a quality signal. Trust the results.
                return (None, None);
            }
            let hint = if is_natural_language {
                suggest_semantic
            } else {
                suggest_find
            };
            (Some(true), Some(hint.to_string()))
        }
        None => {
            let hint = if is_natural_language {
                suggest_semantic
            } else {
                suggest_regex
            };
            (Some(true), Some(hint.to_string()))
        }
        Some(_) => (None, None),
    }
}

/// Parse individual import statements from chunk content.
///
/// Handles: `use`, `import`, `from ... import`, `#include`, `require(...)`.
/// Limitation: multi-line imports (e.g. Python `from X import (\n  a,\n  b\n)`)
/// are only partially captured — the first line is matched, continuation lines
/// are missed. Acceptable for v1; a proper AST-based approach would require
/// changes to the chunker.
fn parse_import_lines(content: &str, start_line: usize) -> Vec<ImportItem> {
    let mut items = Vec::new();

    for (offset, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let parsed = if let Some(rest) = trimmed.strip_prefix("use ") {
            Some((
                "use".to_string(),
                rest.trim().trim_end_matches(';').to_string(),
            ))
        } else if let Some(rest) = trimmed.strip_prefix("using ") {
            // C# using directive — skip `using (...)` statements and `using var` declarations
            if rest.starts_with('(') || rest.starts_with("var ") {
                None
            } else {
                Some((
                    "using".to_string(),
                    rest.trim().trim_end_matches(';').to_string(),
                ))
            }
        } else if let Some(rest) = trimmed.strip_prefix("import ") {
            Some((
                "import".to_string(),
                rest.trim().trim_end_matches(';').to_string(),
            ))
        } else if let Some(rest) = trimmed.strip_prefix("from ") {
            Some((
                "import".to_string(),
                rest.trim().trim_end_matches(';').to_string(),
            ))
        } else if trimmed.starts_with("#include") {
            Some((
                "include".to_string(),
                trimmed
                    .trim_start_matches("#include")
                    .trim()
                    .trim_end_matches(';')
                    .to_string(),
            ))
        } else if trimmed.contains("require(") {
            Some(("require".to_string(), trimmed.to_string()))
        } else {
            None
        };

        if let Some((kind, imported)) = parsed {
            items.push(ImportItem {
                imported,
                // `start_line` is the chunk's 1-based first line and `offset`
                // is 0-based within it; the sum is the match's editor line.
                line: start_line + offset,
                kind,
            });
        }
    }

    items
}

/// Whether a failed shared vector-store read may open a second `VectorStore` on `db_path`.
///
/// Stdio MCP (`--mode local`) and HTTP serve both hold a live `SharedStores` on
/// the same LMDB path. A second open is rejected by `TrackedEnv`. Gating only on
/// `serve_state` left stdio (shared stores, no serve state) on the fallback path.
pub(crate) fn allow_vector_store_second_open(has_shared_stores: bool) -> bool {
    !has_shared_stores
}

// === Tool Router Implementation ===

#[tool_router(allow_empty)] // ctors only; real tools merge in via merged_tool_router()
impl CodesearchService {
    /// Create a new CodesearchService (standalone mode - opens its own VectorStore)
    #[allow(dead_code)] // Reserved for standalone MCP server mode
    pub fn new(requested_path: Option<PathBuf>) -> Result<Self> {
        Self::new_with_stores(requested_path, None)
    }

    /// Create a new CodesearchService with shared stores (for use with IndexManager)
    pub fn new_with_stores(
        requested_path: Option<PathBuf>,
        shared_stores: Option<Arc<SharedStores>>,
    ) -> Result<Self> {
        // Find the best database to use
        let db_info = find_best_database(requested_path.as_deref())?;

        if db_info.is_none() {
            return Err(anyhow::anyhow!(
                "No database found in current directory, parent directories, or globally tracked repositories. \
                 Run 'codesearch index' first to index the codebase."
            ));
        }

        let db_info = db_info.unwrap();
        let db_path = db_info.db_path;
        let project_path = db_info.project_path;

        // Read model metadata from database
        EmbeddingModel::validate_strategy(&db_path)?;
        let metadata_path = db_path.join("metadata.json");
        let (model_type, dimensions) = if crate::embed::active_config().remote() {
            let model = EmbeddingModel::resolve_index(&db_path)?;
            (model, model.try_dimensions()?)
        } else if metadata_path.exists() {
            let content = std::fs::read_to_string(&metadata_path)?;
            let json: serde_json::Value = serde_json::from_str(&content)?;
            let model_name = json
                .get("model_short_name")
                .and_then(|value| value.as_str())
                .unwrap_or("minilm-l6");
            let dimensions = json
                .get("dimensions")
                .and_then(|value| value.as_u64())
                .unwrap_or(crate::constants::DEFAULT_EMBEDDING_DIMENSIONS as u64)
                as usize;
            let model = crate::embed::ModelType::parse(model_name).unwrap_or_default();
            (EmbeddingModel::Local(model), dimensions)
        } else {
            (
                EmbeddingModel::default(),
                crate::constants::DEFAULT_EMBEDDING_DIMENSIONS,
            )
        };

        Ok(Self {
            tool_router: Self::merged_tool_router(),
            db_path,
            project_path,
            model_type,
            dimensions,
            embedding_pool: Arc::new(EmbeddingServicePool::new(
                crate::constants::get_global_models_cache_dir().ok(),
            )),
            shared_stores,
            serve_state: None,
            symbol_registry: Arc::new(SymbolIndexerRegistry::new()),
            tracks_session: false,
            session_roots: RwLock::new(None),
            roots_epoch: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Create a CodesearchService for use inside `codesearch serve`.
    ///
    /// In serve mode, the service does not have a single local DB; instead
    /// it routes requests to the repo identified by `project`/`group`.
    pub fn new_for_serve(serve_state: Arc<dyn ServeHandle>) -> Result<Self> {
        let symbol_registry = serve_state.symbol_registry();
        // Seed the service with the serve-wide default model (`serve --model`),
        // the same value `POST /repos` stamps into a newly created index, so the
        // scope-free status summary reports it. It is deliberately NOT the query
        // fallback for a repo whose metadata records no model — that resolves to
        // the built-in default, with a warning. See `resolve_query_model`.
        let model_type = serve_state.default_model().unwrap_or_default();
        Ok(Self {
            tool_router: Self::merged_tool_router(),
            db_path: PathBuf::from("serve://multi-repo"),
            project_path: PathBuf::from("serve://multi-repo"),
            model_type,
            dimensions: model_type.try_dimensions()?,
            embedding_pool: serve_state.embedding_pool(),
            shared_stores: None,
            serve_state: Some(serve_state),
            symbol_registry,
            tracks_session: false,
            session_roots: RwLock::new(None),
            roots_epoch: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Mark this service as owning a session slot so `Drop` will balance the
    /// `session_connected()` the caller already made.
    ///
    /// Only the serve-mode MCP session factory (`run_serve`) should call this:
    /// it calls `session_connected()` and then this. Per-request REST services
    /// built via `make_service` must NOT — they never increment the counter, so
    /// decrementing it on drop would underflow `active_sessions` to `u64::MAX`.
    pub fn mark_session_tracked(&mut self) {
        self.tracks_session = true;
    }

    /// Resolve the embedding model a query against `alias` must use.
    ///
    /// With a repo alias (`project=` / group member) the model is read from that
    /// repo's index metadata — an index built with EmbeddingGemma must be
    /// queried with EmbeddingGemma, not the 384-dim default. A repo whose
    /// metadata records no model is queried with the built-in default, never the
    /// serve-wide `--model` default (see [`Self::resolve_query_model`]). With no
    /// alias this returns the service's own `model_type`: the local index
    /// metadata in stdio mode, the serve default in serve mode (the scope-free
    /// status summary). Prefer [`Self::resolve_query_model`] when the caller can
    /// surface the unrecorded-model warning.
    pub fn query_model(&self, alias: Option<&str>) -> EmbeddingModel {
        self.resolve_query_model(alias).model
    }

    /// Resolve the query model together with a warning when it had to be assumed.
    ///
    /// The model a query is embedded with must match the model the target index
    /// was built with. When `alias`'s metadata records no model the model is
    /// unknowable, so this assumes the BUILT-IN default: that is both the
    /// historical 384-dim behaviour and the value every other reader assumes for
    /// metadata without a `model_short_name`. It deliberately does NOT assume the
    /// serve-wide `--model` default: that flag selects the model for newly
    /// created indexes, and using it here would break a working legacy repo the
    /// moment an operator set it (a 384-dim index queried with a 768-dim model
    /// fails, and a same-dimension model degrades rankings silently). The
    /// returned warning names the repo, the assumption, and the re-index command.
    pub fn resolve_query_model(&self, alias: Option<&str>) -> QueryModel {
        if let (Some(state), Some(alias)) = (self.serve_state.as_ref(), alias) {
            if let Some(model) = state.model_for_alias(alias) {
                return QueryModel {
                    model,
                    assumed_warning: None,
                };
            }
            let model = EmbeddingModel::default();
            let warning = format!(
                "repo '{alias}' records no embedding model; queried with the built-in default '{}' ({} dims). If this repo was indexed with a different model, re-index it: codesearch index --force --model <name>",
                model.short_name(),
                model.dimensions()
            );
            if state.mark_legacy_model_warned(alias) {
                tracing::warn!("{}", warning);
            }
            return QueryModel {
                model,
                assumed_warning: Some(warning),
            };
        }
        QueryModel {
            model: self.model_type,
            assumed_warning: None,
        }
    }

    /// Resolve the embedding service for a SEARCH query — or `None` when the
    /// model cannot be used without a network fetch.
    ///
    /// Search is interactive: a cold-cache model resolves through hf-hub, and
    /// on networks that black-hole the model host that fetch never completes
    /// and never errors — the whole-night serve stall. So search accepts only
    /// a model that is already loaded or whose files are provably on disk
    /// ([`crate::embed::is_model_in_cache`], a pure fs probe). Downloading
    /// stays on the indexing path (`codesearch index`, `codesearch setup`),
    /// where it belongs to a background task with progress, not to a query.
    pub(crate) async fn embedding_service_for_query(
        &self,
        model: EmbeddingModel,
    ) -> Result<Option<Arc<Mutex<crate::embed::EmbeddingService>>>> {
        if let Some(service) = self.embedding_pool.get_if_cached(model) {
            return Ok(Some(service));
        }
        if !crate::embed::is_model_in_cache(model) {
            return Ok(None);
        }
        // Files are on disk, so this load cannot become a network fetch. It
        // is still ONNX init work (hundreds of MB mapped) — keep it off the
        // async worker; the pool bounds it by MODEL_LOAD_TIMEOUT_SECS.
        let pool = self.embedding_pool.clone();
        match tokio::task::spawn_blocking(move || pool.get(model)).await {
            Ok(result) => result.map(Some),
            Err(e) => Err(anyhow::anyhow!("embedding model load task failed: {e}")),
        }
    }

    /// Return the current MCP mode as a string for diagnostics.
    fn mcp_mode(&self) -> Option<String> {
        if self.serve_state.is_some() {
            Some("serve_hub".to_string())
        } else {
            Some("stdio".to_string())
        }
    }

    /// Check if database exists and return error if not
    fn ensure_database_exists(&self) -> Result<(), String> {
        if !self.db_path.exists() {
            return Err(format!(
                "❌ No index database found at: {}\n\n\
                 ⚠️  IMPORTANT: This MCP server cannot index the codebase itself. Indexing takes 30-60 seconds and must be done manually.\n\n\
                 To fix this, run the following command in your terminal:\n\
                 $ cd {}\n\
                 $ codesearch index\n\n\
                 For more information about database locations, use the `status` tool with `kind=\"projects\"`.",
                self.db_path.display(),
                self.project_path.display()
            ));
        }
        Ok(())
    }

    /// Fetch the client's MCP roots once per session (best-effort).
    ///
    /// Only serve mode resolves scope from roots; stdio mode has a single DB
    /// and never raises `scope_required`, so it records an empty set without a
    /// round-trip. A client that did not advertise the `roots` capability, an
    /// error, or a timeout all record an empty set — resolution then falls
    /// back to the historical `scope_required` behaviour.
    #[allow(deprecated)] // roots is deprecated by SEP-2577; still the only mechanism this SDK ships
    async fn ensure_session_roots(&self, peer: &rmcp::service::Peer<rmcp::RoleServer>) {
        let already_fetched = self.session_roots.read().unwrap().is_some();
        if already_fetched {
            return;
        }
        let my_epoch = self.roots_epoch.load(std::sync::atomic::Ordering::SeqCst);
        let roots: Vec<PathBuf> = if self.serve_state.is_none() {
            vec![]
        } else if peer
            .peer_info()
            .is_some_and(|info| info.capabilities.roots.is_some())
        {
            match tokio::time::timeout(std::time::Duration::from_secs(5), peer.list_roots()).await {
                Ok(Ok(result)) => {
                    let parsed: Vec<PathBuf> = result
                        .roots
                        .iter()
                        .filter_map(|r| root_uri_to_path(&r.uri))
                        .collect();
                    tracing::info!("MCP: session roots: {:?}", parsed);
                    parsed
                }
                Ok(Err(e)) => {
                    tracing::debug!(
                        "MCP: roots/list failed ({e:#}); scope falls back to explicit project"
                    );
                    vec![]
                }
                Err(_) => {
                    tracing::debug!(
                        "MCP: roots/list timed out; scope falls back to explicit project"
                    );
                    vec![]
                }
            }
        } else {
            vec![]
        };
        // Store only if nothing invalidated the cache while the fetch was in
        // flight (epoch unchanged) and no fresher fetch stored first. A stale
        // result must never pin the session's scoping; the next tool call
        // fetches fresh instead.
        let mut roots_slot = self.session_roots.write().unwrap();
        if roots_slot.is_none()
            && self.roots_epoch.load(std::sync::atomic::Ordering::SeqCst) == my_epoch
        {
            *roots_slot = Some(Arc::new(roots));
        }
    }

    /// The session's MCP roots (empty when none were fetched or the fetch has
    /// not happened yet).
    fn session_roots_snapshot(&self) -> Vec<PathBuf> {
        self.session_roots
            .read()
            .unwrap()
            .as_ref()
            .map(|roots| roots.as_ref().clone())
            .unwrap_or_default()
    }

    /// Resolve the session's roots against the registered projects.
    ///
    /// A root picks the project whose `project_path` equals it after
    /// normalization (separators unified, case-insensitive on Windows).
    /// Exact match only — no prefix guessing, because a prefix match would
    /// silently route a parent-directory session into a child repo. Zero or
    /// multiple matches return `None`: multiple means an ambiguous multi-root
    /// workspace, and the historical `scope_required` behaviour stands.
    fn resolve_root_project(
        &self,
        cfg: &crate::db_discovery::repos::ReposConfig,
        cwd: Option<&str>,
    ) -> Option<String> {
        resolve_root_project_in(
            &effective_scoping_roots(&self.session_roots_snapshot(), cwd),
            cfg,
        )
    }

    /// Caller-facing warning for an explicit `project` that differs from the
    /// session root's own index: the agent is working in a directory with its
    /// own registered index but queried another one. The request is served
    /// anyway — the explicit choice wins — but the mismatch is surfaced so
    /// the agent can correct course instead of reasoning over stale code.
    fn root_mismatch_warning(
        &self,
        cfg: &crate::db_discovery::repos::ReposConfig,
        alias: &str,
        cwd: Option<&str>,
    ) -> Option<String> {
        root_mismatch_in(
            &effective_scoping_roots(&self.session_roots_snapshot(), cwd),
            cfg,
            alias,
        )
    }

    /// Resolve project/group parameters to a specific `Arc<SharedStores>`.
    ///
    /// For groups with multiple members, only the first store is returned.
    /// Use `resolve_repo_stores_multi` for full group fan-out.
    ///
    /// Returns:
    /// Resolve project/group parameters to all matching `Arc<SharedStores>`.
    ///
    /// For groups, returns stores for ALL group members (fan-out).
    /// For project, returns a single-element vec.
    ///
    /// Returns:
    /// - `Ok(None)` — no project/group specified, use default local stores
    /// - `Ok(Some(vec))` — one or more stores to query (fan out and merge)
    /// - `Err(msg)` — validation error
    async fn resolve_repo_stores_multi(
        &self,
        project: &Option<String>,
        group: &Option<String>,
        allow_unscoped: bool,
        root_scopable: bool,
        tool_cwd: Option<&str>,
    ) -> std::result::Result<Option<(Vec<Arc<SharedStores>>, Vec<String>)>, String> {
        // No routing params → resolve based on repo count
        if project.is_none() && group.is_none() {
            if let Some(ref serve_state) = self.serve_state {
                let cfg = serve_state.config_snapshot();
                // Worktree-safe scoping: a session root that exactly matches
                // one registered project picks it. Scoped tools resolve as if
                // the agent had passed project= (touch=true); get_chunk
                // narrows its fan-out but keeps touch=false — the fan-out rule
                // deliberately avoids spawning FSW from it. status keeps the
                // full fan-out: its scope-free answer IS the hub overview.
                if root_scopable {
                    if let Some(alias) = self.resolve_root_project(&cfg, tool_cwd) {
                        let stores = serve_state
                            .get_or_open_stores(&alias, !allow_unscoped)
                            .await?;
                        return Ok(Some((vec![stores], vec![alias])));
                    }
                }
                let aliases: Vec<String> = cfg.repos.keys().cloned().collect();
                if aliases.len() > 1 && !allow_unscoped {
                    // Multi-repo: reject fan-out, require explicit scope
                    return Err(self.format_scope_error());
                }
                if !aliases.is_empty() {
                    let mut all_stores = Vec::with_capacity(aliases.len());
                    for alias in &aliases {
                        all_stores.push(serve_state.get_or_open_stores(alias, false).await?);
                    }
                    return Ok(Some((all_stores, aliases)));
                }
                // No repos configured — fall through to local DB
            }
            return Ok(None);
        }

        // Must have serve_state to route
        let serve_state = match self.serve_state.as_ref() {
            Some(ss) => ss,
            None => {
                // Local/stdio mode: only one DB available, project/group are meaningless.
                // Fall through to local DB instead of erroring.
                tracing::warn!(
                    "MCP: project/group ignored in local mode (no serve running). \
                     Using local database."
                );
                return Ok(None);
            }
        };

        // Validate params
        types::validate_project_group(project, group, true)?;

        if let Some(ref alias) = project {
            let stores = serve_state.get_or_open_stores(alias, true).await?;
            return Ok(Some((vec![stores], vec![alias.clone()])));
        }

        if let Some(ref group_name) = group {
            // Backfill missing git identities before expansion reads them, so
            // repos registered before the field existed still expand once.
            serve_state.backfill_group_identities(group_name).await;
            let aliases = serve_state.resolve_group_aliases(group_name)?;
            if aliases.is_empty() {
                return Err(format!("Group '{}' has no members.", group_name));
            }
            let mut all_stores = Vec::with_capacity(aliases.len());
            for alias in &aliases {
                all_stores.push(serve_state.get_or_open_stores(alias, false).await?);
            }
            return Ok(Some((all_stores, aliases)));
        }

        Ok(None)
    }

    /// Resolve project/group params into a ready-to-use routing context.
    ///
    /// Encapsulates the common pattern: resolve multi-stores, extract single override
    /// vs multi-store vec, and determine if local DB check is needed.
    /// Also records the tool call for dashboard tracking when serve_state is active.
    async fn resolve_routing(
        &self,
        project: &Option<String>,
        group: &Option<String>,
        allow_unscoped: bool,
        tool_name: &str,
    ) -> std::result::Result<MultiStoreContext, String> {
        // Root-based scoping applies to the scoped tools and to get_chunk's
        // fan-out; status keeps the full fan-out (its scope-free answer is the
        // hub overview).
        let root_scopable = !allow_unscoped || tool_name == "get_chunk";
        // Agent-supplied working directory (remote-HTTP clients never send
        // roots); outside a tool dispatch this reads as None.
        let tool_cwd = TOOL_CWD.try_with(|c| c.clone()).unwrap_or(None);
        let resolved = self
            .resolve_repo_stores_multi(
                project,
                group,
                allow_unscoped,
                root_scopable,
                tool_cwd.as_deref(),
            )
            .await?;
        let is_multi = resolved
            .as_ref()
            .is_some_and(|(stores, _)| stores.len() > 1);
        let (stores, stores_vec, store_aliases, project_alias) = match &resolved {
            None => (None, None, None, None),
            Some((store_vec, aliases)) if store_vec.len() == 1 => {
                let alias = aliases.first().cloned();
                (Some(store_vec[0].clone()), None, None, alias)
            }
            Some((store_vec, aliases)) => {
                (None, Some(store_vec.clone()), Some(aliases.clone()), None)
            }
        };

        // Build alias → normalized project root map for path prefixing
        let mut alias_roots = std::collections::HashMap::new();
        if let Some(ref serve_state) = self.serve_state {
            let cfg = serve_state.config_snapshot();
            let all_aliases = store_aliases.as_deref().unwrap_or(&[]);
            for alias in all_aliases.iter() {
                if let Some(path) = cfg.resolve(alias) {
                    let root = crate::cache::normalize_path_str(path.to_string_lossy().as_ref())
                        .trim_end_matches('/')
                        .to_string();
                    alias_roots.insert(alias.clone(), root);
                }
            }
            if let Some(ref alias) = project_alias {
                if let Some(path) = cfg.resolve(alias) {
                    let root = crate::cache::normalize_path_str(path.to_string_lossy().as_ref())
                        .trim_end_matches('/')
                        .to_string();
                    alias_roots.insert(alias.clone(), root);
                }
            }
        }

        let needs_local_db = stores.is_none() && !is_multi;

        // Explicit project that differs from the session root's own index:
        // serve it, but surface the mismatch so the agent can correct course.
        // Marked as a routing NOTE so empty-result qualification counts only
        // real store failures, never this advisory.
        let mut routing_warnings: Vec<String> = Vec::new();
        if let Some(alias) = project {
            if let Some(ref serve_state) = self.serve_state {
                let cfg = serve_state.config_snapshot();
                if let Some(warning) = self.root_mismatch_warning(&cfg, alias, tool_cwd.as_deref())
                {
                    routing_warnings.push(as_routing_note(warning));
                }
            }
        }

        // A repo mid-refresh answers from a partially updated index: say so
        // on every answer shape instead of silently serving pre-refresh
        // content. An agent that just switched branches or landed edits must
        // be able to tell "not in the index yet" from "not in the code".
        if let Some(ref serve_state) = self.serve_state {
            if let Some(warning) = indexing_refresh_warning(
                project_alias.as_deref(),
                store_aliases.as_deref(),
                |alias| serve_state.is_indexing(alias),
            ) {
                routing_warnings.push(warning);
            }
        }

        // Degraded-restore record (todo #377): the agent working in a repo
        // whose private feed died must learn the C# index is degraded and
        // how to fix it — once per hub process per queried project, as an
        // advisory NOTE (environment state must not read as a store
        // failure in `qualify_empty_result`). Roots come from the config:
        // `alias_roots` covers only group fan-out, and the single-project
        // path never fills it. Only tools that render `routing_warnings`
        // may consume the note: `status` and `refresh_symbol_index` route
        // through here but never read the warnings, so noting on their
        // calls would burn the once-per-process note unseen.
        if renders_routing_notes(tool_name) {
            if let Some(ref serve_state) = self.serve_state {
                let cfg = serve_state.config_snapshot();
                if let Some(indexer) = self.symbol_registry.get(crate::constants::LANG_CSHARP) {
                    let aliases = project_alias
                        .as_deref()
                        .into_iter()
                        .chain(store_aliases.iter().flatten().map(|s| s.as_str()));
                    if let Ok(mut noted) =
                        RESTORE_DEGRADED_NOTED.get_or_init(Default::default).lock()
                    {
                        for alias in aliases {
                            // Cost guard: a noted alias skips the LMDB read.
                            if noted.contains(alias) {
                                continue;
                            }
                            let Some(root) = cfg.resolve(alias) else {
                                continue;
                            };
                            if !indexer.applies_to(&root) {
                                continue;
                            }
                            let db_path = root.join(crate::constants::DB_DIR_NAME);
                            if let Some(note) = restore_degraded_note(
                                alias,
                                indexer.restore_degraded(&db_path),
                                &mut noted,
                            ) {
                                routing_warnings.push(note);
                            }
                        }
                    }
                }
            }
        }

        // Record tool call for serve dashboard tracking.
        // Skip recording for unscoped multi-store fan-out (allow_unscoped=true means
        // get_chunk or status — get_chunk will record after candidate detection,
        // status doesn't need per-repo recording).
        if let Some(ref serve_state) = self.serve_state {
            if !allow_unscoped || !is_multi {
                if let Some(ref aliases) = store_aliases {
                    for alias in aliases {
                        serve_state.record_tool_call(alias, tool_name);
                        // Explicit multi-repo/group query: treat as access.
                        // (Unscoped multi fan-out is skipped by the outer condition.)
                        serve_state.touch_access(alias);
                    }
                }
                if let Some(ref alias) = project_alias {
                    serve_state.record_tool_call(alias, tool_name);
                }
            }
        }

        Ok(MultiStoreContext {
            stores,
            stores_vec,
            store_aliases,
            project_alias,
            alias_roots,
            is_multi,
            needs_local_db,
            routing_warnings,
        })
    }

    /// Build a structured `scope_required` error JSON for multi-repo mode.
    ///
    /// Returns a JSON string containing `error_code`, `message`, `available_projects`,
    /// `available_groups`, `project_groups`, `worktree_families`, and `hint_for_agent`
    /// so that LLM agents can programmatically react to the scope requirement.
    /// `project_groups` maps each project to the named group(s) it belongs to, so an
    /// agent can tell that picking a single project would miss sibling repos in the
    /// same group (e.g. a separate config / import-data repo). `worktree_families`
    /// maps each worktree alias to its family's main-tree alias — searching a
    /// worktree alias means the main tree (and its siblings) answer through the
    /// same identity, and a group over the family collapses duplicate hits.
    pub fn format_scope_error(&self) -> String {
        let (projects, mut groups, project_groups, worktree_families) =
            if let Some(ref serve_state) = self.serve_state {
                let cfg = serve_state.config_snapshot();
                let mut projects: Vec<String> = cfg.repos.keys().cloned().collect();
                // Include opt-in mounted remote projects so an agent can discover and
                // route to them by name (they are first-class `project=` targets).
                projects.extend(
                    cfg.mounted_remote_projects()
                        .into_iter()
                        .map(|(name, _)| name),
                );
                projects.sort();
                projects.dedup();
                let mut groups: Vec<String> = cfg.groups.keys().cloned().collect();
                groups.sort();
                (
                    projects,
                    groups,
                    cfg.project_groups(),
                    cfg.worktree_family_map(),
                )
            } else {
                (
                    vec![],
                    vec![],
                    std::collections::HashMap::new(),
                    std::collections::HashMap::new(),
                )
            };
        // The "all" virtual group is always available when there are projects to
        // search — advertise it so agents discover the cross-repo shortcut.
        // (scope_required only fires when >1 repo is registered, so this is safe.)
        let all = crate::constants::ALL_GROUP_NAME.to_string();
        if !projects.is_empty() && !groups.contains(&all) {
            groups.push(all);
            groups.sort();
        }

        let payload = serde_json::json!({
            "error_code": "scope_required",
            "message": "Specify project= for a single repository or group= for cross-repo search.",
            "available_projects": projects,
            "available_groups": groups,
            "project_groups": project_groups,
            "worktree_families": worktree_families,
            "hint_for_agent": "If the user has not indicated which repository to search, ask them to choose. Show available_projects and available_groups as options. IMPORTANT: project_groups maps each project to the group(s) it belongs to — if the project you would pick is listed there, prefer group= over project= so related repos (e.g. a separate config or import-data repo) are searched too. worktree_families maps each worktree alias to its main-tree alias — a group= search over that main tree already covers the worktrees (duplicate hits collapse), so prefer the main alias or group=."
        });
        payload.to_string()
    }

    /// Execute a read-only action against the vector store with an explicit store override.
    ///
    /// If `store_override` is provided (from project/group routing), it takes precedence.
    async fn with_vector_store_read_for<R, F>(
        &self,
        mut action: F,
        store_override: Option<Arc<SharedStores>>,
    ) -> Result<R>
    where
        F: FnMut(&VectorStore) -> anyhow::Result<R>,
    {
        // Priority 1: explicit store override (from project/group routing)
        if let Some(stores) = store_override {
            let store = bounded_vector_read(&stores.vector_store).await?;
            return action(&store).context("Error reading from project-routed vector store");
        }

        // Priority 2: shared stores (set during IndexManager init)
        if let Some(ref stores) = self.shared_stores {
            let store = bounded_vector_read(&stores.vector_store).await?;
            match action(&store) {
                Ok(result) => return Ok(result),
                Err(shared_err) => {
                    tracing::error!("Shared vector store read failed: {:?}", shared_err);

                    // This branch already holds a live SharedStores (stdio and serve).
                    // Do not open a second VectorStore on the same db_path.
                    if !allow_vector_store_second_open(true) {
                        return Err(shared_err.context(
                            "Shared vector store read failed; \
                             standalone fallback disabled to prevent LMDB double-open",
                        ));
                    }
                }
            }
        }

        // No live shared store: true standalone CLI (not stdio MCP with SharedStores).
        let store = VectorStore::new(&self.db_path, self.dimensions)
            .context("Error opening database for read fallback")?;
        action(&store).context("Error reading from vector store")
    }

    /// Execute a read-only action against the FTS store with an explicit store override.
    ///
    /// If `store_override` is provided (from project/group routing), it takes precedence.
    async fn with_fts_store_read_for<R, F>(
        &self,
        action: F,
        store_override: Option<Arc<SharedStores>>,
    ) -> Result<R>
    where
        F: Fn(&FtsStore) -> Result<R>,
    {
        // Priority 1: explicit store override (from project/group routing)
        if let Some(stores) = store_override {
            let fts = bounded_fts_read(&stores.fts_store).await?;
            return action(&fts);
        }

        // Priority 2: shared stores
        if let Some(ref stores) = self.shared_stores {
            let fts = bounded_fts_read(&stores.fts_store).await?;
            return action(&fts);
        }

        // Fallback: open a new FtsStore
        let fts_store = FtsStore::new(&self.db_path).context("Error opening FTS store")?;
        action(&fts_store)
    }

    /// Fan-out vector store read across multiple stores, merging results.
    ///
    /// Runs `action(alias, store)` against each store and merges all results into
    /// a single vec, deduplicating by (alias, chunk_id) (keeping highest score)
    /// and sorting by score descending. The `alias` is passed to the closure so
    /// callers can select per-repo state — notably the query embedding for that
    /// repo's own model (see `semantic_search_multi`).
    ///
    /// A per-store failure does NOT abort the fan-out — one broken repo should
    /// not blind a group query to the healthy ones — but it is reported back in
    /// [`MultiReadOutcome::failures`] so the caller can tell an genuinely empty
    /// result apart from a total failure.
    async fn with_vector_store_read_multi<R, F>(
        &self,
        mut action: F,
        stores: Vec<Arc<SharedStores>>,
        aliases: &[String],
    ) -> Result<MultiReadOutcome<R>>
    where
        F: FnMut(&str, &VectorStore) -> anyhow::Result<Vec<R>>,
        R: Clone + HasChunkId + HasScore,
    {
        let mut failures: Vec<(String, String)> = Vec::new();
        let mut all_results: Vec<SourcedResult<R>> = Vec::new();
        let mut seen_ids: std::collections::HashMap<(String, u32), usize> =
            std::collections::HashMap::new();

        for (idx, store_arc) in stores.iter().enumerate() {
            let alias = aliases.get(idx).map(|s| s.as_str()).unwrap_or("unknown");
            // Try-lock, never wait: a multi-repo fan-out is an interactive
            // query, and waiting for one busy repo's write lock would stall
            // every other repo's result behind it (waits sum up per busy
            // store, up to the full bounded wait each). A store held by a
            // running indexing batch is skipped and reported instead; the
            // same request against that single repo alone still waits, via
            // the bounded single-store helpers.
            let store = match store_arc.vector_store.try_read() {
                Ok(store) => store,
                Err(_) => {
                    failures.push((
                        alias.to_string(),
                        "store busy: active indexing holds the write lock — \
                         repo skipped in this fan-out, retry shortly"
                            .to_string(),
                    ));
                    continue;
                }
            };
            match action(alias, &store) {
                Ok(results) => {
                    for r in results {
                        let key = (alias.to_string(), r.chunk_id());
                        if let Some(&existing_idx) = seen_ids.get(&key) {
                            // Keep the one with higher score
                            if r.score() > all_results[existing_idx].result.score() {
                                all_results[existing_idx].result = r;
                            }
                        } else {
                            seen_ids.insert(key, all_results.len());
                            // The tag is load-bearing: chunk ids repeat across
                            // repos, so a bare id cannot address the chunk that
                            // produced this hit at resolution time.
                            all_results.push(SourcedResult::new(alias.to_string(), r));
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "Vector store read failed for multi-store fan-out (alias {}): {:?}",
                        alias,
                        e
                    );
                    // Remembered, not just logged: a caller that only sees an
                    // empty Vec cannot tell "nothing matched" from "every store
                    // failed", and the second one must never be reported as a
                    // successful empty search.
                    failures.push((alias.to_string(), format!("{e:#}")));
                }
            }
        }

        // Sort by score descending
        all_results.sort_by(|a, b| {
            b.result
                .score()
                .partial_cmp(&a.result.score())
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        Ok(MultiReadOutcome {
            results: all_results,
            failures,
        })
    }

    /// Fan-out FTS store read across multiple stores, merging results.
    ///
    /// Runs `action` against each store and merges all results into a single vec,
    /// deduplicating by (alias, chunk_id) (keeping highest score) and sorting by score descending.
    ///
    /// Like the vector fan-out, a per-store failure does not abort the query but
    /// IS reported in [`MultiReadOutcome::failures`]. The literal path is not
    /// hypothetical here: during the cloud read-only incident every affected
    /// vendor returned 0 results for literal search too, and it looked clean.
    async fn with_fts_store_read_multi<R, F>(
        &self,
        mut action: F,
        stores: Vec<Arc<SharedStores>>,
        aliases: &[String],
    ) -> Result<MultiReadOutcome<R>>
    where
        F: FnMut(&FtsStore) -> Result<Vec<R>>,
        R: Clone + HasChunkId + HasScore,
    {
        let mut failures: Vec<(String, String)> = Vec::new();
        let mut all_results: Vec<SourcedResult<R>> = Vec::new();
        let mut seen_ids: std::collections::HashMap<(String, u32), usize> =
            std::collections::HashMap::new();

        for (idx, store_arc) in stores.iter().enumerate() {
            let alias = aliases.get(idx).map(|s| s.as_str()).unwrap_or("unknown");
            // Try-lock, never wait — same rationale as the vector fan-out:
            // a busy repo is skipped and reported, not allowed to stall the
            // whole group's literal results.
            let fts = match store_arc.fts_store.try_read() {
                Ok(fts) => fts,
                Err(_) => {
                    failures.push((
                        alias.to_string(),
                        "store busy: active indexing holds the write lock — \
                         repo skipped in this fan-out, retry shortly"
                            .to_string(),
                    ));
                    continue;
                }
            };
            match action(&fts) {
                Ok(results) => {
                    for r in results {
                        let key = (alias.to_string(), r.chunk_id());
                        if let Some(&existing_idx) = seen_ids.get(&key) {
                            if r.score() > all_results[existing_idx].result.score() {
                                all_results[existing_idx].result = r;
                            }
                        } else {
                            seen_ids.insert(key, all_results.len());
                            // Same contract as the vector fan-out: the tag, not
                            // the bare id, is what identifies the chunk later.
                            all_results.push(SourcedResult::new(alias.to_string(), r));
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "FTS store read failed for multi-store fan-out (alias {}): {:?}",
                        alias,
                        e
                    );
                    // Same contract as the vector fan-out: a swallowed failure
                    // must not reach the caller as an ordinary empty result.
                    failures.push((alias.to_string(), format!("{e:#}")));
                }
            }
        }

        // Sort by score descending
        all_results.sort_by(|a, b| {
            b.result
                .score()
                .partial_cmp(&a.result.score())
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        Ok(MultiReadOutcome {
            results: all_results,
            failures,
        })
    }

    // ─────────────────────────────────────────────────────────────────
    // Federation — cross-instance query merging (remote peers in a group).
    // ─────────────────────────────────────────────────────────────────

    /// Load the current repos config: from the live serve state when available,
    /// else straight from disk (stdio mode). A missing disk file yields the
    /// default (empty) config — federation simply has no peers to query.
    fn federation_config(&self) -> crate::db_discovery::repos::ReposConfig {
        if let Some(ref ss) = self.serve_state {
            return ss.config_snapshot();
        }
        crate::db_discovery::repos::ReposConfig::load().unwrap_or_default()
    }

    /// True when the given group fans out to at least one **mounted** remote
    /// project. A group that references `@peer` but where the user has mounted
    /// none of that peer's individual indexes is treated as local-only.
    fn group_has_remotes(cfg: &crate::db_discovery::repos::ReposConfig, group: &str) -> bool {
        !cfg.group_remote_projects(group).is_empty()
    }

    /// Merge local + remote search results for a group that has `@<peer>`
    /// members. Runs the local query (restricted to the group's local repos),
    /// fans out in parallel to each **mounted** remote project of the referenced
    /// peers (`<peer>/<alias>`, opt-in `remote_mounts`), then RRF-interleaves the
    /// disjoint ranked lists. One unreachable project becomes a `warning`, never
    /// a hard failure.
    /// Build the JSON body shipped to a remote peer for a federated search
    /// (group fan-out or single-project fan-out). Both call sites forward the
    /// same fields — `mode` and `limit_value` are passed explicitly because
    /// each caller computes them slightly differently (single lowercased
    /// `mode` string shared across a whole request; a per-call `limit_value`
    /// that may be over-fetched to compensate for client-side `filter_path`
    /// filtering). Extracted so the two bodies can't drift out of sync.
    fn build_remote_search_body(
        request: &SearchRequest,
        mode: &str,
        limit_value: Option<usize>,
    ) -> serde_json::Value {
        serde_json::json!({
            "query": request.query,
            "mode": mode,
            "compact": request.compact,
            "semantic_mode": request.semantic_mode,
            "min_score": request.min_score,
            "regex": request.regex,
            "phrase": request.phrase,
            "file_glob": request.file_glob,
            "language": request.language,
            "format": request.format,
            "limit": limit_value,
        })
    }

    async fn federated_search(
        &self,
        request: &SearchRequest,
        cfg: &crate::db_discovery::repos::ReposConfig,
        remote_projects: Vec<(String, crate::db_discovery::repos::RemotePeer, String)>,
    ) -> Result<CallToolResult, McpError> {
        use crate::federation::{FederationClient, Outcome};
        use crate::rerank::DEFAULT_RRF_K;

        let mode = request.mode.as_deref().unwrap_or("semantic").to_lowercase();
        let limit = request.limit.unwrap_or(10);
        let group = request.group.clone().unwrap_or_default();

        // `filter_path` is applied CLIENT-SIDE (retain_by_filter_path) on the
        // namespaced result paths for BOTH the local and remote lists, never
        // forwarded to a peer nor down into the local group search — matching
        // against a store's own paths (wrong project root in serve mode) drops
        // everything. Over-fetch when a filter is set so enough survives.
        let has_filter = is_meaningful_filter(request.filter_path.as_deref());
        let fetch_limit = if has_filter {
            Some(request.limit.map(|l| (l * 10).max(50)).unwrap_or(50))
        } else {
            request.limit
        };

        // 1) Local results — internal handlers ignore `@remote` group members
        //    (they aren't local aliases), so they search only the group's local
        //    repos. Skip entirely when the group has no local repos.
        let (locals, _) = cfg.split_group_targets(&group);
        let mut local_items: Vec<SearchResultItem> = Vec::new();
        // Refusal notes from legs that answered empty by their own threshold
        // (min_score): merged into the response warnings, so an honest refusal
        // never reads as "no hits there".
        let mut leg_notes: Vec<String> = Vec::new();
        if !locals.is_empty() {
            let local_result = match mode.as_str() {
                "semantic" => {
                    let req = SemanticSearchRequest {
                        query: request.query.clone(),
                        limit: fetch_limit,
                        compact: request.compact,
                        filter_path: None,
                        mode: request.semantic_mode.clone(),
                        project: None,
                        group: Some(group.clone()),
                        min_score: request.min_score,
                        wait_secs: request.wait_secs,
                    };
                    self.semantic_search(Parameters(req)).await?
                }
                "literal" => {
                    let req = LiteralSearchRequest {
                        query: request.query.clone(),
                        regex: request.regex,
                        phrase: request.phrase,
                        limit: fetch_limit,
                        file_glob: request.file_glob.clone(),
                        language: request.language.clone(),
                        format: request.format.clone(),
                        project: None,
                        group: Some(group.clone()),
                    };
                    self.literal_search(Parameters(req)).await?
                }
                _ => {
                    return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                        "Unknown search mode '{}'. Use `semantic` or `literal`.",
                        mode
                    ))]));
                }
            };
            local_items = parse_search_items_from_call_result(&local_result, &mode);
            if let Some(note) = parse_note_from_call_result(&local_result) {
                leg_notes.push(format!("local group: {note}"));
            }
            retain_by_filter_path(&mut local_items, request.filter_path.as_deref());
        }

        // 2) Build the request body shipped to each remote (group forced to the
        //    peer's own scope + project stripped by the federation client).
        //    `filter_path` intentionally omitted — applied client-side below.
        let body = Self::build_remote_search_body(request, &mode, fetch_limit);

        let client = match FederationClient::new() {
            Ok(c) => c,
            Err(e) => {
                // Can't build the HTTP client at all — degrade to local-only.
                return Ok(self.build_federated_response(
                    local_items,
                    vec![format!("federation disabled (http client error): {e}")],
                ));
            }
        };

        // 3) Fan out to each mounted remote project concurrently. Each is a
        //    project-scoped query (`project=<remote_alias>`) to its peer, so a
        //    group only ever searches the indexes the user opted into.
        // Record real activity per targeted peer so the embedded TUI can poke an
        // immediate `/status` refresh for the peer(s) the operator just used —
        // scale-to-zero friendly (no fixed-interval polling needed to learn a
        // peer was active). A peer is already awake the instant it serves this
        // very search, so the follow-up status poll can't keep it pinned.
        if let Some(ref serve_state) = self.serve_state {
            for (peer_name, _, _) in remote_projects.iter() {
                serve_state.record_remote_peer_activity(peer_name);
            }
        }
        let mut join = tokio::task::JoinSet::new();
        for (peer_name, peer, remote_alias) in remote_projects.into_iter() {
            let body = body.clone();
            let client = client.clone();
            join.spawn(async move {
                let outcome = client.search_project(&peer, body, &remote_alias).await;
                (peer_name, remote_alias, outcome)
            });
        }

        let mut warnings: Vec<String> = Vec::new();
        let mut all_lists: Vec<Vec<SearchResultItem>> = vec![local_items];
        while let Some(res) = join.join_next().await {
            match res {
                Ok((peer_name, remote_alias, Outcome::Ok(reply))) => {
                    let mut converted: Vec<SearchResultItem> = reply
                        .items
                        .into_iter()
                        .map(|it| convert_remote_item(&peer_name, &remote_alias, it))
                        .collect();
                    retain_by_filter_path(&mut converted, request.filter_path.as_deref());
                    all_lists.push(converted);
                    if let Some(note) = reply.note {
                        warnings.push(format!(
                            "remote project '{peer_name}/{remote_alias}': {note}"
                        ));
                    }
                }
                Ok((peer_name, remote_alias, Outcome::Unreachable(reason))) => {
                    warnings.push(format!(
                        "remote project '{}/{}' unreachable: {}",
                        peer_name, remote_alias, reason
                    ));
                }
                Err(joinerr) => {
                    warnings.push(format!("federation task failed: {joinerr}"));
                }
            }
        }

        // 4) RRF-interleave the disjoint ranked lists and render. Leg refusal
        //    notes ride along as warnings, after the per-store failures.
        warnings.extend(leg_notes);
        let merged = merge_ranked_lists(all_lists, DEFAULT_RRF_K, limit);
        Ok(self.build_federated_response(merged, warnings))
    }

    /// Query a single mounted remote project (`project=<peer>/<alias>`).
    ///
    /// A 1-to-1 passthrough: the query is forwarded to `peer` scoped to its own
    /// `remote_alias` project, and the peer's results are re-namespaced so
    /// `chunk_ref`s route back through `federated_get_chunk`. There is no local
    /// list to merge, but results still pass through `merge_ranked_lists` (a
    /// single list), so item `score`s are the RRF rank score, keeping rendering
    /// identical to the group path. An unreachable peer yields a warning with
    /// zero results rather than a hard error.
    async fn federated_project_search(
        &self,
        request: &SearchRequest,
        peer_name: String,
        peer: crate::db_discovery::repos::RemotePeer,
        remote_alias: String,
    ) -> Result<CallToolResult, McpError> {
        use crate::federation::{FederationClient, Outcome};
        use crate::rerank::DEFAULT_RRF_K;

        let mode = request.mode.as_deref().unwrap_or("semantic").to_lowercase();
        let limit = request.limit.unwrap_or(10);

        // `filter_path` is applied CLIENT-SIDE (see retain_by_filter_path) on the
        // namespaced result paths, NOT forwarded to the peer — a server-side
        // match against the peer's own store paths returns 0 for any value. When
        // a filter is set we over-fetch from the peer so enough survives the
        // post-filter to still fill `limit`.
        let has_filter = is_meaningful_filter(request.filter_path.as_deref());
        let peer_limit = if has_filter {
            Some(request.limit.map(|l| (l * 10).max(50)).unwrap_or(50))
        } else {
            request.limit
        };

        // Same shape as the group fan-out body; the federation client forces
        // `project=<remote_alias>` and strips `group`. `filter_path` is
        // intentionally omitted — applied client-side below.
        let body = Self::build_remote_search_body(request, &mode, peer_limit);

        let client = match FederationClient::new() {
            Ok(c) => c,
            Err(e) => {
                return Ok(self.build_federated_response(
                    vec![],
                    vec![format!("federation disabled (http client error): {e}")],
                ));
            }
        };

        // Record real activity on this peer so the embedded TUI pokes an
        // immediate `/status` refresh (scale-to-zero friendly). See
        // `federated_search` for the same note.
        if let Some(ref serve_state) = self.serve_state {
            serve_state.record_remote_peer_activity(&peer_name);
        }

        let outcome = client.search_project(&peer, body, &remote_alias).await;
        let (mut items, warnings) = match outcome {
            Outcome::Ok(reply) => {
                let mut peer_warnings = Vec::new();
                if let Some(note) = reply.note {
                    peer_warnings.push(format!(
                        "remote project '{peer_name}/{remote_alias}': {note}"
                    ));
                }
                (
                    reply
                        .items
                        .into_iter()
                        .map(|it| convert_remote_item(&peer_name, &remote_alias, it))
                        .collect::<Vec<_>>(),
                    peer_warnings,
                )
            }
            Outcome::Unreachable(reason) => (
                Vec::new(),
                vec![format!(
                    "remote project '{}/{}' unreachable: {}",
                    peer_name, remote_alias, reason
                )],
            ),
        };

        // Client-side path scoping on the namespaced result paths.
        retain_by_filter_path(&mut items, request.filter_path.as_deref());

        // Single ranked list — RRF here is order-preserving and just caps to
        // `limit`, keeping rendering identical to the group path.
        let merged = merge_ranked_lists(vec![items], DEFAULT_RRF_K, limit);
        Ok(self.build_federated_response(merged, warnings))
    }

    /// Fetch a chunk from a remote peer by its namespaced `chunk_ref`.
    async fn federated_get_chunk(
        &self,
        chunk_ref: &str,
        context_lines: Option<usize>,
    ) -> Result<CallToolResult, McpError> {
        use crate::federation::{FederationClient, Outcome};

        let (peer_name, remote_alias, chunk_id) = match parse_federated_chunk_ref(chunk_ref) {
            Some(parts) => parts,
            None => {
                return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Invalid chunk_ref '{}': expected '<peer>/<alias>:<chunk_id>'.",
                    chunk_ref
                ))]));
            }
        };
        let cfg = self.federation_config();
        let peer = match cfg.remotes.get(peer_name) {
            Some(p) => p.clone(),
            None => {
                let known: Vec<String> = cfg.remotes.keys().cloned().collect();
                return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Unknown remote peer '{}' in chunk_ref '{}'. Known remotes: {}",
                    peer_name,
                    chunk_ref,
                    known.join(", ")
                ))]));
            }
        };
        let client = match FederationClient::new() {
            Ok(c) => c,
            Err(e) => {
                return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "federation disabled (http client error): {e}"
                ))]));
            }
        };
        // Record real activity on this peer so the embedded TUI pokes an
        // immediate `/status` refresh (scale-to-zero friendly). See
        // `federated_search` for the same note.
        if let Some(ref serve_state) = self.serve_state {
            serve_state.record_remote_peer_activity(peer_name);
        }
        match client
            .get_chunk(&peer, remote_alias, chunk_id, context_lines)
            .await
        {
            Outcome::Ok(value) => Ok(CallToolResult::success(vec![ContentBlock::text(
                value.to_string(),
            )])),
            Outcome::Unreachable(reason) => {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "Could not fetch chunk from remote peer '{}': {}",
                    peer_name, reason
                ))]))
            }
        }
    }

    /// Render the merged federated results as a `SemanticSearchResponse` JSON.
    ///
    /// `low_confidence` is only flagged when the merged set is empty: RRF-fused
    /// scores (`1/(k+rank+1)`, max ≈ 0.048 for k=20) are NOT comparable to the
    /// single-source embedding/BM25 thresholds, so applying any score cutoff
    /// here would be meaningless. An empty result, however, is a genuine signal
    /// to the agent that federation yielded nothing and it should try a broader
    /// query or a different scope.
    fn build_federated_response(
        &self,
        items: Vec<SearchResultItem>,
        warnings: Vec<String>,
    ) -> CallToolResult {
        let response = SemanticSearchResponse {
            low_confidence: if items.is_empty() { Some(true) } else { None },
            results: items,
            suggested_tool: None,
            note: None,
            warnings: if warnings.is_empty() {
                None
            } else {
                Some(warnings)
            },
        };
        let json = serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());
        CallToolResult::success(vec![ContentBlock::text(json)])
    }
}

// === Server Handler Implementation ===

/// Check if a chunk is a definition of the given symbol.
///
/// Best-effort heuristic for v1: a chunk is considered a definition if:
/// 1. Its kind is a definition kind (Function, Struct, Class, etc.)
/// 2. Its signature starts with a common definition pattern containing the symbol name
///
/// Limitation: this uses simple substring matching on the signature field.
/// False positives/negatives are possible for symbols that appear in signatures
/// of chunks that are not their definitions.
fn is_definition_chunk(kind: &str, signature: &Option<String>, symbol: &str) -> bool {
    // Only check definition kinds
    if !DEFINITION_KINDS.contains(&kind) {
        return false;
    }

    let sig = match signature {
        Some(s) if !s.is_empty() => s,
        _ => return false,
    };

    // Common definition prefixes across languages.
    // Keep this allocation-free in hot paths by using &str prefixes and boundary checks.
    const PREFIXES: &[&str] = &[
        "fn ",
        "def ",
        "class ",
        "struct ",
        "enum ",
        "trait ",
        "type ",
        "interface ",
        "impl ",
        "pub fn ",
        "pub async fn ",
        "pub struct ",
        "pub enum ",
        "pub trait ",
        "pub type ",
        "async fn ",
        "const ",
        "static ",
    ];

    let prefix_match = PREFIXES.iter().any(|prefix| {
        if !sig.starts_with(prefix) {
            return false;
        }

        let rest = &sig[prefix.len()..];
        if !rest.starts_with(symbol) {
            return false;
        }

        let next = rest[symbol.len()..].chars().next();
        matches!(next, None | Some('(' | '<' | ':' | ' ' | '\t'))
    });

    if prefix_match {
        return true;
    }

    // Fallback for languages with verbose signatures (C#, Java):
    // signatures include access modifiers and return types before the symbol name,
    // e.g. "public async Task<string> UploadFileAsync(...)" or "protected override void Update(...)".
    // Search for the symbol as a whole word anywhere in the signature.
    contains_symbol_as_word(sig, symbol)
}

/// Check whether `symbol` appears as a whole word in `sig`.
/// A word boundary requires the character before to be a space/tab (or start-of-string)
/// and the character after to be `(`, `<`, `:`, space, tab, or end-of-string.
/// This is intentionally conservative to avoid matching parameter type names.
fn contains_symbol_as_word(sig: &str, symbol: &str) -> bool {
    let sig_bytes = sig.as_bytes();
    let sym_len = symbol.len();
    let mut start = 0usize;
    while start + sym_len <= sig.len() {
        if let Some(rel) = sig[start..].find(symbol) {
            let abs = start + rel;
            let before_ok = abs == 0
                || matches!(
                    sig_bytes.get(abs - 1),
                    Some(&b' ') | Some(&b'\t') | Some(&b'\n')
                );
            let after_char = sig[abs + sym_len..].chars().next();
            let after_ok = matches!(after_char, None | Some('(' | '<' | ':' | ' ' | '\t'));
            if before_ok && after_ok {
                return true;
            }
            start = abs + 1;
        } else {
            break;
        }
    }
    false
}

impl CodesearchService {
    /// Single composition point for the tool router: this file's own routes
    /// plus every per-module router merged in. `#[tool_handler]` and both
    /// ctors wire through here, so extracting a `#[tool]` method into its own
    /// module only adds one `ToolRouter::merge` line — and the registration
    /// test in `tests.rs` proves nothing was silently dropped (`#[tool]` fns
    /// in an impl block the router macro does not scan are NOT registered).
    fn merged_tool_router() -> ToolRouter<CodesearchService> {
        let mut router = Self::tool_router();
        // The macro generates `find_impact_router` as an associated fn of
        // CodesearchService (inside the find_impact.rs impl block), so the
        // per-module routers all resolve through the type, not the module.
        router.merge(Self::find_impact_router());
        router.merge(Self::search_router());
        router.merge(Self::find_router());
        router.merge(Self::explore_router());
        router.merge(Self::status_router());
        router.merge(Self::get_chunk_router());
        router.merge(Self::refresh_symbols_router());
        router
    }
}

/// Exact-match resolution of session roots against registered projects.
///
/// Pure so the matching rules are testable without a live service.
fn resolve_root_project_in(
    roots: &[PathBuf],
    cfg: &crate::db_discovery::repos::ReposConfig,
) -> Option<String> {
    if roots.is_empty() {
        return None;
    }
    let root_keys: HashSet<String> = roots.iter().map(|p| normalize_root_key(p)).collect();
    let matches: Vec<String> = cfg
        .repos
        .iter()
        .filter(|(_, path)| root_keys.contains(&normalize_root_key(path)))
        .map(|(alias, _)| alias.clone())
        .collect();
    if matches.len() == 1 {
        matches.into_iter().next()
    } else {
        None
    }
}

/// The mismatch warning for an explicit `project` alias whose session root
/// has its own index. Pure sibling of [`resolve_root_project_in`].
fn root_mismatch_in(
    roots: &[PathBuf],
    cfg: &crate::db_discovery::repos::ReposConfig,
    alias: &str,
) -> Option<String> {
    let root_alias = resolve_root_project_in(roots, cfg)?;
    if root_alias == alias {
        return None;
    }
    let root_display = cfg
        .resolve(&root_alias)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| root_alias.clone());
    Some(format!(
        "working directory {root_display} has its own index '{root_alias}'; you queried '{alias}'"
    ))
}

/// Routing note naming every queried repo whose index refresh is still in
/// flight. Pure (the liveness predicate is injected) so the warning injection
/// is testable without a serve orchestrator. Sourced from the WT2 incident:
/// mid-refresh searches silently served hours-old content and the calling
/// agent fell back to git diffs — the answer must carry the lag itself.
fn indexing_refresh_warning(
    project_alias: Option<&str>,
    store_aliases: Option<&[String]>,
    is_indexing: impl Fn(&str) -> bool,
) -> Option<String> {
    let mut indexing: Vec<&str> = Vec::new();
    if let Some(alias) = project_alias {
        if is_indexing(alias) {
            indexing.push(alias);
        }
    }
    if let Some(aliases) = store_aliases {
        for alias in aliases {
            if is_indexing(alias) && !indexing.contains(&alias.as_str()) {
                indexing.push(alias);
            }
        }
    }
    (!indexing.is_empty()).then(|| {
        as_routing_note(format!(
            "index refresh in flight for '{}'; results may lag the current \
             tree state — retry once it settles",
            indexing.join("', '")
        ))
    })
}

/// Tools whose answers render `routing_warnings` — the degraded-restore
/// note (todo #377) may only be consumed by a call that actually shows
/// it: `status` and `refresh_symbol_index` route through
/// `resolve_routing` but never read the warnings, so noting there would
/// burn the once-per-process note without the agent ever seeing it.
fn renders_routing_notes(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "search" | "find" | "find_impact" | "explore" | "get_chunk"
    )
}

/// Aliases that already carried their degraded-restore note this hub
/// process (todo #377) — the record is per-repo environment state, and a
/// note on every answer would train agents to skip warnings.
static RESTORE_DEGRADED_NOTED: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::OnceLock::new();

/// Decision core of the degraded-restore note (todo #377): render the
/// shared hint once per alias per hub process, wrapped as an advisory
/// routing note. Pure so the once-only discipline is testable without a
/// hub. A `None` record leaves the alias unnoted, so a record appearing
/// on a later rebuild can still fire.
fn restore_degraded_note(
    alias: &str,
    record: Option<crate::symbols::csharp::RestoreDegraded>,
    noted: &mut std::collections::HashSet<String>,
) -> Option<String> {
    let record = record?;
    if noted.contains(alias) {
        return None;
    }
    noted.insert(alias.to_string());
    // Group fan-out notes several repos at once — an anonymous note per
    // degraded repo is unactionable, so the note names its repo.
    Some(as_routing_note(format!("'{alias}': {}", record.hint())))
}

/// Normalized comparison key for a project path: separators unified via the
/// single normalize utility, plus case-folding on Windows where paths are
/// case-insensitive.
fn normalize_root_key(path: &Path) -> String {
    let normalized = crate::cache::normalize_path(path);
    #[cfg(windows)]
    {
        normalized.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        normalized
    }
}

/// Convert an MCP root URI (`file:///C:/repo`, `file:///home/x`) to a path.
///
/// Roots are workspace directories in practice; anything that is not a
/// `file://` URI is skipped rather than guessed at.
#[allow(deprecated)] // Root is deprecated by SEP-2577; still the only roots shape in this SDK
fn root_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let decoded = percent_decode(rest);
    #[cfg(windows)]
    {
        let p = decoded.trim_start_matches('/');
        // file:///C:/repo → "/C:/repo" → "C:/repo"; a path without a drive
        // letter is not a Windows workspace root.
        if p.len() >= 2 && p.as_bytes()[1] == b':' {
            Some(PathBuf::from(p))
        } else {
            None
        }
    }
    #[cfg(not(windows))]
    {
        Some(PathBuf::from(decoded))
    }
}

/// Minimal percent-decoding for root URIs (`%20` → space). Roots rarely carry
/// escapes beyond this, and a full URL crate dependency is not warranted.
fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = if bytes[i] == b'%' && i + 2 < bytes.len() {
            std::str::from_utf8(&bytes[i + 1..i + 3]).ok()
        } else {
            None
        };
        if let Some(hex) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
            out.push(hex);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

tokio::task_local! {
    /// Working directory the agent passed as a tool-call `cwd` argument —
    /// set by `call_tool` from the raw arguments for the duration of the
    /// dispatch, read by `resolve_routing`. Task-local so concurrent tool
    /// calls on one session never see each other's value; outside a scoped
    /// dispatch (REST handlers) it reads as `None`.
    static TOOL_CWD: Option<String>;
}

/// Extract the optional `cwd` argument from raw tool-call arguments.
fn extract_tool_cwd(args: &Option<rmcp::model::JsonObject>) -> Option<String> {
    let args = args.as_ref()?;
    args.get("cwd")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Roots for scope resolution: the session's MCP roots when present, else the
/// agent-supplied `cwd` (remote-HTTP clients never send roots, but the agent
/// always knows its own working directory). Pure so precedence is testable.
fn effective_scoping_roots(session: &[PathBuf], cwd: Option<&str>) -> Vec<PathBuf> {
    if !session.is_empty() {
        return session.to_vec();
    }
    cwd.map(|c| vec![PathBuf::from(c)]).unwrap_or_default()
}

#[tool_handler(router = Self::merged_tool_router())]
impl ServerHandler for CodesearchService {
    /// Fetch the client's MCP roots once per session, then dispatch to the
    /// tool router.
    ///
    /// `#[tool_handler]` only generates `call_tool` when the impl block lacks
    /// one, so this override is the single seam where a request context (and
    /// therefore the client peer) is available. SEP-2260: a server→client
    /// request must ride an originating client request — rmcp attaches that id
    /// automatically inside this scope — which is why roots are fetched here
    /// and not in `on_initialized`.
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> std::result::Result<rmcp::model::CallToolResponse, McpError> {
        self.ensure_session_roots(&context.peer).await;
        let cwd = extract_tool_cwd(&request.arguments);
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        TOOL_CWD
            .scope(cwd, Self::merged_tool_router().call(tcc))
            .await
    }

    /// The client changed its roots — drop the cache so the next tool call
    /// re-fetches via the same lazy path as the first fetch.
    async fn on_roots_list_changed(
        &self,
        _context: rmcp::service::NotificationContext<rmcp::RoleServer>,
    ) {
        *self.session_roots.write().unwrap() = None;
        self.roots_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn get_info(&self) -> ServerConfig {
        let db_exists = self.db_path.exists();
        let mode = if self.serve_state.is_some() {
            "serve hub (direct)"
        } else {
            "self-contained (stdio)"
        };

        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("codesearch", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                INSTRUCTIONS_TEMPLATE
                    .replace("{mode}", mode)
                    .replace("{project}", &self.project_path.display().to_string())
                    .replace("{db}", &self.db_path.display().to_string())
                    .replace("{exists}", if db_exists { "ready" } else { "not found" })
                    .replace("{model}", self.model_type.short_name())
                    .replace("{dims}", &self.dimensions.to_string()),
            )
    }
}
