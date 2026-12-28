//! `resolve_query` semantics for the generic SCIP-CLI adapters (Rust +
//! Python, hand-populated LMDB — no helper binary). Mirrors the TypeScript
//! fixture: two `add` "overloads" sharing a simple name, one unique `mul`,
//! plus the multi-language coexistence guarantees the scheme-namespaced
//! tables buy.

use std::path::PathBuf;

use super::*;
use crate::constants::SCIP_SCHEME_TYPESCRIPT;
use crate::lmdb_registry::open_named_db;
use crate::symbols::scip_parse::{serialize_keys_v1, serialize_refs, DefPosition, StoredReference};
use heed::types::{Bytes, Str};

/// Writes scip_symbols / scip_simple_names / scip_positions directly and
/// returns the three canonical keys it stored.
fn populate_ambiguity_fixture(db_path: &Path) -> (String, String, String) {
    let env = crate::symbols::get_shared_scip_env(db_path).expect("shared env");
    let mut wtxn = env.write_txn().expect("wtxn");

    let add1 = "rust-analyzer cargo probe 0.1.0 add().".to_string();
    let add2 = "rust-analyzer cargo probe 0.1.0 add(x: u32).".to_string();
    let mul = "rust-analyzer cargo probe 0.1.0 mul().".to_string();

    let symbols = open_named_db::<Str, Bytes>(&env, SCIP_DB_NAME)
        .unwrap()
        .unwrap();
    for key in [&add1, &add2, &mul] {
        let refs = serialize_refs(&[StoredReference {
            file: PathBuf::from("src/lib.rs"),
            start_line: 1,
            end_line: 1,
            kind: "definition".to_string(),
        }])
        .unwrap();
        symbols.put(&mut wtxn, key.as_str(), &refs).unwrap();
    }
    wtxn.commit().unwrap();

    let names = open_named_db::<Str, Bytes>(&env, SCIP_SIMPLE_NAMES_DB_NAME)
        .unwrap()
        .unwrap();
    let mut wtxn = env.write_txn().unwrap();
    let simple = crate::symbols::scip_parse::simple_name_key(SCIP_SCHEME_RUST, "add");
    let keys = serialize_keys_v1(&[add1.clone(), add2.clone()]).unwrap();
    names.put(&mut wtxn, simple.as_str(), &keys).unwrap();
    let simple = crate::symbols::scip_parse::simple_name_key(SCIP_SCHEME_RUST, "mul");
    let keys = serialize_keys_v1(std::slice::from_ref(&mul)).unwrap();
    names.put(&mut wtxn, simple.as_str(), &keys).unwrap();
    wtxn.commit().unwrap();

    let positions = open_named_db::<Str, Bytes>(&env, SCIP_POS_DB_NAME)
        .unwrap()
        .unwrap();
    let mut wtxn = env.write_txn().unwrap();
    for (line, key) in [(10u32, &add1), (10, &add2), (20, &mul)] {
        let pos_key = format!("src/lib.rs:{line}");
        let mut keys = match positions.get(&wtxn, pos_key.as_str()).unwrap() {
            Some(b) => crate::symbols::scip_parse::deserialize_keys_v1(b).unwrap(),
            None => Vec::new(),
        };
        keys.push(key.clone());
        let bytes = serialize_keys_v1(&keys).unwrap();
        positions.put(&mut wtxn, pos_key.as_str(), &bytes).unwrap();
    }
    wtxn.commit().unwrap();

    // Definition anchors (the stage-5 store): 0-based file/line/col per
    // symbol, the shape `definition_position` reads back.
    let defpos = open_named_db::<Str, Bytes>(&env, SCIP_DEF_POSITIONS_DB_NAME)
        .unwrap()
        .unwrap();
    let mut wtxn = env.write_txn().unwrap();
    for (key, line, col) in [(&add1, 9u32, 6u32), (&add2, 14, 6), (&mul, 20, 6)] {
        let bytes = crate::symbols::scip_parse::serialize_def_position(&DefPosition {
            file: PathBuf::from("src/lib.rs"),
            line,
            col,
        })
        .unwrap();
        defpos.put(&mut wtxn, key.as_str(), &bytes).unwrap();
    }
    wtxn.commit().unwrap();

    (add1, add2, mul)
}

#[test]
fn definition_position_reads_the_stage5_store() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let (a1, _a2, mul) = populate_ambiguity_fixture(&db);
    let indexer = ScipCliIndexer::rust();

    let pos = indexer
        .definition_position(&db, &a1)
        .expect("anchor recorded");
    assert_eq!(pos.file.to_str().unwrap(), "src/lib.rs");
    assert_eq!(pos.line, 9, "0-based, LSP-ready");
    assert_eq!(pos.col, 6);

    let pos = indexer
        .definition_position(&db, &mul)
        .expect("anchor recorded");
    assert_eq!(pos.line, 20);

    // A symbol the fixture never gave an anchor answers None, not an error.
    assert!(indexer
        .definition_position(&db, "rust-analyzer cargo probe 0.1.0 ghost().")
        .is_none());
}

#[test]
fn resolve_name_unique_and_ambiguous() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let (a1, a2, mul) = populate_ambiguity_fixture(&db);
    let indexer = ScipCliIndexer::rust();
    assert_eq!(
        indexer
            .resolve_query(&db, &ImpactQuery::Name("mul".into()))
            .unwrap(),
        KeyMatch::Resolved(mul)
    );
    // Two overloads sharing a simple name are ambiguity, never a silent
    // shortest pick.
    assert_eq!(
        indexer
            .resolve_query(&db, &ImpactQuery::Name("add".into()))
            .unwrap(),
        KeyMatch::Ambiguous(vec![a1, a2])
    );
}

#[test]
fn resolve_exact_key_is_verbatim_and_never_fuzzy() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let (a1, _a2, _mul) = populate_ambiguity_fixture(&db);
    let indexer = ScipCliIndexer::rust();
    assert_eq!(
        indexer
            .resolve_query(&db, &ImpactQuery::ExactKey(a1.clone()))
            .unwrap(),
        KeyMatch::Resolved(a1)
    );
    // A key that is only a prefix of a stored one must miss.
    assert_eq!(
        indexer
            .resolve_query(
                &db,
                &ImpactQuery::ExactKey("rust-analyzer cargo probe 0.1.0 add".into())
            )
            .unwrap(),
        KeyMatch::NotFound
    );
}

#[test]
fn resolve_position_resolves_and_ambiguates() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let (a1, a2, mul) = populate_ambiguity_fixture(&db);
    let indexer = ScipCliIndexer::rust();
    assert_eq!(
        indexer
            .resolve_query(
                &db,
                &ImpactQuery::Position {
                    file: PathBuf::from("src/lib.rs"),
                    line: 20
                }
            )
            .unwrap(),
        KeyMatch::Resolved(mul)
    );
    assert_eq!(
        indexer
            .resolve_query(
                &db,
                &ImpactQuery::Position {
                    file: PathBuf::from("src/lib.rs"),
                    line: 10
                }
            )
            .unwrap(),
        KeyMatch::Ambiguous(vec![a1, a2])
    );
    assert_eq!(
        indexer
            .resolve_query(
                &db,
                &ImpactQuery::Position {
                    file: PathBuf::from("src/lib.rs"),
                    line: 99
                }
            )
            .unwrap(),
        KeyMatch::NotFound
    );
}

#[test]
fn references_for_key_returns_stored_definitions() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let (a1, _a2, _mul) = populate_ambiguity_fixture(&db);
    let indexer = ScipCliIndexer::rust();
    let refs = indexer.find_references_for_key(&db, &a1).unwrap();
    assert_eq!(refs.len(), 1, "definitions only, got {refs:?}");
    assert_eq!(refs[0].kind, "definition");
    assert_eq!(refs[0].file, PathBuf::from("src/lib.rs"));
}

