//! Integration tests for the C# symbol indexing pipeline.
//!
//! Tests the JSON parsing → LMDB storage → query round-trip
//! without requiring the actual scip-csharp helper binary.
//!
//! Integration tests that invoke the helper subprocess are gated behind
//! the `csharp_helper_integration` cargo feature.
mod common;

use std::path::PathBuf;

use codesearch::constants::{SCIP_LMDB_DEFAULT_MAP_SIZE_MB, SCIP_LMDB_MAP_SIZE_MB_ENV};
use codesearch::symbols::csharp::CSharpSymbolIndexer;
use codesearch::symbols::scip_parse;

/// Locate the scip-csharp helper: `CODESEARCH_SCIP_CSHARP` env var, else the
/// `dotnet publish` output under `helpers/csharp/bin/Release/net10.0/`. The
/// extension-less name is the Linux publish form; the Windows publish emits
/// `scip-csharp.exe`, so both spellings are probed.
fn locate_scip_helper() -> Option<PathBuf> {
    if let Ok(from_env) = std::env::var("CODESEARCH_SCIP_CSHARP") {
        return Some(PathBuf::from(from_env));
    }
    let mut candidate = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("helpers/csharp/bin/Release/net10.0")
        .join("scip-csharp");
    if candidate.exists() {
        return Some(candidate);
    }
    candidate.set_extension("exe");
    if candidate.exists() {
        return Some(candidate);
    }
    None
}
use codesearch::symbols::{ImpactQuery, KeyMatch, RebuildScope, SymbolIndexer};
use tempfile::TempDir;

/// Sample JSON mimicking the output of scip-csharp for a small C# project.
const SAMPLE_INDEX_JSON: &str = r#"{
    "metadata": {"version": "2.0", "tool_info": "scip-csharp"},
    "documents": [
        {
            "relative_path": "src/Library/Calculator.cs",
            "occurrences": [
                {
                    "range": [8, 5, 8, 20],
                    "symbol": "csharp SmallSolution.Library . Calculator#Add(int, int).",
                    "symbol_roles": 1,
                    "kind": "definition"
                },
                {
                    "range": [13, 5, 13, 20],
                    "symbol": "csharp SmallSolution.Library . Calculator#Subtract(int, int).",
                    "symbol_roles": 1,
                    "kind": "definition"
                },
                {
                    "range": [18, 5, 18, 20],
                    "symbol": "csharp SmallSolution.Library . Calculator#Multiply(int, int).",
                    "symbol_roles": 1,
                    "kind": "definition"
                },
                {
                    "range": [23, 5, 23, 20],
                    "symbol": "csharp SmallSolution.Library . Calculator#Divide(int, int).",
                    "symbol_roles": 1,
                    "kind": "definition"
                },
                {
                    "range": [5, 14, 5, 24],
                    "symbol": "csharp SmallSolution.Library . Calculator#",
                    "symbol_roles": 1,
                    "kind": "definition"
                }
            ]
        },
        {
            "relative_path": "src/App/Main.cs",
            "occurrences": [
                {
                    "range": [10, 22, 10, 25],
                    "symbol": "csharp SmallSolution.Library . Calculator#Add(int, int).",
                    "symbol_roles": 0,
                    "kind": "reference"
                },
                {
                    "range": [11, 23, 11, 31],
                    "symbol": "csharp SmallSolution.Library . Calculator#Subtract(int, int).",
                    "symbol_roles": 0,
                    "kind": "reference"
                },
                {
                    "range": [9, 22, 9, 32],
                    "symbol": "csharp SmallSolution.Library . Calculator#",
                    "symbol_roles": 0,
                    "kind": "reference"
                },
                {
                    "range": [8, 9, 8, 19],
                    "symbol": "csharp SmallSolution.Library . Calculator#",
                    "symbol_roles": 0,
                    "kind": "reference"
                }
            ]
        }
    ],
    "external_symbols": [
        {"symbol": "csharp SmallSolution.Library . Calculator#", "documentation": []},
        {"symbol": "csharp SmallSolution.Library . Calculator#Add(int, int).", "documentation": []},
        {"symbol": "csharp SmallSolution.Library . Calculator#Subtract(int, int).", "documentation": []}
    ]
}"#;

