//! `resolve_query` semantics for the TypeScript adapter (hand-populated
//! LMDB — no `scip-typescript` helper). Mirrors the C# fixture: two
//! `add` "overloads" sharing a simple name, one unique `mul`.

use super::*;

/// Writes scip_symbols / scip_simple_names / scip_positions directly and
/// returns the three canonical keys it stored.
fn populate_ambiguity_fixture(db_path: &Path) -> (String, String, String) {
    let env = crate::symbols::get_shared_scip_env(db_path).expect("shared env");
    let mut wtxn = env.write_txn().expect("wtxn");

    let add1 = "scip-typescript npm mypkg 1.0.0 `src/math.ts`/add().".to_string();
    let add2 = "scip-typescript npm mypkg 1.0.0 `src/math.ts`/add(`x`: number).".to_string();
    let mul = "scip-typescript npm mypkg 1.0.0 `src/math.ts`/mul().".to_string();

    let symbols = crate::lmdb_registry::open_named_db::<Str, Bytes>(&env, SCIP_DB_NAME)
        .unwrap()
        .unwrap();
    for key in [&add1, &add2, &mul] {
        let refs = serialize_refs(&[StoredReference {
            file: PathBuf::from("src/math.ts"),
            start_line: 1,
            end_line: 1,
            kind: "definition".into(),
        }])
        .unwrap();
        symbols.put(&mut wtxn, key.as_str(), &refs).unwrap();
    }

    let names = crate::lmdb_registry::open_named_db::<Str, Bytes>(&env, SCIP_NAMES_DB_NAME)
        .unwrap()
        .unwrap();
    // Stored deliberately out of order: resolution must sort. Keys are
    // scheme-namespaced, exactly the way the rebuild flow writes them.
    names
        .put(
            &mut wtxn,
            simple_name_key(SCIP_SCHEME_TYPESCRIPT, "add").as_str(),
            &serialize_keys_v1(&[add2.clone(), add1.clone()]).unwrap(),
        )
        .unwrap();
    names
        .put(
            &mut wtxn,
            simple_name_key(SCIP_SCHEME_TYPESCRIPT, "mul").as_str(),
            &serialize_keys_v1(std::slice::from_ref(&mul)).unwrap(),
        )
        .unwrap();

    let positions = crate::lmdb_registry::open_named_db::<Str, Bytes>(&env, SCIP_POS_DB_NAME)
        .unwrap()
        .unwrap();
    positions
        .put(
            &mut wtxn,
            "src/math.ts:10",
            &serialize_keys_v1(&[add1.clone(), add2.clone()]).unwrap(),
        )
        .unwrap();
    positions
        .put(
            &mut wtxn,
            "src/math.ts:20",
            &serialize_keys_v1(std::slice::from_ref(&mul)).unwrap(),
        )
        .unwrap();

    wtxn.commit().unwrap();
    (add1, add2, mul)
}

#[test]
fn resolve_name_unique_fuzzy_resolves_the_single_candidate() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let (_a1, _a2, mul) = populate_ambiguity_fixture(&db);
    let indexer = TypeScriptSymbolIndexer::new();
    assert_eq!(
        indexer
            .resolve_query(&db, &ImpactQuery::Name("mul".into()))
            .unwrap(),
        KeyMatch::Resolved(mul)
    );
}

#[test]
fn resolve_name_overloads_come_back_ambiguous_and_sorted() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let (a1, a2, _mul) = populate_ambiguity_fixture(&db);
    let indexer = TypeScriptSymbolIndexer::new();
    // The pre-fix behaviour silently picked the shortest key here and
    // answered about the wrong overload.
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
    let indexer = TypeScriptSymbolIndexer::new();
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
                &ImpactQuery::ExactKey("scip-typescript npm mypkg 1.0.0 `src/math.ts`/add".into())
            )
            .unwrap(),
        KeyMatch::NotFound
    );
}

