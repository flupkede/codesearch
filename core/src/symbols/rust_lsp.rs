//! Resident rust-analyzer client: a minimal LSP-over-stdio client that
//! plugs the Rust workspace pool into a live `rust-analyzer` process
//! (todo #339 Part 3). Unlike `scip-csharp serve`, rust-analyzer speaks
//! standard LSP: references are answered per POSITION (the caller resolves
//! the canonical symbol key to its definition anchor first), file updates
//! arrive as `workspace/didChangeWatchedFiles`, and "indexing done" is the
//! `experimental/serverStatus` quiescent flag (enabled via the initialize
//! capability).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

use super::resident::{
    ClientLike, DocSymbol, NameLookup, PositionLookup, ResidentRefs, SpawnFn, UpdateOutcome,
    WorkspacePool, WsSymbolHit,
};
use crate::constants::env_resolved;
use crate::lmdb_registry::open_named_db;
use crate::symbols::SymbolReference;
use heed::types::Str;

type PendingMap = Arc<Mutex<HashMap<i64, std::sync::mpsc::SyncSender<Value>>>>;

pub(crate) struct RustAnalyzerClient {
    stdin: Mutex<Box<dyn Write + Send>>,
    child: Mutex<Option<Child>>,
    /// Windows Job Object handle (raw, as usize) enforcing the process
    /// memory cap; `None` when no job was assigned (non-Windows).
    job: Mutex<Option<usize>>,
    /// The workspace root the server was started in: live reference paths
    /// arrive absolute and are relativized against it to match the stored
    /// index's repo-relative shape.
    workspace: PathBuf,
    next_id: AtomicI64,
    /// Response waiters, keyed by request id; the reader thread removes on
    /// delivery. `SyncSender` because the waiter may time out and drop its
    /// receive half while the reader is still sending.
    pending: PendingMap,
    /// Documents this client has `didOpen`ed, with their LSP version
    /// counter. An open document is client-owned: the server takes its
    /// text from `didChange` pushes, not from disk — so every query-time
    /// sync re-pushes the current disk text and the server's view stays
    /// current even though the watcher never fires for open files.
    open_docs: Mutex<HashMap<PathBuf, i64>>,
    quiescent: Arc<AtomicBool>,
    killed: AtomicBool,
}

impl RustAnalyzerClient {
    /// Peak committed memory of this resident and its whole process tree
    /// so far — the Job Object's kernel high-water mark, the measurement
    /// source for todo #384 item 10. `None` where no Job Object exists.
    /// Test-only: the measurement harness is an `#[ignore]`d test.
    #[cfg(test)]
    pub(crate) fn peak_working_set(&self) -> Option<u64> {
        let job = self.job.lock().expect("lsp job poisoned").unwrap_or(0);
        super::proc_cap::query_job_peak_memory(job)
    }

    /// Spawn `rust-analyzer` on stdio (under a Windows Job Object memory
    /// cap where supported) and complete the initialize handshake. Returns
    /// immediately after the handshake — workspace loading continues in the
    /// background and the first reference query waits for the quiescent
    /// flag (bounded, see `wait_quiescent`).
    pub(crate) fn spawn_managed(helper: &Path, workspace: &Path, heap_cap: u64) -> Result<Self> {
        let mut cmd = Command::new(helper);
        cmd.current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Windows: Job Object commit cap; Unix: RLIMIT_AS — see proc_cap.
        let (child, job) = super::proc_cap::spawn_capped(&mut cmd, heap_cap)?;
        let mut child = child;
        let stdin: ChildStdin = child
            .stdin
            .take()
            .context("rust-analyzer stdin unavailable")?;
        let stdout: ChildStdout = child
            .stdout
            .take()
            .context("rust-analyzer stdout unavailable")?;

        let client = Self::over(
            Box::new(BufReader::new(stdout)),
            Box::new(stdin),
            Some(child),
            job,
            workspace.to_path_buf(),
        );
        client.initialize().map(|_| client)
    }

    /// Build the client over arbitrary halves — the seam the tests use
    /// (TcpStream pairs) instead of a real child process.
    fn over(
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        child: Option<Child>,
        job: usize,
        workspace: PathBuf,
    ) -> Self {
        let client = Self {
            stdin: Mutex::new(writer),
            child: Mutex::new(child),
            job: Mutex::new(if job == 0 { None } else { Some(job) }),
            workspace,
            next_id: AtomicI64::new(1),
            pending: Arc::new(Mutex::new(HashMap::new())),
            open_docs: Mutex::new(HashMap::new()),
            quiescent: Arc::new(AtomicBool::new(false)),
            killed: AtomicBool::new(false),
        };
        client.spawn_reader(reader);
        client
    }

