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
/// waits for that flag. Windows-only caller (the fixture is Windows-shaped).
#[cfg(windows)]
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
/// through a channel. The TEST owns all reads of the client's frames; no
/// drain thread may compete for them (a second reader eating a frame
/// left the frame-exact tests hanging on a read that never came — the
/// kernel wakes one of two competing readers unpredictably).
fn connected_with_test_driven_server() -> (RustAnalyzerClient, std::net::TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<std::net::TcpStream>();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let _ = tx.send(stream);
    });
    // Connect BEFORE waiting on the channel: accept() blocks until a
    // connection arrives, and the kernel backlog holds it between connect
    // and accept, so this order cannot deadlock. The client's few small
    // frames sit in the kernel buffers until the test reads them.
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

/// The Rust resident pool holds ONE workspace by default: a second
/// resident doubles peak memory for a workload that almost always
/// targets one repo. Pin the default so a bump is a deliberate change.
#[test]
#[serial_test::serial]
fn rust_resident_pool_defaults_to_one_workspace() {
    let _env = crate::testing::EnvRestore::set(&[]);
    assert_eq!(
        crate::constants::DEFAULT_SCIP_RUST_MAX_RESIDENT_WORKSPACES,
        1,
        "bumping this doubles resident memory; see todo #384 item 8"
    );
}

/// Measures the resident rust-analyzer's peak committed memory on a
/// real repo (todo #384 item 10). Ignored by default: it needs a real
/// repo path in `CODESEARCH_RESIDENT_MEASURE_REPO`, a rust-analyzer on
/// PATH (or `CODESEARCH_SCIP_RUST_HELPER`), and minutes for the initial
/// load. Run explicitly with `--ignored --nocapture`.
#[test]
#[serial_test::serial]
#[ignore]
fn resident_peak_memory_on_a_real_repo() {
    // The initial load of a large repo takes minutes; the default 30s
    // quiescent wait is for queries, not for this measurement.
    let _env = crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_RUST_INDEXING_TIMEOUT_SECS_ENV,
        "900",
    )]);
    let repo = std::env::var("CODESEARCH_RESIDENT_MEASURE_REPO")
        .map(PathBuf::from)
        .unwrap_or_else(|_| panic!("set CODESEARCH_RESIDENT_MEASURE_REPO to the repo to measure"));
    let helper = std::env::var(crate::constants::SCIP_RUST_HELPER_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("rust-analyzer"));
    // The measurement wants the TRUE peak, so it uses its own cap
    // (CODESEARCH_RESIDENT_MEASURE_HEAP_CAP, default 8 GiB) — the
    // production 3 GiB cap is a policy decision that the numbers inform.
    let heap_cap: u64 = std::env::var("CODESEARCH_RESIDENT_MEASURE_HEAP_CAP")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8 * 1024 * 1024 * 1024);
    eprintln!(
        "MEASURE: spawning {} on {} (heap cap {heap_cap} bytes)",
        helper.display(),
        repo.display(),
    );
    let client =
        RustAnalyzerClient::spawn_managed(&helper, &repo, heap_cap).expect("resident spawn");

    // Phase 1: initial load + one references query (refs_for_line waits
    // for quiescence first, so this measures the loaded steady state).
    let probe = repo.join("core/src/symbols/rust_lsp.rs");
    let symbols = match client.document_symbols(&probe) {
        Ok(symbols) => symbols,
        Err(e) => {
            eprintln!(
                "MEASURE: document symbols failed: {e:#} — is the helper still alive? cap too low?"
            );
            panic!("no document symbols: {e:#}");
        }
    };
    let target = symbols
        .iter()
        .find(|s| s.name == "kill")
        .expect("the kill method exists in rust_lsp.rs");
    let lookup = client
        .refs_for_line(&probe, target.range_start_line + 1)
        .expect("a live answer once loaded");
    let refs = match lookup {
        crate::symbols::resident::PositionLookup::Live { references, .. } => references.len(),
        crate::symbols::resident::PositionLookup::Busy => {
            panic!("still indexing past the wait budget")
        }
    };
    let peak_loaded = client.peak_working_set();
    eprintln!("MEASURE: after load + find_impact: {refs} refs, peak = {peak_loaded:?} bytes");

    // Phase 2: an edit (a scratch file outside any mod tree, removed
    // afterwards) + the incremental update a watcher would forward.
    // The guard removes the file even when a later expect panics: a
    // stray .rs in the source tree would be commitable noise.
    struct ScratchGuard(std::path::PathBuf);
    impl Drop for ScratchGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let scratch = repo.join("core/src/symbols/measure_scratch.rs");
    std::fs::write(&scratch, "pub fn measure_scratch_fn() {}\n").unwrap();
    let _scratch_guard = ScratchGuard(scratch.clone());
    let outcome = client
        .update(std::slice::from_ref(&scratch), &[])
        .expect("update accepted");
    let lookup = client
        .refs_for_line(&scratch, 1)
        .expect("the scratch symbol answers");
    let scratch_refs = match lookup {
        crate::symbols::resident::PositionLookup::Live { references, .. } => references.len(),
        crate::symbols::resident::PositionLookup::Busy => 0,
    };
    let peak_edited = client.peak_working_set();
    eprintln!(
        "MEASURE: after edit + update ({outcome:?}): {scratch_refs} refs, peak = {peak_edited:?} bytes"
    );

    // Restore the tree and the resident's view, then report.
    let _ = client.update(&[], std::slice::from_ref(&scratch));
    drop(_scratch_guard);
    client.kill();
    eprintln!(
        "MEASURE: done. peak after load = {peak_loaded:?}, peak after edit = {peak_edited:?}"
    );
}

