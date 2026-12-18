//! Tests for the rust-analyzer LSP client: framing and URI round trips are
//! pure; the client flow runs against an in-process mock server over a
//! TcpStream pair — no child process, no node/PowerShell dependency.

use super::*;
use std::net::TcpListener;

/// A canned LSP response/notification body.
fn frame(msg: &Value) -> Vec<u8> {
    let mut buf = Vec::new();
    write_frame(&mut buf, msg).unwrap();
    buf
}

/// Respond to `initialize`, and when `report_quiescent` mark quiescent
/// after `initialized`; answer `textDocument/references` with one
/// definition (the anchor) and one call site, accept
/// `didChangeWatchedFiles` silently, answer `shutdown`.
fn mock_server(stream: std::net::TcpStream, report_quiescent: bool) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut writer = stream;
    loop {
        let Some(body) = read_frame(&mut reader) else {
            return;
        };
        let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let id = msg.get("id").and_then(Value::as_i64);
        match (method, id) {
            ("initialize", Some(id)) => {
                let _ = writer.write_all(&frame(&json!({
                    "jsonrpc": "2.0", "id": id, "result": { "capabilities": {} }
                })));
            }
            ("initialized", _) => {
                if report_quiescent {
                    let _ = writer.write_all(&frame(&json!({
                        "jsonrpc": "2.0",
                        "method": "experimental/serverStatus",
                        "params": { "quiescent": true }
                    })));
                }
            }
            ("textDocument/references", Some(id)) => {
                let _ = writer.write_all(&frame(&json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": [
                        { "uri": "file:///C:/repo/src/lib.rs",
                          "range": { "start": { "line": 9, "character": 6 },
                                     "end": { "line": 9, "character": 11 } } },
                        { "uri": "file:///C:/repo/src/main.rs",
                          "range": { "start": { "line": 4, "character": 0 },
                                     "end": { "line": 4, "character": 5 } } }
                    ]
                })));
            }
            ("shutdown", Some(id)) => {
                let _ = writer.write_all(&frame(&json!({
                    "jsonrpc": "2.0", "id": id, "result": Value::Null
                })));
            }
            _ => {}
        }
    }
}

/// Client wired to a live mock server thread. The thread ends on EOF once
/// the test kills the client. Workspace root matches the mock's URIs so
/// relativization is exercised. Runs the initialize handshake — the mock
/// marks quiescent only in reply to `initialized`, and `find_refs_at`
/// waits for that flag.
fn connected_client() -> RustAnalyzerClient {
    connected_client_with(true)
}

/// `report_quiescent = false` builds a server that never reports indexing
/// done — the fixture for the bounded-wait test.
fn connected_client_with(report_quiescent: bool) -> RustAnalyzerClient {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            mock_server(stream, report_quiescent);
        }
    });
    let client_side = std::net::TcpStream::connect(addr).unwrap();
    let read_half = Box::new(client_side.try_clone().unwrap());
    let write_half = Box::new(client_side);
    let client =
        RustAnalyzerClient::over(read_half, write_half, None, 0, PathBuf::from(r"C:\repo"));
    client.initialize().expect("handshake completes");
    client
}

/// Client wired to a socket whose server side the TEST drives directly —
/// a background thread accepts and hands the server-side stream back
/// through a channel, then drains reads so test writes never block. For
/// tests that need frame-exact control over what the "server" sends.
fn connected_with_test_driven_server() -> (RustAnalyzerClient, std::net::TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<std::net::TcpStream>();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        // Signal the server side first, then drain: frames the test writes
        // before draining starts are still buffered by the kernel.
        let _ = tx.send(stream);
        while read_frame(&mut reader).is_some() {}
    });
    // Connect BEFORE waiting on the channel: accept() blocks until a
    // connection arrives, and the kernel backlog holds it between connect
    // and accept, so this order cannot deadlock.
    let client_side = std::net::TcpStream::connect(addr).unwrap();
    let server_side = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("mock server accepts");
    let read_half = Box::new(client_side.try_clone().unwrap());
    let write_half = Box::new(client_side);
    // No initialize() here: the test drives every server frame itself,
    // including the quiescent flag the query path waits on.
    let client =
        RustAnalyzerClient::over(read_half, write_half, None, 0, PathBuf::from(r"C:\repo"));
    (client, server_side)
}