#[test]
fn each_language_owns_its_own_scheme() {
    let rust = ScipCliIndexer::rust();
    let python = ScipCliIndexer::python();
    assert!(rust.owns_symbol_key("rust-analyzer cargo probe 0.1.0 add()."));
    assert!(!rust.owns_symbol_key("scip-python python pkg 1.0 f."));
    assert!(python.owns_symbol_key("scip-python python pkg 1.0 f."));
    assert!(!python.owns_symbol_key("rust-analyzer cargo probe 0.1.0 add()."));
}

#[test]
fn shared_simple_name_never_collides_across_languages() {
    // The whole point of the `<scheme>|<name>` namespacing: a Rust and a
    // TypeScript symbol that both extract to simple name `add` must keep
    // two independent candidate lists in the one shared table.
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let env = crate::symbols::get_shared_scip_env(&db).expect("shared env");
    let rust_key = "rust-analyzer cargo probe 0.1.0 add().".to_string();
    let ts_key = "scip-typescript npm mypkg 1.0.0 `src/math.ts`/add().".to_string();

    let names = open_named_db::<Str, Bytes>(&env, SCIP_SIMPLE_NAMES_DB_NAME)
        .unwrap()
        .unwrap();
    let mut wtxn = env.write_txn().unwrap();
    for (scheme, key) in [
        (SCIP_SCHEME_RUST, &rust_key),
        (SCIP_SCHEME_TYPESCRIPT, &ts_key),
    ] {
        let simple = crate::symbols::scip_parse::simple_name_key(scheme, "add");
        let keys = serialize_keys_v1(std::slice::from_ref(key)).unwrap();
        names.put(&mut wtxn, simple.as_str(), &keys).unwrap();
    }
    wtxn.commit().unwrap();

    let rust = ScipCliIndexer::rust();
    assert_eq!(
        rust.resolve_query(&db, &ImpactQuery::Name("add".into()))
            .unwrap(),
        KeyMatch::Resolved(rust_key),
        "the TS candidate list must be invisible to the Rust adapter"
    );
}

#[test]
fn scheme_scoped_delete_spares_other_languages_data() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let env = crate::symbols::get_shared_scip_env(&db).expect("shared env");
    let rust_key = "rust-analyzer cargo probe 0.1.0 add().".to_string();
    let ts_key = "scip-typescript npm mypkg 1.0.0 `src/math.ts`/add().".to_string();

    let symbols = open_named_db::<Str, Bytes>(&env, SCIP_DB_NAME)
        .unwrap()
        .unwrap();
    let mut wtxn = env.write_txn().unwrap();
    for key in [&rust_key, &ts_key] {
        let refs = serialize_refs(&[StoredReference {
            file: PathBuf::from("src/x"),
            start_line: 1,
            end_line: 1,
            kind: "definition".to_string(),
        }])
        .unwrap();
        symbols.put(&mut wtxn, key.as_str(), &refs).unwrap();
    }
    wtxn.commit().unwrap();

    let mut wtxn = env.write_txn().unwrap();
    let deleted =
        crate::symbols::delete_scip_prefixed(&symbols, &mut wtxn, &format!("{SCIP_SCHEME_RUST} "))
            .unwrap();
    wtxn.commit().unwrap();
    assert_eq!(deleted, 1, "only the rust-analyzer slice goes");

    let rtxn = env.read_txn().unwrap();
    assert!(symbols.get(&rtxn, rust_key.as_str()).unwrap().is_none());
    assert!(
        symbols.get(&rtxn, ts_key.as_str()).unwrap().is_some(),
        "the TypeScript entry must survive a Rust rebuild's deletes"
    );
}

#[test]
fn file_position_delete_scopes_to_one_file() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let env = crate::symbols::get_shared_scip_env(&db).expect("shared env");
    let positions = open_named_db::<Str, Bytes>(&env, SCIP_POS_DB_NAME)
        .unwrap()
        .unwrap();

    let mut wtxn = env.write_txn().unwrap();
    for key in ["src/a.rs:1", "src/a.rs:2", "src/b.rs:1"] {
        let bytes = serialize_keys_v1(&["k".to_string()]).unwrap();
        positions.put(&mut wtxn, key, &bytes).unwrap();
    }
    wtxn.commit().unwrap();

    let mut wtxn = env.write_txn().unwrap();
    let deleted =
        crate::symbols::delete_scip_file_positions(&positions, &mut wtxn, "src/a.rs").unwrap();
    wtxn.commit().unwrap();
    assert_eq!(deleted, 2);

    let rtxn = env.read_txn().unwrap();
    assert!(positions.get(&rtxn, "src/b.rs:1").unwrap().is_some());
}

#[test]
fn applicability_probes_the_root_markers() {
    let dir = tempfile::TempDir::new().unwrap();
    let empty = dir.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let rust = ScipCliIndexer::rust();
    let python = ScipCliIndexer::python();
    assert!(!rust.applies_to(&empty));
    assert!(!python.applies_to(&empty));

    let cargo = dir.path().join("cargo-proj");
    std::fs::create_dir_all(&cargo).unwrap();
    std::fs::write(cargo.join("Cargo.toml"), "[package]\n").unwrap();
    assert!(rust.applies_to(&cargo));
    assert!(!python.applies_to(&cargo));

    let py = dir.path().join("py-proj");
    std::fs::create_dir_all(&py).unwrap();
    std::fs::write(py.join("pyproject.toml"), "").unwrap();
    assert!(python.applies_to(&py));
    assert!(!rust.applies_to(&py));
}

// ── Size ceiling & helper timeout (todo #339 part 1) ──────────────

#[test]
fn count_source_files_matches_extensions_and_respects_gitignore() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();
    std::fs::write(root.join("a.rs"), "").unwrap();
    std::fs::write(root.join("notes.txt"), "").unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "").unwrap();
    std::fs::create_dir_all(root.join("target")).unwrap();
    std::fs::write(root.join("target/junk.rs"), "").unwrap();
    // The ignore walker honours .gitignore only inside a git repo.
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join(".gitignore"), "target/\n").unwrap();

    assert_eq!(super::count_source_files(root, &["rs"]), 2);
    assert_eq!(super::count_source_files(root, &["py"]), 0);
}

#[test]
#[serial_test::serial]
fn rebuild_refuses_a_repo_above_the_source_file_ceiling() {
    let _env =
        crate::testing::EnvRestore::set(&[(crate::constants::SCIP_CLI_MAX_SOURCE_FILES_ENV, "1")]);
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[package]\n").unwrap();
    std::fs::write(dir.path().join("a.rs"), "").unwrap();
    std::fs::write(dir.path().join("b.rs"), "").unwrap();

    let err = ScipCliIndexer::rust()
        .rebuild(dir.path(), &dir.path().join("db"), RebuildScope::Full)
        .unwrap_err();
    assert!(
        err.to_string().contains("not indexed, too large"),
        "got: {err:#}"
    );
}