/// The innermost symbol containing a line wins: a method on the line
/// beats its enclosing impl block (flatten order is outermost-first,
/// so the LAST containing entry is the deepest).
#[test]
fn symbol_at_line_picks_the_innermost_container() {
    use crate::symbols::resident::DocSymbol;
    let doc = |name: &str, start: u32, end: u32| DocSymbol {
        name: name.to_string(),
        containers: Vec::new(),
        line: start,
        col: 2,
        range_start_line: start,
        range_end_line: end,
    };
    let symbols = vec![
        doc("Calculator", 0, 40),
        doc("add", 10, 20),
        doc("mul", 30, 35),
    ];
    assert_eq!(
        symbol_at_line(&symbols, 12).map(|s| s.name.as_str()),
        Some("add"),
        "a line inside the method picks the method"
    );
    assert_eq!(
        symbol_at_line(&symbols, 25).map(|s| s.name.as_str()),
        Some("Calculator"),
        "a line between methods picks the impl-level symbol"
    );
    assert_eq!(
        symbol_at_line(&symbols, 60),
        None,
        "a line outside every extent matches nothing"
    );
}

/// The key-less position path end to end over a real socket: quiescent
/// → documentSymbol (hierarchical, with ranges) → references, answered
/// live with the resolved location; a still-indexing server (no
/// quiescent flag within the wait budget) answers Busy, never empty.
#[test]
#[serial_test::serial]
fn refs_for_line_answers_live_then_busy_over_the_wire() {
    let (client, mut server) = connected_with_test_driven_server();
    // Quiescent first: the live path's wait ends once the client's
    // reader processes this. Written before the responder thread takes
    // ownership of the server side.
    server
        .write_all(&frame(&json!({
            "jsonrpc": "2.0",
            "method": "experimental/serverStatus",
            "params": { "quiescent": true }
        })))
        .unwrap();
    // Responder thread: refs_for_line blocks on its requests, so the
    // reads/responses happen off the calling thread.
    std::thread::spawn(move || {
        let mut reader = BufReader::new(server.try_clone().unwrap());
        while let Some(body) = read_frame(&mut reader) {
            let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                continue;
            };
            let Some(id) = msg.get("id").cloned() else {
                continue;
            };
            match msg.get("method").and_then(Value::as_str) {
                Some("textDocument/documentSymbol") => {
                    let _ = server.write_all(&frame(&json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": [{
                            "name": "add",
                            "range": { "start": { "line": 0, "character": 0 },
                                       "end": { "line": 0, "character": 10 } },
                            "selectionRange": { "start": { "line": 0, "character": 4 } },
                            "children": []
                        }]
                    })));
                }
                Some("textDocument/references") => {
                    let _ = server.write_all(&frame(&json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": [{
                            "uri": "file:///C:/repo/src/lib.rs",
                            "range": { "start": { "line": 7, "character": 0 },
                                       "end": { "line": 7, "character": 3 } }
                        }]
                    })));
                }
                _ => {}
            }
        }
    });
    let dir = tempfile::TempDir::new().unwrap();
    let file = dir.path().join("lib.rs");
    std::fs::write(&file, "fn add() {}\n").unwrap();
    let answer = client.refs_for_line(&file, 1).expect("live path runs");
    match answer {
        crate::symbols::resident::PositionLookup::Live { references, .. } => {
            assert_eq!(references.len(), 1, "the resolved location: {references:?}");
            assert_eq!(references[0].start_line, 8, "1-based pipeline lines");
        }
        crate::symbols::resident::PositionLookup::Busy => {
            panic!("quiescent server must answer live")
        }
    }
    client.kill();
}