/// Client wired to a mock server that ANSWERS the references request
/// itself: on receiving `textDocument/references` it first sends a
/// server→client REQUEST reusing that id, then the real response. The id
/// is parsed from the received frame. Deterministic where the
/// write-both-then-query shape was not: `request` registers its pending
/// slot BEFORE sending, so anything the server writes after receiving the
/// frame can never arrive to an empty pending map — the race that made
/// the old variant time out under full-suite load.
fn connected_with_responding_server() -> RustAnalyzerClient {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        // Quiescent immediately: the query path's wait ends as soon as the
        // client's reader processes this.
        let _ = writer.write_all(&frame(&json!({
            "jsonrpc": "2.0",
            "method": "experimental/serverStatus",
            "params": { "quiescent": true }
        })));
        while let Some(body) = read_frame(&mut reader) {
            let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                continue;
            };
            if msg.get("method").and_then(Value::as_str) != Some("textDocument/references") {
                continue;
            }
            let id = msg.get("id").cloned().unwrap_or(json!(1));
            // A spec-legal server→client REQUEST colliding with the pending
            // id, then the real answer behind it.
            let _ = writer.write_all(&frame(&json!({
                "jsonrpc": "2.0", "id": id,
                "method": "workspace/applyEdit",
                "params": { "label": "bogus" }
            })));
            let _ = writer.write_all(&frame(&json!({
                "jsonrpc": "2.0", "id": id,
                "result": [{
                    "uri": "file:///C:/repo/src/lib.rs",
                    "range": { "start": { "line": 0, "character": 0 },
                               "end": { "line": 0, "character": 3 } }
                }]
            })));
        }
    });
    let client_side = std::net::TcpStream::connect(addr).unwrap();
    let read_half = Box::new(client_side.try_clone().unwrap());
    let write_half = Box::new(client_side);
    RustAnalyzerClient::over(read_half, write_half, None, 0, PathBuf::from(r"C:\repo"))
}

#[test]
fn framing_roundtrip() {
    let msg = json!({"jsonrpc": "2.0", "id": 7, "method": "x"});
    let mut buf = Vec::new();
    write_frame(&mut buf, &msg).unwrap();
    let mut cursor = std::io::Cursor::new(buf);
    let body = read_frame(&mut cursor).expect("frame readable");
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed, msg);
    assert!(read_frame(&mut cursor).is_none(), "EOF ends the stream");
}

#[test]
fn uri_roundtrip_survives_spaces_and_drive_letters() {
    // The drive-letter shape is Windows-only; space encoding is checked
    // against each platform's own absolute form.
    #[cfg(windows)]
    {
        let p = PathBuf::from(r"C:\repo dir\src\lib.rs");
        assert_eq!(path_to_uri(&p), "file:///C:/repo%20dir/src/lib.rs");
        assert_eq!(uri_to_path("file:///C:/repo%20dir/src/lib.rs").unwrap(), p);
    }
    #[cfg(not(windows))]
    {
        let p = PathBuf::from("/home/repo dir/src/lib.rs");
        assert_eq!(path_to_uri(&p), "file:///home/repo%20dir/src/lib.rs");
        assert_eq!(
            uri_to_path("file:///home/repo%20dir/src/lib.rs").unwrap(),
            p
        );
    }

    let p = PathBuf::from("/home/u/x.rs");
    assert_eq!(path_to_uri(&p), "file:///home/u/x.rs");
    assert_eq!(uri_to_path("file:///home/u/x.rs").unwrap(), p);
    assert!(uri_to_path("https://x/y").is_err());
}