#[test]
fn resolve_position_single_resolves_two_symbols_are_ambiguous() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let (a1, a2, mul) = populate_ambiguity_fixture(&db);
    let indexer = TypeScriptSymbolIndexer::new();

    assert_eq!(
        indexer
            .resolve_query(
                &db,
                &ImpactQuery::Position {
                    file: PathBuf::from("src/math.ts"),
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
                    file: PathBuf::from("src/math.ts"),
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
                    file: PathBuf::from("src/math.ts"),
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
    let indexer = TypeScriptSymbolIndexer::new();
    let refs = indexer.find_references_for_key(&db, &a1).unwrap();
    assert_eq!(refs.len(), 1, "definitions only, got {refs:?}");
    assert_eq!(refs[0].kind, "definition");
    assert_eq!(refs[0].file, PathBuf::from("src/math.ts"));
}

#[test]
fn lookup_warnings_reads_the_index_warnings_meta_entry() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let (a1, _a2, _mul) = populate_ambiguity_fixture(&db);
    let indexer = TypeScriptSymbolIndexer::new();

    // No entry yet (pre-warnings index) → empty = complete.
    assert!(indexer.lookup_warnings(&db, &a1).is_empty());

    // Hand-populate the meta entry exactly the way the rebuild flow writes
    // it: a JSON array under the namespaced meta key.
    let env = crate::symbols::get_shared_scip_env(&db).unwrap();
    let meta = crate::lmdb_registry::open_named_db::<Str, Str>(&env, SCIP_META_DB_NAME)
        .unwrap()
        .unwrap();
    let mut wtxn = env.write_txn().unwrap();
    meta.put(
        &mut wtxn,
        META_INDEX_WARNINGS,
        r#"["scip-typescript exited with 1 for /repo — index may be incomplete"]"#,
    )
    .unwrap();
    wtxn.commit().unwrap();

    let warnings = indexer.lookup_warnings(&db, &a1);
    assert_eq!(warnings.len(), 1, "the stored warning must be read back");
    assert!(
        warnings[0].contains("scip-typescript exited with 1"),
        "warning text must round-trip, got: {}",
        warnings[0]
    );

    // The entry is per-index, not per-symbol: every key reports it.
    assert_eq!(
        indexer
            .lookup_warnings(&db, "scip-typescript npm mypkg 1.0.0 `src/other.ts`/x().")
            .len(),
        1
    );

    // An empty array (what a clean reindex writes) must read as complete.
    let meta = crate::lmdb_registry::open_named_db::<Str, Str>(&env, SCIP_META_DB_NAME)
        .unwrap()
        .unwrap();
    let mut wtxn = env.write_txn().unwrap();
    meta.put(&mut wtxn, META_INDEX_WARNINGS, "[]").unwrap();
    wtxn.commit().unwrap();
    assert!(
        indexer.lookup_warnings(&db, &a1).is_empty(),
        "an empty warnings array must mean complete"
    );
}

// ── B3 warnings: the rebuild's meta-write site, driven for real ──────
//
// The test above hand-writes the META_INDEX_WARNINGS entry (consumer
// half). This one drives the producer: a helper that exits non-zero, so
// the rebuild flow must persist the completeness warning itself.

/// A fake `scip-typescript` with the partial-output contract: exits
/// non-zero AFTER writing the `--output` file, so the rebuild must both
/// capture the warning and parse the (here empty — a valid default index)
/// output. `resolve_helper` only checks `is_file()`, so a shell script is
/// accepted as the env-var helper.
fn write_failing_helper(dir: &Path) -> PathBuf {
    let (path, script) = if cfg!(windows) {
        (
            dir.join("fake-scip-typescript.cmd"),
            "@echo off\r\ntype nul > \"%~3\"\r\nexit /b 3\r\n".to_string(),
        )
    } else {
        (
            dir.join("fake-scip-typescript"),
            "#!/bin/sh\n: > \"$3\"\nexit 3\n".to_string(),
        )
    };
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

/// A fake `scip-typescript` that succeeds: writes the `--output` file
/// (empty — parses as a valid default index) and exits 0. The adopt
/// path's deferred writes land only after such a success.
fn write_succeeding_helper(dir: &Path) -> PathBuf {
    let (path, script) = if cfg!(windows) {
        (
            dir.join("fake-scip-typescript.cmd"),
            "@echo off\r\ntype nul > \"%~3\"\r\nexit /b 0\r\n".to_string(),
        )
    } else {
        (
            dir.join("fake-scip-typescript"),
            "#!/bin/sh\n: > \"$3\"\nexit 0\n".to_string(),
        )
    };
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

#[test]
#[serial_test::serial]
fn rebuild_persists_the_nonzero_exit_warning_into_the_meta_table() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("db");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("tsconfig.json"), "{}").unwrap();

    let helper_bin = dir.path().join("helper-bin");
    std::fs::create_dir(&helper_bin).unwrap();
    let helper = write_failing_helper(&helper_bin);
    let _guard = crate::testing::EnvRestore::set(&[(
        SCIP_TYPESCRIPT_HELPER_ENV,
        helper.to_string_lossy().as_ref(),
    )]);

    let indexer = TypeScriptSymbolIndexer::new();
    let any_key = "scip-typescript npm mypkg 1.0.0 `src/x.ts`/f().";
    assert!(indexer.lookup_warnings(&db, any_key).is_empty());

    // Non-zero helper exit must NOT fail the rebuild — partial output is
    // acceptable — but the warning must ride into the meta table.
    let summary = indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("a failing helper must still complete the rebuild");
    assert_eq!(
        summary.symbols_indexed, 0,
        "the fake helper wrote an empty index, nothing else"
    );

    // THE PRODUCER ASSERTION: the warning from the non-zero exit was
    // persisted by the rebuild's META_INDEX_WARNINGS write.
    let warnings = indexer.lookup_warnings(&db, any_key);
    assert_eq!(
        warnings.len(),
        1,
        "the rebuild must persist the non-zero-exit warning"
    );
    assert!(
        warnings[0].contains("exit code: 3"),
        "warning text must name the exit status, got: {}",
        warnings[0]
    );
}

#[test]
fn exit_status_text_is_platform_stable() {
    // ExitStatus's Display prints "exit code: N" on Windows but
    // "exit status: N" on Unix — persisted warning text (and the test
    // above) must not drift with the host OS. Pin the helper on both.
    #[cfg(unix)]
    let status = std::os::unix::process::ExitStatusExt::from_raw(3 << 8);
    #[cfg(windows)]
    let status = std::os::windows::process::ExitStatusExt::from_raw(3);
    assert_eq!(crate::symbols::exit_status_text(&status), "exit code: 3");
}

/// The install-pending flag is the persisted meta state, read back through
/// the trait surface the status composition and find_impact use: true only
/// while the gate says `installing`, false for ready/failed/absent.
#[test]
fn install_pending_reads_the_meta_state() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    let indexer = TypeScriptSymbolIndexer::new();

    assert!(
        !indexer.install_pending(&db),
        "no meta at all is never pending"
    );

    indexer
        .write_install_state(&db, Some("installing"))
        .unwrap();
    assert!(indexer.install_pending(&db));

    indexer.write_install_state(&db, Some("ready")).unwrap();
    assert!(
        !indexer.install_pending(&db),
        "a finished install is not pending"
    );

    indexer.write_install_state(&db, Some("failed")).unwrap();
    assert!(
        !indexer.install_pending(&db),
        "a failed install is not pending"
    );
}