    fn spawn_reader(&self, reader: Box<dyn Read + Send>) {
        let pending: PendingMap = Arc::clone(&self.pending);
        let quiescent = Arc::clone(&self.quiescent);
        std::thread::Builder::new()
            .name("rust-analyzer-lsp-reader".into())
            .spawn(move || {
                // One BufReader for the whole stream: buffered header bytes
                // must survive across frames.
                let mut reader = BufReader::new(reader);
                loop {
                    let Some(body) = read_frame(&mut reader) else {
                        // EOF or malformed stream: the server is gone.
                        // Clearing the map drops every SyncSender, which
                        // surfaces as Disconnected at each waiter.
                        pending.lock().expect("pending poisoned").clear();
                        return;
                    };
                    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                        continue;
                    };
                    if msg.get("method").and_then(Value::as_str)
                        == Some("experimental/serverStatus")
                    {
                        // Both directions matter: quiescent=true unblocks the
                        // first query, quiescent=false (a fresh edit batch
                        // triggered re-indexing) must re-arm the wait so a
                        // query right after an update does not read a stale
                        // workspace.
                        let q = msg
                            .pointer("/params/quiescent")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        quiescent.store(q, Ordering::SeqCst);
                        continue;
                    }
                    // A response: carries an id. Server→client REQUESTS also
                    // carry ids, and LSP ids are namespaced per direction —
                    // a colliding id must never be delivered as the answer
                    // to a pending client request (an empty "result" would
                    // read as a complete empty reference set). This client
                    // registers no server→client request handlers, so a
                    // method-bearing message is never ours to answer.
                    if msg.get("method").is_some() {
                        continue;
                    }
                    let Some(id) = msg.get("id").and_then(Value::as_i64) else {
                        continue;
                    };
                    let waiter = pending.lock().expect("pending poisoned").remove(&id);
                    if let Some(tx) = waiter {
                        let _ = tx.send(msg);
                    }
                }
            })
            .expect("spawn LSP reader thread");
    }

    fn send_frame(&self, msg: &Value) -> Result<()> {
        let mut buf = Vec::new();
        write_frame(&mut buf, msg)?;
        let mut stdin = self.stdin.lock().expect("lsp stdin poisoned");
        stdin
            .write_all(&buf)
            .and_then(|_| stdin.flush())
            .map_err(|e| anyhow!("rust-analyzer pipe write failed: {e}"))
    }

    fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.pending
            .lock()
            .expect("pending poisoned")
            .insert(id, tx);
        if let Err(e) = self.send_frame(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })) {
            self.pending.lock().expect("pending poisoned").remove(&id);
            return Err(e);
        }
        match rx.recv_timeout(timeout) {
            Ok(msg) => {
                if let Some(err) = msg.get("error") {
                    bail!("rust-analyzer rejected {method}: {err}");
                }
                Ok(msg.get("result").cloned().unwrap_or(Value::Null))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                self.pending.lock().expect("pending poisoned").remove(&id);
                bail!("{method} timed out after {}s", timeout.as_secs())
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                self.pending.lock().expect("pending poisoned").remove(&id);
                bail!("rust-analyzer closed the pipe during {method}")
            }
        }
    }

    fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.send_frame(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
    }

    fn initialize(&self) -> Result<()> {
        self.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": Value::Null,
                "capabilities": {
                    "experimental": { "serverStatusNotification": true },
                    // Hierarchical symbols carry the container chain the
                    // anchor relocation narrows by; flat SymbolInformation
                    // would lose it.
                    "textDocument": { "documentSymbol": {
                        "hierarchicalDocumentSymbolSupport": true
                    } }
                },
                // workspace/symbol defaults to only_types and a 128-entry
                // limit — a plain function added after the rebuild would
                // not be listed. all_symbols + a higher limit cover the
                // key-less name path.
                "initializationOptions": { "workspace": { "symbol": { "search": {
                    "kind": crate::constants::SCIP_RUST_WS_SYMBOL_KIND,
                    "limit": crate::constants::DEFAULT_SCIP_RUST_WS_SYMBOL_LIMIT
                } } } },
            }),
            Duration::from_secs(crate::constants::SCIP_RESIDENT_INIT_TIMEOUT_SECS),
        )?;
        self.notify("initialized", json!({}))
    }

    /// Block until the server reports quiescent (workspace indexing done),
    /// bounded. On timeout the caller falls back to the stored index
    /// labelled stale — never an unbounded wait on the query path.
    fn wait_quiescent(&self, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        while !self.quiescent.load(Ordering::SeqCst) {
            if start.elapsed() >= timeout {
                bail!(
                    "rust-analyzer still indexing after {}s — falling back to the stored index",
                    timeout.as_secs()
                );
            }
            std::thread::sleep(Duration::from_millis(
                crate::constants::SCIP_HELPER_WAIT_POLL_MS,
            ));
        }
        Ok(())
    }

    /// Push the current on-disk text of `file` into the server's VFS —
    /// `didOpen` the first time (the doc becomes client-owned), a
    /// full-text `didChange` after that. Text push, not
    /// `didChangeWatchedFiles`: the watched-files reload is asynchronous
    /// and `quiescent` can still read true while it queues, so a query
    /// sent right after the notification could be answered from the old
    /// text. `didOpen`/`didChange` apply the text to the VFS before the
    /// next request is processed — the next request is guaranteed to see
    /// it (todo #384). `Ok(false)` = the file is gone from disk (the
    /// caller treats it as deleted); only a pipe failure is an `Err`.
    fn push_file_text(&self, file: &Path) -> Result<bool> {
        let Ok(text) = std::fs::read_to_string(file) else {
            return Ok(false);
        };
        let uri = path_to_uri(file);
        let mut docs = self.open_docs.lock().expect("open docs poisoned");
        match docs.get_mut(file) {
            Some(version) => {
                *version += 1;
                let version = *version;
                drop(docs);
                self.notify(
                    "textDocument/didChange",
                    json!({
                        "textDocument": { "uri": uri, "version": version },
                        "contentChanges": [{ "text": text }],
                    }),
                )?;
            }
            None => {
                docs.insert(file.to_path_buf(), 1);
                drop(docs);
                self.notify(
                    "textDocument/didOpen",
                    json!({
                        "textDocument": {
                            "uri": uri,
                            "languageId": "rust",
                            "version": 1,
                            "text": text,
                        },
                    }),
                )?;
            }
        }
        Ok(true)
    }

    /// Drop `file` from the server's VFS: `didClose` when this client
    /// opened it (reverting the client-owned override), plus a
    /// `didChangeWatchedFiles` Deleted event so the server forgets the
    /// file entirely.
    fn close_doc(&self, file: &Path) -> Result<()> {
        let uri = path_to_uri(file);
        let mut docs = self.open_docs.lock().expect("open docs poisoned");
        if docs.remove(file).is_some() {
            drop(docs);
            self.notify(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": uri } }),
            )?;
        }
        self.notify(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": [{ "uri": uri, "type": 3 }] }),
        )
    }
}

