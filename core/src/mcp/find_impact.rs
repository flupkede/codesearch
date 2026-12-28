use super::helpers::strip_alias_prefix;
use super::responses::respond_with_object;
use super::types::FindImpactRequest;
use super::CodesearchService;
use crate::symbols::{
    ImpactQuery, KeyMatch, SymbolIndexer, SymbolIndexerRegistry, SymbolReference,
};
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    tool, tool_router, ErrorData as McpError,
};
use std::path::{Path, PathBuf};

/// Resolve the `find_impact` wall-clock budget: env var →
/// `DEFAULT_FIND_IMPACT_BUDGET_SECS`. `0` disables the budget (unbounded
/// lookup, the pre-budget behaviour). Mirrors
/// `resolve_proxy_idle_disconnect_secs`.
fn resolve_find_impact_budget_secs() -> u64 {
    std::env::var(crate::constants::FIND_IMPACT_BUDGET_SECS_ENV)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(crate::constants::DEFAULT_FIND_IMPACT_BUDGET_SECS)
}

/// Outcome of a budget-bounded `find_impact` lookup. Generic over the
/// lookup's payload: the keyed path resolves references, the key-less
/// position path a `PositionLookup`.
pub(crate) enum ImpactLookupOutcome<T = Vec<SymbolReference>> {
    /// The lookup finished within the budget (or the budget is disabled).
    /// `Err` preserves the store/helper failure for the caller to report.
    Done(Result<T, anyhow::Error>),
    /// The budget overran; the lookup keeps running in the background.
    Busy {
        /// What is still running (goes into the busy envelope verbatim).
        state: String,
        /// Wall-clock time actually waited before giving up.
        waited_ms: u64,
    },
}

/// Race a `find_impact` lookup against its wall-clock budget.
///
/// `lookup` is the already-offloaded lookup future (the handler runs the
/// blocking SCIP call on `spawn_blocking`); it is NOT cancelled on overrun —
/// dropping the future abandons it while the detached blocking task keeps
/// running, so its reference-cache writes still land in LMDB and the retry
/// hinted by the busy answer is served warm. `budget_secs == 0` disables the
/// race entirely. Kept generic over the future so tests can plant a sleeping
/// handler instead of a real SCIP helper.
pub async fn find_impact_with_budget<F, T>(
    budget_secs: u64,
    state: String,
    lookup: F,
) -> ImpactLookupOutcome<T>
where
    F: std::future::Future<Output = Result<T, anyhow::Error>>,
{
    if budget_secs == 0 {
        return ImpactLookupOutcome::Done(lookup.await);
    }
    let started = std::time::Instant::now();
    match tokio::time::timeout(std::time::Duration::from_secs(budget_secs), lookup).await {
        Ok(result) => ImpactLookupOutcome::Done(result),
        Err(_elapsed) => ImpactLookupOutcome::Busy {
            state,
            waited_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        },
    }
}

/// Collapse exact-duplicate references from the SCIP find-refs output.
///
/// The helper can emit multiple occurrences of the same symbol at the same
/// file:line (declaration plus multiple roles on one line), which reaches the
/// agent as visible noise (observed live: a definition listed 5×). Two
/// references that are identical in ALL of (file, line range, kind) carry no
/// information the agent could act on separately — `SymbolReference` has no
/// column, so two genuinely distinct same-line calls are indistinguishable
/// from duplicates and collapse too, which is the right call for a caller
/// that wants "where is this used", not occurrence counts. Order is stable.
fn dedupe_references(
    refs: Vec<crate::symbols::SymbolReference>,
) -> Vec<crate::symbols::SymbolReference> {
    let mut seen: std::collections::HashSet<(String, u32, u32, String)> =
        std::collections::HashSet::with_capacity(refs.len());
    let mut out = Vec::with_capacity(refs.len());
    for r in refs {
        let key = (
            r.file.to_string_lossy().into_owned(),
            r.start_line,
            r.end_line,
            r.kind.clone(),
        );
        if seen.insert(key) {
            out.push(r);
        }
    }
    out
}

/// What find_impact actually did (or could not do) about a missing symbol
/// index — drives the wording of [`missing_index_warning`] so the answer
/// never claims a rebuild that is not running.
pub(crate) enum SymbolIndexHeal {
    /// Serve mode with a routed alias: the self-heal task was spawned.
    BackgroundStarted,
    /// No serve / no routed alias: nothing runs automatically; the caller
    /// must build the index explicitly.
    Manual,
    /// The backend is on-demand-only (`auto_full_rebuild() == false`): a full
    /// helper run over the whole repo is never started as a side effect of a
    /// query, even in serve mode — the caller refreshes explicitly.
    ExplicitOnly,
    /// The indexer does not apply to this repository (e.g. no top-level
    /// tsconfig.json for TypeScript) — no rebuild can ever start here.
    NotApplicable(&'static str),
}

/// Which route a missing symbol index takes. Extracted as a pure decision
/// so the precedence order (NotApplicable → ExplicitOnly → BackgroundStarted
/// → Manual) is table-testable: a reorder that lets serve mode spawn a
/// full-repo helper run for an on-demand backend must fail here first.
pub(crate) fn heal_decision(
    applies: bool,
    hint: &'static str,
    auto_full_rebuild: bool,
    serve_mode: bool,
    alias_present: bool,
) -> SymbolIndexHeal {
    if !applies {
        return SymbolIndexHeal::NotApplicable(hint);
    }
    if !auto_full_rebuild {
        // On-demand backend: a query side effect must never kick a
        // full-repo helper run, serve mode or not (owner constraint,
        // todo #339).
        return SymbolIndexHeal::ExplicitOnly;
    }
    if serve_mode && alias_present {
        return SymbolIndexHeal::BackgroundStarted;
    }
    SymbolIndexHeal::Manual
}

/// Caller-facing warning for a find_impact answer against a project whose
/// symbol index was never built. The empty reference list such an answer
/// carries means UNKNOWN — stamping this on the payload is what keeps it from
/// passing for "no callers" while the status says what will actually happen.
pub(crate) fn missing_index_warning(lang: &str, heal: SymbolIndexHeal) -> String {
    match heal {
        SymbolIndexHeal::BackgroundStarted => format!(
            "No {lang} symbol index exists for this project — an empty reference list means UNKNOWN, not 'no references'. A background rebuild was started; retry this call once it completes."
        ),
        SymbolIndexHeal::Manual => format!(
            "No {lang} symbol index exists for this project — an empty reference list means UNKNOWN, not 'no references'. Background rebuilds only run in serve mode; build it with `codesearch index symbol <alias>` and retry."
        ),
        SymbolIndexHeal::ExplicitOnly => format!(
            "No {lang} symbol index exists for this project — an empty reference list means UNKNOWN, not 'no references'. The {lang} helper indexes the whole repo per run, so an index is only built on explicit demand: run `codesearch index symbol <alias>` and retry."
        ),
        SymbolIndexHeal::NotApplicable(reason) => format!(
            "No {lang} symbol index exists for this project and none can be built automatically ({reason}) — an empty reference list means UNKNOWN, not 'no references'."
        ),
    }
}

/// Which symbol index answers a `find_impact` call.
pub(crate) enum LanguageChoice {
    /// One language answers; the handler routes to it.
    Language(String),
    /// A caller-facing refusal, returned as plain text.
    Refused(String),
    /// The server cannot decide: the answer carries one retry entry per
    /// language. `warnings` names every index it failed to consult.
    Ambiguous {
        languages: Vec<String>,
        warnings: Vec<String>,
    },
}

fn non_blank(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|s| !s.trim().is_empty())
}