/// A fake `bun` on PATH that exits 1 — the deterministic stand-in for a
/// failing install (network down, registry auth, cache corruption). The
/// gate spawns the real package-manager name, so PATH interception is the
/// only seam; `cmd /C bun` resolves `.cmd` shims via PATHEXT.
fn write_failing_bun(dir: &Path) {
    let (name, script) = if cfg!(windows) {
        ("bun.cmd", "@echo off\r\nexit /b 1\r\n".to_string())
    } else {
        ("bun", "#!/bin/sh\nexit 1\n".to_string())
    };
    let path = dir.join(name);
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// No lockfile → no auto-install (unpredictable what would resolve): the
/// gate must not attempt an install (no install meta, no node_modules)
/// and the helper path must still run.
#[test]
#[serial_test::serial]
fn no_lockfile_skips_auto_install() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("db");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("tsconfig.json"), "{}").unwrap();

    let helper_bin = dir.path().join("helper-bin");
    std::fs::create_dir(&helper_bin).unwrap();
    let helper = write_failing_helper(&helper_bin);
    let _guard = crate::testing::EnvRestore::set(&[(
        SCIP_TYPESCRIPT_HELPER_ENV,
        helper.to_string_lossy().as_ref(),
    )]);

    let indexer = TypeScriptSymbolIndexer::new();
    indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("the rebuild completes through the skipped gate");

    let any_key = "scip-typescript npm mypkg 1.0.0 `src/x.ts`/f().";
    assert_eq!(
        indexer.lookup_warnings(&db, any_key).len(),
        1,
        "the helper path ran — its non-zero-exit warning persisted"
    );
    assert_eq!(
        indexer.read_install_state(&db),
        None,
        "no install attempted — no install meta may exist"
    );
    assert!(
        !repo.join("node_modules").exists(),
        "auto-install must not run without a lockfile"
    );
}

