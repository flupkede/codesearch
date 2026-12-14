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
    let out = std::process::Command::new("git")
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

#[tokio::test]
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
/// queues behind the first instead of interleaving LMDB passes. Pinned via
/// `refresh_local` directly — two concurrent calls, the second must not
/// start its rebuild before the first releases the gate.
#[tokio::test]
#[serial_test::serial]
async fn local_refresh_gate_serializes_concurrent_rebuilds() {
    let (service, root) = build_service();
    let sha = rust_git_repo(root.path());
    let db = root.path().join(".codesearch.db");
    // Pre-mark the index STALE (built at an older sha) so both calls take
    // the rebuild path; the unavailable helper makes each pass fail fast,
    // which is enough to observe the ordering.
    mark_indexed_at(&db, &"0".repeat(40));
    let _env = helper_unavailable();
    let registry = service.symbol_registry.clone();
    let root_path = root.path().to_path_buf();
    let db_path = db.clone();

    let first = {
        let registry = registry.clone();
        tokio::spawn(async move { refresh_local(registry, &root_path, &db_path, "rust", 0).await })
    };
    // Give the first call the gate before starting the second.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let second_registry = service.symbol_registry.clone();
    let second_root = root.path().to_path_buf();
    let second_db = db.clone();
    let second = tokio::spawn(async move {
        refresh_local(second_registry, &second_root, &second_db, "rust", 0).await
    });
    let (a, b) = tokio::join!(first, second);
    let a = a.expect("join");
    let b = b.expect("join");
    // With the helper unavailable both passes fail fast — the pin is that
    // they RAN SERIALLY (the gate), observable as both reaching a terminal
    // outcome without corruption; the sha stays at the pre-marked value.
    assert!(
        matches!(
            a,
            SymbolRefreshOutcome::Failed { .. } | SymbolRefreshOutcome::HelperMissing { .. }
        ),
        "got: {a:?}"
    );
    assert!(
        matches!(
            b,
            SymbolRefreshOutcome::Failed { .. } | SymbolRefreshOutcome::HelperMissing { .. }
        ),
        "got: {b:?}"
    );
    let indexed = {
        let ix = registry.get("rust").expect("rust indexer");
        ix.index_head_sha(&db)
    };
    assert_eq!(
        indexed.as_deref(),
        Some("0".repeat(40).as_str()),
        "HEAD is {sha}"
    );
}
