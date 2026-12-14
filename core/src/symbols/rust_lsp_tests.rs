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
    let p = PathBuf::from(r"C:\repo dir\src\lib.rs");
    let uri = path_to_uri(&p);
    assert_eq!(uri, "file:///C:/repo%20dir/src/lib.rs");
    assert_eq!(uri_to_path(&uri).unwrap(), p);

    let p = PathBuf::from("/home/u/x.rs");
    assert_eq!(path_to_uri(&p), "file:///home/u/x.rs");
    assert_eq!(uri_to_path("file:///home/u/x.rs").unwrap(), p);
    assert!(uri_to_path("https://x/y").is_err());
}

#[test]
#[serial_test::serial]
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
/// empty-but-complete reference set.
#[test]
fn server_request_with_colliding_id_is_not_delivered_as_a_response() {
    let (client, mut server) = connected_with_test_driven_server();
    // Quiescent so the query proceeds, then let the request arrive.
    let _ = server.write_all(&frame(&json!({
        "jsonrpc": "2.0",
        "method": "experimental/serverStatus",
        "params": { "quiescent": true }
    })));
    std::thread::sleep(std::time::Duration::from_millis(100));
    // The client's first request carries id 1 (initialize was skipped, so
    // the counter starts fresh). A spec-legal server request reusing id 1
    // must be skipped; the real response behind it delivered.
    let _ = server.write_all(&frame(&json!({
        "jsonrpc": "2.0", "id": 1,
        "method": "workspace/applyEdit",
        "params": { "label": "bogus" }
    })));
    let _ = server.write_all(&frame(&json!({
        "jsonrpc": "2.0", "id": 1,
        "result": [{
            "uri": "file:///C:/repo/src/lib.rs",
            "range": { "start": { "line": 0, "character": 0 },
                       "end": { "line": 0, "character": 3 } }
        }]
    })));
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