/// THE DEGRADE CONTRACT: an install failure is `Ok` with a warning —
/// never `Err` — the previous index stands untouched, the failed state is
/// persisted for the status surfaces, and the failure rides the durable
/// index-warnings channel.
#[test]
#[serial_test::serial]
fn install_failure_degrades_to_stale_but_usable() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("db");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("tsconfig.json"), "{}").unwrap();
    std::fs::write(repo.join("bun.lock"), "").unwrap();

    let helper_bin = dir.path().join("helper-bin");
    std::fs::create_dir(&helper_bin).unwrap();
    let helper = write_failing_helper(&helper_bin);
    let fake_bin = dir.path().join("fake-bin");
    std::fs::create_dir(&fake_bin).unwrap();
    write_failing_bun(&fake_bin);
    let sep = if cfg!(windows) { ";" } else { ":" };
    let path_override = format!(
        "{}{sep}{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _guard = crate::testing::EnvRestore::set(&[
        ("PATH", path_override.as_str()),
        (
            SCIP_TYPESCRIPT_HELPER_ENV,
            helper.to_string_lossy().as_ref(),
        ),
    ]);

    let indexer = TypeScriptSymbolIndexer::new();
    let summary = indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("an install failure must degrade, not fail the rebuild");
    assert_eq!(summary.symbols_indexed, 0, "nothing was indexed");
    assert!(
        summary
            .index_warnings
            .iter()
            .any(|w| w.contains("dependency install failed")),
        "the failure must travel as an index warning: {:?}",
        summary.index_warnings
    );
    assert_eq!(
        indexer.read_install_state(&db).as_deref(),
        Some("failed"),
        "the failed state must be persisted for the status surfaces"
    );
    let any_key = "scip-typescript npm mypkg 1.0.0 `src/x.ts`/f().";
    assert!(
        indexer
            .lookup_warnings(&db, any_key)
            .iter()
            .any(|w| w.contains("dependency install failed")),
        "the failure must ride the durable index-warnings channel"
    );
    assert!(
        !repo.join("node_modules").exists(),
        "a failed install must not leave node_modules behind"
    );
}