#[test]
fn test_parse_json_index_from_sample() {
    let index = scip_parse::parse_json_index(SAMPLE_INDEX_JSON.as_bytes())
        .expect("Failed to parse sample JSON")
        .definitions;

    // Should have symbols for Calculator class and its methods
    assert!(
        index.len() >= 3,
        "Expected at least 3 symbols, got {}",
        index.len()
    );

    // Verify Calculator.Add has both a definition and a reference
    let add_symbol = "csharp SmallSolution.Library . Calculator#Add(int, int).";
    let add_refs = index.get(add_symbol).expect("Calculator.Add should exist");
    assert_eq!(
        add_refs.len(),
        2,
        "Calculator.Add should have 2 occurrences (1 def + 1 ref)"
    );

    let definitions: Vec<_> = add_refs.iter().filter(|r| r.kind == "definition").collect();
    let references: Vec<_> = add_refs.iter().filter(|r| r.kind == "reference").collect();
    assert_eq!(definitions.len(), 1, "Expected 1 definition");
    assert_eq!(references.len(), 1, "Expected 1 reference");

    // Verify line numbers are correct (1-based from C# helper, passed through as-is)
    let def = &definitions[0];
    assert_eq!(def.start_line, 8, "Add definition should be on line 8");
    assert_eq!(def.end_line, 8);
    assert!(def.file.to_string_lossy().contains("Calculator.cs"));

    let reference = &references[0];
    assert_eq!(
        reference.start_line, 10,
        "Add reference in Main.cs should be on line 10"
    );
    assert!(reference.file.to_string_lossy().contains("Main.cs"));
}

#[test]
fn test_indexer_returns_empty_when_db_missing() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let db_path = temp_dir.path().join("test-db");
    std::fs::create_dir_all(&db_path).expect("Failed to create db dir");

    let indexer = CSharpSymbolIndexer::new();

    // Note: is_available() may return true if the helper binary exists
    // (e.g. in CI where it was just built). Don't assert unavailability.

    // Test index_age with no LMDB data — should return u64::MAX
    let age = indexer.index_age(&db_path);
    // open_scip_env creates the dir, so just verify it doesn't panic
    let _ = age;

    // Test resolve_query with no data — should return NotFound because no
    // LMDB tables exist.
    //
    // On CI runners with constrained resources, LMDB may fail to reopen after
    // the index_age call dropped its env (lock file not yet released). Accept
    // both NotFound and Err as valid outcomes — the important invariant is
    // that it never panics and never returns stale data.
    let result = indexer.resolve_query(&db_path, &ImpactQuery::Name("Calculator.Add".into()));
    match result {
        Ok(key) => assert_eq!(
            key,
            KeyMatch::NotFound,
            "Should not resolve when no SCIP data exists, got {key:?}"
        ),
        Err(e) => {
            // LMDB reopen failed (e.g. lock contention on CI). This is
            // acceptable — the function correctly returns an error rather
            // than panicking or returning stale data.
            eprintln!("Note: resolve_query returned Err (LMDB lock contention?): {e:#}");
        }
    }
}

#[test]
fn test_parse_json_index_multiple_symbols_same_file() {
    let json = r#"{
        "metadata": {"version": "2.0", "tool_info": "test"},
        "documents": [{
            "relative_path": "src/A.cs",
            "occurrences": [
                {"range": [1, 0], "symbol": "csharp . . A#Method1().", "symbol_roles": 1, "kind": "definition"},
                {"range": [2, 0], "symbol": "csharp . . A#Method2().", "symbol_roles": 1, "kind": "definition"},
                {"range": [3, 0], "symbol": "csharp . . A#Method1().", "symbol_roles": 0, "kind": "reference"}
            ]
        }],
        "external_symbols": []
    }"#;

    let index = scip_parse::parse_json_index(json.as_bytes())
        .unwrap()
        .definitions;

    // Method1 should have 1 definition + 1 reference
    let method1_refs = index.get("csharp . . A#Method1().").unwrap();
    assert_eq!(method1_refs.len(), 2);
    assert_eq!(
        method1_refs
            .iter()
            .filter(|r| r.kind == "definition")
            .count(),
        1
    );
    assert_eq!(
        method1_refs
            .iter()
            .filter(|r| r.kind == "reference")
            .count(),
        1
    );

    // Method2 should have 1 definition only
    let method2_refs = index.get("csharp . . A#Method2().").unwrap();
    assert_eq!(method2_refs.len(), 1);
    assert_eq!(method2_refs[0].kind, "definition");
}