/// A successful rebuild through the fake-helper seam: the helper copies a
/// real in-process-built `.scip` (scip protobuf) to the `--output` path
/// (`%3` — the Rust command shape is `helper scip --output <out> <repo>`),
/// and the rebuild must persist the definition anchors so
/// `definition_position` reads back what the parse recorded — the
/// rebuild→store seam no hand-populated fixture reaches.
#[test]
#[serial_test::serial]
fn rebuild_persists_definition_positions_from_a_real_scip() {
    use scip::types::{Document, Index, Occurrence};

    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();

    // Build a real .scip: `probe()` defined at src/lib.rs line 10 (0-based
    // 9, col 6), called at line 20.
    let sym = "rust-analyzer cargo probe 0.1.0 probe().";
    let mut doc = Document::new();
    doc.relative_path = "src/lib.rs".to_string();
    let occ = |range: Vec<i32>, roles: i32| {
        let mut o = Occurrence::new();
        o.symbol = sym.to_string();
        o.range = range;
        o.symbol_roles = roles;
        o
    };
    doc.occurrences.push(occ(
        vec![9, 6, 9, 11],
        scip::types::SymbolRole::Definition as i32,
    ));
    doc.occurrences.push(occ(vec![19, 4, 19, 9], 0));
    let mut index = Index::new();
    index.metadata = {
        let mut m = scip::types::Metadata::new();
        m.project_root = "file:///".to_string();
        protobuf::MessageField::some(m)
    };
    index.documents.push(doc);
    let preset = dir.path().join("preset.scip");
    std::fs::write(&preset, protobuf::Message::write_to_bytes(&index).unwrap()).unwrap();

    // The fake helper: copy the preset to the --output path.
    #[cfg(windows)]
    let helper = dir.path().join("fake-ra.cmd");
    #[cfg(not(windows))]
    let helper = dir.path().join("fake-ra");
    #[cfg(windows)]
    std::fs::write(
        &helper,
        format!(
            "@echo off\r\ncopy /y \"{}\" \"%~3\" >nul\r\n",
            preset.display()
        ),
    )
    .unwrap();
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            &helper,
            format!("#!/bin/sh\ncp \"{}\" \"$3\"\n", preset.display()),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let _env = crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_RUST_HELPER_ENV,
        helper.to_str().unwrap(),
    )]);
    std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "fn probe() {}\nprobe();\n").unwrap();

    let db = root.join("db");
    let summary = ScipCliIndexer::rust()
        .rebuild(root, &db, RebuildScope::Full)
        .expect("rebuild succeeds");
    assert_eq!(summary.symbols_indexed, 1, "got: {summary:?}");

    // The rebuild-START key rides in the same txn as the end timestamp:
    // it must exist, be in the past, and not exceed the rebuild's own
    // start (the sync layer diffs the tree against it, todo #384).
    let start = crate::symbols::rust_lsp::rebuild_start_secs(&db)
        .expect("rebuild-start key written by the rebuild");
    assert!(
        start
            <= std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
    );

    let indexer = ScipCliIndexer::rust();
    let pos = indexer
        .definition_position(&db, sym)
        .expect("defpos persisted by the rebuild");
    assert_eq!(pos.file.to_str().unwrap(), "src/lib.rs");
    assert_eq!(pos.line, 9, "0-based, LSP-ready");
    assert_eq!(pos.col, 6);
}

#[test]
#[serial_test::serial]
fn rebuild_kills_a_helper_that_overruns_the_wall_clock_budget() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();

    #[cfg(windows)]
    let helper = dir.path().join("slow-helper.cmd");
    #[cfg(not(windows))]
    let helper = dir.path().join("slow-helper");
    #[cfg(windows)]
    std::fs::write(&helper, "@echo off\r\nping -n 6 127.0.0.1 >nul\r\n").unwrap();
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&helper, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let _env = crate::testing::EnvRestore::set(&[
        (
            crate::constants::SCIP_RUST_HELPER_ENV,
            helper.to_str().unwrap(),
        ),
        (crate::constants::SCIP_CLI_HELPER_TIMEOUT_SECS_ENV, "1"),
    ]);
    std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "fn main() {}\n").unwrap();

    let err = ScipCliIndexer::rust()
        .rebuild(root, &root.join("db"), RebuildScope::Full)
        .unwrap_err();
    assert!(
        err.to_string().contains("timed out after 1s"),
        "got: {err:#}"
    );
    // The stale index says why: the timeout persists on the index warnings
    // array, the same channel the non-zero-exit path uses.
    let warnings = ScipCliIndexer::rust().lookup_warnings(&root.join("db"), "any");
    assert!(
        warnings.iter().any(|w| w.contains("timed out after 1s")),
        "timeout persisted on the index warnings: {warnings:?}"
    );
}

/// The query path with nothing resident and the resident layer switched
/// off: the stored answer passes through untouched — no spawn attempt,
/// no warning, no shape change. (With the layer ON the same query would
/// kick a background load; tests keep it off for determinism.)
#[test]
#[serial_test::serial]
fn find_refs_passes_through_when_nothing_is_resident() {
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::SCIP_RUST_RESIDENT_ENV, "0")]);
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let (_a1, _a2, mul) = populate_ambiguity_fixture(&db);
    let refs = ScipCliIndexer::rust()
        .find_references_for_key(&db, &mul)
        .expect("stored answer");
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].start_line, 1);
    assert_eq!(refs[0].kind, "definition");
}

/// The live/stored union dedups on normalized separators and keeps both
/// sides' unique entries, live first.
#[test]
fn merge_live_and_stored_dedups_on_normalized_paths() {
    let live = vec![
        // Same site as a stored entry, separator variant: dropped — the
        // stored entry keeps its true kind (the live vocabulary is coarser).
        SymbolReference {
            file: PathBuf::from("src/lib.rs"),
            start_line: 10,
            end_line: 10,
            kind: "call".to_string(),
        },
        // A genuinely new working-tree site: kept with the live kind.
        SymbolReference {
            file: PathBuf::from("src/new.rs"),
            start_line: 2,
            end_line: 2,
            kind: "call".to_string(),
        },
    ];
    let stored = vec![
        SymbolReference {
            file: PathBuf::from(r"src\lib.rs"),
            start_line: 10,
            end_line: 10,
            kind: "import".to_string(),
        },
        SymbolReference {
            file: PathBuf::from(r"vendor\x\y.rs"),
            start_line: 3,
            end_line: 3,
            kind: "call".to_string(),
        },
    ];
    let merged = super::merge_live_and_stored(live, stored);
    assert_eq!(
        merged.len(),
        3,
        "separator variants dedup to one: {merged:?}"
    );
    assert_eq!(
        merged[0].kind, "import",
        "the stored entry wins the position collision with its true kind"
    );
    assert_eq!(merged[0].file.to_str().unwrap(), r"src\lib.rs");
    assert_eq!(merged[1].file.to_str().unwrap(), r"vendor\x\y.rs");
    assert_eq!(merged[2].file.to_str().unwrap(), "src/new.rs");
}

/// Stored refs from synced files drop from the merged answer (the live
/// half is the current tree); a synced file that had stored refs and got
/// none back from the resident is named in a warning — it may sit
/// outside the resident's workspace. A deleted file drops silently: no
/// live refs for a gone file is the correct answer.
#[test]
fn drop_stored_in_synced_removes_synced_files_and_warns_on_lost_ones() {
    let synced: std::collections::HashSet<String> = [
        "src/lib.rs".to_string(),
        "src/gone.rs".to_string(),
        "src/live.rs".to_string(),
    ]
    .into();
    let deleted: std::collections::HashSet<String> = ["src/gone.rs".to_string()].into();
    let stored = vec![
        SymbolReference {
            file: PathBuf::from(r"src\lib.rs"),
            start_line: 10,
            end_line: 10,
            kind: "call".to_string(),
        },
        SymbolReference {
            file: PathBuf::from("src/gone.rs"),
            start_line: 3,
            end_line: 3,
            kind: "call".to_string(),
        },
        SymbolReference {
            file: PathBuf::from("src/live.rs"),
            start_line: 7,
            end_line: 7,
            kind: "call".to_string(),
        },
        SymbolReference {
            file: PathBuf::from("src/other.rs"),
            start_line: 3,
            end_line: 3,
            kind: "call".to_string(),
        },
    ];
    let live = vec![SymbolReference {
        file: PathBuf::from("src/live.rs"),
        start_line: 9,
        end_line: 9,
        kind: "call".to_string(),
    }];
    let (kept, warnings) = super::drop_stored_in_synced(stored, &live, &synced, &deleted);
    assert_eq!(
        kept.len(),
        1,
        "only unsynced files keep their refs: {kept:?}"
    );
    assert_eq!(kept[0].file.to_str().unwrap(), "src/other.rs");
    assert_eq!(
        warnings.len(),
        1,
        "lib.rs lost its refs with none back; gone.rs is deleted (no warning); \
         live.rs got live refs: {warnings:?}"
    );
    assert!(
        warnings[0].contains("src/lib.rs"),
        "the warning names the file: {warnings:?}"
    );
}