/// Windows-only: the fixture is Windows-shaped (C:\repo workspace,
/// file:///C:/ URIs, backslash relatives). The platform-independent wire
/// contract is covered by framing_roundtrip.
#[test]
#[serial_test::serial]
#[cfg(windows)]
fn references_map_to_pipeline_refs_with_the_anchor_as_definition() {
    let client = connected_client();
    let file = PathBuf::from(r"C:\repo\src\lib.rs");
    let refs = client
        .find_refs_at(&file, 9, 6)
        .expect("references answered");
    assert_eq!(refs.references.len(), 2);
    assert_eq!(refs.references[0].kind, "definition", "the anchor itself");
    assert_eq!(refs.references[0].start_line, 10, "0-based -> 1-based");
    assert_eq!(
        refs.references[0].file.to_str().unwrap(),
        r"src\lib.rs",
        "relativized against the workspace root"
    );
    assert_eq!(refs.references[1].kind, "call");
    assert_eq!(refs.references[1].file.to_str().unwrap(), r"src\main.rs");
    client.kill();
}

#[test]
fn update_sends_did_change_watched_files() {
    let client = connected_client();
    let outcome = client
        .update(
            &[PathBuf::from(r"C:\repo\src\a.rs")],
            &[PathBuf::from(r"C:\repo\src\b.rs")],
        )
        .expect("notification accepted");
    assert_eq!(outcome, UpdateOutcome::Applied(2));
    client.kill();
}

/// A server that never reports quiescent: the bounded wait must give up
/// with the fallback error, never hang the query path.
#[test]
#[serial_test::serial]
fn find_refs_at_gives_up_when_indexing_never_finishes() {
    let _env = crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_RUST_INDEXING_TIMEOUT_SECS_ENV,
        "1",
    )]);
    let client = connected_client_with(false);
    let err = client
        .find_refs_at(&PathBuf::from(r"C:\repo\src\lib.rs"), 9, 6)
        .unwrap_err();
    assert!(
        err.to_string().contains("still indexing after 1s"),
        "got: {err:#}"
    );
    client.kill();
}

/// A server→client REQUEST (method + id) colliding with the pending
/// request's id must never be delivered as the answer: the real response
/// that follows is. Regression pin for the reader's method-bearing skip —
/// without it the bogus frame answers with Null and the query reads as an
/// empty-but-complete reference set. The mock responds to the client's
/// request (id parsed from it), so the collision + answer are written only
/// once the pending slot exists — deterministic under any load.
#[test]
fn server_request_with_colliding_id_is_not_delivered_as_a_response() {
    let client = connected_with_responding_server();
    let refs = client
        .find_refs_at(&PathBuf::from(r"C:\repo\src\lib.rs"), 0, 0)
        .expect("the real response answers the pending request");
    assert_eq!(refs.references.len(), 1, "got: {:?}", refs.references);
    client.kill();
}