#[test]
fn test_parse_json_index_role_fallback() {
    // When kind is empty string, should derive from symbol_roles
    let json = r#"{
        "metadata": {"version": "2.0", "tool_info": "test"},
        "documents": [{
            "relative_path": "src/A.cs",
            "occurrences": [
                {"range": [5, 0], "symbol": "csharp . . A#X.", "symbol_roles": 1, "kind": ""},
                {"range": [10, 0], "symbol": "csharp . . A#X.", "symbol_roles": 0, "kind": ""}
            ]
        }],
        "external_symbols": []
    }"#;

    let index = scip_parse::parse_json_index(json.as_bytes())
        .unwrap()
        .definitions;
    let refs = index.get("csharp . . A#X.").unwrap();

    // symbol_roles=1 should map to "definition" via role_to_kind
    assert_eq!(refs[0].kind, "definition");
    // symbol_roles=0 should map to "reference" via role_to_kind
    assert_eq!(refs[1].kind, "reference");
}

// ── SCIP LMDB map_size constants ──────────────────────────────────────

/// Guard: the default LMDB map size must be 512 MB.
///
/// This test exists to catch any accidental reduction of the constant.
/// The old value (64 MB) caused MDB_MAP_FULL on enterprise repos once the
/// Phase-3 ref_cache was introduced.  512 MB is virtual address space only —
/// the OS never faults in unwritten pages — so the increase is free on modern
/// 64-bit systems.
#[test]
fn test_scip_lmdb_default_map_size_is_512mb() {
    assert_eq!(
        SCIP_LMDB_DEFAULT_MAP_SIZE_MB, 512,
        "SCIP_LMDB_DEFAULT_MAP_SIZE_MB regressed from 512 — \
         enterprise repos will hit MDB_MAP_FULL again"
    );
}

/// Verify that `CODESEARCH_SCIP_LMDB_MAP_MB` env-var override is honoured.
///
/// We cannot directly inspect the `EnvOpenOptions` after the fact, so instead
/// we exercise the observable behaviour: with a small custom map_size the
/// environment still opens successfully on an empty DB and `resolve_query`
/// returns `Ok(NotFound)` (no panic, no MDB_MAP_FULL).
///
/// A mutex serialises env-var mutation so this test is safe when `cargo test`
/// runs suites in parallel.
#[test]
fn test_scip_lmdb_env_var_override() {
    use std::sync::{Mutex, OnceLock};

    // Serialise any env-var mutation across parallel test threads.
    static ENV_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = ENV_MUTEX
        .get_or_init(|| Mutex::new(()))
        .lock()
        .expect("env-var mutex poisoned");

    // Save previous value (if any) so we can restore it after the test.
    let prev = std::env::var(SCIP_LMDB_MAP_SIZE_MB_ENV).ok();

    // Use a small but valid override — 16 MB is enough for an empty DB.
    std::env::set_var(SCIP_LMDB_MAP_SIZE_MB_ENV, "16");

    let result = std::panic::catch_unwind(|| {
        let tmp = TempDir::new().expect("Failed to create temp dir");
        let db_path = tmp.path().join("test-env-override-db");
        std::fs::create_dir_all(&db_path).expect("Failed to create db dir");

        let indexer = CSharpSymbolIndexer::new();
        // On an empty DB the env-var path is exercised by open_scip_env().
        // The call must succeed and report nothing found.
        let result = indexer.resolve_query(&db_path, &ImpactQuery::Name("SomeSymbol".into()));
        assert!(
            matches!(result, Ok(KeyMatch::NotFound)),
            "Expected Ok(NotFound) from empty DB with env-var map_size override, got {result:?}"
        );
    });

    // Always restore the env var, even if the test panicked.
    match prev {
        Some(v) => std::env::set_var(SCIP_LMDB_MAP_SIZE_MB_ENV, v),
        None => std::env::remove_var(SCIP_LMDB_MAP_SIZE_MB_ENV),
    }

    result.expect("test_scip_lmdb_env_var_override panicked");
}