/// A failing bun that counts its own invocations (append-per-run into the
/// repo) — the seam for the skip/retry/adopt matrix: the line count IS the
/// "did the package manager start" oracle.
fn write_counting_failing_bun(dir: &Path) {
    let (name, script) = if cfg!(windows) {
        (
            "bun.cmd",
            "@echo off\r\necho run >> install-ran.txt\r\nexit /b 1\r\n".to_string(),
        )
    } else {
        (
            "bun",
            "#!/bin/sh\necho run >> install-ran.txt\nexit 1\n".to_string(),
        )
    };
    let path = dir.join(name);
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// A bun that hangs past any 1 s budget (ping ≈ 1 s per count) — the
/// install-timeout fixture. Never creates node_modules.
fn write_hanging_bun(dir: &Path) {
    let (name, script) = if cfg!(windows) {
        (
            "bun.cmd",
            "@echo off\r\nping -n 10 127.0.0.1 > nul\r\nexit /b 1\r\n".to_string(),
        )
    } else {
        ("bun", "#!/bin/sh\nsleep 9\nexit 1\n".to_string())
    };
    let path = dir.join(name);
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// A helper that hangs past any 1 s budget and never writes the --output
/// file — the index-timeout fixture: the rebuild must bail, not block.
fn write_hanging_helper(dir: &Path) -> PathBuf {
    let (path, script) = if cfg!(windows) {
        (
            dir.join("fake-scip-typescript.cmd"),
            "@echo off\r\nping -n 10 127.0.0.1 > nul\r\nexit /b 3\r\n".to_string(),
        )
    } else {
        (
            dir.join("fake-scip-typescript"),
            "#!/bin/sh\nsleep 9\nexit 3\n".to_string(),
        )
    };
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

/// Pin an mtime to `secs_ago` — the gate compares unix SECONDS, so a
/// same-second rewrite would read as unchanged; stamping makes the matrix
/// deterministic.
fn set_mtime_secs_ago(path: &Path, secs_ago: u64) {
    use std::fs::FileTimes;
    let f = std::fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap();
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(secs_ago);
    f.set_times(FileTimes::new().set_modified(past)).unwrap();
}

fn bun_invocations(repo: &Path) -> usize {
    std::fs::read_to_string(repo.join("install-ran.txt"))
        .map(|s| s.lines().filter(|l| !l.is_empty()).count())
        .unwrap_or(0)
}

/// Item 36: an install that overruns the shared budget is killed (whole
/// tree reaped via the Job Object) and degrades — never an eternal rebuild.
#[test]
#[serial_test::serial]
fn install_that_overruns_the_budget_is_killed_and_degrades() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("db");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("tsconfig.json"), "{}").unwrap();
    std::fs::write(repo.join("bun.lock"), "").unwrap();

    let fake_bin = dir.path().join("fake-bin");
    std::fs::create_dir(&fake_bin).unwrap();
    write_hanging_bun(&fake_bin);
    let sep = if cfg!(windows) { ";" } else { ":" };
    let path_override = format!(
        "{}{sep}{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _guard = crate::testing::EnvRestore::set(&[
        ("PATH", path_override.as_str()),
        (crate::constants::SCIP_CLI_HELPER_TIMEOUT_SECS_ENV, "1"),
    ]);

    let indexer = TypeScriptSymbolIndexer::new();
    let start = std::time::Instant::now();
    let summary = indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("an install timeout must degrade, not fail the rebuild");
    assert!(
        start.elapsed().as_secs() < 8,
        "killed at the 1 s budget, not waited out"
    );
    assert!(
        summary
            .index_warnings
            .iter()
            .any(|w| w.contains("timed out")),
        "the timeout must travel as an index warning: {:?}",
        summary.index_warnings
    );
    assert_eq!(indexer.read_install_state(&db).as_deref(), Some("failed"));
    assert!(
        indexer.read_install_failed(&db).is_some(),
        "the failed install must be remembered for the next gate decision"
    );
}

/// Item 36: a hung scip-typescript index run is killed at the budget and
/// the rebuild bails — no index is written from a partial run.
#[test]
#[serial_test::serial]
fn index_helper_that_overruns_the_budget_is_killed_and_bails() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("db");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("tsconfig.json"), "{}").unwrap();

    let helper_bin = dir.path().join("helper-bin");
    std::fs::create_dir(&helper_bin).unwrap();
    let helper = write_hanging_helper(&helper_bin);
    let _guard = crate::testing::EnvRestore::set(&[
        (crate::constants::SCIP_CLI_HELPER_TIMEOUT_SECS_ENV, "1"),
        (
            SCIP_TYPESCRIPT_HELPER_ENV,
            helper.to_string_lossy().as_ref(),
        ),
    ]);

    let indexer = TypeScriptSymbolIndexer::new();
    let start = std::time::Instant::now();
    let err = indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect_err("a helper timeout must fail the rebuild");
    assert!(
        start.elapsed().as_secs() < 8,
        "killed at the 1 s budget, not waited out"
    );
    assert!(
        format!("{err:#}").contains("timed out"),
        "the failure must name the timeout: {err:#}"
    );
    assert!(
        indexer
            .lookup_warnings(&db, "scip-typescript npm mypkg 1.0.0 `src/x.ts`/f().")
            .iter()
            .any(|w| w.contains("timed out")),
        "the timeout must land on the durable index-warnings channel: later \
         answers from the old index must say why it is stale"
    );
}

