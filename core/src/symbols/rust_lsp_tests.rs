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