fn language_from_extension(file: &str) -> Option<&'static str> {
    let ext = Path::new(file).extension()?.to_str()?.to_lowercase();
    match ext.as_str() {
        "cs" => Some(crate::constants::LANG_CSHARP),
        "ts" | "tsx" | "mts" | "cts" => Some(crate::constants::LANG_TYPESCRIPT),
        "rs" => Some(crate::constants::LANG_RUST),
        "py" | "pyi" => Some(crate::constants::LANG_PYTHON),
        _ => None,
    }
}

/// The adapters share one set of LMDB tables, so a name lookup returns every
/// language's keys; a language only "has a match" for keys it owns.
fn match_belongs_to(indexer: &dyn SymbolIndexer, found: &KeyMatch) -> bool {
    match found {
        KeyMatch::Resolved(key) => indexer.owns_symbol_key(key),
        KeyMatch::Ambiguous(keys) => keys.iter().any(|k| indexer.owns_symbol_key(k)),
        KeyMatch::NotFound => false,
    }
}

/// The picked language answers only from keys it owns: one other language's
/// key must never surface as a candidate or as the resolved symbol.
fn retain_owned_keys(indexer: &dyn SymbolIndexer, found: KeyMatch) -> KeyMatch {
    match found {
        KeyMatch::Resolved(key) if indexer.owns_symbol_key(&key) => KeyMatch::Resolved(key),
        KeyMatch::Resolved(_) | KeyMatch::NotFound => KeyMatch::NotFound,
        KeyMatch::Ambiguous(keys) => {
            let mut owned: Vec<String> = keys
                .into_iter()
                .filter(|k| indexer.owns_symbol_key(k))
                .collect();
            match owned.len() {
                0 => KeyMatch::NotFound,
                1 => KeyMatch::Resolved(owned.remove(0)),
                _ => KeyMatch::Ambiguous(owned),
            }
        }
    }
}

/// Decide which symbol index answers, in this order: an explicit `language`
/// (refused when it contradicts the `symbol_key` scheme), the `symbol_key`'s
/// own scheme, the `file` extension, then the installed indexers that apply
/// to the repo — narrowed, for a name, to the one that holds a match.
fn resolve_language(
    registry: &SymbolIndexerRegistry,
    request: &FindImpactRequest,
    project_root: &Path,
    db_path: &Path,
) -> LanguageChoice {
    let key = non_blank(&request.symbol_key);
    let key_owner = key.and_then(|k| registry.owner_of_key(k));

    if let Some(language) = &request.language {
        if let (Some(key), Some(owner)) = (key, key_owner) {
            if !owner.language().eq_ignore_ascii_case(language) {
                return LanguageChoice::Refused(format!(
                    "`language` is '{language}' but `symbol_key` is a {} key (scheme '{}'). Drop `language`, or pass a key from the {language} index.",
                    owner.language(),
                    crate::symbols::symbol_key_scheme(key).unwrap_or_default()
                ));
            }
        }
        return LanguageChoice::Language(language.clone());
    }
    if let Some(owner) = key_owner {
        return LanguageChoice::Language(owner.language().to_string());
    }
    if let Some(language) = request.file.as_deref().and_then(language_from_extension) {
        return LanguageChoice::Language(language.to_string());
    }

    let installed = registry.installed_indexers();
    if installed.is_empty() {
        return LanguageChoice::Refused(
            "No symbol indexers installed. Install the `scip-csharp` helper for C# support, `scip-typescript` (via npx) for TypeScript, `rust-analyzer` for Rust, or `scip-python` for Python."
                .to_string(),
        );
    }
    let applicable: Vec<&dyn SymbolIndexer> = installed
        .iter()
        .copied()
        .filter(|i| i.applies_to(project_root))
        .collect();
    let candidates = if applicable.is_empty() {
        installed
    } else {
        applicable
    };
    let languages: Vec<String> = candidates
        .iter()
        .map(|i| i.language().to_string())
        .collect();
    if let [only] = languages.as_slice() {
        return LanguageChoice::Language(only.clone());
    }

    let Some(name) = non_blank(&request.symbol_name) else {
        return LanguageChoice::Ambiguous {
            languages,
            warnings: Vec::new(),
        };
    };
    let query = ImpactQuery::Name(name.to_string());
    let mut matching = Vec::new();
    let mut warnings = Vec::new();
    for indexer in &candidates {
        match indexer.resolve_query(db_path, &query) {
            Ok(found) if match_belongs_to(*indexer, &found) => {
                matching.push(indexer.language().to_string());
            }
            Ok(_) => {}
            Err(e) => warnings.push(format!(
                "Could not check the {} index for '{name}': {e:#}",
                indexer.language()
            )),
        }
    }
    // A language that could not be consulted may hold the match too, so a
    // lone hit among the others is not a safe pick.
    if !warnings.is_empty() || matching.is_empty() {
        return LanguageChoice::Ambiguous {
            languages,
            warnings,
        };
    }
    if matching.len() == 1 {
        return LanguageChoice::Language(matching.remove(0));
    }
    LanguageChoice::Ambiguous {
        languages: matching,
        warnings,
    }
}

/// The caller's original arguments, once per language, with `language` added.
fn retry_with_entries(request: &FindImpactRequest, languages: &[String]) -> Vec<serde_json::Value> {
    let mut args = match serde_json::to_value(request) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    args.retain(|_, value| !value.is_null());
    languages
        .iter()
        .map(|language| {
            let mut entry = args.clone();
            entry.insert(
                "language".to_string(),
                serde_json::Value::String(language.clone()),
            );
            serde_json::Value::Object(entry)
        })
        .collect()
}