impl ClientLike for RustAnalyzerClient {
    /// Standard LSP resolves by position, not by canonical symbol string —
    /// the pool wiring calls `find_refs_at` with the definition anchor.
    fn find_refs(&self, _symbol: &str) -> Result<ResidentRefs> {
        bail!("rust-analyzer resolves references by position; use find_refs_at")
    }

    fn find_refs_at(&self, file: &Path, line: u32, col: u32) -> Result<ResidentRefs> {
        self.wait_quiescent(rust_indexing_timeout())?;
        let result = self.request(
            "textDocument/references",
            json!({
                "textDocument": { "uri": path_to_uri(file) },
                "position": { "line": line, "character": col },
                "context": { "includeDeclaration": true },
            }),
            Duration::from_secs(crate::constants::SCIP_RESIDENT_REQUEST_TIMEOUT_SECS),
        )?;
        let locations = result.as_array().cloned().unwrap_or_default();
        let references = locations
            .iter()
            .filter_map(|loc| location_to_ref(loc, &self.workspace, file, line, col))
            .collect();
        Ok(ResidentRefs {
            references,
            warnings: Vec::new(),
        })
    }

    /// Hierarchical document symbols, flattened with their ancestor
    /// names — the relocation source for a stale stored anchor. The
    /// `selectionRange.start` is the position a references query accepts.
    fn document_symbols(&self, file: &Path) -> Result<Vec<DocSymbol>> {
        self.wait_quiescent(rust_indexing_timeout())?;
        let result = self.request(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": path_to_uri(file) } }),
            Duration::from_secs(crate::constants::SCIP_RESIDENT_REQUEST_TIMEOUT_SECS),
        )?;
        let mut out = Vec::new();
        for sym in result.as_array().cloned().unwrap_or_default() {
            flatten_doc_symbol(&sym, &mut Vec::new(), &mut out);
        }
        Ok(out)
    }

    /// `workspace/symbol` hits, already narrowed to exact matches: the
    /// server's answer is fuzzy, so the caller's pure filter decides what
    /// counts. Lines convert to the 1-based convention every answer
    /// shape in this pipeline uses. A quiescence wait that runs out
    /// means still indexing — `Busy`, never an empty list that could
    /// read as "no such symbol" (the position path's rule).
    fn workspace_symbols(&self, query: &str) -> Result<NameLookup> {
        if self.wait_quiescent(rust_indexing_timeout()).is_err() {
            return Ok(NameLookup::Busy);
        }
        let result = self.request(
            "workspace/symbol",
            json!({ "query": query }),
            Duration::from_secs(crate::constants::SCIP_RESIDENT_REQUEST_TIMEOUT_SECS),
        )?;
        let mut hits = Vec::new();
        for sym in result.as_array().cloned().unwrap_or_default() {
            let Some(name) = sym.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(file) = sym
                .pointer("/location/uri")
                .and_then(Value::as_str)
                .and_then(|uri| uri_to_path(uri).ok())
            else {
                continue;
            };
            let Some(line) = sym
                .pointer("/location/range/start/line")
                .and_then(Value::as_u64)
            else {
                continue;
            };
            // Workspace-relative, the same shape a stored ref carries.
            let rel = file.strip_prefix(&self.workspace).unwrap_or(&file);
            hits.push(WsSymbolHit {
                name: name.to_string(),
                file: rel.to_path_buf(),
                line: line as u32 + 1,
            });
        }
        Ok(NameLookup::Live(hits))
    }

    /// Key-less position path: references for whatever symbol sits at
    /// `line` (1-based, the editor convention find_impact queries use).
    /// A quiescence wait that runs out means still indexing — `Busy`,
    /// never an empty answer that could read as "no callers". No symbol
    /// containing the line is a loud error: blank line, comment, or a
    /// file outside the workspace, and the caller must say so.
    fn refs_for_line(&self, file: &Path, line: u32) -> Result<PositionLookup> {
        let zero_based = line.saturating_sub(1);
        if self.wait_quiescent(rust_indexing_timeout()).is_err() {
            return Ok(PositionLookup::Busy);
        }
        let symbols = self.document_symbols(file)?;
        let Some(symbol) = symbol_at_line(&symbols, zero_based) else {
            bail!(
                "the resident lists no symbol at {}:{}",
                file.display(),
                line
            );
        };
        let ResidentRefs {
            references,
            warnings,
        } = self.find_refs_at(file, symbol.line, symbol.col)?;
        Ok(PositionLookup::Live {
            references,
            warnings,
        })
    }