/// A server that never reports quiescent within the (env-shortened)
/// wait budget maps to `Busy` — never an empty answer that could read
/// as "no callers".
#[test]
#[serial_test::serial]
fn refs_for_line_reports_busy_while_indexing() {
    let _env = crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_RUST_INDEXING_TIMEOUT_SECS_ENV,
        "1",
    )]);
    let (client, server) = connected_with_test_driven_server();
    // No serverStatus frame: the wait runs out.
    drop(server);
    let dir = tempfile::TempDir::new().unwrap();
    let file = dir.path().join("lib.rs");
    std::fs::write(&file, "fn add() {}\n").unwrap();
    let answer = client.refs_for_line(&file, 1).expect("busy path runs");
    assert!(
        matches!(answer, crate::symbols::resident::PositionLookup::Busy),
        "a still-indexing server answers Busy: {answer:?}"
    );
    client.kill();
}

/// A server that never reports quiescent within the (env-shortened)
/// wait budget maps workspace/symbol to `Busy` — never an empty hit list
/// that would read as "no such symbol" (the position path's rule).
#[test]
#[serial_test::serial]
fn workspace_symbols_reports_busy_while_indexing() {
    let _env = crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_RUST_INDEXING_TIMEOUT_SECS_ENV,
        "1",
    )]);
    let (client, server) = connected_with_test_driven_server();
    drop(server);
    let answer = client.workspace_symbols("add").expect("busy path runs");
    assert!(
        matches!(answer, crate::symbols::resident::NameLookup::Busy),
        "a still-indexing server answers Busy: {answer:?}"
    );
    client.kill();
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

