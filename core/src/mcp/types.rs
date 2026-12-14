//! MCP types and request/response structures
//!
//! The tool surface is consolidated into 5 tools:
//! - `search`   — semantic + literal search (mode: "semantic" | "literal")
//! - `find`     — symbol navigation (kind: "definition" | "usages" | "imports" | "dependents")
//! - `explore`  — file exploration (kind: "outline" | "similar")
//! - `get_chunk`— fetch chunk content by ID
//! - `status`   — index + project info (kind: "index" | "projects")

use rmcp::schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// ═══════════════════════════════════════════════════════════════════
// Consolidated request types (the 5 primary tools)
// ═══════════════════════════════════════════════════════════════════

/// Unified search request — replaces `semantic_search` and `literal_search`.
///
/// Set `mode` to choose the search backend:
/// - `"semantic"` (default) — vector embeddings + BM25 FTS + exact-identifier boosting, fused with RRF.
/// - `"literal"` — pure FTS, no embeddings. Supports regex, phrase, and exact-term matching.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct SearchRequest {
    /// The search query (natural language, code snippet, regex, or exact term).
    pub query: String,

    /// Search backend: `"semantic"` (default) or `"literal"`.
    pub mode: Option<String>,

    // ── Semantic-mode options (ignored in literal mode) ──
    /// Return compact results (metadata only) to save tokens (default: true).
    /// Only applies in semantic mode.
    pub compact: Option<bool>,

    /// Override auto-detection of query intent (semantic mode only).
    /// `"auto"` (default) | `"semantic"` | `"lexical"` | `"hybrid"`
    pub semantic_mode: Option<String>,

    /// Only return results from files under this path prefix (semantic mode).
    pub filter_path: Option<String>,

    /// Drop semantic hits scoring below this threshold (semantic mode only).
    /// When nothing survives, the answer is an explicit refusal — an empty
    /// `results` array plus a `note` explaining the threshold — instead of
    /// the nearest neighbours posing as matches. Scores are mode-specific:
    /// cosine similarity under `semantic_mode="semantic"` (0.0-1.0), RRF
    /// points under `"auto"`/`"hybrid"`/`"lexical"` (rarely above 0.2), so
    /// calibrate per mode before reusing a value.
    pub min_score: Option<f32>,

    /// Seconds the call may wait for a repo whose first vector-index build
    /// is still running (semantic mode only) — instead of answering at once
    /// with a "still building" note. Clamped to `SEARCH_WAIT_MAX_SECS`.
    pub wait_secs: Option<u64>,

    // ── Literal-mode options (ignored in semantic mode) ──
    /// Treat `query` as a regex pattern (literal mode only).
    pub regex: Option<bool>,

    /// Treat `query` as a phrase (literal mode only).
    pub phrase: Option<bool>,

    /// File glob filter (literal mode). e.g. "src/mcp/**", "**/*.rs"
    pub file_glob: Option<String>,

    /// Language filter (literal mode). e.g. "Rust", "Python"
    pub language: Option<String>,

    /// Output format for literal mode: `"json"` (default) or `"grep"`.
    pub format: Option<String>,

    // ── Common options ──
    /// Maximum number of results (default: 10 for semantic, 20 for literal).
    pub limit: Option<usize>,

    /// Route to a specific project (requires `codesearch serve`).
    #[serde(default)]
    pub project: Option<String>,

    /// Route to all projects in a group (requires `codesearch serve`).
    #[serde(default)]
    pub group: Option<String>,

    /// Absolute working directory of the agent's session (worktree-safe
    /// scoping). With no `project`/`group` and no MCP roots, scopes to the
    /// registered project whose `project_path` equals this directory.
    #[serde(default)]
    pub cwd: Option<String>,
}