    /// Push on-disk changes into the server's VFS so its answers stay
    /// current between batch rebuilds. Changed files go through
    /// `didOpen`/`didChange` with the disk text (guaranteed visible to
    /// the next request); deleted files through `didClose` + a Deleted
    /// watched-files event. A changed file that cannot be read was
    /// removed between the discovery scan and this push — treated as
    /// deleted, never a failed flush.
    fn update(&self, changed: &[PathBuf], deleted: &[PathBuf]) -> Result<UpdateOutcome> {
        let mut applied = 0usize;
        let mut gone: Vec<PathBuf> = Vec::new();
        for path in changed {
            if self.push_file_text(path)? {
                applied += 1;
            } else {
                gone.push(path.clone());
            }
        }
        for path in deleted.iter().chain(gone.iter()) {
            self.close_doc(path)?;
            applied += 1;
        }
        Ok(UpdateOutcome::Applied(applied))
    }

    /// Kill the server. Idempotent; returns once the process has exited.
    /// Also closes the Job Object handle — `KILL_ON_JOB_CLOSE` makes the
    /// kernel reap the child even if the explicit kill raced.
    fn kill(&self) {
        if self.killed.swap(true, Ordering::SeqCst) {
            return;
        }
        // Graceful first, best-effort: a hung pipe must not block the kill.
        let _ = self.request(
            "shutdown",
            Value::Null,
            Duration::from_secs(crate::constants::SCIP_RESIDENT_KILL_SHUTDOWN_SECS),
        );
        let _ = self.notify("exit", Value::Null);
        let _ = self.stdin.lock().expect("lsp stdin poisoned").flush();
        if let Ok(mut guard) = self.child.lock() {
            if let Some(child) = guard.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        #[cfg(windows)]
        if let Ok(mut job) = self.job.lock() {
            if let Some(raw) = job.take() {
                super::proc_cap::close_job_handle(raw);
            }
        }
        #[cfg(not(windows))]
        {
            self.job.lock().expect("job poisoned").take();
        }
    }
}

impl Drop for RustAnalyzerClient {
    /// Kill-on-drop backstop, mirroring `ServeClient`: the pool kills
    /// explicitly on eviction, but a dropped client must never leak a
    /// child process.
    fn drop(&mut self) {
        self.kill();
    }
}

/// Map one LSP `Location` to the pipeline's reference shape. The anchor
/// position itself is the definition occurrence; everything else is a
/// call-site read. Paths arrive absolute and are relativized against the
/// workspace root so the live answer matches the stored index's
/// repo-relative shape (the merge dedups on the path string).
/// Flatten one hierarchical DocumentSymbol with its ancestor names
/// (outermost first). `selectionRange.start` is the position a
/// references query accepts; the `range` extent feeds the key-less
/// position path's containment test. Entries without either are
/// skipped — a symbol the server cannot place cannot relocate an
/// anchor or answer a line query.
fn flatten_doc_symbol(sym: &Value, containers: &mut Vec<String>, out: &mut Vec<DocSymbol>) {
    let name = sym.get("name").and_then(Value::as_str).unwrap_or_default();
    if !name.is_empty() {
        let selection = sym.pointer("/selectionRange/start");
        let extent = (
            sym.pointer("/range/start/line").and_then(Value::as_u64),
            sym.pointer("/range/end/line").and_then(Value::as_u64),
        );
        if let (Some(selection), (Some(start), Some(end))) = (selection, extent) {
            let (line, col) = (
                selection.get("line").and_then(Value::as_u64),
                selection.get("character").and_then(Value::as_u64),
            );
            if let (Some(line), Some(col)) = (line, col) {
                out.push(DocSymbol {
                    name: name.to_string(),
                    containers: containers.clone(),
                    line: line as u32,
                    col: col as u32,
                    range_start_line: start as u32,
                    range_end_line: end as u32,
                });
            }
        }
        containers.push(name.to_string());
    }
    for child in sym
        .get("children")
        .and_then(Value::as_array)
        .unwrap_or(&Vec::new())
    {
        flatten_doc_symbol(child, containers, out);
    }
    if !name.is_empty() {
        containers.pop();
    }
}

/// The innermost symbol whose extent contains `line` (0-based): flatten
/// order is outermost-first, so the LAST containing entry is the
/// deepest — a method on the line beats its impl block.
fn symbol_at_line(symbols: &[DocSymbol], line: u32) -> Option<&DocSymbol> {
    symbols
        .iter()
        .rev()
        .find(|s| s.range_start_line <= line && line <= s.range_end_line)
}

fn location_to_ref(
    loc: &Value,
    workspace: &Path,
    anchor_file: &Path,
    anchor_line: u32,
    anchor_col: u32,
) -> Option<SymbolReference> {
    let abs = uri_to_path(loc.get("uri")?.as_str()?).ok()?;
    let start_line = loc.pointer("/range/start/line")?.as_u64()? as u32;
    let start_col = loc.pointer("/range/start/character")?.as_u64()? as u32;
    let end_line = loc.pointer("/range/end/line")?.as_u64()? as u32;
    let kind = if abs == anchor_file && start_line == anchor_line && start_col == anchor_col {
        "definition"
    } else {
        "call"
    };
    // Outside the workspace root (should not happen): keep the absolute
    // path rather than guessing a relative form. `components()` rebuilds
    // with the platform separator so the live answer matches the stored
    // index's shape (the batch helper writes the platform separator).
    let file = abs
        .strip_prefix(workspace)
        .unwrap_or(&abs)
        .components()
        .collect::<PathBuf>();
    Some(SymbolReference {
        file,
        start_line: start_line + 1, // pipeline is 1-based
        end_line: end_line + 1,
        kind: kind.to_string(),
    })
}

/// The quiescent wait budget: env override when positive, else the default.
fn rust_indexing_timeout() -> Duration {
    let secs = std::env::var(crate::constants::SCIP_RUST_INDEXING_TIMEOUT_SECS_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(crate::constants::DEFAULT_SCIP_RUST_INDEXING_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

// ── LSP framing ────────────────────────────────────────────────────────

/// Read one `Content-Length`-framed message body. `None` on EOF or a
/// malformed header block — the caller treats that as end-of-stream. Takes
/// the persistent `BufReader`: buffered header bytes must survive across
/// frames.
fn read_frame(reader: &mut dyn BufRead) -> Option<Vec<u8>> {
    let mut header_block = String::new();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => return None, // EOF before the blank separator
            Ok(_) => {
                if line == "\r\n" || line == "\n" {
                    break;
                }
                header_block.push_str(&line);
            }
            Err(_) => return None,
        }
    }
    let len = header_block.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>().ok())?
    })?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).ok()?;
    Some(body)
}