/// Anchor relocation: a unique name match wins; several narrow by the
/// key's container chain; absent or still-ambiguous → None (fail closed
/// — a guessed anchor would merge another symbol's references in).
#[test]
fn relocate_anchor_narrows_by_name_then_containers() {
    use crate::symbols::resident::DocSymbol;
    let doc = |name: &str, containers: &[&str], line: u32| DocSymbol {
        name: name.to_string(),
        containers: containers.iter().map(|s| s.to_string()).collect(),
        line,
        col: 4,
        range_start_line: line,
        range_end_line: line,
    };
    let symbols = vec![
        doc("add", &["Calculator"], 10),
        doc("add", &["Other"], 30),
        doc("mul", &["Calculator"], 20),
    ];
    // Unique name match: containers are not even consulted.
    assert_eq!(
        super::relocate_anchor(
            &symbols,
            "rust-analyzer cargo p 0.1.0 impl#[Calculator]mul().",
            "mul"
        ),
        Some((20, 4))
    );
    // Two `add`s narrow by the key's impl container.
    assert_eq!(
        super::relocate_anchor(
            &symbols,
            "rust-analyzer cargo p 0.1.0 impl#[Calculator]add().",
            "add"
        ),
        Some((10, 4))
    );
    assert_eq!(
        super::relocate_anchor(
            &symbols,
            "rust-analyzer cargo p 0.1.0 impl#[Other]add().",
            "add"
        ),
        Some((30, 4))
    );
    // Ambiguous with no containers to narrow (top-level key, two matches).
    assert_eq!(
        super::relocate_anchor(&symbols, "rust-analyzer cargo p 0.1.0 add().", "add"),
        None,
        "fail closed rather than guess"
    );
    // Not present at all.
    assert_eq!(
        super::relocate_anchor(&symbols, "rust-analyzer cargo p 0.1.0 div().", "div"),
        None
    );
}

/// Per-symbol and per-index warnings concatenate: a non-empty per-symbol
/// list must not mask "index may be incomplete" or the watcher-stale note.
#[test]
#[serial_test::serial]
fn lookup_warnings_concatenates_per_symbol_and_per_index() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();
    let db = root.join("db");
    std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
    crate::symbols::get_shared_scip_env(&db).expect("shared env");

    // A per-symbol fallback warning (the resident merge's failure note)...
    let indexer = ScipCliIndexer::rust();
    indexer.store_ref_warnings(
        &db,
        "rust-analyzer cargo probe 0.1.0 probe().",
        &["resident fallback: answering from the stored index".to_string()],
    );
    // ...and a per-index staleness note from a flush with nothing resident.
    crate::symbols::rust_lsp::watcher_flush(root, &db, &[root.join("src/lib.rs")], &[], false);

    let warnings = indexer.lookup_warnings(&db, "rust-analyzer cargo probe 0.1.0 probe().");
    assert_eq!(
        warnings.len(),
        2,
        "neither layer masks the other: {warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w.contains("resident fallback")),
        "per-symbol warning surfaced: {warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("no resident rust-analyzer")),
        "per-index staleness surfaced: {warnings:?}"
    );
}

/// The watcher flush with nothing resident records the staleness warning in
/// the index meta, and `lookup_warnings` surfaces it — the honesty channel
/// find_impact reads. A second flush must not stack a duplicate.
#[test]
#[serial_test::serial]
fn watcher_flush_records_staleness_when_nothing_is_resident() {
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::SCIP_RUST_RESIDENT_ENV, "1")]);
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();
    let db = root.join("db");
    std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
    crate::symbols::get_shared_scip_env(&db).expect("shared env");

    crate::symbols::rust_lsp::watcher_flush(root, &db, &[root.join("src/lib.rs")], &[], false);
    let indexer = ScipCliIndexer::rust();
    let warnings = indexer.lookup_warnings(&db, "rust-analyzer cargo probe 0.1.0 probe().");
    assert_eq!(warnings.len(), 1, "staleness recorded, got: {warnings:?}");
    assert!(warnings[0].contains("no resident rust-analyzer"));

    // A burst of flushes must not stack duplicates.
    crate::symbols::rust_lsp::watcher_flush(root, &db, &[root.join("src/main.rs")], &[], false);
    let warnings = indexer.lookup_warnings(&db, "rust-analyzer cargo probe 0.1.0 probe().");
    assert_eq!(warnings.len(), 1, "deduped, got: {warnings:?}");
}

/// With the resident layer switched off the flush does nothing at all — a
/// user who opted out must not get a staleness warning on every edit.
#[test]
#[serial_test::serial]
fn watcher_flush_is_a_noop_when_the_resident_layer_is_off() {
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::SCIP_RUST_RESIDENT_ENV, "0")]);
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();
    let db = root.join("db");
    std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
    crate::symbols::get_shared_scip_env(&db).expect("shared env");

    crate::symbols::rust_lsp::watcher_flush(root, &db, &[root.join("src/lib.rs")], &[], false);
    let warnings = ScipCliIndexer::rust().lookup_warnings(&db, "any");
    assert!(warnings.is_empty(), "got: {warnings:?}");
}

/// A non-Rust repo never gets Rust meta written, even with the layer on.
#[test]
#[serial_test::serial]
fn watcher_flush_ignores_non_rust_repos() {
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::SCIP_RUST_RESIDENT_ENV, "1")]);
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();
    let db = root.join("db");
    // Python markers only — not a Rust workspace.
    std::fs::write(root.join("pyproject.toml"), "").unwrap();
    crate::symbols::get_shared_scip_env(&db).expect("shared env");

    crate::symbols::rust_lsp::watcher_flush(root, &db, &[root.join("a.py")], &[], false);
    let warnings = ScipCliIndexer::rust().lookup_warnings(&db, "any");
    assert!(warnings.is_empty(), "got: {warnings:?}");
}

/// `find_on_path` resolves npm-style installs on Windows: `.exe` beats
/// `.cmd`, the `.cmd` shim beats the extensionless sh shim, and the
/// RESOLVED path comes back (spawning the bare name fails on Windows —
/// std does not consult PATHEXT).
#[test]
#[serial_test::serial]
#[cfg(windows)]
fn find_on_path_prefers_exe_then_cmd_over_the_shim() {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join("helper"), "#!/bin/sh\n").unwrap();
    std::fs::write(dir.path().join("helper.cmd"), "@echo off\r\n").unwrap();
    let _env = crate::testing::EnvRestore::set(&[("PATH", dir.path().to_string_lossy().as_ref())]);
    let found = super::find_on_path("helper").expect("cmd shim resolved");
    assert_eq!(
        found.extension().and_then(|e| e.to_str()),
        Some("cmd"),
        "the .cmd shim wins over the extensionless sh shim, got: {found:?}"
    );

    std::fs::write(dir.path().join("helper.exe"), b"MZ").unwrap();
    let found = super::find_on_path("helper").expect("exe resolved");
    assert_eq!(
        found.extension().and_then(|e| e.to_str()),
        Some("exe"),
        "a real binary beats the shim, got: {found:?}"
    );
}

/// Unix resolves the bare name itself; PATHEXT preference is Windows-only.
#[test]
#[serial_test::serial]
#[cfg(not(windows))]
fn find_on_path_resolves_the_bare_name_on_unix() {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join("helper"), "#!/bin/sh\n").unwrap();
    let _env = crate::testing::EnvRestore::set(&[("PATH", dir.path().to_string_lossy().as_ref())]);
    let found = super::find_on_path("helper").expect("bare name resolved");
    assert_eq!(
        found,
        dir.path().join("helper"),
        "the bare name resolves on PATH, got: {found:?}"
    );
}