/// Unified symbol navigation request — replaces `find_definition`, `find_usages`,
/// `find_imports`, and `find_dependents`.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct FindRequest {
    /// What to find: `"definition"` (default) | `"usages"` | `"imports"` | `"dependents"`.
    pub kind: Option<String>,

    /// Symbol name (for definition/usages) or module path (for imports/dependents).
    pub symbol: String,

    /// Optional kind filter for definitions.
    /// Accepted: "Function" | "Class" | "Method" | "Struct" | "Trait" | "Enum" | "TypeAlias" | "Interface"
    pub definition_kind: Option<String>,

    /// Maximum number of results (default: 20).
    pub limit: Option<usize>,

    /// Route to a specific project (requires `codesearch serve`).
    #[serde(default)]
    pub project: Option<String>,

    /// Route to all projects in a group (requires `codesearch serve`).
    #[serde(default)]
    pub group: Option<String>,

    /// Absolute working directory of the agent's session (worktree-safe
    /// scoping). With no `project`/`group` and no MCP roots, scopes to the
    /// registered project whose `project_path` equals this directory.
    #[serde(default)]
    pub cwd: Option<String>,
}

/// Unified exploration request — replaces `file_outline` and `similar_chunks`.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ExploreRequest {
    /// What to explore: `"outline"` (default) | `"similar"`.
    pub kind: Option<String>,

    /// File path for outline mode, or chunk_id for similar mode.
    /// For outline: a file path relative to project root or absolute.
    /// For similar: a numeric chunk_id.
    pub target: String,

    /// Maximum number of results (default: 5 for similar, unlimited for outline).
    pub limit: Option<usize>,

    /// Route to a specific project (requires `codesearch serve`).
    #[serde(default)]
    pub project: Option<String>,

    /// Route to all projects in a group (requires `codesearch serve`).
    #[serde(default)]
    pub group: Option<String>,

    /// Absolute working directory of the agent's session (worktree-safe
    /// scoping). With no `project`/`group` and no MCP roots, scopes to the
    /// registered project whose `project_path` equals this directory.
    #[serde(default)]
    pub cwd: Option<String>,
}

/// Unified status/info request — replaces `index_status` and `list_projects`.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct StatusRequest {
    /// What status to return: `"index"` (default) | `"projects"`.
    pub kind: Option<String>,

    /// Route to a specific project's index status (requires `codesearch serve`).
    #[serde(default)]
    pub project: Option<String>,

    /// Route to all projects in a group for aggregated index status (requires `codesearch serve`).
    #[serde(default)]
    pub group: Option<String>,
}

/// Symbol impact analysis request — returns transitive call-sites of a symbol
/// with file/line precision, using language-specific semantic analysis (SCIP).
///
/// Input variants:
/// - By name: `{ "symbol_name": "FieldDefinition.Validate", "project": "myrepo" }`
/// - By position: `{ "file": "src/Validation/FieldDefinition.cs", "line": 42, "project": "myrepo" }`
/// - By exact key (explicit selection after an ambiguous answer):
///   `{ "symbol_key": "csharp . . . FieldDefinition#Validate().", "project": "myrepo" }`
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct FindImpactRequest {
    /// Symbol name to look up (e.g. `"FieldDefinition.Validate"`).
    /// Mutually exclusive with `symbol_key`; if both a name and
    /// file+line arrive, the name wins (documented precedence).
    pub symbol_name: Option<String>,

    /// File path for position-based lookup (relative to project root or absolute).
    /// Must be combined with `line`.
    pub file: Option<String>,

    /// 1-based line number for position-based lookup.
    /// Must be combined with `file`.
    pub line: Option<u32>,

    /// Exact canonical SCIP symbol key — the explicit selection after an
    /// ambiguous answer listed candidates (or any full key the caller
    /// already has). Looked up verbatim: no fuzzy fallback, no silent
    /// overload picking. Mutually exclusive with `symbol_name` and
    /// `file`+`line`.
    #[serde(default)]
    pub symbol_key: Option<String>,

    /// Language filter (e.g. `"csharp"`). If omitted it is resolved from the
    /// `symbol_key` scheme, the file extension, the languages that apply to
    /// the repo, or the one language whose index holds `symbol_name`. When
    /// that still leaves several, the answer carries `retry_with`: one
    /// ready-to-send argument set per candidate language.
    pub language: Option<String>,

    /// Route to a specific project (requires `codesearch serve`).
    #[serde(default)]
    pub project: Option<String>,

    /// Route to all projects in a group (requires `codesearch serve`).
    #[serde(default)]
    pub group: Option<String>,

    /// Absolute working directory of the agent's session (worktree-safe
    /// scoping). With no `project`/`group` and no MCP roots, scopes to the
    /// registered project whose `project_path` equals this directory.
    #[serde(default)]
    pub cwd: Option<String>,
}