/// Item 36 matrix — skip: a second rebuild with unchanged inputs (same
/// lockfile, no node_modules since the failure) does NOT start the package
/// manager again.
#[test]
#[serial_test::serial]
fn second_rebuild_skips_the_package_manager_after_a_recorded_failure() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("db");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("tsconfig.json"), "{}").unwrap();
    std::fs::write(repo.join("bun.lock"), "").unwrap();

    let fake_bin = dir.path().join("fake-bin");
    std::fs::create_dir(&fake_bin).unwrap();
    write_counting_failing_bun(&fake_bin);
    let sep = if cfg!(windows) { ";" } else { ":" };
    let path_override = format!(
        "{}{sep}{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _guard = crate::testing::EnvRestore::set(&[
        ("PATH", path_override.as_str()),
        (SCIP_TYPESCRIPT_HELPER_ENV, {
            let helper_bin = dir.path().join("helper-bin2");
            std::fs::create_dir(&helper_bin).unwrap();
            write_failing_helper(&helper_bin).to_string_lossy().as_ref()
        }),
    ]);

    let indexer = TypeScriptSymbolIndexer::new();
    let first = indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("the first failure degrades");
    assert!(first
        .index_warnings
        .iter()
        .any(|w| w.contains("dependency install failed")));
    assert_eq!(bun_invocations(&repo), 1, "the package manager ran once");

    let second = indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("the skip degrades the same way");
    assert_eq!(
        bun_invocations(&repo),
        1,
        "the second rebuild must not start the package manager"
    );
    assert!(
        second
            .index_warnings
            .iter()
            .any(|w| w.contains("dependency install skipped")),
        "the skip must be visible as a warning: {:?}",
        second.index_warnings
    );
    assert!(
        second
            .index_warnings
            .iter()
            .any(|w| w.contains("dependency install failed")),
        "the skip must replay the recorded failure reason, not erase it: {:?}",
        second.index_warnings
    );
    assert!(
        indexer.read_install_failed(&db).is_some(),
        "the record stands"
    );
}

/// Item 36 matrix — retry: a changed lockfile is a changed problem, so the
/// install runs again despite the remembered failure.
#[test]
#[serial_test::serial]
fn a_changed_lockfile_retries_the_install() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("db");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("tsconfig.json"), "{}").unwrap();
    std::fs::write(repo.join("bun.lock"), "").unwrap();
    set_mtime_secs_ago(&repo.join("bun.lock"), 100);

    let fake_bin = dir.path().join("fake-bin");
    std::fs::create_dir(&fake_bin).unwrap();
    write_counting_failing_bun(&fake_bin);
    let sep = if cfg!(windows) { ";" } else { ":" };
    let path_override = format!(
        "{}{sep}{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let helper_bin = dir.path().join("helper-bin");
    std::fs::create_dir(&helper_bin).unwrap();
    let _guard = crate::testing::EnvRestore::set(&[
        ("PATH", path_override.as_str()),
        (
            SCIP_TYPESCRIPT_HELPER_ENV,
            write_failing_helper(&helper_bin).to_string_lossy().as_ref(),
        ),
    ]);

    let indexer = TypeScriptSymbolIndexer::new();
    let _first = indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("the first failure degrades");
    assert_eq!(bun_invocations(&repo), 1);

    // The lockfile changed since the recorded failure → retry.
    std::fs::write(repo.join("bun.lock"), "changed").unwrap();
    set_mtime_secs_ago(&repo.join("bun.lock"), 50);
    let _second = indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("the retry degrades the same way");
    assert_eq!(
        bun_invocations(&repo),
        2,
        "a changed lockfile must restart the package manager"
    );
}

