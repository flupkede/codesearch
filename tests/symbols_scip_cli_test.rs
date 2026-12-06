//! Integration tests for the Rust + Python symbol indexing pipeline
//! (`scip_cli.rs` adapters).
//!
//! Mirrors `symbols_typescript_test.rs`: non-gated tests exercise the LMDB
//! round-trip, applicability and helper-detection paths without requiring
//! the actual helpers. The full pipeline test (subprocess → protobuf →
//! LMDB → query) is gated behind the `rust_helper_integration` cargo
//! feature AND requires `rust-analyzer` to be resolvable (via
//! `CODESEARCH_SCIP_RUST_ANALYZER` or on `$PATH`); the Python twin is
//! gated behind `python_helper_integration` + `scip-python`.
mod common;

use std::path::PathBuf;

use codesearch::symbols::scip_cli::ScipCliIndexer;
use codesearch::symbols::{ImpactQuery, KeyMatch, RebuildScope, SymbolIndexer};
use tempfile::TempDir;

#[test]
fn test_indexer_returns_empty_when_db_missing() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let db_path = temp_dir.path().join("test-db");
    std::fs::create_dir_all(&db_path).expect("Failed to create db dir");

    let indexer = ScipCliIndexer::rust();

    // Don't assert unavailability — just exercise the empty-DB path: no
    // panic, and resolve against no data answers NotFound (or an LMDB
    // contention Err), never stale data.
    let _ = indexer.index_age(&db_path);
    match indexer.resolve_query(&db_path, &ImpactQuery::Name("add".into())) {
        Ok(key) => assert_eq!(
            key,
            KeyMatch::NotFound,
            "Should not resolve when no SCIP data exists, got {key:?}"
        ),
        Err(e) => {
            eprintln!("Note: resolve_query returned Err (LMDB lock contention?): {e:#}");
        }
    }
}

#[test]
fn test_applies_to_requires_root_project_marker() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let rust = ScipCliIndexer::rust();
    let python = ScipCliIndexer::python();

    // No project marker present -> neither applies.
    assert!(!rust.applies_to(temp_dir.path()));
    assert!(!python.applies_to(temp_dir.path()));

    // A root Cargo.toml applies Rust only.
    std::fs::write(temp_dir.path().join("Cargo.toml"), "[package]\n").unwrap();
    assert!(rust.applies_to(temp_dir.path()));
    assert!(!python.applies_to(temp_dir.path()));

    // A root pyproject.toml applies Python only.
    let py_dir = TempDir::new().unwrap();
    std::fs::write(py_dir.path().join("pyproject.toml"), "").unwrap();
    assert!(python.applies_to(py_dir.path()));
    assert!(!rust.applies_to(py_dir.path()));
}

#[test]
fn test_fixture_directory_shape() {
    // Sanity check the fixture used by the gated integration test below:
    // `Calculator::add` with a call-site in main.rs, plus a free `add`.
    let fixture_root =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/small_rust_project");
    assert!(fixture_root.join("Cargo.toml").is_file());
    assert!(fixture_root.join("src/lib.rs").is_file());
    assert!(fixture_root.join("src/main.rs").is_file());
}

// ── Integration test (requires rust-analyzer) ────────────────────────