/// Request for the `refresh_symbol_index` tool: bring one or every
/// applicable language's symbol index up to date with the repo's current
/// HEAD, blocking until done or the caller-given timeout.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct RefreshSymbolsRequest {
    /// Restrict the refresh to one language (e.g. `"rust"`). Omitted = every
    /// registered language whose entrypoint marker applies to the repo root.
    #[serde(default)]
    pub language: Option<String>,

    /// Per-language wait budget in seconds; `0` waits indefinitely. Omitted
    /// = `CODESEARCH_SYMBOL_REFRESH_TIMEOUT_SECS` (default 900). On timeout
    /// the rebuild keeps running in the background.
    #[serde(default)]
    pub timeout_secs: Option<u64>,

    /// Route to a specific project (requires `codesearch serve`).
    #[serde(default)]
    pub project: Option<String>,

    /// Route to all projects in a group (requires `codesearch serve`).
    #[serde(default)]
    pub group: Option<String>,

    /// Absolute working directory of the agent's session (worktree-safe
    /// scoping). With no `project`/`group` and no MCP roots, scopes to the
    /// registered project whose `project_path` equals this directory.
    #[serde(default)]
    pub cwd: Option<String>,
}

// ═══════════════════════════════════════════════════════════════════
// Internal parameter types (used by consolidated tools to dispatch to implementations)
// ═══════════════════════════════════════════════════════════════════

/// Internal params for semantic search (used by `search` tool dispatch).
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct SemanticSearchRequest {
    pub query: String,
    pub limit: Option<usize>,
    pub compact: Option<bool>,
    pub filter_path: Option<String>,
    pub mode: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub min_score: Option<f32>,
    /// Seconds the search may wait for a repo whose vector index is still
    /// on its first build (chunks committed, HNSW graph not yet built) to
    /// finish, instead of answering at once. 0/absent keeps the immediate
    /// "still building" answer; clamped to `SEARCH_WAIT_MAX_SECS`.
    #[serde(default)]
    pub wait_secs: Option<u64>,
}

/// Internal params for literal search (used by `search` tool dispatch).
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct LiteralSearchRequest {
    pub query: String,
    pub regex: Option<bool>,
    pub phrase: Option<bool>,
    pub limit: Option<usize>,
    pub file_glob: Option<String>,
    pub language: Option<String>,
    pub format: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
}

/// Internal params for find-definition (used by `find` tool dispatch).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindDefinitionRequest {
    pub symbol: String,
    pub kind: Option<String>,
    pub limit: Option<usize>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
}

/// Internal params for find-usages (used by `find` tool dispatch).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindUsagesRequest {
    pub symbol: String,
    pub limit: Option<usize>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
}

/// Internal params for file-outline (used by `explore` tool dispatch).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileOutlineRequest {
    pub path: String,
    pub project: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
}

/// Internal params for find-imports (used by `find` tool dispatch).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindImportsRequest {
    pub path: String,
    pub project: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
}

/// Internal params for find-dependents (used by `find` tool dispatch).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindDependentsRequest {
    pub symbol_or_path: String,
    pub limit: Option<usize>,
    pub project: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
}

/// Internal params for similar-chunks (used by `explore` tool dispatch).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SimilarChunksRequest {
    pub chunk_id: u32,
    pub limit: Option<usize>,
    pub project: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
}

// ═══════════════════════════════════════════════════════════════════
// Response types
// ═══════════════════════════════════════════════════════════════════