#[tool_router(router = find_impact_router, vis = "pub(crate)")]
impl CodesearchService {
    /// Symbol impact analysis — returns transitive call-sites of a symbol with file/line precision.
    ///
    /// The recommended tool for "who calls X?" / "what breaks if I rename X?". Uses
    /// language-specific semantic analysis (SCIP) to find all references, enabling agents
    /// to plan refactors with IDE-class accuracy instead of text-matching grep heuristics.
    /// Precision backends ship per language: C# (bundled `scip-csharp` helper,
    /// `-with-csharp` releases), TypeScript (`scip-typescript`, resolved via `npx`
    /// or `CODESEARCH_SCIP_TYPESCRIPT`), Rust (`rust-analyzer`, on PATH or
    /// `CODESEARCH_SCIP_RUST_ANALYZER`) and Python (`scip-python`, on PATH or
    /// `CODESEARCH_SCIP_PYTHON`). If no backend is installed for the target
    /// language, the response reports it — fall back to `find` with `kind="usages"`
    /// (lexical) only then.
    ///
    /// Precision limit (all backends): a SCIP index records what the language's
    /// own analyzer can prove. References through untyped or dynamic code — duck
    /// typing, `getattr`, monkeypatching, reflection — are incomplete by nature.
    /// An empty result NEVER means "no callers"; treat zero references on a
    /// symbol you suspect is used as UNKNOWN and cross-check with `find`.
    ///
    /// Ambiguity contract: when several stored symbols match a name or a position
    /// (overloads, same-line definitions), the answer is a typed `{"ambiguous": true,
    /// "candidates": [...]}` envelope — the server never silently picks one. Re-call
    /// with `symbol_key` set to exactly one candidate. Every resolved answer names the
    /// selected canonical key in `resolved_symbol`.
    #[tool(
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = "Symbol impact analysis — find all references to a symbol with IDE-class precision (SCIP).\n\nThe right tool for \"who calls X?\" / \"what breaks if I rename X?\". Returns transitive call-sites with file/line precision, enabling agents to plan refactors without missing a caller. More accurate than text-based `find kind=\"usages\"` because it understands language semantics.\n\nInput variants (mutually exclusive):\n- By name: `{ \"symbol_name\": \"FieldDefinition.Validate\", \"project\": \"myrepo\" }`\n- By position: `{ \"file\": \"src/Validation/FieldDefinition.cs\", \"line\": 42, \"project\": \"myrepo\" }`\n- By exact canonical key: `{ \"symbol_key\": \"csharp . . . FieldDefinition#Validate().\", \"project\": \"myrepo\" }`\n\nAMBIGUITY: if several stored symbols match (overloads, same-line definitions), the answer is `{\"ambiguous\": true, \"query\": ..., \"candidates\": [...]}` — pick one candidate and re-call with `symbol_key` set to it verbatim. A resolved answer names the selected canonical key in `resolved_symbol`; never assume which overload answered.\n\nWARNINGS: a resolved answer may carry a `\"warnings\": [\"...\"]` array — non-empty means the reference list may be INCOMPLETE because a helper failure was survived rather than fatal (a project that failed to compile, an exception during reference resolution, a non-zero scip-typescript exit). Each entry names what failed. Treat warnings as a prompt to reindex the project (or cross-check with `find` `kind=\"usages\"`) before concluding \"no callers\" — absent or empty means the answer is as complete as the index knows.\n\nSYMBOL INDEX: resolved and empty answers carry `\"symbol_index\": [{\"language\", \"state\", \"age_seconds\", ...}]` — the state of the SCIP index that produced the answer (`ready` | `degraded` | `stale` | `restore-pending` | `install-pending` | `absent`). Check it before trusting `references: []`: `absent`/`stale`/`restore-pending`/`install-pending` means the empty answer reflects an unusable or outdated index, not verified absence of callers — trigger/await a reindex and re-call instead of concluding.\n\nRUST RESIDENT: resolved Rust answers carry `\"resident\": \"live\" | \"not_loaded\" | \"unavailable\" | \"disabled\"` — the resident rust-analyzer's part in the answer. `live` means the answer merged the resident's view of the current working tree: `index_stale` alone does NOT require a refresh then. `not_loaded` means a background load was kicked off (this answer is from the stored index; the next call may be live). `unavailable`/`disabled` mean the stored index is all there is.\n\nLANGUAGE: if `language` is omitted it is resolved from the `symbol_key` scheme, the file extension, the languages that apply to the repo, or the one index that holds `symbol_name`. If that still leaves several, the answer is `{\"ambiguous_language\": true, \"languages\": [...], \"retry_with\": [...]}` — copy one `retry_with` entry verbatim as the next call. A `language` that contradicts the `symbol_key` is refused.\n\nPrecision backends (SCIP) ship per language: C# (bundled `scip-csharp` helper, `-with-csharp` releases), TypeScript (via `npx` or `CODESEARCH_SCIP_TYPESCRIPT`), Rust (via `rust-analyzer` on PATH or `CODESEARCH_SCIP_RUST_ANALYZER`) and Python (via `scip-python` on PATH or `CODESEARCH_SCIP_PYTHON`). If no backend is installed for the target language, the response reports it — fall back to `find` with `kind=\"usages\"` (lexical) only then.\n\nOn a busy answer (`\"busy\": true`): sleep `retry_after_seconds` and retry the SAME call. Busy is progress, not failure — never fall back to text search on busy.\n\nIMPORTANT (multi-repo): always specify `project` (single repo). Omitting `project` in multi-repo mode returns a `scope_required` error."
    )]
    pub async fn find_impact(
        &self,
        Parameters(request): Parameters<FindImpactRequest>,
    ) -> Result<CallToolResult, McpError> {
        tracing::info!(
            "📥 find_impact(symbol_name={:?}, file={:?}, line={:?}, language={:?}, project={:?})",
            request.symbol_name,
            request.file,
            request.line,
            request.language,
            request.project,
        );

        // Validate input: exactly one of symbol_key / symbol_name / file+line.
        let has_name = request
            .symbol_name
            .as_ref()
            .is_some_and(|s| !s.trim().is_empty());
        let has_position = request.file.is_some() && request.line.is_some();
        let has_key = request
            .symbol_key
            .as_ref()
            .is_some_and(|s| !s.trim().is_empty());
        if !has_name && !has_position && !has_key {
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                "Must provide `symbol_name`, both `file` and `line`, or an exact `symbol_key`."
                    .to_string(),
            )]));
        }
        // An explicit key IS the selection; combining it with a fuzzy query
        // would let silent precedence decide the answer — the thing this
        // contract exists to remove. Reject instead.
        if has_key && (has_name || has_position) {
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                "`symbol_key` is mutually exclusive with `symbol_name` and `file`+`line`: pass only the explicit selection.".to_string(),
            )]));
        }

        // Resolve project/group routing
        let ctx = match self
            .resolve_routing(&request.project, &request.group, false, "find_impact")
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
            let db = root.join(crate::constants::DB_DIR_NAME);
            (root, db)
        } else {
            // Single-repo / stdio mode: use the service's own paths
            (self.project_path.clone(), self.db_path.clone())
        };

        // Use the shared symbol indexer registry
        let registry = &self.symbol_registry;

        // Language resolution reads LMDB and the repo root, so it runs off
        // the async runtime like every other blocking read in this handler.
        let registry_for_language = self.symbol_registry.clone();
        let request_for_language = request.clone();
        let root_for_language = project_root.clone();
        let db_for_language = db_path.clone();
        let choice = match tokio::task::spawn_blocking(move || {
            resolve_language(
                &registry_for_language,
                &request_for_language,
                &root_for_language,
                &db_for_language,
            )
        })
        .await
        {
            Ok(choice) => choice,
            Err(e) => LanguageChoice::Refused(format!("language resolution task failed: {e:#}")),
        };
        let language = match choice {
            LanguageChoice::Language(language) => language,
            LanguageChoice::Refused(message) => {
                return Ok(CallToolResult::success(vec![ContentBlock::text(message)]));
            }
            LanguageChoice::Ambiguous {
                languages,
                warnings,
            } => {
                let ambiguity = crate::symbols::LanguageAmbiguity {
                    ambiguous_language: true,
                    hint_for_agent: format!(
                        "Cannot tell which symbol index should answer ({}): copy one `retry_with` entry verbatim.",
                        languages.join(", ")
                    ),
                    retry_with: retry_with_entries(&request, &languages),
                    languages,
                };
                let mut all_warnings = ctx.routing_warnings.clone();
                all_warnings.extend(warnings);
                return respond_with_object(&ambiguity, &all_warnings);
            }
        };

        let indexer: &dyn crate::symbols::SymbolIndexer = match registry.get(&language) {
            Some(i) => i,
            None => {
                let available = registry.available_languages();
                return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "No symbol indexer for language '{}'. Available languages: {:?}",
                    language, available
                ))]));
            }
        };

        // A stored index answers WITHOUT the helper: it may have been built
        // elsewhere or the helper uninstalled since, and every read path
        // (LMDB lookups, the resident merge) is helper-free (todo #339
        // Part 2 — the audit read impact `unknown` off a readable index
        // because this probe only tested for the binary). The helper is
        // needed to BUILD, so missing-index + missing-helper stays the one
        // hard error: nothing can recover that combination.
        let index_missing = !indexer.has_index(&db_path);
        if index_missing && !indexer.is_available() {
            let error = crate::symbols::SymbolIndexError {
                error: format!(
                    "Symbol indexer for '{}' is not available. The helper binary is not installed.",
                    indexer.language()
                ),
                available_languages: registry.available_languages(),
                hint_for_agent: format!(
                    "Install the `-with-csharp` release variant, or set {} to the helper path.",
                    crate::constants::SCIP_CSHARP_HELPER_ENV
                ),
            };
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                serde_json::to_string(&error).unwrap_or_else(|_| error.error.clone()),
            )]));
        }

        // Self-heal + honesty: a project whose symbol index was never built
        // answers EVERY query with NotFound/empty references — visually
        // identical to "no callers", the exact trap that reads as "safe to
        // remove" when it is not. Start a background rebuild (serve mode
        // only) whenever the definitions index is absent; the *warning*
        // below rides only on answers that actually come back empty
        // (NotFound / resolution failure) — a successful resolution proves
        // usable data exists and keeps its payload to the persisted
        // warnings channel. Drift (index_head_sha vs current) is
        // deliberately NOT healed — reindexing on every branch switch would
        // thrash (see `SymbolIndexer::index_head_sha`).
        //
        // The warning wording follows the real status: a repo the indexer
        // does not apply to (no top-level tsconfig.json / no .sln) can never
        // get a rebuilt index, so saying "a rebuild was started" there was a
        // promise nothing would fulfil.
        let heal = heal_decision(
            indexer.applies_to(&project_root),
            indexer.applicability_hint(),
            indexer.auto_full_rebuild(),
            self.serve_state.is_some(),
            ctx.project_alias.is_some(),
        );
        let heal_spawned = index_missing && matches!(heal, SymbolIndexHeal::BackgroundStarted);
        let heal_warning: Vec<String> = if index_missing {
            vec![missing_index_warning(indexer.language(), heal)]
        } else {
            Vec::new()
        };
        if heal_spawned {
            if let (Some(ref serve_state), Some(ref alias)) =
                (&self.serve_state, &ctx.project_alias)
            {
                let st = std::sync::Arc::clone(serve_state);
                let alias_heal = alias.clone();
                let lang_heal = indexer.language().to_string();
                tokio::spawn(async move {
                    st.heal_missing_symbol_index(&alias_heal, &lang_heal).await;
                });
            }
        }

        // Perform the lookup under an internal wall-clock budget.
        //
        // `find_references_for_key` may invoke `scip-csharp find-refs` on a cache miss
        // (lazy Opt-2 reference resolution). That subprocess can take several minutes
        // on a large solution. The call therefore runs on `spawn_blocking` (it never
        // blocks an async worker thread) and is raced against
        // CODESEARCH_FIND_IMPACT_BUDGET_SECS: on overrun the caller gets a structured
        // busy answer instead of the MCP client winning the timeout race. The
        // blocking task is abandoned, not cancelled — its cache writes still land
        // in LMDB, so the hinted retry is served warm; the lookup tracker
        // (find_impact_tracker) makes that retry observe progress or the warm
        // result explicitly instead of re-running the helper.
        // Build the typed query. The validation above guarantees exactly
        // one input form, so there is no precedence to guess at.
        let query = if has_key {
            crate::symbols::ImpactQuery::ExactKey(
                request.symbol_key.clone().expect("has_key checked"),
            )
        } else if has_name {
            crate::symbols::ImpactQuery::Name(
                request.symbol_name.clone().expect("has_name checked"),
            )
        } else {
            crate::symbols::ImpactQuery::Position {
                // `find`/`search` report alias-prefixed paths in serve
                // mode ("ALIAS/src/foo.cs"); the position index keys are
                // repo-relative. Strip the prefix before normalizing, or
                // every position query copied from a find result misses.
                file: self.normalize_symbol_query_path(
                    &project_root,
                    Path::new(&strip_alias_prefix(
                        request.file.as_ref().expect("has_position checked"),
                        ctx.project_alias.as_ref(),
                    )),
                ),
                line: request.line.expect("has_position checked"),
            }
        };
        let what = match &query {
            crate::symbols::ImpactQuery::Name(n) => format!("'{n}'"),
            crate::symbols::ImpactQuery::ExactKey(k) => k.clone(),
            crate::symbols::ImpactQuery::Position { file, line } => {
                format!("{}:{}", file.display(), line)
            }
        };
        // The echo the response's `symbol` field has always carried — the
        // query as asked. The selected identity travels in `resolved_symbol`
        // from here on; the echo never claimed to be one.
        let echo = what
            .trim_start_matches('\'')
            .trim_end_matches('\'')
            .to_string();

        let language_for_lookup = indexer.language().to_string();
        let busy_state = format!(
            "resolving {} via the {} SCIP helper (cold reference cache)",
            what, language_for_lookup
        );
        let budget_secs = resolve_find_impact_budget_secs();

        // Index fingerprint: the repository HEAD at response time. The
        // non-fatal git read is offloaded like every blocking call; a
        // failed read simply omits the field. Drift against
        // `index_head_sha` is surfaced, never auto-reindexed (deliberate:
        // reindexing a large solution on every branch switch would thrash).
        let head_root = project_root.clone();
        let current_head_sha =
            tokio::task::spawn_blocking(move || crate::symbols::current_git_head(&head_root))
                .await
                .unwrap_or(None);

        // Per-language symbol-index status, computed once and attached to
        // every answer this handler builds: a consumer reading
        // `references: []` must be able to check the state of the index
        // that produced it (absent/stale/restore-pending) without a second
        // round-trip to repo info. Meta reads are blocking: off the async
        // runtime like every other read here; a failed task degrades to an
        // omitted field, never a failed answer. Non-applicable languages
        // are noise in an answer envelope.
        let registry_for_status = self.symbol_registry.clone();
        let root_for_status = project_root.clone();
        let db_for_status = db_path.clone();
        let symbol_index_status: Vec<crate::symbols::SymbolIndexStatus> =
            match tokio::task::spawn_blocking(move || {
                crate::symbols::symbol_index_status(
                    &registry_for_status,
                    &root_for_status,
                    &db_for_status,
                )
            })
            .await
            {
                Ok(statuses) => statuses.into_iter().filter(|s| !s.not_applicable).collect(),
                Err(_) => Vec::new(),
            };

        // Shared result construction: the warm-retry path (below) must be
        // byte-identical to a budget-fast completion, so both build the
        // response through this one closure.
        let build_impact = |references: Vec<crate::symbols::SymbolReference>,
                            resolved_symbol: Option<String>,
                            warnings: Vec<String>,
                            resident_override: Option<String>|
         -> crate::symbols::FindImpactResult {
            let indexed_head = indexer.index_head_sha(&db_path);
            // Read before the struct move below; a warm retry reads the
            // same persisted state. The override carries the key-less
            // position path's live answer (no canonical key exists to
            // read a persisted state for).
            let resident = resident_override.or_else(|| {
                resolved_symbol
                    .as_ref()
                    .and_then(|key| indexer.resident_state(&db_path, key))
            });
            crate::symbols::FindImpactResult {
                symbol: echo.clone(),
                resolved_symbol,
                references: dedupe_references(references),
                warnings,
                index_age_seconds: indexer.index_age(&db_path),
                language: indexer.language().to_string(),
                scope: ctx
                    .project_alias
                    .map(|a| format!("project:{}", a))
                    .unwrap_or_else(|| "local".to_string()),
                index_head_sha: indexed_head.clone(),
                current_head_sha: current_head_sha.clone(),
                index_stale: matches!((&indexed_head, &current_head_sha),
                    (Some(indexed), Some(current)) if indexed != current),
                resident,
                symbol_index: symbol_index_status.clone(),
            }
        };

        // Resolution: plain LMDB reads, run off the async runtime like every
        // blocking call. Ambiguity surfaces HERE — before any expensive
        // helper invocation — as a typed candidates answer; the server never
        // silently picks among the query's matches (the old behaviour took
        // the shortest fuzzy candidate and answered about the wrong symbol).
        // The same read pass collects the index-level rebuild warnings: a
        // partially loaded solution produces an index whose reference lists
        // are incomplete EVEN WHEN the lookup succeeds, and that honesty
        // rides on every answer from this index.
        let registry_for_resolve = self.symbol_registry.clone();
        let language_for_resolve = language_for_lookup.clone();
        let db_path_for_resolve = db_path.clone();
        let query_for_resolve = query.clone();
        let resolution = match tokio::task::spawn_blocking(move || {
            let indexer = registry_for_resolve
                .get(&language_for_resolve)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "symbol indexer for '{}' disappeared mid-request",
                        language_for_resolve
                    )
                })?;
            // A Rust position query into a file the discovery diff says
            // changed skips the stored position table entirely: its
            // lines predate the edit, so a hit would answer the symbol
            // that USED to sit on the line. Forcing NotFound routes the
            // query into the key-less resident path (or the loud
            // failure), never the stale table.
            let mut skip_stored_position = false;
            if let crate::symbols::ImpactQuery::Position { file, .. } = &query_for_resolve {
                if indexer.language() == crate::constants::LANG_RUST
                    && indexer
                        .file_changed_since_rebuild(&db_path_for_resolve, file)
                        .unwrap_or(false)
                {
                    skip_stored_position = true;
                }
            }
            let resolution = if skip_stored_position {
                crate::symbols::KeyMatch::NotFound
            } else {
                retain_owned_keys(
                    indexer,
                    indexer.resolve_query(&db_path_for_resolve, &query_for_resolve)?,
                )
            };
            let mut index_warnings = indexer.index_warnings(&db_path_for_resolve);
            // A rebuild waiting out a restore (issue #225) refreshes nothing:
            // every answer from this index comes from the previous one and
            // must say so, on every path that carries warnings.
            if indexer.restore_pending(&db_path_for_resolve) {
                index_warnings
                    .push(crate::symbols::csharp::RESTORE_PENDING_INDEX_WARNING.to_string());
            }
            // A rebuild proactively installing dependencies (TS gate)
            // refreshes nothing either: every answer comes from the previous
            // index and must say so, same honesty rule as the restore gate.
            if indexer.install_pending(&db_path_for_resolve) {
                index_warnings
                    .push(crate::symbols::typescript::INSTALL_PENDING_INDEX_WARNING.to_string());
            }
            Ok((resolution, index_warnings))
        })
        .await
        {
            Ok(inner) => inner,
            // The handler returns an MCP error type, not anyhow::Error, so
            // a JoinError is folded into the lookup-failure path below
            // (classified stale/failed by the index age) instead of `?`.
            Err(e) => Err(anyhow::anyhow!("symbol resolve task failed: {e:#}")),
        };
        // Both are read from the SAME env/txn pass above; on a JoinError the
        // warnings are unknown and the failure path below speaks for itself.
        let (resolution, index_warnings) = match resolution {
            Ok((resolution, index_warnings)) => (Ok(resolution), index_warnings),
            Err(e) => (Err(e), Vec::new()),
        };
        // Warnings assembled per answer path: routing warnings (an explicit
        // project that differs from the session root's own index) + persisted
        // per-symbol warnings (set at the lookup sites) + index-level rebuild
        // warnings. The missing-index self-heal warning does NOT belong here —
        // a successful resolution proves usable data exists (see the NotFound
        // arm, the only payload that carries it).
        let answer_warnings = |mut persisted: Vec<String>| -> Vec<String> {
            let mut warnings = ctx.routing_warnings.clone();
            warnings.append(&mut persisted);
            warnings.extend(index_warnings.iter().cloned());
            warnings
        };

        let canonical = match resolution {
            Err(e) => {
                let mut failure = crate::symbols::SymbolLookupFailure::classify(
                    format!("{e:#}"),
                    indexer.index_age(&db_path),
                );
                if index_missing {
                    failure.hint_for_agent.push_str(
                        " A background rebuild of the missing index was started — retry this call once it completes.",
                    );
                }
                let json =
                    serde_json::to_string(&failure).unwrap_or_else(|_| failure.error.clone());
                return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
            }
            Ok(crate::symbols::KeyMatch::Ambiguous(candidates)) => {
                let ambiguity = crate::symbols::SymbolAmbiguity {
                    ambiguous: true,
                    query: what,
                    candidates,
                    hint_for_agent: "Several stored symbols match this query. Re-call find_impact with `symbol_key` set to exactly one of `candidates`, verbatim.".to_string(),
                };
                let json = serde_json::to_string(&ambiguity)
                    .unwrap_or_else(|_| "{\"ambiguous\":true}".to_string());
                return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
            }
            Ok(crate::symbols::KeyMatch::NotFound) if has_key => {
                // An explicit key that misses is a loud failure, not an
                // empty answer: the caller selected that key deliberately,
                // so a miss means the answer it came from and the index
                // have drifted apart.
                let mut failure_warnings = answer_warnings(Vec::new());
                failure_warnings.extend(heal_warning.iter().cloned());
                let failure = crate::symbols::SymbolLookupFailure {
                    error: format!(
                        "symbol_key '{}' is not in the {} index",
                        echo, language_for_lookup
                    ),
                    class: crate::symbols::SymbolLookupFailureClass::Failed,
                    hint_for_agent: "The index was likely rebuilt since the ambiguous answer. Re-run the original name or position query to list the current candidates instead of retrying the key."
                        .to_string(),
                    warnings: failure_warnings,
                };
                let json =
                    serde_json::to_string(&failure).unwrap_or_else(|_| failure.error.clone());
                return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
            }
            Ok(crate::symbols::KeyMatch::NotFound) => {
                // Preserve the historical contract for fuzzy NAME queries:
                // an unresolvable name answers empty references. A POSITION
                // query is exact input — NotFound means the (file, line)
                // pair maps to nothing in this index (wrong line
                // convention, lines from a stale chunker, a file the
                // indexer never saw), and an empty-references answer
                // reads as "no callers" (observed live: an agent concluded
                // a heavily-called method had zero call sites because the
                // position query missed). Loud failure, not silence.
                if !has_position {
                    // Key-less name path (Rust only): a name the batch
                    // index never saw may still live in a loaded
                    // resident. One exact hit answers live (via its
                    // position); several list as candidates with file
                    // and line — never a silent pick.
                    if language_for_lookup == crate::constants::LANG_RUST && has_name {
                        let name = request.symbol_name.clone().expect("has_name checked");
                        let registry_for_name = self.symbol_registry.clone();
                        let db_for_name = db_path.clone();
                        let name_lookup = async move {
                            tokio::task::spawn_blocking(move || {
                                let indexer = registry_for_name
                                    .get(crate::constants::LANG_RUST)
                                    .ok_or_else(|| {
                                        anyhow::anyhow!(
                                            "symbol indexer for 'rust' disappeared mid-request"
                                        )
                                    })?;
                                indexer.resident_name_lookup(&db_for_name, &name)
                            })
                            .await
                            .map_err(|e| anyhow::anyhow!("resident name task failed: {e:#}"))?
                        };
                        let name_busy_state =
                            format!("querying the resident rust-analyzer for '{what}'");
                        match find_impact_with_budget(budget_secs, name_busy_state, name_lookup)
                            .await
                        {
                            ImpactLookupOutcome::Done(Ok(Some(hits))) if hits.len() == 1 => {
                                let hit = &hits[0];
                                let registry_for_refs = self.symbol_registry.clone();
                                let db_for_refs = db_path.clone();
                                let hit_file = hit.file.clone();
                                let hit_line = hit.line;
                                let refs_lookup = async move {
                                    tokio::task::spawn_blocking(move || {
                                        let indexer = registry_for_refs
                                            .get(crate::constants::LANG_RUST)
                                            .ok_or_else(|| {
                                                anyhow::anyhow!(
                                                    "symbol indexer for 'rust' disappeared mid-request"
                                                )
                                            })?;
                                        indexer.resident_position_lookup(
                                            &db_for_refs,
                                            &hit_file,
                                            hit_line,
                                        )
                                    })
                                    .await
                                    .map_err(|e| {
                                        anyhow::anyhow!("resident position task failed: {e:#}")
                                    })?
                                };
                                let refs_busy_state = format!(
                                    "querying the resident rust-analyzer for the symbol at {}:{}",
                                    hit.file.display(),
                                    hit.line
                                );
                                match find_impact_with_budget(
                                    budget_secs,
                                    refs_busy_state,
                                    refs_lookup,
                                )
                                .await
                                {
                                    ImpactLookupOutcome::Done(Ok(Some(
                                        crate::symbols::resident::PositionLookup::Live {
                                            references,
                                            mut warnings,
                                        },
                                    ))) => {
                                        warnings.push(
                                            "key-less live answer from the resident \
                                             rust-analyzer — the batch index does not know this \
                                             name; there is no canonical symbol key to pass to a \
                                             later call"
                                                .to_string(),
                                        );
                                        let impact = build_impact(
                                            references,
                                            None,
                                            answer_warnings(warnings),
                                            Some(crate::constants::RESIDENT_STATE_LIVE.to_string()),
                                        );
                                        let json = serde_json::to_string(&impact)
                                            .unwrap_or_else(|_| "{}".to_string());
                                        return Ok(CallToolResult::success(vec![
                                            ContentBlock::text(json),
                                        ]));
                                    }
                                    ImpactLookupOutcome::Done(Ok(Some(
                                        crate::symbols::resident::PositionLookup::Busy,
                                    ))) => {
                                        let busy = crate::symbols::SymbolLookupBusy {
                                            busy: true,
                                            state: "the resident rust-analyzer is still indexing"
                                                .to_string(),
                                            waited_ms: 0,
                                            advice: format!(
                                                "retry the same call in ~{}s; the resident \
                                                 answers once its initial load finishes",
                                                budget_secs.max(1)
                                            ),
                                            retry_after_seconds: budget_secs.max(1),
                                        };
                                        let json = serde_json::to_string(&busy)
                                            .unwrap_or_else(|_| "{\"busy\":true}".to_string());
                                        return Ok(CallToolResult::success(vec![
                                            ContentBlock::text(json),
                                        ]));
                                    }
                                    // No live answer for the hit: the empty
                                    // answer below is the honest fallback.
                                    ImpactLookupOutcome::Done(Ok(None)) => {}
                                    ImpactLookupOutcome::Done(Err(e)) => {
                                        let failure = crate::symbols::SymbolLookupFailure::classify(
                                            format!("{e:#}"),
                                            indexer.index_age(&db_path),
                                        );
                                        let json = serde_json::to_string(&failure)
                                            .unwrap_or_else(|_| failure.error.clone());
                                        return Ok(CallToolResult::success(vec![
                                            ContentBlock::text(json),
                                        ]));
                                    }
                                    ImpactLookupOutcome::Busy { state, waited_ms } => {
                                        let busy = crate::symbols::SymbolLookupBusy {
                                            busy: true,
                                            state,
                                            waited_ms,
                                            advice: format!(
                                                "retry the same call in ~{}s; the lookup keeps \
                                                 running in the background",
                                                budget_secs.max(1)
                                            ),
                                            retry_after_seconds: budget_secs.max(1),
                                        };
                                        let json = serde_json::to_string(&busy)
                                            .unwrap_or_else(|_| "{\"busy\":true}".to_string());
                                        return Ok(CallToolResult::success(vec![
                                            ContentBlock::text(json),
                                        ]));
                                    }
                                }
                            }
                            ImpactLookupOutcome::Done(Ok(Some(hits))) if !hits.is_empty() => {
                                // Several exact hits: list them, never
                                // pick one — the caller disambiguates by
                                // file and line.
                                let candidates: Vec<String> = hits
                                    .iter()
                                    .map(|h| {
                                        format!("{} ({}:{})", h.name, h.file.display(), h.line)
                                    })
                                    .collect();
                                let ambiguity = crate::symbols::SymbolAmbiguity {
                                    ambiguous: true,
                                    query: what.clone(),
                                    candidates,
                                    hint_for_agent: "The resident rust-analyzer lists several \
                                        exact matches. Re-call find_impact with the `file` and \
                                        `line` of exactly one of `candidates`."
                                        .to_string(),
                                };
                                let json = serde_json::to_string(&ambiguity)
                                    .unwrap_or_else(|_| "{\"ambiguous\":true}".to_string());
                                return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
                            }
                            // No resident part or no exact hit: the
                            // historical empty answer below stands.
                            ImpactLookupOutcome::Done(Ok(_)) => {}
                            ImpactLookupOutcome::Done(Err(e)) => {
                                let failure = crate::symbols::SymbolLookupFailure::classify(
                                    format!("{e:#}"),
                                    indexer.index_age(&db_path),
                                );
                                let json = serde_json::to_string(&failure)
                                    .unwrap_or_else(|_| failure.error.clone());
                                return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
                            }
                            ImpactLookupOutcome::Busy { state, waited_ms } => {
                                let busy = crate::symbols::SymbolLookupBusy {
                                    busy: true,
                                    state,
                                    waited_ms,
                                    advice: format!(
                                        "retry the same call in ~{}s; the lookup keeps running \
                                         in the background",
                                        budget_secs.max(1)
                                    ),
                                    retry_after_seconds: budget_secs.max(1),
                                };
                                let json = serde_json::to_string(&busy)
                                    .unwrap_or_else(|_| "{\"busy\":true}".to_string());
                                return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
                            }
                        }
                    }
                    let mut warnings = answer_warnings(Vec::new());
                    warnings.extend(heal_warning.iter().cloned());
                    let impact = build_impact(Vec::new(), None, warnings, None);
                    let json = serde_json::to_string(&impact).unwrap_or_else(|_| "{}".to_string());
                    return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
                }
                // Key-less live path (Rust only): the stored position table
                // missed, but a loaded resident may know the symbol at this
                // line — added since the rebuild, or the lines shifted.
                // Resident calls are budgeted like every lookup; the
                // answer carries no canonical key, so `resolved_symbol`
                // stays absent and the resident state rides the override.
                if language_for_lookup == crate::constants::LANG_RUST {
                    let (file_rel, line) = match &query {
                        crate::symbols::ImpactQuery::Position { file, line } => {
                            (file.clone(), *line)
                        }
                        _ => unreachable!("has_position checked"),
                    };
                    let registry_for_position = self.symbol_registry.clone();
                    let db_for_position = db_path.clone();
                    let resident_lookup = async move {
                        tokio::task::spawn_blocking(move || {
                            let indexer = registry_for_position
                                .get(crate::constants::LANG_RUST)
                                .ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "symbol indexer for 'rust' disappeared mid-request"
                                    )
                                })?;
                            indexer.resident_position_lookup(&db_for_position, &file_rel, line)
                        })
                        .await
                        .map_err(|e| anyhow::anyhow!("resident position task failed: {e:#}"))?
                    };
                    let resident_busy_state =
                        format!("querying the resident rust-analyzer for the symbol at {what}");
                    match find_impact_with_budget(budget_secs, resident_busy_state, resident_lookup)
                        .await
                    {
                        ImpactLookupOutcome::Done(Ok(Some(
                            crate::symbols::resident::PositionLookup::Live {
                                references,
                                mut warnings,
                            },
                        ))) => {
                            warnings.push(
                                "key-less live answer from the resident rust-analyzer — the \
                                 batch index does not know this position; there is no \
                                 canonical symbol key to pass to a later call"
                                    .to_string(),
                            );
                            let impact = build_impact(
                                references,
                                None,
                                answer_warnings(warnings),
                                Some(crate::constants::RESIDENT_STATE_LIVE.to_string()),
                            );
                            let json =
                                serde_json::to_string(&impact).unwrap_or_else(|_| "{}".to_string());
                            return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
                        }
                        ImpactLookupOutcome::Done(Ok(Some(
                            crate::symbols::resident::PositionLookup::Busy,
                        ))) => {
                            let busy = crate::symbols::SymbolLookupBusy {
                                busy: true,
                                state: "the resident rust-analyzer is still indexing".to_string(),
                                waited_ms: 0,
                                advice: format!(
                                    "retry the same call in ~{}s; the resident answers once \
                                     its initial load finishes",
                                    budget_secs.max(1)
                                ),
                                retry_after_seconds: budget_secs.max(1),
                            };
                            let json = serde_json::to_string(&busy)
                                .unwrap_or_else(|_| "{\"busy\":true}".to_string());
                            return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
                        }
                        // No resident part (layer off, nothing loaded, or a
                        // not-current view): the stored miss wording below
                        // is the honest answer.
                        ImpactLookupOutcome::Done(Ok(None)) => {}
                        ImpactLookupOutcome::Done(Err(e)) => {
                            let failure = crate::symbols::SymbolLookupFailure::classify(
                                format!("{e:#}"),
                                indexer.index_age(&db_path),
                            );
                            let json = serde_json::to_string(&failure)
                                .unwrap_or_else(|_| failure.error.clone());
                            return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
                        }
                        ImpactLookupOutcome::Busy { state, waited_ms } => {
                            let busy = crate::symbols::SymbolLookupBusy {
                                busy: true,
                                state,
                                waited_ms,
                                advice: format!(
                                    "retry the same call in ~{}s; the lookup keeps running in \
                                     the background",
                                    budget_secs.max(1)
                                ),
                                retry_after_seconds: budget_secs.max(1),
                            };
                            let json = serde_json::to_string(&busy)
                                .unwrap_or_else(|_| "{\"busy\":true}".to_string());
                            return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
                        }
                    }
                }
                // Warnings ride on EVERY answer shape — the failure must
                // not advise an action that is already running (heal) or
                // hide that the index is known-incomplete.
                let mut failure_warnings = answer_warnings(Vec::new());
                failure_warnings.extend(heal_warning.iter().cloned());
                let failure = crate::symbols::SymbolLookupFailure {
                    error: format!(
                        "no indexed symbol at {} in the {} index",
                        echo, language_for_lookup
                    ),
                    class: crate::symbols::SymbolLookupFailureClass::Failed,
                    hint_for_agent: "Position lines are 1-based (editor lines). If the line came from `find` on an index that has not been reindexed since the 1-based chunk-line fix, it may be off by one — reindex the repo, or resolve by `symbol_name` and pass `symbol_key` from the candidates instead.".to_string(),
                    warnings: failure_warnings,
                };
                let json =
                    serde_json::to_string(&failure).unwrap_or_else(|_| failure.error.clone());
                return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
            }
            Ok(crate::symbols::KeyMatch::Resolved(canonical)) => canonical,
        };

        // Background continuation: consult the tracker before starting a
        // (potentially cold, minutes-long) lookup. A retry of an overran
        // lookup observes progress or the warm result instead of racing a
        // second identical helper subprocess against the cold cache.
        let tracker_key: find_impact_tracker::LookupKey = (db_path.clone(), what.clone());
        match find_impact_tracker::IMPACT_LOOKUP_TRACKER.check(&tracker_key) {
            Some(find_impact_tracker::TrackedStatus::Running { elapsed_ms }) => {
                tracing::info!(
                    "find_impact retry: lookup still running ({}ms elapsed): {}",
                    elapsed_ms,
                    busy_state
                );
                let busy = crate::symbols::SymbolLookupBusy {
                    busy: true,
                    state: busy_state.clone(),
                    waited_ms: elapsed_ms,
                    advice: format!(
                        "still running ({}s elapsed); retry the same call in ~{}s",
                        elapsed_ms / 1000,
                        budget_secs.max(1)
                    ),
                    retry_after_seconds: budget_secs.max(1),
                };
                let json =
                    serde_json::to_string(&busy).unwrap_or_else(|_| "{\"busy\":true}".to_string());
                return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
            }
            Some(find_impact_tracker::TrackedStatus::Done(Ok(references))) => {
                tracing::info!(
                    "find_impact retry: serving warm result ({} references) from the finished background lookup: {}",
                    references.len(),
                    busy_state
                );
                // The warm retry must carry the same honesty as a fresh
                // answer: read the persisted warnings for this key.
                let warnings = indexer.lookup_warnings(&db_path, &canonical);
                let impact = build_impact(
                    references,
                    Some(canonical.clone()),
                    answer_warnings(warnings),
                    None,
                );
                let json = serde_json::to_string(&impact).unwrap_or_else(|_| "{}".to_string());
                return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
            }
            Some(find_impact_tracker::TrackedStatus::Done(Err(chain))) => {
                // Same classification as a fresh failure: the tracked chain
                // is already `{:#}`-rendered, the index age decides the class.
                let failure = crate::symbols::SymbolLookupFailure::classify(
                    chain,
                    indexer.index_age(&db_path),
                );
                let json =
                    serde_json::to_string(&failure).unwrap_or_else(|_| failure.error.clone());
                return Ok(CallToolResult::success(vec![ContentBlock::text(json)]));
            }
            None => {}
        }

        let registry_for_lookup = self.symbol_registry.clone();
        let db_path_for_lookup = db_path.clone();
        let canonical_for_lookup = canonical.clone();
        let lookup_entry = find_impact_tracker::IMPACT_LOOKUP_TRACKER.register(tracker_key.clone());
        let lookup_entry_in_task = lookup_entry;
        let lookup = async move {
            tokio::task::spawn_blocking(move || {
                let indexer = registry_for_lookup
                    .get(&language_for_lookup)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "symbol indexer for '{}' disappeared mid-request",
                            language_for_lookup
                        )
                    })?;
                let result =
                    indexer.find_references_for_key(&db_path_for_lookup, &canonical_for_lookup);
                // Record INSIDE the blocking task: the handler's awaiting
                // future is dropped at budget overrun, but this detached
                // task survives and the recorded outcome is what the hinted
                // retry observes. (`anyhow::Error` is not `Clone`, so the
                // failure side is recorded as its rendered `{:#}` chain.)
                let recorded = result.as_ref().map_err(|e| format!("{e:#}")).cloned();
                lookup_entry_in_task.finish(recorded);
                result
            })
            .await
            .map_err(|e| anyhow::anyhow!("symbol lookup task failed: {e:#}"))?
        };

        match find_impact_with_budget(budget_secs, busy_state, lookup).await {
            ImpactLookupOutcome::Done(Ok(references)) => {
                // Completed within the budget: nothing is in flight, so a
                // later lookup must consult the real cache, not the tracker.
                find_impact_tracker::IMPACT_LOOKUP_TRACKER.remove(&tracker_key);
                // Surface what the lookup survived: a partial answer must
                // say so in its own payload, not only in a log line.
                let warnings = indexer.lookup_warnings(&db_path, &canonical);
                let impact =
                    build_impact(references, Some(canonical), answer_warnings(warnings), None);
                let json = serde_json::to_string(&impact).unwrap_or_else(|_| "{}".to_string());
                Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
            }
            ImpactLookupOutcome::Done(Err(e)) => {
                find_impact_tracker::IMPACT_LOOKUP_TRACKER.remove(&tracker_key);
                // Typed failure envelope (busy/stale/failed must stay
                // machine-branchable; the index age decides stale vs failed).
                let failure = crate::symbols::SymbolLookupFailure::classify(
                    format!("{e:#}"),
                    indexer.index_age(&db_path),
                );
                let json =
                    serde_json::to_string(&failure).unwrap_or_else(|_| failure.error.clone());
                Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
            }
            ImpactLookupOutcome::Busy { state, waited_ms } => {
                tracing::warn!(
                    "find_impact budget overrun after {}ms (budget {}s): {} — answering busy, lookup continues in background",
                    waited_ms,
                    budget_secs,
                    state
                );
                let busy = crate::symbols::SymbolLookupBusy {
                    busy: true,
                    state,
                    waited_ms,
                    advice: format!(
                        "retry the same call in ~{}s; the lookup keeps running in the background and the retry is served from cache once it completes",
                        budget_secs.max(1)
                    ),
                    retry_after_seconds: budget_secs.max(1),
                };
                let json =
                    serde_json::to_string(&busy).unwrap_or_else(|_| "{\"busy\":true}".to_string());
                Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
            }
        }
    }
}

#[cfg(test)]
#[path = "find_impact_tests.rs"]
pub(crate) mod find_impact_tests;

// `#[path]` is load-bearing: a plain `mod` from find_impact.rs would resolve
// under src/mcp/find_impact/, and the file stays at src/mcp/.
#[path = "find_impact_tracker.rs"]
mod find_impact_tracker;