/// Full pipeline integration test: `rust-analyzer scip` subprocess → SCIP
/// protobuf → LMDB → query, verifying that `resolve_query()` +
/// `find_references_for_key()` return the definition and call-sites of a
/// Rust symbol across multiple files.
///
/// Requires the `rust_helper_integration` feature flag AND either:
/// - `CODESEARCH_SCIP_RUST_ANALYZER` env var pointing to a
///   `rust-analyzer` binary, or
/// - `rust-analyzer` resolvable on `$PATH`.
#[test]
#[cfg_attr(not(feature = "rust_helper_integration"), ignore)]
fn test_rust_pipeline_small_rust_project_roundtrip() {
    let fixture_root =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/small_rust_project");
    assert!(
        fixture_root.join("Cargo.toml").exists(),
        "Fixture not found at {}",
        fixture_root.display()
    );

    let indexer = ScipCliIndexer::rust();
    assert!(
        indexer.is_available(),
        "rust-analyzer not resolvable (no CODESEARCH_SCIP_RUST_ANALYZER and not on PATH)"
    );
    assert!(
        indexer.applies_to(&fixture_root),
        "Fixture should be recognized as a Rust project (root Cargo.toml)"
    );

    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path();

    let summary = indexer
        .rebuild(&fixture_root, db_path, RebuildScope::Full)
        .expect("rebuild failed");
    assert!(
        summary.symbols_indexed > 0,
        "No symbols indexed from small_rust_project fixture"
    );

    // `add` is defined twice in this fixture (the free function in
    // main.rs and the method on Calculator); std's `Add::add` shares the
    // simple name via the `+` operator in main.rs. A name lookup must
    // come back ambiguous, never a silent pick.
    let resolved = indexer
        .resolve_query(db_path, &ImpactQuery::Name("add".into()))
        .expect("fuzzy resolution failed");
    let candidates = match resolved {
        KeyMatch::Ambiguous(keys) => keys,
        other => panic!("ambiguous 'add' expected, got {other:?}"),
    };
    let own: Vec<&String> = candidates
        .iter()
        .filter(|k| k.contains("test-project"))
        .collect();
    assert_eq!(
        own.len(),
        2,
        "both fixture `add` definitions listed: {candidates:?}"
    );
    assert!(
        candidates.iter().all(|k| k.starts_with("rust-analyzer ")),
        "every candidate is a rust-analyzer key: {candidates:?}"
    );

    // Each resolved key answers with its own references.
    for key in &own {
        let refs = indexer
            .find_references_for_key(db_path, key)
            .expect("find_references_for_key failed");
        assert!(
            !refs.is_empty(),
            "the resolved key must have references: {key}"
        );
        assert!(
            refs.iter().any(|r| r.kind == "definition"),
            "the definition site is stored: {key}"
        );
    }

    // A position lookup at the free `add` definition in main.rs resolves.
    let main_src =
        std::fs::read_to_string(fixture_root.join("src/main.rs")).expect("fixture source");
    let add_line = main_src
        .lines()
        .position(|l| l.starts_with("fn add("))
        .expect("fixture has a free `add` fn")
        + 1;
    let resolved = indexer
        .resolve_query(
            db_path,
            &ImpactQuery::Position {
                file: PathBuf::from("src/main.rs"),
                line: add_line as u32,
            },
        )
        .expect("position resolution failed");
    // The signature line also carries the parameters' `local N` symbols,
    // so one candidate or an ambiguity that includes the free `add` both
    // prove the position indexed; a miss would not.
    let hits = match &resolved {
        KeyMatch::Resolved(k) => candidates.contains(k) as usize,
        KeyMatch::Ambiguous(keys) => keys.iter().filter(|k| candidates.contains(k)).count(),
        KeyMatch::NotFound => 0,
    };
    assert!(
        hits >= 1,
        "the position at the free `add` must resolve to it among its candidates, got {resolved:?}"
    );
}

// ── Integration test (requires scip-python) ──────────────────────────

/// Same pipeline for Python: `scip-python index` subprocess → SCIP
/// protobuf → LMDB → query. Requires the `python_helper_integration`
/// feature flag AND `scip-python` resolvable (env override or `$PATH`).
/// No Python fixture ships with the repo yet — the test synthesizes a
/// minimal project on the fly.
#[test]
#[cfg_attr(not(feature = "python_helper_integration"), ignore)]
fn test_python_pipeline_synthesized_project_roundtrip() {
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(
        fixture.path().join("pyproject.toml"),
        "[project]\nname = \"probe\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        fixture.path().join("probe.py"),
        "def greet(name: str) -> str:\n    return f\"Hello, {name}!\"\n\nmessage = greet(\"World\")\n",
    )
    .unwrap();

    let indexer = ScipCliIndexer::python();
    assert!(
        indexer.is_available(),
        "scip-python not resolvable (no CODESEARCH_SCIP_PYTHON and not on PATH)"
    );
    assert!(indexer.applies_to(fixture.path()));

    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path();
    let summary = indexer
        .rebuild(fixture.path(), db_path, RebuildScope::Full)
        .expect("rebuild failed");
    assert!(
        summary.symbols_indexed > 0,
        "No symbols indexed from the synthesized Python project"
    );

    let resolved = indexer
        .resolve_query(db_path, &ImpactQuery::Name("greet".into()))
        .expect("fuzzy resolution failed");
    let canonical = match resolved {
        KeyMatch::Resolved(k) => k,
        other => panic!("'greet' should resolve uniquely, got {other:?}"),
    };
    assert!(
        canonical.starts_with("scip-python "),
        "the resolved key is a scip-python key: {canonical}"
    );
    let refs = indexer
        .find_references_for_key(db_path, &canonical)
        .expect("find_references_for_key failed");
    assert!(
        refs.iter().any(|r| r.kind == "definition"),
        "the definition site is stored: {canonical}"
    );
}