/// `update` pushes the CURRENT DISK TEXT: first push is a
/// `textDocument/didOpen` carrying the text (client-owned doc), second
/// push of the same file a full-text `didChange` with a bumped version,
/// a deleted file a `didClose` plus a Deleted watched-files event. The
/// text push — not `didChangeWatchedFiles` — is what guarantees the
/// next request sees the change (todo #384).
#[test]
#[serial_test::serial]
fn update_pushes_disk_text_via_did_open_then_did_change() {
    let (client, server) = connected_with_test_driven_server();
    let dir = tempfile::TempDir::new().unwrap();
    let file = dir.path().join("lib.rs");

    // ONE persistent reader for the whole test: a fresh BufReader per
    // read would swallow a back-to-back frame into its dropped buffer
    // (didClose + didChangeWatchedFiles arrive together) and the next
    // read would block forever on bytes already consumed.
    let mut server_reader = BufReader::new(server.try_clone().unwrap());
    let read_method = |reader: &mut BufReader<std::net::TcpStream>| loop {
        let Some(body) = read_frame(reader) else {
            panic!("server side closed")
        };
        let msg: Value = serde_json::from_slice(&body).unwrap();
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            return (method.to_string(), msg);
        }
    };

    std::fs::write(&file, "fn one() {}\n").unwrap();
    let outcome = client
        .update(std::slice::from_ref(&file), &[])
        .expect("push accepted");
    assert_eq!(outcome, UpdateOutcome::Applied(1));
    let (method, msg) = read_method(&mut server_reader);
    assert_eq!(method, "textDocument/didOpen");
    assert_eq!(
        msg.pointer("/params/textDocument/text")
            .and_then(Value::as_str),
        Some("fn one() {}\n"),
        "the disk text travels with the open: {msg}"
    );
    assert_eq!(
        msg.pointer("/params/textDocument/languageId")
            .and_then(Value::as_str),
        Some("rust")
    );

    std::fs::write(&file, "fn one() {}\nfn two() {}\n").unwrap();
    client.update(std::slice::from_ref(&file), &[]).unwrap();
    let (method, msg) = read_method(&mut server_reader);
    assert_eq!(method, "textDocument/didChange");
    assert_eq!(
        msg.pointer("/params/contentChanges/0/text")
            .and_then(Value::as_str),
        Some("fn one() {}\nfn two() {}\n"),
        "the re-push carries the new text: {msg}"
    );
    assert_eq!(
        msg.pointer("/params/textDocument/version")
            .and_then(Value::as_i64),
        Some(2),
        "version bumps per push: {msg}"
    );

    // A deleted file: didClose (the doc was client-owned) + a Deleted
    // watched-files event so the server forgets it.
    std::fs::remove_file(&file).unwrap();
    client.update(&[], std::slice::from_ref(&file)).unwrap();
    let (method, _) = read_method(&mut server_reader);
    assert_eq!(method, "textDocument/didClose");
    let (method, msg) = read_method(&mut server_reader);
    assert_eq!(method, "workspace/didChangeWatchedFiles");
    assert_eq!(
        msg.pointer("/params/changes/0/type")
            .and_then(Value::as_i64),
        Some(3)
    );
    client.kill();
}