/// One-shot measurement driver for the todo #339 Python batch path: run the
/// REAL `scip-python` adapter against a REAL repo (its project db, not a
/// temp dir) and print the wall time + summary. Never runs in CI:
///
/// ```text
/// CODESEARCH_MEASURE_PYTHON_REPO=C:/path/to/repo \
///   cargo test -p codesearch-core --lib -- --ignored measure_python_batch
/// ```
///
/// The env var is REQUIRED (unset → hard failure, never a silent green):
/// this test exists to produce a measurement, not to pass vacuously.
#[test]
#[ignore = "measurement driver — needs CODESEARCH_MEASURE_PYTHON_REPO"]
#[serial_test::serial]
fn measure_python_batch_rebuild() {
    let repo = std::env::var("CODESEARCH_MEASURE_PYTHON_REPO")
        .expect("set CODESEARCH_MEASURE_PYTHON_REPO=<repo path>");
    let repo = PathBuf::from(repo);
    assert!(
        repo.join("pyproject.toml").is_file() || repo.join("setup.py").is_file(),
        "{} is not a Python project root",
        repo.display()
    );
    let db = repo.join(crate::constants::DB_DIR_NAME);
    let start = std::time::Instant::now();
    let summary = ScipCliIndexer::python()
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("batch rebuild");
    let wall = start.elapsed();
    println!(
        "MEASURE python batch: wall={wall:?} symbols={} refs={} warnings={:?}",
        summary.symbols_indexed, summary.references_stored, summary.index_warnings
    );
}

/// Same driver for the Rust batch path (todo #339 item 9): the on-demand
/// wait bound for `rust-analyzer scip` on a real repo.
///
/// ```text
/// CODESEARCH_MEASURE_RUST_REPO=C:/path/to/repo \
///   cargo test -p codesearch-core --lib -- --ignored measure_rust_batch
/// ```
#[test]
#[ignore = "measurement driver — needs CODESEARCH_MEASURE_RUST_REPO"]
#[serial_test::serial]
fn measure_rust_batch_rebuild() {
    let repo = std::env::var("CODESEARCH_MEASURE_RUST_REPO")
        .expect("set CODESEARCH_MEASURE_RUST_REPO=<repo path>");
    let repo = PathBuf::from(repo);
    assert!(
        repo.join("Cargo.toml").is_file(),
        "{} is not a Rust project root",
        repo.display()
    );
    let db = repo.join(crate::constants::DB_DIR_NAME);
    let start = std::time::Instant::now();
    let summary = ScipCliIndexer::rust()
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("batch rebuild");
    let wall = start.elapsed();
    println!(
        "MEASURE rust batch: wall={wall:?} symbols={} refs={} warnings={:?}",
        summary.symbols_indexed, summary.references_stored, summary.index_warnings
    );
}

/// The defpos anchor is only valid while the text under it is still the
/// definition: an edit that moved the line must NOT let a resident answer
/// with ANOTHER symbol's references. A mismatching anchor (and an
/// unreadable file) falls back to the stored index behind the per-symbol
/// warning; a matching anchor proceeds to the pool (kill switch off here,
/// so nothing is resident and the stored answer returns).
#[test]
#[serial_test::serial]
fn merge_resident_refs_verifies_the_anchor_identifier_before_querying() {
    let _off = crate::testing::EnvRestore::set(&[(crate::constants::SCIP_RUST_RESIDENT_ENV, "0")]);
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let (add1, _add2, _mul) = populate_ambiguity_fixture(&db);
    let indexer = ScipCliIndexer::rust();
    let repo = db.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let stored = vec![SymbolReference {
        file: PathBuf::from("src/lib.rs"),
        start_line: 1,
        end_line: 1,
        kind: "definition".to_string(),
    }];

    // Matching anchor: the fixture pins add1 at (9, 6) 0-based — line 10
    // holding `add` at col 6 verifies, the pool is off, the stored answer
    // comes back with NO warning.
    std::fs::write(
        repo.join("src/lib.rs"),
        "use std;\n\nfn main() {}\n\nstruct S;\n\nimpl S {\n    fn x(&self) {}\n}\n      add(1);\n",
    )
    .unwrap();
    let refs = indexer
        .merge_resident_refs(&db, &add1, stored.clone())
        .unwrap();
    assert_eq!(refs.len(), 1);
    assert!(
        indexer.lookup_warnings(&db, &add1).is_empty(),
        "a verified anchor must not warn: {:?}",
        indexer.lookup_warnings(&db, &add1)
    );

    // The same position now holds a different identifier (the definition
    // moved): the live half is refused, the stored answer stands, and the
    // per-symbol warning names the drift.
    std::fs::write(
        repo.join("src/lib.rs"),
        "use std;\n\nfn main() {}\n\nstruct S;\n\nimpl S {\n    fn x(&self) {}\n}\n      mul(1);\n",
    )
    .unwrap();
    let refs = indexer
        .merge_resident_refs(&db, &add1, stored.clone())
        .unwrap();
    assert_eq!(refs.len(), 1);
    let warnings = indexer.lookup_warnings(&db, &add1);
    assert!(
        warnings.iter().any(|w| w.contains("no longer holds 'add'")),
        "got: {warnings:?}"
    );

    // Fail closed: an unreadable anchor file (the definition was deleted
    // with the file) also refuses the live half — stored answer plus the
    // "cannot verify" warning, never a propagated error or a panic.
    std::fs::remove_file(repo.join("src/lib.rs")).unwrap();
    let refs = indexer
        .merge_resident_refs(&db, &add1, stored.clone())
        .unwrap();
    assert_eq!(refs.len(), 1);
    let warnings = indexer.lookup_warnings(&db, &add1);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("cannot verify the definition anchor")),
        "got: {warnings:?}"
    );
}

// ── Pre-query resident sync (todo #384 stage 1) ───────────────────

use crate::symbols::resident::{ResidentRefs, UpdateOutcome};

/// A fake resident for the global RUST pool: records every update push,
/// every `find_refs_at` position, and answers a fixed reference set;
/// `document_symbols` serves the entries it was given.
struct FakeResident {
    pushed: std::sync::Mutex<Vec<(Vec<PathBuf>, Vec<PathBuf>)>>,
    queried_at: std::sync::Mutex<Vec<(u32, u32)>>,
    answer: Vec<SymbolReference>,
    doc_symbols: Vec<crate::symbols::resident::DocSymbol>,
    /// The key-less position path's canned answer; unset → the call
    /// errors (no test reaches it by accident).
    line_answer: Option<crate::symbols::resident::PositionLookup>,
    /// The key-less name path's canned answer; unset → the call
    /// errors (no test reaches it by accident).
    ws_hits: Option<Vec<crate::symbols::resident::WsSymbolHit>>,
}

impl FakeResident {
    fn new(answer: Vec<SymbolReference>) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            pushed: std::sync::Mutex::new(Vec::new()),
            queried_at: std::sync::Mutex::new(Vec::new()),
            answer,
            doc_symbols: Vec::new(),
            line_answer: None,
            ws_hits: None,
        })
    }
}

impl crate::symbols::resident::ClientLike for FakeResident {
    fn find_refs(&self, _symbol: &str) -> Result<ResidentRefs> {
        anyhow::bail!("fake answers by position only")
    }

    fn find_refs_at(&self, _file: &Path, line: u32, col: u32) -> Result<ResidentRefs> {
        self.queried_at.lock().unwrap().push((line, col));
        Ok(ResidentRefs {
            references: self.answer.clone(),
            warnings: Vec::new(),
        })
    }

