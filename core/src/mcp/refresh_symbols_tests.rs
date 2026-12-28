//! `refresh_symbol_index` contract tests: routing refusals, the fresh
//! no-op (which must not need a helper), helper-missing and timeout
//! outcomes, and the outcome serialization shape. Env-mutating tests are
//! serialised per the repo rule.

use super::{refresh_local, CodesearchService, SymbolRefreshOutcome};
use crate::lmdb_registry::open_named_db;
use crate::mcp::find_impact::find_impact_tests::build_service;
use crate::mcp::types::RefreshSymbolsRequest;
use heed::types::Str;
use rmcp::handler::server::wrapper::Parameters;
use std::path::Path;

fn request(language: Option<&str>, timeout_secs: Option<u64>) -> RefreshSymbolsRequest {
    RefreshSymbolsRequest {
        language: language.map(str::to_string),
        timeout_secs,
        project: None,
        group: None,
        cwd: None,
    }
}

async fn tool_text(service: &CodesearchService, req: RefreshSymbolsRequest) -> String {
    let result = service
        .refresh_symbol_index(Parameters(req))
        .await
        .expect("tool result");
    result
        .content
        .first()
        .and_then(|c| c.as_text())
        .expect("text content")
        .text
        .clone()
}

fn git(repo: &Path, args: &[&str]) -> String {
    // Scrub the hook git env: under a pre-push QC gate the process
    // inherits GIT_DIR/GIT_WORK_TREE of the REAL repo, and unscrubbed
    // config/commit calls then land on the live branch instead of the
    // fixture (observed as empty "init" commits on the checked-out
    // branch during gate runs).
    let out = crate::db_discovery::repos::test_support::scrub_hook_git_env(
        &mut std::process::Command::new("git"),
    )
    .args(args)
    .current_dir(repo)
    .output()
    .expect("git on PATH");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Fixture root with a Rust entrypoint and a git HEAD; returns the HEAD sha.
fn rust_git_repo(root: &Path) -> String {
    std::fs::write(root.join("Cargo.toml"), b"[package]\n").expect("Cargo.toml");
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.email", "t@example.test"]);
    git(root, &["config", "user.name", "t"]);
    git(root, &["commit", "--allow-empty", "-q", "-m", "init"]);
    git(root, &["rev-parse", "HEAD"])
}

/// Marks the rust index as built at `sha`: head-sha + rebuild-ts meta, the
/// exact keys the batch rebuild writes. `has_index` = scip dir + ts.
fn mark_indexed_at(db_path: &Path, sha: &str) {
    let env = crate::symbols::get_shared_scip_env(db_path).expect("shared scip env");
    let meta = open_named_db::<Str, Str>(&env, crate::constants::SCIP_META_DB_NAME)
        .expect("meta db open")
        .expect("meta db");
    let mut wtxn = env.write_txn().expect("wtxn");
    meta.put(&mut wtxn, crate::constants::SCIP_RUST_HEAD_SHA_KEY, sha)
        .expect("put sha");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    meta.put(
        &mut wtxn,
        crate::constants::SCIP_RUST_REBUILD_TIMESTAMP_KEY,
        &now.to_string(),
    )
    .expect("put ts");
    wtxn.commit().expect("commit");
}

/// The helper override pointing nowhere: if a test reaches the availability
/// gate it must fail FAST as `helper_missing`, never run a real
/// `rust-analyzer scip` for minutes.
fn helper_unavailable() -> crate::testing::EnvRestore {
    crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_RUST_HELPER_ENV,
        "Z:/nonexistent/scip-helper",
    )])
}

#[test]
fn outcome_serializes_the_action_tag() {
    let v = serde_json::to_value(SymbolRefreshOutcome::Fresh {
        index_head_sha: "abc".to_string(),
    })
    .unwrap();
    assert_eq!(v["action"], "fresh");
    assert_eq!(v["index_head_sha"], "abc");
    let v = serde_json::to_value(SymbolRefreshOutcome::TimedOut { timeout_secs: 5 }).unwrap();
    assert_eq!(v["action"], "timed_out");
    let v = serde_json::to_value(SymbolRefreshOutcome::Busy).unwrap();
    assert_eq!(v["action"], "busy");
    let v = serde_json::to_value(SymbolRefreshOutcome::Rebuilt {
        index_head_sha: "abc".to_string(),
        duration_ms: 12,
        warnings: vec!["w".to_string()],
    })
    .unwrap();
    assert_eq!(v["action"], "rebuilt");
    assert_eq!(v["duration_ms"], 12);
    assert_eq!(v["warnings"][0], "w");
}