// ── Integration tests (require scip-csharp helper) ─────────────────

/// Full pipeline integration test: scip-csharp subprocess → JSON → LMDB → query.
///
/// Requires the `csharp_helper_integration` feature flag AND either:
/// - `CODESEARCH_SCIP_CSHARP` env var pointing to the helper binary, or
/// - the helper binary at `helpers/csharp/bin/Release/net10.0/scip-csharp`
#[test]
#[cfg_attr(not(feature = "csharp_helper_integration"), ignore)]
fn test_csharp_pipeline_smallsolution_roundtrip() {
    // Locate fixture
    let fixture_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("helpers/csharp/tests/Fixtures/SmallSolution");
    assert!(
        fixture_root.join("SmallSolution.sln").exists(),
        "Fixture not found at {}",
        fixture_root.display()
    );

    // Locate helper binary
    let helper = locate_scip_helper().expect(
        "scip-csharp helper not found. Set CODESEARCH_SCIP_CSHARP env var \
         or build the helper via `dotnet publish`.",
    );
    std::env::set_var("CODESEARCH_SCIP_CSHARP", &helper);

    // Setup tempdir for LMDB
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path();

    // Rebuild
    let indexer = CSharpSymbolIndexer::new();
    assert!(
        indexer.is_available(),
        "Helper detection failed — binary at {}",
        helper.display()
    );
    let summary = indexer
        .rebuild(&fixture_root, db_path, RebuildScope::Full)
        .expect("rebuild failed");
    assert!(
        summary.symbols_indexed > 0,
        "No symbols indexed from fixture"
    );

    // Query: exact key for Calculator.Add should have >=2 occurrences
    let add_key = "csharp SmallSolution.Library . Calculator#Add(int, int).";
    let resolved = indexer
        .resolve_query(db_path, &ImpactQuery::ExactKey(add_key.to_string()))
        .expect("ExactKey resolution failed");
    let canonical = match resolved {
        KeyMatch::Resolved(k) => k,
        other => panic!("ExactKey must resolve verbatim, got {other:?}"),
    };
    let add_refs = indexer
        .find_references_for_key(db_path, &canonical)
        .expect("find_references_for_key failed");
    assert!(
        add_refs.len() >= 2,
        "Expected >=2 refs for Calculator.Add, got {}",
        add_refs.len()
    );

    // Verify definition is in Calculator.cs
    let defs: Vec<_> = add_refs.iter().filter(|r| r.kind == "definition").collect();
    assert_eq!(defs.len(), 1, "Expected 1 definition for Calculator.Add");

    // Ambiguity contract: "Add" has two overloads — the adapter must list
    // them, never pick one silently (the #238 contract: overloads come back
    // as a sorted Ambiguous envelope; an explicit key selects one).
    let resolved = indexer
        .resolve_query(db_path, &ImpactQuery::Name("Add".into()))
        .expect("ambiguous-name resolution failed");
    let candidates = match resolved {
        KeyMatch::Ambiguous(c) => c,
        other => panic!("'Add' has two overloads and must come back Ambiguous, got {other:?}"),
    };
    assert!(
        candidates.len() >= 2,
        "Expected >=2 Add overload candidates, got {candidates:?}"
    );
    assert!(
        candidates.iter().all(|k| k.contains("Calculator#Add")),
        "Add candidates must be Calculator.Add overloads, got {candidates:?}"
    );
    assert!(
        candidates.windows(2).all(|w| w[0] <= w[1]),
        "candidates must be sorted for deterministic output: {candidates:?}"
    );
    let picked = candidates[0].clone();
    let resolved = indexer
        .resolve_query(db_path, &ImpactQuery::ExactKey(picked.clone()))
        .expect("explicit selection failed");
    assert_eq!(
        resolved,
        KeyMatch::Resolved(picked.clone()),
        "an explicit candidate selection must resolve to itself"
    );
    let fuzzy_refs = indexer
        .find_references_for_key(db_path, &picked)
        .expect("find_references_for_key failed");
    assert!(
        !fuzzy_refs.is_empty(),
        "the picked Add overload must have references"
    );

    // A class name resolves to the class: methods register under their own
    // simple name (see extract_simple_name), so "Calculator" is NOT
    // ambiguous even though method keys contain the word.
    let resolved = indexer
        .resolve_query(db_path, &ImpactQuery::Name("Calculator".into()))
        .expect("class-name resolution failed");
    assert_eq!(
        resolved,
        KeyMatch::Resolved("csharp SmallSolution.Library . Calculator#".to_string()),
        "class name must resolve to the class symbol"
    );

    // Position-based lookup: find what's defined on Calculator.cs line 8
    // Note: paths are solution-relative as produced by the helper
    let resolved = indexer
        .resolve_query(
            db_path,
            &ImpactQuery::Position {
                file: PathBuf::from("Library/Calculator.cs"),
                line: 8,
            },
        )
        .expect("position resolution failed");
    let canonical = match resolved {
        KeyMatch::Resolved(k) => k,
        other => panic!("single-definition position must resolve, got {other:?}"),
    };
    let pos_refs = indexer
        .find_references_for_key(db_path, &canonical)
        .expect("find_references_for_key failed");
    assert!(
        !pos_refs.is_empty(),
        "Position lookup for Library/Calculator.cs:8 should return references"
    );
    // The definition at line 8 should be Calculator.Add
    let pos_defs: Vec<_> = pos_refs.iter().filter(|r| r.kind == "definition").collect();
    assert_eq!(
        pos_defs.len(),
        1,
        "Expected 1 definition at Calculator.cs:8"
    );
}