    fn document_symbols(&self, _file: &Path) -> Result<Vec<crate::symbols::resident::DocSymbol>> {
        Ok(self.doc_symbols.clone())
    }

    fn refs_for_line(
        &self,
        _file: &Path,
        _line: u32,
    ) -> Result<crate::symbols::resident::PositionLookup> {
        self.line_answer
            .clone()
            .ok_or_else(|| anyhow::anyhow!("fake has no key-less line answer configured"))
    }

    fn workspace_symbols(&self, _query: &str) -> Result<crate::symbols::resident::NameLookup> {
        match &self.ws_hits {
            Some(hits) => Ok(crate::symbols::resident::NameLookup::Live(hits.clone())),
            None => anyhow::bail!("fake has no workspace symbol answer configured"),
        }
    }

    fn update(&self, changed: &[PathBuf], deleted: &[PathBuf]) -> Result<UpdateOutcome> {
        self.pushed
            .lock()
            .unwrap()
            .push((changed.to_vec(), deleted.to_vec()));
        Ok(UpdateOutcome::Applied(changed.len() + deleted.len()))
    }

    fn kill(&self) {}
}

/// The merged-answer fixture for the sync tests: a repo whose stored
/// index anchors `add1` at src/lib.rs (9,6) 0-based with the identifier
/// in place, a start key of `start`, and the given files written after
/// it. Returns (root, db, canonical add1).
fn sync_answer_fixture(start: u64, late_edits: &[&str]) -> (tempfile::TempDir, PathBuf, String) {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "use std;\n\nfn main() {}\n\nstruct S;\n\nimpl S {\n    fn x(&self) {}\n}\n      add(1);\n",
    )
    .unwrap();
    let db = root.join("db");
    let (add1, _add2, _mul) = populate_ambiguity_fixture(&db);
    // Backdate Cargo.toml so the fixture counts as workspace-stable; the
    // anchor file stays fresh (within the start slack) on purpose.
    {
        use std::fs::FileTimes;
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(root.join("Cargo.toml"))
            .unwrap()
            .set_times(FileTimes::new().set_modified(old))
            .unwrap();
    }
    {
        let env = crate::symbols::get_shared_scip_env(&db).unwrap();
        let meta = open_named_db::<Str, Str>(&env, crate::constants::SCIP_META_DB_NAME)
            .unwrap()
            .unwrap();
        let mut wtxn = env.write_txn().unwrap();
        meta.put(
            &mut wtxn,
            crate::constants::SCIP_RUST_REBUILD_START_KEY,
            start.to_string().as_str(),
        )
        .unwrap();
        wtxn.commit().unwrap();
    }
    for rel in late_edits {
        std::fs::write(root.join(rel), "fn late() {}\n").unwrap();
    }
    (dir, db, add1)
}

/// The watcher is OFF in this test: the edit reaches the resident only
/// through the pre-query sync — the pushed file list must contain every
/// file the tree diff discovered, and the merged answer must contain the
/// resident's live reference.
#[test]
#[serial_test::serial]
fn query_syncs_edits_to_the_resident_before_trusting_it() {
    let _env =
        crate::testing::EnvRestore::set(&[(crate::constants::SCIP_RUST_SYNC_SCAN_MIN_MS_ENV, "0")]);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (_dir, db, add1) = sync_answer_fixture(now, &["src/edited.rs"]);
    let root = db.parent().unwrap().to_path_buf();
    crate::symbols::rust_lsp::clear_tree_scan(&root);

    let live_ref = SymbolReference {
        file: PathBuf::from("src/live.rs"),
        start_line: 5,
        end_line: 5,
        kind: "call".to_string(),
    };
    let fake = FakeResident::new(vec![live_ref.clone()]);
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.install_for_test(&root, fake.clone());

    let refs = ScipCliIndexer::rust()
        .find_references_for_key(&db, &add1)
        .expect("merged answer");
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.evict(&root);

    // The sync ran before the query: every discovered change was pushed.
    let pushed = fake.pushed.lock().unwrap();
    let pushed_changed: Vec<PathBuf> = pushed
        .iter()
        .flat_map(|(changed, _)| changed.clone())
        .collect();
    assert!(
        pushed_changed.iter().any(|p| p.ends_with("lib.rs")),
        "the anchor file (within the start slack) is pushed: {pushed_changed:?}"
    );
    assert!(
        pushed_changed.iter().any(|p| p.ends_with("edited.rs")),
        "the post-start edit is pushed: {pushed_changed:?}"
    );
    // The live half is in the merged answer.
    assert!(
        refs.iter().any(|r| r.file == Path::new("src/live.rs")),
        "the resident's answer merged in: {refs:?}"
    );
    // The anchor file is within the start slack, so it counts as synced:
    // its stored ref (the fixture's only one) drops in favour of the
    // live half, and the fake resident's silence about it surfaces as a
    // warning naming the file. No in-memory registry exists to seed —
    // the drop list is derived from disk + the start key, so the same
    // answer would follow a serve restart between the edit and here.
    assert!(
        !refs.iter().any(|r| r.file == Path::new("src/lib.rs")),
        "the synced file's stored refs drop: {refs:?}"
    );
    let warnings = ScipCliIndexer::rust().lookup_warnings(&db, &add1);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("src/lib.rs") && w.contains("synced file")),
        "the file that lost its refs is named: {warnings:?}"
    );
    assert_eq!(
        ScipCliIndexer::rust().resident_state(&db, &add1).as_deref(),
        Some(crate::constants::RESIDENT_STATE_LIVE),
        "the resident answered → live"
    );
}

/// A `Cargo.toml` change since the rebuild evicts the resident and the
/// query answers from the stored index behind the crate-graph warning.
#[test]
#[serial_test::serial]
fn a_cargo_change_evicts_the_resident_and_answers_stored() {
    let _env =
        crate::testing::EnvRestore::set(&[(crate::constants::SCIP_RUST_SYNC_SCAN_MIN_MS_ENV, "0")]);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // Start two hours before now: the fixture's Cargo.toml (backdated
    // one hour) still counts as changed since the rebuild.
    let (_dir, db, add1) = sync_answer_fixture(now.saturating_sub(7200), &[]);
    let root = db.parent().unwrap().to_path_buf();
    crate::symbols::rust_lsp::clear_tree_scan(&root);

    let live_ref = SymbolReference {
        file: PathBuf::from("src/live.rs"),
        start_line: 5,
        end_line: 5,
        kind: "call".to_string(),
    };
    let fake = FakeResident::new(vec![live_ref]);
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.install_for_test(&root, fake.clone());

    let refs = ScipCliIndexer::rust()
        .find_references_for_key(&db, &add1)
        .expect("stored answer");
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.evict(&root);

    assert!(
        !refs.iter().any(|r| r.file == Path::new("src/live.rs")),
        "the evicted resident never answered: {refs:?}"
    );
    assert!(
        crate::symbols::rust_lsp::RUST_WORKSPACE_POOL
            .query_if_resident(&root, |_| Ok(()))
            .unwrap()
            .is_none(),
        "the resident is gone"
    );
    let warnings = ScipCliIndexer::rust().lookup_warnings(&db, &add1);
    assert!(
        warnings.iter().any(|w| w.contains("crate graph is stale")),
        "the eviction is named in the warnings: {warnings:?}"
    );
    assert_eq!(
        ScipCliIndexer::rust().resident_state(&db, &add1).as_deref(),
        Some(crate::constants::RESIDENT_STATE_UNAVAILABLE),
        "a stale crate graph answers unavailable"
    );
    assert!(
        fake.pushed.lock().unwrap().is_empty(),
        "no sync happens for a stale crate graph"
    );
}