/// The shared fresh no-op predicate (todo #377): a same-HEAD index is a
/// no-op UNLESS a degraded-restore record is set — the watcher ignores
/// obj/, so nothing else would ever trigger the rebuild that re-observes
/// the restore state while the feed is dead.
#[test]
fn fresh_shortcut_is_blocked_by_a_degraded_restore_record() {
    let sha = || Some("abc123".to_string());
    assert!(crate::symbols::fresh_shortcut(true, sha(), sha(), false));
    assert!(!crate::symbols::fresh_shortcut(true, sha(), sha(), true));
    assert!(
        !crate::symbols::fresh_shortcut(true, Some("old".to_string()), sha(), false),
        "a stale index is never fresh"
    );
    assert!(!crate::symbols::fresh_shortcut(false, sha(), sha(), false));
    assert!(!crate::symbols::fresh_shortcut(true, None, sha(), false));
}

/// A degraded-restore record blocks the fresh no-op on the LOCAL path
/// too (todo #377): at the same HEAD nothing else would ever trigger the
/// rebuild that re-observes the restore state. Same shape as the rust
/// fresh test, but csharp plus a seeded record; the dummy helper (exists,
/// fails on execution) proves the fallthrough order — availability passes,
/// the rebuild is attempted, the spawn fails → `failed`. A missing env
/// path would NOT make the helper unavailable: the C# resolver falls
/// back to the default search (real helper on a dev machine, none in CI).
#[tokio::test]
#[serial_test::serial]
async fn a_degraded_record_blocks_the_local_fresh_no_op() {
    let (service, root) = build_service();
    std::fs::write(root.path().join("FakeSolution.sln"), b"Solution File").expect("sln");
    git(root.path(), &["init", "-q", "-b", "main"]);
    git(root.path(), &["config", "user.email", "t@example.test"]);
    git(root.path(), &["config", "user.name", "t"]);
    git(
        root.path(),
        &["commit", "--allow-empty", "-q", "-m", "init"],
    );
    let sha = git(root.path(), &["rev-parse", "HEAD"]);
    let db = root.path().join(".codesearch.db");
    // A complete csharp index at HEAD plus a degraded-restore record —
    // the exact keys `has_index`/`index_head_sha`/`restore_degraded` read.
    let env = crate::symbols::get_shared_scip_env(&db).expect("shared scip env");
    let meta = open_named_db::<Str, Str>(&env, crate::constants::SCIP_META_DB_NAME)
        .expect("meta db open")
        .expect("meta db");
    let mut wtxn = env.write_txn().expect("wtxn");
    meta.put(&mut wtxn, crate::constants::SCIP_HEAD_SHA_KEY, sha.as_str())
        .expect("put sha");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    meta.put(
        &mut wtxn,
        crate::constants::SCIP_REBUILD_TIMESTAMP_KEY,
        &now.to_string(),
    )
    .expect("put ts");
    meta.put(
        &mut wtxn,
        crate::constants::SCIP_KEY_FORMAT_KEY,
        crate::constants::SCIP_KEY_FORMAT,
    )
    .expect("put key format");
    meta.put(
        &mut wtxn,
        crate::constants::SCIP_RESTORE_DEGRADED_KEY,
        r#"{"failed":1,"projects":[{"name":"Src/Broken.csproj","error":"error NU1301"}],"overflow":0}"#,
    )
    .expect("put record");
    wtxn.commit().expect("commit");
    // Dummy helper (exists, fails on execution) — deterministic on every
    // machine; see the test doc comment.
    let helper_root = tempfile::tempdir().expect("helper dir");
    let helper = helper_root.path().join(if cfg!(windows) {
        "scip-csharp.exe"
    } else {
        "scip-csharp"
    });
    std::fs::write(&helper, b"dummy").expect("dummy helper");
    let _env = crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_CSHARP_HELPER_ENV,
        helper.to_string_lossy().as_ref(),
    )]);

    let text = tool_text(&service, request(Some("csharp"), None)).await;
    let v: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(
        v["results"][0]["outcome"]["action"], "failed",
        "a degraded record must block the fresh no-op and reach the attempted \
         rebuild (the dummy helper makes the spawn failure deterministic), got: {text}"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn unknown_language_is_refused_with_the_installed_list() {
    let (service, _root) = build_service();
    let text = tool_text(&service, request(Some("klingon"), None)).await;
    assert!(text.contains("Unknown language 'klingon'"), "got: {text}");
    assert!(
        text.contains("rust"),
        "the list must name rust, got: {text}"
    );
}

/// The core contract: stored sha == HEAD → `fresh`, and the check runs
/// BEFORE helper availability — a current index needs no helper. The
/// unavailable-helper override is the safety net: if the fresh check
/// regresses, the answer degrades to `helper_missing` (fast) instead of
/// running a real `rust-analyzer scip`.
#[tokio::test]
#[serial_test::serial]
async fn fresh_rust_index_is_a_no_op_that_needs_no_helper() {
    let (service, root) = build_service();
    let sha = rust_git_repo(root.path());
    let db = root.path().join(".codesearch.db");
    mark_indexed_at(&db, &sha);
    let _env = helper_unavailable();

    let text = tool_text(&service, request(Some("rust"), None)).await;
    let v: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(v["results"][0]["language"], "rust", "got: {text}");
    assert_eq!(v["results"][0]["outcome"]["action"], "fresh", "got: {text}");
    assert_eq!(v["results"][0]["outcome"]["index_head_sha"], sha);
    assert_eq!(v["refreshed"], false, "a no-op is not a refresh: {text}");
}

#[tokio::test]
#[serial_test::serial]
async fn missing_helper_reports_helper_missing_with_hint() {
    let (service, root) = build_service();
    std::fs::write(root.path().join("Cargo.toml"), b"[package]\n").expect("Cargo.toml");
    let _env = helper_unavailable();

    let text = tool_text(&service, request(Some("rust"), None)).await;
    let v: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(
        v["results"][0]["outcome"]["action"], "helper_missing",
        "got: {text}"
    );
    assert!(
        v["results"][0]["outcome"]["hint"]
            .as_str()
            .is_some_and(|h| !h.is_empty()),
        "the hint must name the install path, got: {text}"
    );
}

/// A language whose entrypoint is absent is `not_applicable`, not an error:
/// asking for python on a Rust-only repo is a normal agent mistake.
#[tokio::test]
#[serial_test::serial]
async fn wrong_language_for_the_repo_reports_not_applicable() {
    let (service, root) = build_service();
    std::fs::write(root.path().join("Cargo.toml"), b"[package]\n").expect("Cargo.toml");
    let _env = helper_unavailable();

    let text = tool_text(&service, request(Some("python"), None)).await;
    let v: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(
        v["results"][0]["outcome"]["action"], "not_applicable",
        "got: {text}"
    );
}

/// The wait budget is honoured: a helper that runs long past a 1s budget
/// answers `timed_out` (the detached pass keeps running; the gate stays
/// held so a retry cannot interleave LMDB writes).
#[tokio::test]
#[serial_test::serial]
async fn slow_helper_hits_the_wait_budget_and_reports_timed_out() {
    let (service, root) = build_service();
    std::fs::write(root.path().join("Cargo.toml"), b"[package]\n").expect("Cargo.toml");
    let helper_root = tempfile::tempdir().expect("helper dir");
    #[cfg(windows)]
    let helper = {
        let script = helper_root.path().join("rust-analyzer.cmd");
        std::fs::write(&script, "@echo off\r\nping -n 6 127.0.0.1 >nul\r\n").expect("script");
        script
    };
    #[cfg(not(windows))]
    let helper = {
        use std::os::unix::fs::PermissionsExt;
        let script = helper_root.path().join("rust-analyzer");
        std::fs::write(&script, "#!/bin/sh\nsleep 5\n").expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    };
    let _env = crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_RUST_HELPER_ENV,
        helper.to_string_lossy().as_ref(),
    )]);

    let text = tool_text(&service, request(Some("rust"), Some(1))).await;
    let v: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(
        v["results"][0]["outcome"]["action"], "timed_out",
        "got: {text}"
    );
    assert_eq!(v["results"][0]["outcome"]["timeout_secs"], 1);
}