/// Item 36 matrix — adopt: node_modules newer than at the recorded failure
/// is a manual install and is never overwritten. The adopt writes (marker,
/// state, record clear) are DEFERRED until the helper run produced a usable
/// index — here the helper HANGS and is killed at the budget, so the
/// rebuild bails and the failure record must stand: a rebuild that stamped
/// the marker anyway would let the next rebuild reinstall over the manual
/// install.
#[test]
#[serial_test::serial]
fn a_manual_install_survives_a_failing_helper_run() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("db");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("tsconfig.json"), "{}").unwrap();
    std::fs::write(repo.join("bun.lock"), "").unwrap();

    let fake_bin = dir.path().join("fake-bin");
    std::fs::create_dir(&fake_bin).unwrap();
    write_counting_failing_bun(&fake_bin);
    let sep = if cfg!(windows) { ";" } else { ":" };
    let path_override = format!(
        "{}{sep}{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let helper_bin = dir.path().join("helper-bin");
    std::fs::create_dir(&helper_bin).unwrap();
    let succeeding_helper = write_succeeding_helper(&helper_bin);
    let _guard = crate::testing::EnvRestore::set(&[
        ("PATH", path_override.as_str()),
        (crate::constants::SCIP_CLI_HELPER_TIMEOUT_SECS_ENV, "1"),
        (
            SCIP_TYPESCRIPT_HELPER_ENV,
            succeeding_helper.to_string_lossy().as_ref(),
        ),
    ]);

    let indexer = TypeScriptSymbolIndexer::new();
    let _first = indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("the first failure degrades");
    assert_eq!(bun_invocations(&repo), 1);
    assert!(!repo.join("node_modules").exists());

    // A manual install lands after the failure (node_modules was absent
    // when the failure was recorded); the helper run then hangs and is
    // killed at the budget — the rebuild bails.
    std::fs::create_dir_all(repo.join("node_modules")).unwrap();
    let hanging_helper = write_hanging_helper(&helper_bin);
    let _guard2 = crate::testing::EnvRestore::set(&[(
        SCIP_TYPESCRIPT_HELPER_ENV,
        hanging_helper.to_string_lossy().as_ref(),
    )]);
    let err = indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect_err("a helper killed at the budget must bail the rebuild");
    assert!(
        format!("{err:#}").contains("timed out"),
        "the failure must name the timeout: {err:#}"
    );
    assert_eq!(
        bun_invocations(&repo),
        1,
        "the manual install must never be overwritten by a package-manager run"
    );
    assert!(
        !repo
            .join("node_modules")
            .join(".codesearch-install")
            .is_file(),
        "the marker must not be stamped while the helper run failed"
    );
    assert_eq!(indexer.read_install_state(&db).as_deref(), Some("failed"));
    assert!(
        indexer.read_install_failed(&db).is_some(),
        "a failing helper run must leave the failure record standing"
    );
}

/// Item 36 matrix — adopt, success arm: the same manual install with a
/// helper that succeeds — NOW the deferred writes land: marker stamped,
/// gate state ready, failure record cleared.
#[test]
#[serial_test::serial]
fn a_manual_install_is_adopted_after_a_successful_helper_run() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("db");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("tsconfig.json"), "{}").unwrap();
    std::fs::write(repo.join("bun.lock"), "").unwrap();

    let fake_bin = dir.path().join("fake-bin");
    std::fs::create_dir(&fake_bin).unwrap();
    write_counting_failing_bun(&fake_bin);
    let sep = if cfg!(windows) { ";" } else { ":" };
    let path_override = format!(
        "{}{sep}{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let helper_bin = dir.path().join("helper-bin");
    std::fs::create_dir(&helper_bin).unwrap();
    let _guard = crate::testing::EnvRestore::set(&[
        ("PATH", path_override.as_str()),
        (
            SCIP_TYPESCRIPT_HELPER_ENV,
            write_succeeding_helper(&helper_bin)
                .to_string_lossy()
                .as_ref(),
        ),
    ]);

    let indexer = TypeScriptSymbolIndexer::new();
    let _first = indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("the first failure degrades");
    assert_eq!(bun_invocations(&repo), 1);

    // A manual install lands after the failure; the helper run succeeds,
    // so the adopt completes and the gate reads Ready next time.
    std::fs::create_dir_all(repo.join("node_modules")).unwrap();
    let _second = indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("the adopt path completes through the helper run");
    assert_eq!(
        bun_invocations(&repo),
        1,
        "the manual install must never be overwritten by a package-manager run"
    );
    assert!(
        repo.join("node_modules")
            .join(".codesearch-install")
            .is_file(),
        "the marker must be stamped so the gate reads Ready next time"
    );
    assert_eq!(indexer.read_install_state(&db).as_deref(), Some("ready"));
    assert!(
        indexer.read_install_failed(&db).is_none(),
        "a successful adopt clears the failure record"
    );
}