/// The relocation wiring end to end: a stale anchor (the identifier at
/// the stored position moved) with a resident that lists a unique
/// `add` at a new position — the live half is queried AT THE RELOCATED
/// position, merges in, and no honesty warning is emitted.
#[test]
#[serial_test::serial]
fn a_stale_anchor_relocates_through_the_residents_document_symbols() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (_dir, db, add1) = sync_answer_fixture(now, &[]);
    let root = db.parent().unwrap().to_path_buf();
    crate::symbols::rust_lsp::clear_tree_scan(&root);

    // The identifier at the stored anchor (9, 6) is no longer `add`.
    std::fs::write(
        root.join("src/lib.rs"),
        "use std;\n\nfn main() {}\n\nstruct S;\n\nimpl S {\n    fn x(&self) {}\n}\n      mul(1);\n",
    )
    .unwrap();

    let live_ref = SymbolReference {
        file: PathBuf::from("src/live.rs"),
        start_line: 5,
        end_line: 5,
        kind: "call".to_string(),
    };
    let mut fake = FakeResident::new(vec![live_ref.clone()]);
    std::sync::Arc::get_mut(&mut fake).unwrap().doc_symbols =
        vec![crate::symbols::resident::DocSymbol {
            name: "add".to_string(),
            containers: Vec::new(),
            line: 20,
            col: 4,
            range_start_line: 18,
            range_end_line: 22,
        }];
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.install_for_test(&root, fake.clone());

    let refs = ScipCliIndexer::rust()
        .find_references_for_key(&db, &add1)
        .expect("merged answer");
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.evict(&root);

    assert!(
        refs.iter()
            .any(|r| r.file == live_ref.file && r.start_line == live_ref.start_line),
        "the relocated anchor's live answer merged in: {refs:?}"
    );
    assert_eq!(
        *fake.queried_at.lock().unwrap(),
        vec![(20, 4)],
        "find_refs_at ran at the RELOCATED position, not the stale one"
    );
    assert!(
        ScipCliIndexer::rust()
            .lookup_warnings(&db, &add1)
            .iter()
            .all(|w| !w.contains("no longer holds")),
        "a successful relocation does not leave the drift warning: {:?}",
        ScipCliIndexer::rust().lookup_warnings(&db, &add1)
    );
}

/// The key-less position path: a loaded resident answers for a line the
/// batch index never saw; a busy resident (still indexing) maps to
/// `Busy`; no resident at all maps to `None` — the caller falls back to
/// the stored answer's own failure wording.
#[test]
#[serial_test::serial]
fn resident_position_lookup_maps_live_busy_and_absent() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (_dir, db, _add1) = sync_answer_fixture(now, &[]);
    let root = db.parent().unwrap().to_path_buf();
    crate::symbols::rust_lsp::clear_tree_scan(&root);

    let live_ref = SymbolReference {
        file: PathBuf::from("src/lib.rs"),
        start_line: 42,
        end_line: 42,
        kind: "definition".to_string(),
    };
    let mut fake = FakeResident::new(Vec::new());
    std::sync::Arc::get_mut(&mut fake).unwrap().line_answer =
        Some(crate::symbols::resident::PositionLookup::Live {
            references: vec![live_ref.clone()],
            warnings: Vec::new(),
        });
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.install_for_test(&root, fake.clone());
    let lookup = ScipCliIndexer::rust()
        .resident_position_lookup(&db, Path::new("src/lib.rs"), 43)
        .expect("lookup runs");
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.evict(&root);
    match lookup {
        Some(crate::symbols::resident::PositionLookup::Live { references, .. }) => {
            assert!(
                references
                    .iter()
                    .any(|r| r.start_line == live_ref.start_line),
                "the resident's line answer came through: {references:?}"
            );
        }
        other => panic!("expected a live answer, got {other:?}"),
    }

    // Still indexing → Busy.
    let mut fake = FakeResident::new(Vec::new());
    std::sync::Arc::get_mut(&mut fake).unwrap().line_answer =
        Some(crate::symbols::resident::PositionLookup::Busy);
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.install_for_test(&root, fake);
    let lookup = ScipCliIndexer::rust()
        .resident_position_lookup(&db, Path::new("src/lib.rs"), 43)
        .expect("lookup runs");
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.evict(&root);
    assert!(
        matches!(lookup, Some(crate::symbols::resident::PositionLookup::Busy)),
        "still indexing maps to Busy: {lookup:?}"
    );

    // Nothing resident → None.
    let lookup = ScipCliIndexer::rust()
        .resident_position_lookup(&db, Path::new("src/lib.rs"), 43)
        .expect("lookup runs");
    assert!(lookup.is_none(), "no resident maps to None: {lookup:?}");
}

/// The workspace/symbol narrowing rule: only exact name matches survive,
/// `Type.method` splits into container and name, duplicates collapse.
#[test]
fn narrow_ws_hits_keeps_exact_matches_and_splits_containers() {
    use crate::symbols::resident::WsSymbolHit;
    let hit = |name: &str, file: &str, line: u32| WsSymbolHit {
        name: name.to_string(),
        file: PathBuf::from(file),
        line,
    };
    let hits = vec![
        hit("add", "src/lib.rs", 10),
        hit("Calculator.add", "src/calc.rs", 30),
        hit("addition", "src/other.rs", 5),
        hit("Sub.add", "src/sub.rs", 8),
        hit("add", "src/lib.rs", 10),
    ];
    let narrowed = super::narrow_ws_hits(hits, "add");
    assert_eq!(
        narrowed,
        vec![
            hit("add", "src/lib.rs", 10),
            hit("Calculator.add", "src/calc.rs", 30),
            hit("Sub.add", "src/sub.rs", 8),
        ],
        "exact method-name matches survive (Type.method splits), fuzzy ones and duplicates drop"
    );
    let narrowed = super::narrow_ws_hits(
        vec![
            hit("Calculator.add", "src/calc.rs", 30),
            hit("Sub.add", "src/sub.rs", 8),
        ],
        "Calculator.add",
    );
    assert_eq!(
        narrowed,
        vec![hit("Calculator.add", "src/calc.rs", 30)],
        "a container in the query narrows to that container"
    );
    // rust-analyzer qualifies workspace/symbol names with `::` — the
    // same narrowing must hold across the wire shape.
    let narrowed = super::narrow_ws_hits(
        vec![
            hit("Calculator::add", "src/calc.rs", 30),
            hit("Sub::add", "src/sub.rs", 8),
            hit("add", "src/lib.rs", 10),
        ],
        "Calculator.add",
    );
    assert_eq!(
        narrowed,
        vec![hit("Calculator::add", "src/calc.rs", 30)],
        "`::`-qualified hits narrow by normalized container"
    );
    // `impl Trait for X` narrows to the implemented-for type, not the trait.
    assert_eq!(
        super::normalize_container("impl Display for Calculator"),
        "Calculator"
    );
    assert_eq!(
        super::normalize_container("impl#[Calculator]"),
        "Calculator"
    );
    assert_eq!(super::normalize_container("impl Calculator"), "Calculator");
    assert_eq!(super::normalize_container("Calculator"), "Calculator");
}