/// A repo with no applicable entrypoint answers the no-languages refusal
/// instead of an empty results array.
#[tokio::test]
async fn no_applicable_language_is_reported_not_silently_empty() {
    let (service, _root) = build_service();
    let text = tool_text(&service, request(None, None)).await;
    assert!(text.contains("No symbol language applies"), "got: {text}");
}

/// The local-mode gate serializes: a second refresh for the same language
/// queues behind the first instead of interleaving LMDB passes. The first
/// helper BLOCKS on a release file while holding the gate, so "the second
/// helper has not started" is observable as its marker staying absent —
/// deleting the gate makes this test fail (both helpers would run at once).
#[tokio::test]
#[serial_test::serial]
async fn local_refresh_gate_serializes_concurrent_rebuilds() {
    let (service, root) = build_service();
    std::fs::write(root.path().join("Cargo.toml"), b"[package]\n").expect("Cargo.toml");
    let db = root.path().join(".codesearch.db");
    let helper_root = tempfile::tempdir().expect("helper dir");
    let marker1 = helper_root.path().join("ran1");
    let marker2 = helper_root.path().join("ran2");
    let release = helper_root.path().join("release");
    let m1 = marker1.to_string_lossy().replace('\\', "/");
    let m2 = marker2.to_string_lossy().replace('\\', "/");
    let rel = release.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    let helper = {
        let script = helper_root.path().join("rust-analyzer.cmd");
        std::fs::write(
            &script,
            format!(
                "@echo off\r\nif exist \"{m1}\" goto second\r\n(echo ran) > \"{m1}\"\r\nset /a n=0\r\n:wait\r\nif exist \"{rel}\" exit /b 1\r\nif %n% GEQ 150 exit /b 1\r\nping -n 2 127.0.0.1 >nul\r\nset /a n=n+1\r\ngoto wait\r\n:second\r\n(echo ran) > \"{m2}\"\r\nexit /b 1\r\n"
            ),
        )
        .expect("script");
        script
    };
    #[cfg(not(windows))]
    let helper = {
        use std::os::unix::fs::PermissionsExt;
        let script = helper_root.path().join("rust-analyzer");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ -e '{m1}' ]; then echo ran > '{m2}'; exit 1; fi\necho ran > '{m1}'\nn=0\nwhile [ ! -e '{rel}' ] && [ $n -lt 150 ]; do sleep 0.2; n=$((n+1)); done\nexit 1\n"
            ),
        )
        .expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    };
    let _env = crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_RUST_HELPER_ENV,
        helper.to_string_lossy().as_ref(),
    )]);
    let registry = service.symbol_registry.clone();
    let root_path = root.path().to_path_buf();
    let db_path = db.clone();

    let first = {
        let registry = registry.clone();
        let root_path = root_path.clone();
        let db_path = db_path.clone();
        tokio::spawn(async move { refresh_local(registry, &root_path, &db_path, "rust", 0).await })
    };
    // Wait until the first helper actually started (it holds the gate).
    let started = {
        let mut ok = false;
        for _ in 0..100 {
            if marker1.exists() {
                ok = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        ok
    };
    assert!(started, "the first helper must start within 10s");

    let second_registry = service.symbol_registry.clone();
    let second = tokio::spawn(async move {
        refresh_local(second_registry, &root_path, &db_path, "rust", 0).await
    });
    // While the first holds the gate, the second must still be QUEUED: its
    // helper has not run. This is the assertion a gate-less build fails.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !marker2.exists(),
        "the second helper ran while the first still held the gate — \
         LOCAL_REFRESH_GATE is not serializing"
    );

    // Release the first helper; both passes then run to their (failing)
    // outcome and the second helper finally starts.
    std::fs::write(&release, b"go").expect("release");
    let (a, b) = tokio::join!(first, second);
    let a = a.expect("join");
    let b = b.expect("join");
    assert!(
        matches!(a, SymbolRefreshOutcome::Failed { .. }),
        "the dummy helper produces no scip output — got: {a:?}"
    );
    assert!(
        matches!(b, SymbolRefreshOutcome::Failed { .. }),
        "got: {b:?}"
    );
    assert!(
        marker2.exists(),
        "the queued second helper must eventually run"
    );
}