/// Item 36 matrix — expiry: a failure older than the retry window is
/// retried — a skip must never pin the index stale forever. The capture
/// clock is not injectable, so the record is aged directly through the
/// same meta write the gate reads.
#[test]
#[serial_test::serial]
fn an_expired_failure_record_retries_the_install() {
    let dir = tempfile::TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("db");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("tsconfig.json"), "{}").unwrap();
    std::fs::write(repo.join("bun.lock"), "").unwrap();

    let fake_bin = dir.path().join("fake-bin");
    std::fs::create_dir(&fake_bin).unwrap();
    write_counting_failing_bun(&fake_bin);
    let sep = if cfg!(windows) { ";" } else { ":" };
    let path_override = format!(
        "{}{sep}{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _guard = crate::testing::EnvRestore::set(&[("PATH", path_override.as_str())]);

    let indexer = TypeScriptSymbolIndexer::new();
    let _first = indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("the first failure degrades");
    assert_eq!(bun_invocations(&repo), 1);

    let mut record = indexer
        .read_install_failed(&db)
        .expect("the failure is remembered");
    record.failed_at_secs = record
        .failed_at_secs
        .saturating_sub(INSTALL_FAILURE_RETRY_SECS + 60);
    indexer
        .write_install_failed(&db, Some(&record))
        .expect("the aged record must be writable");

    let _second = indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("the retry degrades the same way");
    assert_eq!(
        bun_invocations(&repo),
        2,
        "an expired record must restart the package manager"
    );
}

/// A run that died between the marker write and the terminal meta write
/// leaves `installing` behind; the gate is the only writer, so the next
/// rebuild must reconcile it — otherwise install-pending sticks forever
/// and every find_impact answer carries the pending warning eternally.
#[test]
#[serial_test::serial]
fn rebuild_reconciles_a_leftover_installing_state() {
    use std::fs::FileTimes;
    let dir = tempfile::TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("db");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("tsconfig.json"), "{}").unwrap();
    std::fs::write(repo.join("bun.lock"), "").unwrap();
    std::fs::create_dir(repo.join("node_modules")).unwrap();
    std::fs::write(repo.join("node_modules").join(".codesearch-install"), b"").unwrap();
    // Pin the mtimes: the marker must read NEWER than the lockfile so the
    // gate short-circuits on Ready (the reconcile path, not a reinstall).
    let stamp = |path: &Path, secs_ago: u64| {
        let f = std::fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap();
        let past = SystemTime::now() - std::time::Duration::from_secs(secs_ago);
        f.set_times(FileTimes::new().set_modified(past)).unwrap();
    };
    stamp(&repo.join("bun.lock"), 100);
    stamp(&repo.join("node_modules").join(".codesearch-install"), 50);

    let helper_bin = dir.path().join("helper-bin");
    std::fs::create_dir(&helper_bin).unwrap();
    let helper = write_failing_helper(&helper_bin);
    let _guard = crate::testing::EnvRestore::set(&[(
        SCIP_TYPESCRIPT_HELPER_ENV,
        helper.to_string_lossy().as_ref(),
    )]);

    let indexer = TypeScriptSymbolIndexer::new();
    // Simulate the crash: the gate said installing, the terminal write
    // never landed.
    indexer
        .write_install_state(&db, Some("installing"))
        .unwrap();
    assert!(indexer.install_pending(&db));

    indexer
        .rebuild(&repo, &db, RebuildScope::Full)
        .expect("the rebuild completes through the Ready short-circuit");
    assert_eq!(
        indexer.read_install_state(&db).as_deref(),
        Some("ready"),
        "the Ready short-circuit must reconcile the leftover installing state"
    );
    assert!(!indexer.install_pending(&db), "the pending flag must lift");
}