/// The key-less name path: a loaded resident's workspace/symbol answer
/// is narrowed and returned; no resident maps to None; a transport
/// error is loud, never a silent None.
#[test]
#[serial_test::serial]
fn resident_name_lookup_narrows_and_fails_loud() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (_dir, db, _add1) = sync_answer_fixture(now, &[]);
    let root = db.parent().unwrap().to_path_buf();
    crate::symbols::rust_lsp::clear_tree_scan(&root);

    let mut fake = FakeResident::new(Vec::new());
    std::sync::Arc::get_mut(&mut fake).unwrap().ws_hits = Some(vec![
        crate::symbols::resident::WsSymbolHit {
            name: "add".to_string(),
            file: PathBuf::from("src/lib.rs"),
            line: 10,
        },
        crate::symbols::resident::WsSymbolHit {
            name: "add".to_string(),
            file: PathBuf::from("src/lib.rs"),
            line: 10,
        },
        crate::symbols::resident::WsSymbolHit {
            name: "addition".to_string(),
            file: PathBuf::from("src/other.rs"),
            line: 5,
        },
    ]);
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.install_for_test(&root, fake);
    let hits = match ScipCliIndexer::rust()
        .resident_name_lookup(&db, "add")
        .expect("lookup runs")
        .expect("a resident answered")
    {
        crate::symbols::resident::NameLookup::Live(hits) => hits,
        crate::symbols::resident::NameLookup::Busy => {
            panic!("a quiescent fake must answer live")
        }
    };
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.evict(&root);
    assert_eq!(
        hits,
        vec![crate::symbols::resident::WsSymbolHit {
            name: "add".to_string(),
            file: PathBuf::from("src/lib.rs"),
            line: 10,
        }],
        "narrowed to the single exact hit, duplicate collapsed: {hits:?}"
    );

    // No resident → None.
    let none = ScipCliIndexer::rust()
        .resident_name_lookup(&db, "add")
        .expect("lookup runs");
    assert!(none.is_none(), "no resident maps to None: {none:?}");

    // Transport failure → loud Err, never None.
    let fake = FakeResident::new(Vec::new());
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.install_for_test(&root, fake);
    let err = ScipCliIndexer::rust()
        .resident_name_lookup(&db, "add")
        .expect_err("an unconfigured fake fails loudly");
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.evict(&root);
    assert!(
        err.to_string().contains("workspace/symbol"),
        "the error names the failed call: {err:#}"
    );
}

/// The changed-file check a position query consults before trusting the
/// stored position table: a file on the discovery diff says true, an
/// untouched one false, and no rebuild-start baseline says None.
#[test]
#[serial_test::serial]
fn file_changed_since_rebuild_reflects_the_discovery_diff() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (_dir, db, _add1) = sync_answer_fixture(now, &["src/edited.rs"]);
    let root = db.parent().unwrap().to_path_buf();
    crate::symbols::rust_lsp::clear_tree_scan(&root);

    let indexer = ScipCliIndexer::rust();
    assert_eq!(
        indexer.file_changed_since_rebuild(&db, Path::new("src/edited.rs")),
        Some(true),
        "the late edit is on the diff"
    );
    assert_eq!(
        indexer.file_changed_since_rebuild(&db, Path::new("src/untouched.rs")),
        Some(false),
        "a file the diff never saw is unchanged"
    );

    // No baseline: the stored table is all there is.
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
    let db = root.join("db");
    populate_ambiguity_fixture(&db);
    crate::symbols::rust_lsp::clear_tree_scan(&root);
    assert_eq!(
        indexer.file_changed_since_rebuild(&db, Path::new("src/lib.rs")),
        None,
        "no rebuild-start key means no baseline"
    );
}

/// A Rust batch rebuild never runs next to a resident: the resident is
/// evicted before the batch helper spawns (both hold a full crate
/// graph), and Rust batch runs take their own gate, not the C# budget.
/// The dummy helper fails to spawn — the eviction still must have run.
#[test]
#[serial_test::serial]
fn a_rust_batch_rebuild_evicts_the_resident_before_spawning() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
    std::fs::write(root.join("dummy-helper.txt"), "not an executable\n").unwrap();
    let db = root.join("db");
    populate_ambiguity_fixture(&db);
    let _env = crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_RUST_HELPER_ENV,
        root.join("dummy-helper.txt").to_str().unwrap(),
    )]);
    crate::symbols::rust_lsp::clear_tree_scan(&root);

    let fake = FakeResident::new(Vec::new());
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.install_for_test(&root, fake);
    assert!(
        crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.has_resident(&root),
        "precondition: a resident is loaded"
    );

    let indexer = ScipCliIndexer::rust();
    let invocation = indexer
        .detect_helper()
        .expect("the env override points at the dummy file");
    let output = root.join("out.scip");
    let result = indexer.invoke_index_helper(&invocation, &root, &db, &output);
    // The dummy is not an executable: the spawn fails. The point is what
    // happened before it.
    assert!(result.is_err(), "the dummy helper cannot run: {result:?}");
    assert!(
        !crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.has_resident(&root),
        "the resident was evicted before the batch spawn"
    );
}

/// The resident's part is persisted per symbol and read back per value:
/// `live` after a resident answered, `not_loaded` when only a background
/// load was kicked off, `unavailable` when nothing resident can answer.
/// `disabled` is derived from the env var, never stored; Python (no
/// resident backend) omits the field entirely.
#[test]
#[serial_test::serial]
fn resident_state_persists_per_symbol_and_reads_back_per_value() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    crate::symbols::get_shared_scip_env(&db).expect("shared env");
    let indexer = ScipCliIndexer::rust();
    let key = "rust-analyzer cargo probe 0.1.0 probe().";

    for state in [
        crate::constants::RESIDENT_STATE_LIVE,
        crate::constants::RESIDENT_STATE_NOT_LOADED,
        crate::constants::RESIDENT_STATE_UNAVAILABLE,
    ] {
        indexer.store_resident_state(&db, key, state);
        assert_eq!(
            indexer.resident_state(&db, key).as_deref(),
            Some(state),
            "state {state} round-trips"
        );
    }

    // No stored state (pre-#384 index): unknown, not absent.
    indexer.store_resident_state(&db, "other().", crate::constants::RESIDENT_STATE_LIVE);
    assert_eq!(
        indexer.resident_state(&db, "never-queried().").as_deref(),
        Some(crate::constants::RESIDENT_STATE_UNAVAILABLE),
        "an unqueried symbol reads unavailable, not None"
    );

    // Layer off: derived at read time, regardless of what is stored.
    let _env = crate::testing::EnvRestore::set(&[(crate::constants::SCIP_RUST_RESIDENT_ENV, "0")]);
    assert_eq!(
        indexer.resident_state(&db, key).as_deref(),
        Some(crate::constants::RESIDENT_STATE_DISABLED),
        "env var off wins over the stored state"
    );

    // Python has no resident backend: the answer omits the field.
    assert_eq!(
        ScipCliIndexer::python().resident_state(&db, key),
        None,
        "non-Rust languages report no resident state"
    );
}

/// A query with a detectable helper but nothing resident answers from the
/// stored index and records `not_loaded` — a background load was kicked
/// off, so the next call may be live. The helper override points at a
/// dummy file so detection is deterministic on every machine (the
/// background prewarm of the dummy fails fast and harmlessly).
#[test]
#[serial_test::serial]
fn a_query_with_no_resident_records_not_loaded() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (dir, db, add1) = sync_answer_fixture(now, &[]);
    let root = db.parent().unwrap().to_path_buf();
    std::fs::write(root.join("dummy-helper.txt"), "not an executable\n").unwrap();
    let _env = crate::testing::EnvRestore::set(&[
        (
            crate::constants::SCIP_RUST_HELPER_ENV,
            root.join("dummy-helper.txt").to_str().unwrap(),
        ),
        (crate::constants::SCIP_RUST_SYNC_SCAN_MIN_MS_ENV, "0"),
    ]);
    crate::symbols::rust_lsp::clear_tree_scan(&root);
    crate::symbols::rust_lsp::RUST_WORKSPACE_POOL.evict(&root);

    let refs = ScipCliIndexer::rust()
        .find_references_for_key(&db, &add1)
        .expect("stored answer");
    assert!(!refs.is_empty(), "the stored refs answer: {refs:?}");
    assert_eq!(
        ScipCliIndexer::rust().resident_state(&db, &add1).as_deref(),
        Some(crate::constants::RESIDENT_STATE_NOT_LOADED),
        "no resident loaded → not_loaded, and the state survives for a warm retry"
    );
    drop(dir);
}