/// Write one framed message into `buf` (pure — unit-tested).
fn write_frame(buf: &mut Vec<u8>, msg: &Value) -> Result<()> {
    let body = serde_json::to_vec(msg).context("serialize LSP message")?;
    buf.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
    buf.extend_from_slice(&body);
    Ok(())
}

// ── file:// URI mapping ────────────────────────────────────────────────

/// Map a filesystem path to an LSP `file://` URI. Hand-rolled percent
/// encoding: the `url` crate is not a dependency and the paths are local
/// repo files. `C:\x\y` → `file:///C:/x/y`; `/x/y` → `file:///x/y`.
fn path_to_uri(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    // Unix absolute paths already carry their leading slash; a Windows
    // drive path needs one inserted after the scheme.
    let mut uri = String::from(if text.starts_with('/') {
        "file://"
    } else {
        "file:///"
    });
    for (i, ch) in text.char_indices() {
        // The drive colon is structural; every other reserved byte is
        // percent-encoded, unreserved bytes and '/' pass through.
        if (ch == ':' && i == 1) || ch.is_ascii_alphanumeric() || "-._~/".contains(ch) {
            uri.push(ch);
        } else {
            let mut buf = [0u8; 4];
            for byte in ch.encode_utf8(&mut buf).as_bytes() {
                uri.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    uri
}

/// Inverse of [`path_to_uri`]; non-file schemes fail. Percent escapes are
/// collected as raw bytes so multi-byte UTF-8 survives the round trip.
/// `file:///C:/x` → `C:\x` (Windows drive form drops the empty-host slash)
/// while `file:///home/x` → `/home/x` keeps its absolute leading slash.
fn uri_to_path(uri: &str) -> Result<PathBuf> {
    let rest = uri
        .strip_prefix("file://")
        .ok_or_else(|| anyhow!("not a file URI: {uri}"))?;
    // Windows drive form: "/C:/..." → "C:/...". Everything else (Unix
    // absolute "/home/...") keeps its leading slash.
    let rest = if rest.len() >= 3 && rest.starts_with('/') && rest.as_bytes()[2] == b':' {
        &rest[1..]
    } else {
        rest
    };
    let mut decoded: Vec<u8> = Vec::with_capacity(rest.len());
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                decoded.push(v);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(decoded)
        .map(PathBuf::from)
        .map_err(|e| anyhow!("file URI is not valid UTF-8: {e}"))
}

// ── Spawn: shared capped spawn ─────────────────────────────────────────
// The Windows Job Object / Unix RLIMIT_AS mechanics live in `proc_cap`,
// shared with the scip CLI batch runs — one enforcement mechanism for every
// heavy helper, whatever the platform.

// ── The Rust workspace pool ────────────────────────────────────────────

/// The process-global RUST pool — separate from the C# `WORKSPACE_POOL` so
/// the two languages never evict each other's workspaces (todo #339
/// Part 3). Shares the helper gate: one process-wide budget on concurrent
/// heavy helper spawns, whatever the backend.
pub(crate) static RUST_WORKSPACE_POOL: std::sync::LazyLock<WorkspacePool> =
    std::sync::LazyLock::new(|| {
        let spawn: SpawnFn = Box::new(|helper: &Path, workspace: &Path, heap_cap: u64| {
            Ok(Arc::new(RustAnalyzerClient::spawn_managed(
                helper, workspace, heap_cap,
            )?))
        });
        WorkspacePool::new(
            env_resolved(
                crate::constants::SCIP_RUST_MAX_RESIDENT_WORKSPACES_ENV,
                crate::constants::DEFAULT_SCIP_RUST_MAX_RESIDENT_WORKSPACES,
            ),
            Duration::from_secs(env_resolved(
                crate::constants::SCIP_RUST_WORKSPACE_IDLE_SECS_ENV,
                crate::constants::DEFAULT_SCIP_RUST_WORKSPACE_IDLE_SECS,
            )),
            env_resolved(
                crate::constants::SCIP_RUST_WORKSPACE_HEAP_CAP_ENV,
                crate::constants::DEFAULT_SCIP_RUST_WORKSPACE_HEAP_CAP,
            ),
            spawn,
            Arc::clone(super::helper_gate::global()),
        )
    });

/// The Rust resident layer's kill switch: only an exact `0` turns it off
/// (the `prewarm_enabled` convention — `bool::from_str` rejects `0`, so
/// `env_resolved` cannot carry this knob).
pub(crate) fn rust_resident_enabled() -> bool {
    match std::env::var(crate::constants::SCIP_RUST_RESIDENT_ENV) {
        Ok(raw) => raw != "0",
        Err(_) => crate::constants::DEFAULT_SCIP_RUST_RESIDENT,
    }
}

/// Kick a background resident load for `workspace` — the lazy-spawn leg of
/// the Rust query path. Fire-and-forget: the caller's query answers from
/// the stored index immediately, later queries hit the live server. The
/// pool's per-key spawn lock dedups concurrent kicks; a prewarm on an
/// already-resident workspace is a no-op. Gated by
/// `CODESEARCH_SCIP_RUST_RESIDENT` (default on) so tests and exotic
/// deployments can switch the whole resident layer off.
pub(crate) fn maybe_spawn_resident(workspace: &Path, helper: &Path) {
    if !rust_resident_enabled() {
        return;
    }
    let pool = &RUST_WORKSPACE_POOL;
    let ws = workspace.to_path_buf();
    let helper = helper.to_path_buf();
    let spawned = std::thread::Builder::new()
        .name("rust-resident-prewarm".into())
        .spawn(move || {
            if let Err(e) = pool.prewarm(&helper, &ws, &ws) {
                tracing::debug!("rust resident prewarm skipped: {e:#}");
            }
        })
        .is_ok();
    if spawned {
        tracing::debug!(
            "rust resident load kicked off in the background for {}",
            workspace.display()
        );
    }
}

/// Caller-facing warning recorded in the index meta when `.rs` changes
/// could not be forwarded to a resident server: the stored batch index no
/// longer reflects the working tree. The next successful batch rebuild
/// rewrites the whole warnings array (clearing this); a forwarded flush
/// clears this layer's entries too — the live server is current again. The
/// batch path's own warnings stay: they describe the stored index, not the
/// resident.
pub const RUST_WATCHER_STALE_WARNING: &str =
    "working tree changed while no resident rust-analyzer was loaded — \
     index may lag uncommitted changes; run `codesearch index reindex --symbols` \
     to refresh";

/// Normalize one changed/deleted path to the sync list's key shape:
/// repo-relative, `/`-separated. Paths outside the repo keep their
/// absolute normalized form — they can never match a stored ref's
/// repo-relative file.
pub(crate) fn synced_file_key(repo: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(repo).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

// ── Working-tree diff for the pre-query sync (todo #384) ──────────

/// Working-tree changes since the last Rust batch rebuild started.
#[derive(Debug, Default)]
pub(crate) struct TreeChanges {
    /// `.rs` files with `mtime >= rebuild_start - slack` (the disk state
    /// a resident rust-analyzer has not necessarily seen).
    pub changed: Vec<PathBuf>,
    /// Indexed files that no longer exist on disk.
    pub deleted: Vec<PathBuf>,
}

/// What the pre-query sync does for one repo.
#[derive(Debug)]
pub(crate) enum SyncPlan {
    /// The index predates the rebuild-start key: no baseline to diff
    /// against, so nothing is synced (and nothing dropped from a merged
    /// answer — the discovery list is also the drop list).
    NoStart,
    /// Forward the diff to a resident before querying it.
    Sync(TreeChanges),
    /// Workspace inputs changed: the resident must be evicted and the
    /// query answers from the stored index as unavailable.
    WorkspaceInputsChanged,
}

/// One repo's cached tree scan: the full gitignore-aware `.rs` file list
/// with mtimes, plus the Rust scheme's indexed-file slice. Refreshed at
/// most once per [`scan_min_interval`] so bursty queries do not rewalk
/// the tree each time.
struct TreeScan {
    scanned_at: Instant,
    files: Vec<(PathBuf, u64)>,
    indexed: Vec<String>,
}

static TREE_SCANS: std::sync::LazyLock<Mutex<HashMap<PathBuf, TreeScan>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Minimum interval between full tree scans of one repo (env
/// `CODESEARCH_SCIP_RUST_SYNC_SCAN_MIN_MS`).
fn scan_min_interval() -> Duration {
    Duration::from_millis(crate::constants::env_resolved(
        crate::constants::SCIP_RUST_SYNC_SCAN_MIN_MS_ENV,
        crate::constants::SCIP_RUST_SYNC_SCAN_MIN_MS,
    ))
}

/// The gitignore-aware `.rs` walk, mirroring `count_source_files` (no
/// `target/` — the ignore walker honours the repo's rules). Walk errors
/// skip the entry: the diff is a freshness probe, not a census.
fn scan_rust_files(repo_root: &Path) -> Vec<(PathBuf, u64)> {
    let mut out = Vec::new();
    for entry in ignore::WalkBuilder::new(repo_root).build() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        if entry.path().extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let mtime = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        out.push((entry.path().to_path_buf(), mtime));
    }
    out
}

/// The Rust scheme's slice of `scip_files` — repo-relative, `/`-separated
/// paths, the same shape the rebuild wrote.
fn indexed_rust_files(db_path: &Path) -> Vec<String> {
    let Ok(env) = crate::symbols::get_shared_scip_env(db_path) else {
        return Vec::new();
    };
    let Ok(Some(files_db)) =
        open_named_db::<Str, heed::types::Bytes>(&env, crate::constants::SCIP_FILES_DB_NAME)
    else {
        return Vec::new();
    };
    let Ok(rtxn) = env.read_txn() else {
        return Vec::new();
    };
    let prefix = format!("{} ", crate::constants::SCIP_SCHEME_RUST);
    let mut out = Vec::new();
    let Ok(cursor) = files_db.range(
        &rtxn,
        &(
            std::ops::Bound::Included(prefix.as_str()),
            std::ops::Bound::Unbounded,
        ),
    ) else {
        return out;
    };
    for item in cursor {
        let Ok((key, _)) = item else { break };
        if !key.starts_with(&prefix) {
            break;
        }
        out.push(key[prefix.len()..].to_string());
    }
    out
}

/// The wall-clock start (whole seconds) of the last Rust batch rebuild,
/// from the meta key the rebuild writes in its final transaction.
/// `None` = the index predates the key — no baseline to diff against.
pub(crate) fn rebuild_start_secs(db_path: &Path) -> Option<u64> {
    let env = crate::symbols::get_shared_scip_env(db_path).ok()?;
    let meta = open_named_db::<Str, Str>(&env, crate::constants::SCIP_META_DB_NAME).ok()??;
    let rtxn = env.read_txn().ok()?;
    meta.get(&rtxn, crate::constants::SCIP_RUST_REBUILD_START_KEY)
        .ok()?
        .and_then(|raw| raw.parse().ok())
}

/// The cached tree scan for `repo_root`, refreshed when older than the
/// minimum rescan interval.
fn tree_scan(repo_root: &Path, db_path: &Path) -> (Vec<(PathBuf, u64)>, Vec<String>) {
    let fresh = {
        let scans = TREE_SCANS.lock().expect("tree scans poisoned");
        scans
            .get(repo_root)
            .is_some_and(|s| s.scanned_at.elapsed() < scan_min_interval())
    };
    if !fresh {
        let scan = TreeScan {
            scanned_at: Instant::now(),
            files: scan_rust_files(repo_root),
            indexed: indexed_rust_files(db_path),
        };
        TREE_SCANS
            .lock()
            .expect("tree scans poisoned")
            .insert(repo_root.to_path_buf(), scan);
    }
    let scans = TREE_SCANS.lock().expect("tree scans poisoned");
    let scan = scans.get(repo_root).expect("just inserted");
    (scan.files.clone(), scan.indexed.clone())
}

/// Drop the cached tree scan for `repo_root` — the rebuild path calls
/// this so the next query rescans against the new baseline instead of
/// judging fresh mtimes by a stale list.
pub(crate) fn clear_tree_scan(repo_root: &Path) {
    TREE_SCANS
        .lock()
        .expect("tree scans poisoned")
        .remove(repo_root);
}

/// Diff the working tree against the rebuild-start baseline: the files a
/// resident rust-analyzer must be told about before its answer can be
/// trusted. Runs only when a start time exists; the scan cost is bounded
/// by the cached tree walk.
pub(crate) fn sync_plan(repo_root: &Path, db_path: &Path) -> SyncPlan {
    let Some(start) = rebuild_start_secs(db_path) else {
        return SyncPlan::NoStart;
    };
    let cutoff = start.saturating_sub(crate::constants::SCIP_RUST_SYNC_SLACK_SECS);
    let (files, indexed) = tree_scan(repo_root, db_path);

    let changed: Vec<PathBuf> = files
        .iter()
        .filter(|(_, mtime)| *mtime >= cutoff)
        .map(|(path, _)| path.clone())
        .collect();
    let deleted: Vec<PathBuf> = indexed
        .iter()
        .filter(|rel| !repo_root.join(rel).is_file())
        .map(|rel| repo_root.join(rel))
        .collect();
    let workspace_inputs_changed = ["Cargo.toml", "Cargo.lock"].iter().any(|name| {
        repo_root
            .join(name)
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .is_some_and(|mtime| mtime >= cutoff)
    });
    if workspace_inputs_changed {
        return SyncPlan::WorkspaceInputsChanged;
    }

    SyncPlan::Sync(TreeChanges { changed, deleted })
}

/// The watcher leg (todo #339 Part 3): forward buffered `.rs` changes to a
/// resident rust-analyzer, or record index staleness when none is loaded.
/// NEVER runs a batch rebuild — Rust has no incremental batch, and the
/// on-demand policy keeps automatic batch work out of the watcher (the
/// stage-2 gate); the batch path stays the explicit refresh/reindex
/// commands.
///
/// `reload` (a Cargo.toml/Cargo.lock event) means the workspace graph
/// itself changed: a resident server is evicted (its answers would come
/// from a stale crate graph) and the staleness is recorded the same way.
pub fn watcher_flush(
    repo_path: &Path,
    db_path: &Path,
    changed: &[PathBuf],
    deleted: &[PathBuf],
    reload: bool,
) {
    // Layer switched off: the user opted out of resident mode entirely, so
    // no flush bookkeeping — staleness stays surfaced by the head-sha
    // drift check instead of a warning on every edit.
    if !rust_resident_enabled() {
        return;
    }
    // Only meaningful for a Rust repo; other languages' watchers must not
    // touch the Rust meta.
    if !super::scip_cli::rust_applies_to(repo_path) {
        return;
    }
    let outcome = if reload {
        // Workspace structure changed — a resident's crate graph is stale
        // by definition.
        RUST_WORKSPACE_POOL.evict(repo_path);
        Err(anyhow!("workspace inputs changed (Cargo.toml/Cargo.lock)"))
    } else {
        RUST_WORKSPACE_POOL.update(
            repo_path,
            changed,
            deleted,
            Duration::from_secs(crate::constants::SCIP_RESIDENT_UPDATE_TIMEOUT_SECS),
        )
    };
    match outcome {
        Ok(UpdateOutcome::Applied(_)) => {
            // The resident now reflects the working tree; a previous
            // staleness note no longer describes the merged answers. The
            // pre-query sync's tree diff (not an in-memory registry)
            // carries these files into the next merged answer's drop
            // list.
            set_rust_index_warning(db_path, None);
            tracing::debug!(
                "forwarded {} change(s) to the resident rust-analyzer",
                changed.len() + deleted.len()
            );
        }
        Ok(UpdateOutcome::NotResident) => {
            set_rust_index_warning(db_path, Some(RUST_WATCHER_STALE_WARNING));
        }
        Ok(UpdateOutcome::NeedsReload(reason)) => {
            // Stale workspace graph: evict so the next query respawns
            // fresh, and keep the staleness honest.
            RUST_WORKSPACE_POOL.evict(repo_path);
            set_rust_index_warning(
                db_path,
                Some(&format!(
                    "{RUST_WATCHER_STALE_WARNING} (last flush: {reason})"
                )),
            );
            tracing::warn!("rust watcher flush fell back to staleness: {reason}");
        }
        Err(reason) => {
            // Dead server: evict so the next query respawns fresh, and
            // keep the staleness honest.
            RUST_WORKSPACE_POOL.evict(repo_path);
            set_rust_index_warning(
                db_path,
                Some(&format!(
                    "{RUST_WATCHER_STALE_WARNING} (last flush: {reason:#})"
                )),
            );
            tracing::warn!("rust watcher flush fell back to staleness: {reason:#}");
        }
    }
}

/// Set or clear the Rust watcher layer's staleness entries in the shared
/// meta. Read-modify-write on the JSON array so a burst of flushes cannot
/// stack duplicates; `None` removes ONLY this layer's entries — the batch
/// path's own warnings ("exited non-zero, index may be incomplete") describe
/// the stored index and must survive a flush that made the resident current.
/// Best-effort: a warning that cannot be persisted must not fail the flush
/// that produced it.
fn set_rust_index_warning(db_path: &Path, warning: Option<&str>) {
    let Ok(env) = crate::symbols::get_shared_scip_env(db_path) else {
        return;
    };
    let Ok(Some(meta_db)) = open_named_db::<Str, Str>(&env, crate::constants::SCIP_META_DB_NAME)
    else {
        return;
    };
    let Ok(mut wtxn) = env.write_txn() else {
        return;
    };
    let key = crate::constants::SCIP_RUST_INDEX_WARNINGS_KEY;
    if let Some(text) = warning {
        let mut list: Vec<String> = meta_db
            .get(&wtxn, key)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        let text = text.to_string();
        if !list.contains(&text) {
            list.push(text);
        }
        if let Ok(json) = serde_json::to_string(&list) {
            let _ = meta_db.put(&mut wtxn, key, json.as_str());
        }
    } else {
        // Clearing: drop only the staleness entries this layer wrote (the
        // plain form and its "(last flush: ...)" variants), keep the rest —
        // an explicit write of the filtered array, which readers treat the
        // same as absence or [].
        let list: Vec<String> = meta_db
            .get(&wtxn, key)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        let kept: Vec<String> = list
            .into_iter()
            .filter(|entry| !entry.starts_with(RUST_WATCHER_STALE_WARNING))
            .collect();
        if let Ok(json) = serde_json::to_string(&kept) {
            let _ = meta_db.put(&mut wtxn, key, json.as_str());
        }
    }
    let _ = wtxn.commit();
}

#[cfg(test)]
#[path = "rust_lsp_tests.rs"]
mod rust_lsp_tests;