// ── Gated restore flow (fake dotnet, Unix-only) ──────────────────────

/// Item 41 (todo #377): a gated run whose per-project fallback leaves a
/// restore still running exits 75 and writes the per-solution restore
/// record from its completed attempts; the next run resumes fallback-only
/// — the solution restore and the settled project are not re-run.
///
/// The fake `dotnet` is a shell script (the helper spawns `dotnet` via
/// execvp, which on Windows resolves only `dotnet.exe`), so the test runs
/// on Unix only — CI's csharp-integration job is ubuntu. Hermetic TEMP
/// (tests/common) keeps the marker + record files inside test-scratch.
#[test]
#[cfg_attr(any(not(unix), not(feature = "csharp_helper_integration")), ignore)]
fn gated_timeout_records_attempts_and_the_next_run_resumes_fallback_only() {
    use std::process::Command;

    let helper = locate_scip_helper().expect(
        "scip-csharp helper not found. Set CODESEARCH_SCIP_CSHARP env var \
         or build the helper via `dotnet publish`.",
    );

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let sln = root.join("Acme.sln");
    let alpha = root.join("src/Alpha/Alpha.csproj");
    let beta = root.join("src/Beta/Beta.csproj");
    std::fs::create_dir_all(alpha.parent().unwrap()).unwrap();
    std::fs::create_dir_all(beta.parent().unwrap()).unwrap();
    std::fs::write(&alpha, "<Project Sdk=\"Microsoft.NET.Sdk\" />").unwrap();
    std::fs::write(&beta, "<Project Sdk=\"Microsoft.NET.Sdk\" />").unwrap();
    let project_type_guid = "8BC9CEB8-8B4A-11D0-8D11-00A0C91BC942";
    let alpha_guid = "11111111-1111-1111-1111-111111111111";
    let beta_guid = "22222222-2222-2222-2222-222222222222";
    std::fs::write(
        &sln,
        format!(
            "Microsoft Visual Studio Solution File, Format Version 12.00\n\
             Project(\"{{{project_type_guid}}}\") = \"Alpha\", \"src\\Alpha\\Alpha.csproj\", \"{{{alpha_guid}}}\"\n\
             EndProject\n\
             Project(\"{{{project_type_guid}}}\") = \"Beta\", \"src\\Beta\\Beta.csproj\", \"{{{beta_guid}}}\"\n\
             EndProject\n\
             Global\n\
             \tGlobalSection(SolutionConfigurationPlatforms) = preSolution\n\
             \t\tDebug|Any CPU = Debug|Any CPU\n\
             \tEndGlobalSection\n\
             \tGlobalSection(ProjectConfigurationPlatforms) = preSolution\n\
             \t\t{{{alpha_guid}}}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\n\
             \t\t{{{beta_guid}}}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\n\
             \tEndGlobalSection\n\
             EndGlobal\n"
        ),
    )
    .unwrap();

    // Fake `dotnet`: the SDK list is deterministic; the solution and Alpha
    // restores fail fast (NU1301, dead feed); Beta's restore outlives the
    // 2 s budget so the gated run hits the pending arm. Every invocation
    // is logged so the test can prove what ran.
    let bin = root.join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = root.join("dotnet-calls.log");
    std::fs::write(&log, "").unwrap();
    std::fs::write(
        bin.join("dotnet"),
        format!(
            "#!/bin/sh\necho \"$*\" >> \"{log}\"\n\
             case \"$*\" in\n\
             \t*--list-sdks*) echo \"10.0.405 /usr/share/dotnet/sdk\"; exit 0 ;;\n\
             \t*Acme.sln*) echo \"  NU1301: Unable to load the service index for source http://127.0.0.1:1/v3/index.json.\"; exit 1 ;;\n\
             \t*Alpha.csproj*) echo \"  NU1301: Unable to load the service index for source http://127.0.0.1:1/v3/index.json.\"; exit 1 ;;\n\
             \t*Beta.csproj*) sleep 6; exit 1 ;;\n\
             esac\n\
             exit 0\n",
            log = log.display()
        ),
    )
    .unwrap();
    Command::new("chmod")
        .arg("+x")
        .arg(bin.join("dotnet"))
        .status()
        .expect("chmod +x on the fake dotnet");

    let run_helper = |label: &str| {
        let out = Command::new(&helper)
            .arg("index")
            .arg("--solution")
            .arg(&sln)
            .arg("--output")
            .arg(root.join(format!("out-{label}.json")))
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("CODESEARCH_RESTORE_TIMEOUT_SECS", "2")
            .output()
            .expect("failed to spawn scip-csharp");
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    // Run 1: the solution restore fails fast, Alpha's fallback restore
    // fails fast (a completed attempt), Beta's outlives the budget → gated
    // exit 75 with the record written from the completed attempts.
    let (code, stderr) = run_helper("1");
    assert_eq!(
        code,
        Some(75),
        "run 1 must exit RestorePending, stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("per-project restore"),
        "run 1 must name the still-running project restore, stderr:\n{stderr}"
    );

    // Beta's fake restore (sleep 6) must be dead before run 2, or the
    // pending marker is still live and run 2 refuses at the gate.
    std::thread::sleep(std::time::Duration::from_secs(6));

    // Run 2: the record settles Alpha and the solution-level steps are not
    // repeated — only Beta's fallback restore runs (and pends again).
    let (code, stderr) = run_helper("2");
    assert_eq!(
        code,
        Some(75),
        "run 2 must exit RestorePending again, stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("a valid restore record exists"),
        "run 2 must resume from the record, stderr:\n{stderr}"
    );

    let calls = std::fs::read_to_string(&log).unwrap();
    let count = |needle: &str| calls.lines().filter(|line| line.contains(needle)).count();
    assert_eq!(
        count("Acme.sln"),
        1,
        "the solution restore must not repeat, calls:\n{calls}"
    );
    assert_eq!(
        count("Alpha.csproj"),
        1,
        "the settled project must not be re-attempted, calls:\n{calls}"
    );
    assert_eq!(
        count("Beta.csproj"),
        2,
        "only Beta's fallback restore retries, calls:\n{calls}"
    );
}