/// The quiescent flag must store BOTH directions: after `true` unblocked a
/// query, a `false` (fresh re-indexing triggered by an update) must re-arm
/// the wait. Regression pin for the one-directional `if q { store(true) }`.
#[test]
fn quiescent_flag_stores_false_after_true() {
    use std::sync::atomic::Ordering;
    let (client, mut server) = connected_with_test_driven_server();
    let send_status = |server: &mut std::net::TcpStream, q: bool| {
        let _ = server.write_all(&frame(&json!({
            "jsonrpc": "2.0",
            "method": "experimental/serverStatus",
            "params": { "quiescent": q }
        })));
    };
    let wait_flag = |client: &RustAnalyzerClient, expected: bool| {
        for _ in 0..40 {
            if client.quiescent.load(Ordering::SeqCst) == expected {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("quiescent flag never reached {expected}");
    };
    send_status(&mut server, true);
    wait_flag(&client, true);
    send_status(&mut server, false);
    wait_flag(&client, false);
    send_status(&mut server, true);
    wait_flag(&client, true);
    client.kill();
}

/// One-shot measurement driver for the todo #339 resident cost (item 16):
/// cold start (spawn → workspace loaded → first position-based answer)
/// against a REAL repo. Never runs in CI:
///
/// ```text
/// CODESEARCH_MEASURE_RUST_REPO=C:/path/to/repo \
///   CODESEARCH_SCIP_RUST_INDEXING_TIMEOUT_SECS=1200 \
///   cargo test -p codesearch-core --lib -- --ignored --nocapture measure_rust_resident_cold_start
/// ```
///
/// The indexing-timeout override is REQUIRED in practice: a cold
/// rust-analyzer load of any real workspace exceeds the 30 s default, and
/// the bounded wait falling back to the stored index IS the production
/// behaviour this measurement deliberately steps around. Sample
/// `rust-analyzer` working-set from outside (Get-Process) while this runs
/// to record the memory held per project.
#[test]
#[ignore = "measurement driver — needs CODESEARCH_MEASURE_RUST_REPO"]
#[serial_test::serial]
fn measure_rust_resident_cold_start() {
    let repo = std::env::var("CODESEARCH_MEASURE_RUST_REPO")
        .expect("set CODESEARCH_MEASURE_RUST_REPO=<repo path>");
    let root = PathBuf::from(repo);
    assert!(root.join("Cargo.toml").is_file(), "not a Rust root");
    let helper =
        crate::symbols::scip_cli::find_on_path("rust-analyzer").expect("rust-analyzer on PATH");

    let start = std::time::Instant::now();
    super::RUST_WORKSPACE_POOL
        .prewarm(&helper, &root, &root)
        .expect("resident load");
    let cold = start.elapsed();

    let target = root.join("core/src/constants.rs");
    let start2 = std::time::Instant::now();
    let refs = super::RUST_WORKSPACE_POOL
        .query_if_resident(&root, |client| client.find_refs_at(&target, 40, 12))
        .expect("query")
        .expect("resident after prewarm");
    let first = start2.elapsed();
    println!(
        "MEASURE rust resident: cold_start={cold:?} first_answer={first:?} refs={} warnings={:?}",
        refs.references.len(),
        refs.warnings,
    );
    super::RUST_WORKSPACE_POOL.evict(&root);
}

/// Clearing the staleness after a successful flush keeps the batch path's
/// own warnings: they describe the stored index, not the resident, and a
/// partial index must not read as complete after the next edit flush.
#[test]
#[serial_test::serial]
fn clearing_staleness_keeps_the_batch_warnings() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    crate::symbols::get_shared_scip_env(&db).expect("shared env");

    set_rust_index_warning(&db, Some(RUST_WATCHER_STALE_WARNING));
    let batch = "rust-analyzer exited with exit code: 101 for /repo — index may be incomplete";
    set_rust_index_warning(&db, Some(batch));
    set_rust_index_warning(
        &db,
        Some(&format!(
            "{RUST_WATCHER_STALE_WARNING} (last flush: dead pipe)"
        )),
    );

    set_rust_index_warning(&db, None);

    let env = crate::symbols::get_shared_scip_env(&db).unwrap();
    let meta =
        crate::lmdb_registry::open_named_db::<Str, Str>(&env, crate::constants::SCIP_META_DB_NAME)
            .unwrap()
            .expect("meta db");
    let rtxn = env.read_txn().unwrap();
    let raw = meta
        .get(&rtxn, crate::constants::SCIP_RUST_INDEX_WARNINGS_KEY)
        .unwrap()
        .expect("key always written");
    let list: Vec<String> = serde_json::from_str(raw).unwrap();
    assert_eq!(
        list,
        vec![batch.to_string()],
        "only the batch warning stays"
    );
}

/// A successful flush records the forwarded files; a batch rebuild clears
/// the registry. The merge consults this set to drop ghost call sites.
#[test]
#[serial_test::serial]
fn flushed_files_record_and_clear() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();
    clear_flushed_files(root);

    record_flushed_files(
        root,
        &[root.join("src").join("lib.rs"), root.join("src\\back.rs")],
        &[root.join("old.rs")],
    );
    let flushed = flushed_files(root);
    assert!(flushed.contains("src/lib.rs"), "got: {flushed:?}");
    assert!(
        flushed.contains("src/back.rs"),
        "backslashes normalize, got: {flushed:?}"
    );
    assert!(
        flushed.contains("old.rs"),
        "deleted files register too, got: {flushed:?}"
    );

    clear_flushed_files(root);
    assert!(
        flushed_files(root).is_empty(),
        "rebuild resets the registry"
    );
}