/// Search result item — returned by semantic search
#[derive(Debug, Serialize, Deserialize)]
pub struct SearchResultItem {
    /// Store-assigned chunk id. `Some` for semantic hits (where the store
    /// returned a real id); **`None` for literal-mode hits** — literal results
    /// carry no chunk id and the field is omitted from the JSON entirely.
    ///
    /// Never fabricate an id (e.g. `unwrap_or(0)`) for absent values: a
    /// caller can combine a rendered `0` with the item's `source` into a
    /// bogus `chunk_ref` (`"<peer>/<alias>:0"`) that `get_chunk` will
    /// silently resolve to an *unrelated* chunk. An absent id must render
    /// as an absent field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_id: Option<u32>,
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub kind: String,
    pub score: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_prev: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_next: Option<String>,
    /// Federation source tag: `None` for local single-repo results,
    /// `Some("<peer>/<remote_alias>")` for results merged in from a remote peer
    /// (e.g. `Some("cloud/inriver")`), or `Some("<alias>")` for local
    /// group-fan-out results naming the repo the hit came from. Lets the
    /// agent tell where a hit originated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Aliases of other registered repos sharing this hit's git identity
    /// (linked worktrees of the same clone) whose identical copy — same
    /// relative path + content hash — was collapsed into this hit. Empty on
    /// single-repo paths and when no duplicate was collapsed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_in: Vec<String>,
    /// Federated chunk reference for retrieval, of the form
    /// `"<peer>/<remote_alias>:<chunk_id>"` (e.g. `"cloud/inriver:12345"`).
    /// Present only for remote results; pass it back to
    /// `get_chunk(chunk_ref=...)` to fetch the chunk content from the peer.
    /// Local results are fetched with the plain numeric `chunk_id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_ref: Option<String>,
}

/// Reference/call site item — returned by find_references, find_definition, find_usages
#[derive(Debug, Serialize)]
pub struct ReferenceItem {
    /// Chunk ID of the containing chunk
    pub chunk_id: u32,
    /// File path containing the reference
    pub path: String,
    /// Line number of the reference
    pub line: usize,
    /// The kind of chunk (e.g., "Function", "Method", "Class")
    pub kind: String,
    /// Signature of the containing function/method (if available)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Relevance score (BM25 or RRF-fused)
    pub score: f32,
}