/// A changed file that vanished between discovery and the push is a
/// deletion, not a failed flush: the push reports it and the client
/// closes it like a deleted file.
#[test]
#[serial_test::serial]
fn update_treats_a_vanished_changed_file_as_deleted() {
    let (client, server) = connected_with_test_driven_server();
    let dir = tempfile::TempDir::new().unwrap();
    let ghost = dir.path().join("ghost.rs"); // never written to disk

    let outcome = client
        .update(std::slice::from_ref(&ghost), &[])
        .expect("vanish handled");
    assert_eq!(outcome, UpdateOutcome::Applied(1));

    let mut reader = BufReader::new(server.try_clone().unwrap());
    let mut saw_deleted_event = false;
    // The ghost produces exactly ONE frame (didChangeWatchedFiles Deleted
    // — the doc was never opened, so no didClose): read until it is seen,
    // never a fixed frame count that would block on a frame never sent.
    for _ in 0..2 {
        let Some(body) = read_frame(&mut reader) else {
            break;
        };
        let msg: Value = serde_json::from_slice(&body).unwrap();
        if msg.get("method").and_then(Value::as_str) == Some("workspace/didChangeWatchedFiles") {
            saw_deleted_event = msg.pointer("/params/changes/0/type") == Some(&json!(3));
            if saw_deleted_event {
                break;
            }
        }
    }
    assert!(
        saw_deleted_event,
        "the vanished file is announced as a deletion"
    );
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

/// Flatten one hierarchical documentSymbol answer: every symbol carries
/// its ancestor names (outermost first) and its `selectionRange.start`
/// position; entries without a position are skipped.
#[test]
fn flatten_doc_symbol_carries_containers_and_positions() {
    let doc = json!({
        "name": "Calculator",
        "range": { "start": { "line": 3, "character": 0 },
                   "end": { "line": 20, "character": 0 } },
        "selectionRange": { "start": { "line": 3, "character": 10 } },
        "children": [
            {
                "name": "add",
                "range": { "start": { "line": 8, "character": 4 },
                           "end": { "line": 9, "character": 4 } },
                "selectionRange": { "start": { "line": 8, "character": 12 } },
                "children": []
            },
            { "name": "no_position", "children": [] }
        ]
    });
    let mut out = Vec::new();
    flatten_doc_symbol(&doc, &mut Vec::new(), &mut out);
    assert_eq!(out.len(), 2, "the positionless child is skipped: {out:?}");
    assert_eq!(out[0].name, "Calculator");
    assert!(out[0].containers.is_empty(), "top level has no containers");
    assert_eq!((out[0].line, out[0].col), (3, 10));
    assert_eq!((out[0].range_start_line, out[0].range_end_line), (3, 20));
    assert_eq!(out[1].name, "add");
    assert_eq!(
        out[1].containers,
        vec!["Calculator".to_string()],
        "the method names its enclosing type"
    );
    assert_eq!((out[1].line, out[1].col), (8, 12));
}

/// The sync list's key shape: repo-relative, `/`-separated, backslashes
/// normalized; paths outside the repo keep their absolute form (they can
/// never match a stored ref's repo-relative file).
#[test]
fn synced_file_key_normalizes_to_repo_relative_slashes() {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path();
    assert_eq!(
        synced_file_key(root, &root.join("src").join("lib.rs")),
        "src/lib.rs"
    );
    assert_eq!(
        synced_file_key(root, &root.join(r"src\back.rs")),
        "src/back.rs",
        "backslashes normalize"
    );
    let outside = PathBuf::from("C:/elsewhere/other.rs");
    assert_eq!(
        synced_file_key(root, &outside),
        "C:/elsewhere/other.rs",
        "outside paths stay absolute"
    );
}

// ── Pre-query sync: tree diff against the rebuild start (todo #384) ──

/// Write the rebuild-start meta key the rebuild writes in its final txn.
fn write_start_key(db_path: &Path, start: u64) {
    let env = crate::symbols::get_shared_scip_env(db_path).expect("shared env");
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

/// Write one indexed-file coverage entry, the shape the rebuild stores.
fn write_indexed_file(db_path: &Path, rel: &str) {
    use heed::types::Bytes;
    let env = crate::symbols::get_shared_scip_env(db_path).expect("shared env");
    let files = open_named_db::<Str, Bytes>(&env, crate::constants::SCIP_FILES_DB_NAME)
        .unwrap()
        .unwrap();
    let key = crate::symbols::scip_parse::indexed_file_key(crate::constants::SCIP_SCHEME_RUST, rel);
    let mut wtxn = env.write_txn().unwrap();
    files.put(&mut wtxn, key.as_str(), &[]).unwrap();
    wtxn.commit().unwrap();
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Backdate a file's mtime one hour: fixture files must read as
/// "unchanged since the rebuild" against a start of `now`.
fn backdate(path: &Path) {
    use std::fs::FileTimes;
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let f = std::fs::File::options().write(true).open(path).unwrap();
    f.set_times(FileTimes::new().set_modified(old)).unwrap();
}

/// A minimal Rust repo: Cargo.toml, one untouched `.rs` file, the db
/// with a start key and one indexed-but-deleted file. All pre-existing
/// files are backdated so only the test's own edits read as changed.
fn sync_fixture() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "fn untouched() {}\n").unwrap();
    backdate(&root.join("Cargo.toml"));
    backdate(&root.join("src/lib.rs"));
    let db = root.join("db");
    write_start_key(&db, now_secs());
    write_indexed_file(&db, "src/gone.rs");
    (dir, db)
}

#[test]
#[serial_test::serial]
fn sync_plan_answers_no_start_without_the_baseline() {
    let _env =
        crate::testing::EnvRestore::set(&[(crate::constants::SCIP_RUST_SYNC_SCAN_MIN_MS_ENV, "0")]);
    let dir = tempfile::TempDir::new().unwrap();
    let db = dir.path().join("db");
    crate::symbols::get_shared_scip_env(&db).expect("shared env");
    assert!(matches!(sync_plan(dir.path(), &db), SyncPlan::NoStart));
}

#[test]
#[serial_test::serial]
fn sync_plan_diffs_against_the_start_cutoff() {
    let _env =
        crate::testing::EnvRestore::set(&[(crate::constants::SCIP_RUST_SYNC_SCAN_MIN_MS_ENV, "0")]);
    let (_dir, db) = sync_fixture();
    let root = db.parent().unwrap();
    clear_tree_scan(root);

    // Start = now: nothing changed since the rebuild (the fixture files
    // predate it), the deleted indexed file is still reported.
    let changes = match sync_plan(root, &db) {
        SyncPlan::Sync(changes) => changes,
        other => panic!("expected Sync, got {other:?}"),
    };
    assert!(
        changes.changed.is_empty(),
        "nothing edited since the start: {changes:?}"
    );
    assert_eq!(
        changes.deleted,
        vec![root.join("src").join("gone.rs")],
        "indexed-but-missing files are deletions: {changes:?}"
    );

    // An edit after the start: the file enters the changed list.
    std::fs::write(root.join("src/edited.rs"), "fn edited() {}\n").unwrap();
    let changes = match sync_plan(root, &db) {
        SyncPlan::Sync(changes) => changes,
        other => panic!("expected Sync, got {other:?}"),
    };
    assert_eq!(
        changes.changed,
        vec![root.join("src").join("edited.rs")],
        "the edit is discovered: {changes:?}"
    );
}

#[test]
#[serial_test::serial]
fn sync_plan_reports_workspace_inputs_changed() {
    let _env =
        crate::testing::EnvRestore::set(&[(crate::constants::SCIP_RUST_SYNC_SCAN_MIN_MS_ENV, "0")]);
    let (_dir, db) = sync_fixture();
    let root = db.parent().unwrap();
    clear_tree_scan(root);

    // Start long before the fixture wrote (and backdated) Cargo.toml:
    // the workspace inputs changed since the rebuild.
    write_start_key(&db, now_secs().saturating_sub(7200));
    assert!(matches!(
        sync_plan(root, &db),
        SyncPlan::WorkspaceInputsChanged
    ));
}

/// The scan cache bounds the cost: within the minimum interval the tree
/// is not rewalked, so a file created after the cached scan is not
/// discovered until the interval lapses (or the rebuild clears the
/// cache). With the interval at 0 every call rescans.
#[test]
#[serial_test::serial]
fn sync_scan_cache_bounds_rewalks() {
    let _env = crate::testing::EnvRestore::set(&[(
        crate::constants::SCIP_RUST_SYNC_SCAN_MIN_MS_ENV,
        "600000",
    )]);
    let (_dir, db) = sync_fixture();
    let root = db.parent().unwrap();
    clear_tree_scan(root);

    // Prime the cache.
    assert!(matches!(sync_plan(root, &db), SyncPlan::Sync(_)));
    // A file created now is invisible while the cached scan is fresh.
    std::fs::write(root.join("src/late.rs"), "").unwrap();
    let changes = match sync_plan(root, &db) {
        SyncPlan::Sync(changes) => changes,
        other => panic!("expected Sync, got {other:?}"),
    };
    assert!(
        !changes.changed.iter().any(|p| p.ends_with("late.rs")),
        "the fresh cache serves the stale list: {changes:?}"
    );

    // The rebuild path clears the cache — the next query sees the file.
    clear_tree_scan(root);
    let changes = match sync_plan(root, &db) {
        SyncPlan::Sync(changes) => changes,
        other => panic!("expected Sync, got {other:?}"),
    };
    assert!(
        changes.changed.iter().any(|p| p.ends_with("late.rs")),
        "after the clear the scan is fresh: {changes:?}"
    );
}