/// Index status response
#[derive(Debug, Serialize)]
pub struct IndexStatusResponse {
    pub indexed: bool,
    /// Index status: "not_indexed", "building", "ready", "error"
    pub status: String,
    /// Human-readable status message
    pub status_message: String,
    pub total_chunks: usize,
    pub total_files: usize,
    pub model: String,
    pub dimensions: usize,
    pub max_chunk_id: u32,
    pub db_path: String,
    pub project_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// MCP mode: "serve_hub" or "stdio"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

/// Search result item — returned by literal search
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiteralSearchResultItem {
    /// File path (relative to project root)
    pub path: String,
    /// Line number of the matching line (not the chunk start)
    pub start_line: usize,
    /// Same as start_line — literal search pinpoints a single matching line
    pub end_line: usize,
    /// The matching line (truncated to 200 chars centered on the match)
    pub snippet: String,
    pub score: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

/// Response from `search(mode="literal")`.
///
/// Replaces the previous bare `Vec<LiteralSearchResultItem>` JSON array.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiteralSearchResponse {
    pub results: Vec<LiteralSearchResultItem>,

    /// True when codesearch auto-escaped the query and enabled regex mode
    /// because the original query contained code-like punctuation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_promoted_to_regex: Option<bool>,

    /// True when the exact AND pass matched nothing and these results come
    /// from the relaxed OR fallback: every kept hit covers >=60% of the
    /// query's significant (non-stopword) terms, at least two of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relaxed_fallback: Option<bool>,

    /// True when the BM25 token-regex matched nothing and these results come
    /// from the raw chunk-content scan fallback instead (unranked, score 0.0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan_fallback: Option<bool>,

    /// Actionable note for the LLM caller (present iff auto_promoted_to_regex,
    /// relaxed_fallback, scan_fallback or low_confidence is set).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,

    /// True when results are empty or top BM25 score is below threshold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low_confidence: Option<bool>,

    /// Suggested next tool when low_confidence is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_tool: Option<String>,

    /// Repos that failed during this search. Without this a broken store is
    /// indistinguishable from a repo that simply holds no match — a false
    /// negative for the calling agent, which never sees the server log.
    /// Omitted entirely when empty, so healthy responses are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Vec<String>>,
}

/// Semantic search response wrapper with low-confidence signaling
#[derive(Debug, Serialize)]
pub struct SemanticSearchResponse {
    pub results: Vec<SearchResultItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low_confidence: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_tool: Option<String>,
    /// Explains an outcome the caller must not mistake for "no match in the
    /// index": e.g. candidate hits existed but all fell below `min_score`
    /// and were refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Federation health warnings — populated when one or more remote peers in
    /// the queried group were unreachable. The query still returns (degraded)
    /// local + remaining-remote results; these warnings explain the gap so an
    /// agent doesn't mistake a partial result set for exhaustive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Vec<String>>,
}

/// File outline entry
#[derive(Debug, Serialize)]
pub struct FileOutlineItem {
    pub chunk_id: u32,
    pub kind: String,
    pub signature: Option<String>,
    pub start_line: usize,
    pub end_line: usize,
}

/// Request to fetch a chunk by ID
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GetChunkRequest {
    /// Local chunk id. Ignored when `chunk_ref` is set (federated fetch).
    #[serde(default)]
    pub chunk_id: u32,
    /// Federated chunk reference `"<peer>/<remote_alias>:<chunk_id>"`
    /// (e.g. `"cloud/inriver:12345"`), as returned verbatim in a remote search
    /// result's `chunk_ref`. The `<remote_alias>` segment scopes the fetch to a
    /// single remote project so the multi-repo peer can disambiguate the
    /// chunk_id. When set, the chunk is fetched from the named remote peer and
    /// `chunk_id`/`project`/`group` are ignored. (A legacy `"<peer>:<chunk_id>"`
    /// ref without an alias is still accepted for backward compatibility.)
    #[serde(default)]
    pub chunk_ref: Option<String>,
    pub context_lines: Option<usize>,
    pub project: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    /// Absolute working directory of the agent's session (worktree-safe
    /// scoping). With no `project`/`group` and no MCP roots, scopes to the
    /// registered project whose `project_path` equals this directory.
    #[serde(default)]
    pub cwd: Option<String>,
}

/// Response payload for get_chunk
#[derive(Debug, Serialize)]
pub struct GetChunkResponse {
    pub chunk_id: u32,
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub kind: String,
    pub signature: Option<String>,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_after: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_lines_clamped: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Import/dependency item found in a file
#[derive(Debug, Serialize)]
pub struct ImportItem {
    pub imported: String,
    pub line: usize,
    pub kind: String,
}

/// File/path dependent item
#[derive(Debug, Serialize)]
pub struct DependentItem {
    pub path: String,
    pub line: usize,
    pub import_statement: String,
}

/// Response for the `list_projects` tool.
#[derive(Debug, Serialize)]
pub struct ListProjectsResponse {
    pub repos: Vec<RepoInfo>,
    pub groups: HashMap<String, Vec<String>>,
    /// Mounted remote projects (opt-in federation), each routable by `name` as a
    /// first-class `project=`. Empty when nothing is mounted. Kept separate from
    /// `repos` so an agent can tell local indexes from federated ones.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub remote_projects: Vec<RemoteProjectInfo>,
    pub serve_active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serve_url: Option<String>,
    pub current_directory: String,
}

/// A mounted remote project surfaced as a first-class, routable project.
#[derive(Debug, Serialize)]
pub struct RemoteProjectInfo {
    /// Local name to pass as `project=` — the canonical `<peer>/<alias>` or the
    /// user's rename.
    pub name: String,
    /// The federation peer this project lives on.
    pub peer: String,
    /// The bare project alias on the peer (what is forwarded as `project=`).
    pub remote_alias: String,
    /// The peer's base URL.
    pub peer_url: String,
}

/// Information about a single registered project/repo.
/// `Clone`: the snapshot stores the computed list and every projects answer
/// clones it out (the slot lock is never held across response building).
#[derive(Debug, Clone, Serialize)]
pub struct RepoInfo {
    pub alias: String,
    pub project_path: String,
    pub database_path: String,
    pub total_chunks: usize,
    pub total_files: usize,
    pub model: String,
    pub lock_status: String,
    /// Named group(s) this repo belongs to (sorted; excludes the virtual "all"
    /// group). Lets an agent see that a single repo is part of a larger group
    /// and prefer a cross-repo `group=` query — e.g. a separate config /
    /// import-data repo that shares a group with the main project. Empty when
    /// the repo is in no named group.
    pub groups: Vec<String>,
    /// Set when this repo's store failed to report stats (e.g. the LMDB env
    /// returned an error). `total_chunks`/`total_files` are 0 in that case,
    /// which is otherwise indistinguishable from "not yet indexed" — this is
    /// the signal that tells the two apart. Absent when stats were read fine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Health response served by `codesearch serve` at GET /health.
#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub codesearch_server: bool,
    pub version: String,
}

// ═══════════════════════════════════════════════════════════════════
// Helpers
// ═══════════════════════════════════════════════════════════════════

/// Validate project/group routing params — returns error message if invalid.
pub fn validate_project_group(
    project: &Option<String>,
    group: &Option<String>,
    serve_active: bool,
) -> Result<(), String> {
    match (project, group) {
        // Both project and group are mutually exclusive.
        (Some(_), Some(_)) => Err(
            "Cannot specify both `project` and `group` — they are mutually exclusive.".to_string(),
        ),
        // Either project or group is set but empty/whitespace.
        // The pattern binds `p` from whichever side is Some — both arms share the same guard.
        (Some(p), None) | (None, Some(p)) if p.trim().is_empty() => {
            Err("`project`/`group` must not be empty.".to_string())
        }
        // Either project or group is set but serve is not running.
        (Some(_), None) | (None, Some(_)) if !serve_active => {
            Err("project/group routing requires `codesearch serve` to be running.".to_string())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_neither_set() {
        assert!(validate_project_group(&None, &None, false).is_ok());
        assert!(validate_project_group(&None, &None, true).is_ok());
    }

    #[test]
    fn test_validate_both_set_rejected() {
        let err =
            validate_project_group(&Some("foo".into()), &Some("bar".into()), true).unwrap_err();
        assert!(
            err.contains("mutually exclusive"),
            "Expected mutual exclusion error, got: {}",
            err
        );
    }

    #[test]
    fn test_validate_project_requires_serve() {
        let err = validate_project_group(&Some("myrepo".into()), &None, false).unwrap_err();
        assert!(
            err.contains("serve"),
            "Expected serve-required error, got: {}",
            err
        );
    }

    #[test]
    fn test_validate_group_requires_serve() {
        let err = validate_project_group(&None, &Some("mygroup".into()), false).unwrap_err();
        assert!(
            err.contains("serve"),
            "Expected serve-required error, got: {}",
            err
        );
    }

    #[test]
    fn test_validate_project_ok_when_serving() {
        assert!(validate_project_group(&Some("myrepo".into()), &None, true).is_ok());
    }

    #[test]
    fn test_validate_group_ok_when_serving() {
        assert!(validate_project_group(&None, &Some("mygroup".into()), true).is_ok());
    }

    #[test]
    fn test_validate_empty_project_rejected() {
        let err = validate_project_group(&Some("".into()), &None, true).unwrap_err();
        assert!(
            err.contains("must not be empty"),
            "Expected empty error, got: {}",
            err
        );
    }

    #[test]
    fn test_validate_empty_group_rejected() {
        let err = validate_project_group(&None, &Some("  ".into()), true).unwrap_err();
        assert!(
            err.contains("must not be empty"),
            "Expected empty error, got: {}",
            err
        );
    }

    fn sample_repo_info(error: Option<String>) -> RepoInfo {
        RepoInfo {
            alias: "inriver".to_string(),
            project_path: "/repos/inriver".to_string(),
            database_path: "/repos/inriver/.codesearch.db".to_string(),
            total_chunks: 0,
            total_files: 0,
            model: "minilm-l6-q".to_string(),
            lock_status: "available".to_string(),
            groups: vec![],
            error,
        }
    }

    // These pin the wire shape only — whether `error` is omitted or present —
    // not the fan-out decision that populates it (that belongs to
    // `index_status_summary` and the `list_projects`/`index_status_impl`
    // handlers, which own the Ok/Err match and are exercised there).
    #[test]
    fn repo_info_omits_error_when_healthy() {
        let json = serde_json::to_string(&sample_repo_info(None)).unwrap();
        assert!(
            !json.contains("\"error\""),
            "a healthy repo must not carry an `error` key at all, got: {json}"
        );
    }

    #[test]
    fn repo_info_carries_error_when_stats_failed() {
        let json = serde_json::to_string(&sample_repo_info(Some(
            "stats unavailable: os error 22".into(),
        )))
        .unwrap();
        assert!(
            json.contains("\"error\":\"stats unavailable: os error 22\""),
            "got: {json}"
        );
    }
}
