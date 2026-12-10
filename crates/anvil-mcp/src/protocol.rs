//! MCP JSON-RPC 2.0 over stdio (newline-delimited JSON messages).
//!
//! Tool calls run on worker threads while the main loop keeps reading stdin, so
//! `notifications/cancelled` can stop a long build and `notifications/progress`
//! can be streamed back (when the client sends a `progressToken`). Read-only
//! calls (such as parallel `lsp_*` queries) execute concurrently up to
//! `MAX_CONCURRENT_READS`, while mutating/build/run tools act as strict FIFO
//! barriers (`ping` is answered at once).

use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anvil_lsp::uri_to_path;
use serde_json::{json, Value};

use crate::toolchain::CallContext;
use crate::tools::{ToolCallOutcome, ToolRegistry};

pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
pub const DEFAULT_PROTOCOL_VERSION: &str = SUPPORTED_PROTOCOL_VERSIONS[0];

const SKILL_URI_PREFIX: &str = "anvil://skills/";
/// Maximum bytes accepted in a single JSON-RPC stdio line (64 MiB).
const MAX_LINE_BYTES: usize = 64 << 20;
/// Maximum concurrent read-only `tools/call` executions allowed in flight.
const MAX_CONCURRENT_READS: usize = 8;
/// Prefix used for server-initiated `roots/list` JSON-RPC request IDs.
const ROOTS_REQ_ID_PREFIX: &str = "anvil-roots-";
/// Brief grace period to let a client answer `roots/list` before dispatching queued tool calls.
const ROOTS_WAIT_BUDGET: Duration = Duration::from_millis(250);

/// Sent in `initialize`: how an agent should drive this server.
pub const INSTRUCTIONS: &str = "Anvil: offline Windows x86_64 toolchain (Clang/LLVM, Rust gnullvm/UCRT, CMake/Ninja/CTest, Make, NASM, LLDB, clangd, rust-analyzer). \
All line/col numbers are 1-based; returned paths are absolute; relative input paths resolve against active MCP roots or the workspace. \
Loop: build with rust_cargo (check/build/test/clippy/clippy_fix/doc/fmt/cached_crates + `env`) or cc_build (direct Clang/NASM, CMake+Ninja, or Makefile; supports `sanitizers`, `env`, returns output/executables, auto-refreshes clangd), lint C/C++ with cc_lint and format with cc_format (`mode` check or fix), test with rust_cargo(test)/cc_test, run with run_program (`env`), debug crashes with debug_run (supports `stdin`, `env`, `breakpoints` with `ignore N`/`if expr`, `unresolved_breakpoints`). \
Read `summary` first, then `diagnostics` (errors prioritized; `label`, `notes`, exact `fixes`) or `tests.failures`. \
Verbose fields (`command`, raw stdout/stderr, redundant debug transcripts, applied rename edits) are omitted by default (`output_omitted`/`truncated`/`warnings_omitted` flag cuts); pass `verbose: true` to include them. \
For plain text search use grep/rg; use lsp_* (`lsp_diagnostics` accepts `file` or `files`) for types, expand_macro, semantic definition/implementation/type_definition/references/call_hierarchy and rename — pass `symbol` on `line` instead of counting `col` (if `indexing` or `complete: false`, call again). Read-only LSP calls run in parallel. Guides: guide_list / guide_read.";

type Shared<'a, W> = Arc<Mutex<&'a mut W>>;

fn write_msg<W: Write>(writer: &Mutex<&mut W>, msg: &Value) -> io::Result<()> {
    let mut encoded = serde_json::to_string(msg).expect("JSON-RPC message serializes");
    encoded.push('\n');
    let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
    w.write_all(encoded.as_bytes())?;
    w.flush()
}

enum Incoming {
    Line(String),
    Oversized,
}

fn read_bounded_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>, max_bytes: usize) -> io::Result<Option<bool>> {
    buf.clear();
    let mut exceeded = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(if buf.is_empty() && !exceeded {
                None
            } else {
                Some(exceeded)
            });
        }
        let (chunk, done) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (&available[..=i], true),
            None => (available, false),
        };
        let take = chunk.len();
        if !exceeded {
            if buf.len().saturating_add(take) > max_bytes {
                exceeded = true;
                buf.clear();
            } else {
                buf.extend_from_slice(chunk);
            }
        }
        reader.consume(take);
        if done {
            return Ok(Some(exceeded));
        }
    }
}

struct InFlightCall {
    id: Value,
    cancel: Arc<AtomicBool>,
    is_read_only: bool,
}

struct FinishedCall {
    id: Value,
    cancel: Arc<AtomicBool>,
    outcome: ToolCallOutcome,
}

struct ProgressEvent {
    token: Value,
    progress: u64,
    message: String,
}

/// Extract `requestId` from a `notifications/cancelled` JSON-RPC line.
fn cancelled_request_id(raw: &str) -> Option<Value> {
    let msg: Value = serde_json::from_str(raw).ok()?;
    if msg.get("method").and_then(Value::as_str) != Some("notifications/cancelled") {
        return None;
    }
    msg.pointer("/params/requestId").cloned()
}

fn cancel_all(in_flight: &[InFlightCall]) {
    for c in in_flight {
        c.cancel.store(true, Ordering::Relaxed);
    }
}

struct RootsState {
    client_supports_roots: bool,
    next_req_seq: u64,
    last_applied_seq: u64,
    pending: Option<(Value, Instant)>,
}

impl RootsState {
    fn new() -> Self {
        Self {
            client_supports_roots: false,
            next_req_seq: 1,
            last_applied_seq: 0,
            pending: None,
        }
    }

    fn request_roots<W: Write>(&mut self, writer: &Shared<'_, W>, in_flight: &[InFlightCall]) -> io::Result<()> {
        let id = Value::String(format!("{ROOTS_REQ_ID_PREFIX}{}", self.next_req_seq));
        self.next_req_seq += 1;
        if let Err(e) = write_msg(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "roots/list",
                "params": {}
            }),
        ) {
            cancel_all(in_flight);
            return Err(e);
        }
        self.pending = Some((id, Instant::now()));
        Ok(())
    }

    fn waiting_for_roots(&self, stdin_open: bool) -> bool {
        stdin_open
            && self
                .pending
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() < ROOTS_WAIT_BUDGET)
    }
}

/// If `raw` is a JSON-RPC response to one of our server-initiated `roots/list` requests,
/// apply the returned roots to `registry` and return `true`.
fn try_handle_roots_response(raw: &str, registry: &ToolRegistry, roots: &mut RootsState) -> bool {
    let Ok(msg) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    if msg.get("method").is_some() {
        return false;
    }
    let Some(id) = msg.get("id") else {
        return false;
    };
    let Some(seq) = id
        .as_str()
        .and_then(|s| s.strip_prefix(ROOTS_REQ_ID_PREFIX))
        .and_then(|n| n.parse::<u64>().ok())
    else {
        return false;
    };
    if roots.pending.as_ref().is_some_and(|(pid, _)| pid == id) {
        roots.pending = None;
    }
    if seq < roots.last_applied_seq {
        return true;
    }
    if let Some(arr) = msg.pointer("/result/roots").and_then(Value::as_array) {
        roots.last_applied_seq = seq;
        let mut paths: Vec<PathBuf> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for item in arr {
            if let Some(uri) = item.get("uri").and_then(Value::as_str) {
                if let Some(path) = uri_to_path(uri).filter(|p| p.is_dir()) {
                    let key = path
                        .to_string_lossy()
                        .replace('/', "\\")
                        .trim_end_matches('\\')
                        .to_ascii_lowercase();
                    if !seen.contains(&key) {
                        seen.push(key);
                        paths.push(path);
                    }
                }
            }
        }
        registry.set_roots(paths);
    }
    true
}

fn initialize_supports_roots(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw).ok().is_some_and(|m| {
        m.get("method").and_then(Value::as_str) == Some("initialize")
            && m.pointer("/params/capabilities/roots").is_some_and(Value::is_object)
    })
}

fn notification_method(raw: &str) -> Option<String> {
    let msg: Value = serde_json::from_str(raw).ok()?;
    if msg.get("id").is_some() {
        return None;
    }
    msg.get("method").and_then(Value::as_str).map(str::to_string)
}

/// Run the MCP stdio loop reading line-delimited JSON-RPC from `reader` and writing responses to `writer`.
///
/// Read-only `tools/call` requests (e.g. `lsp_hover`, `lsp_references`, `lsp_definition`) execute
/// concurrently up to `MAX_CONCURRENT_READS`; mutating/build/run tools act as strict FIFO barriers.
pub fn serve_stdio<R: BufRead + Send, W: Write + Send>(
    reader: &mut R,
    writer: &mut W,
    registry: &ToolRegistry,
) -> io::Result<()> {
    let writer: Shared<'_, W> = Arc::new(Mutex::new(writer));
    let (line_tx, line_rx) = mpsc::channel::<Incoming>();

    thread::scope(|scope| -> io::Result<()> {
        let reader_handle = scope.spawn(move || -> io::Result<()> {
            // Raw bytes, decoded lossily: a line that is not valid UTF-8 gets a JSON-RPC
            // parse error instead of ending the whole session (`read_line` would fail).
            let mut line = Vec::new();
            loop {
                match read_bounded_line(reader, &mut line, MAX_LINE_BYTES)? {
                    None => return Ok(()),
                    Some(true) => {
                        if line_tx.send(Incoming::Oversized).is_err() {
                            return Ok(());
                        }
                    }
                    Some(false) => {
                        let text = String::from_utf8_lossy(&line);
                        let trimmed = text.trim();
                        if !trimmed.is_empty() && line_tx.send(Incoming::Line(trimmed.to_string())).is_err() {
                            return Ok(());
                        }
                    }
                }
            }
        });

        let (done_tx, done_rx) = mpsc::channel::<FinishedCall>();
        let (progress_tx, progress_rx) = mpsc::channel::<ProgressEvent>();
        let mut queue: VecDeque<Incoming> = VecDeque::new();
        let mut in_flight: Vec<InFlightCall> = Vec::new();
        let mut stdin_open = true;
        let mut roots = RootsState::new();

        let handle_incoming_fast = |item: Incoming,
                                    in_flight: &[InFlightCall],
                                    queue: &mut VecDeque<Incoming>,
                                    roots: &mut RootsState,
                                    writer: &Shared<'_, W>|
         -> io::Result<()> {
            if let Incoming::Line(ref l) = item {
                if try_handle_roots_response(l, registry, roots) {
                    return Ok(());
                }
                if !in_flight.is_empty() && is_ping(l) {
                    if let Some(resp) = handle_line(l, registry) {
                        if let Err(e) = write_msg(writer, &resp) {
                            cancel_all(in_flight);
                            return Err(e);
                        }
                    }
                    return Ok(());
                }
                if let Some(cancel_id) = cancelled_request_id(l) {
                    if let Some(active) = in_flight.iter().find(|c| c.id == cancel_id) {
                        active.cancel.store(true, Ordering::Relaxed);
                        return Ok(());
                    }
                }
            }
            queue.push_back(item);
            Ok(())
        };

        let flush_progress = |progress_rx: &mpsc::Receiver<ProgressEvent>,
                              in_flight: &[InFlightCall],
                              writer: &Shared<'_, W>|
         -> io::Result<()> {
            for ev in progress_rx.try_iter() {
                if let Err(e) = write_msg(
                    writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/progress",
                        "params": {
                            "progressToken": ev.token,
                            "progress": ev.progress,
                            "message": ev.message
                        }
                    }),
                ) {
                    cancel_all(in_flight);
                    return Err(e);
                }
            }
            Ok(())
        };

        let finish_one =
            |fin: FinishedCall, in_flight: &mut Vec<InFlightCall>, writer: &Shared<'_, W>| -> io::Result<()> {
                // The worker sends all of its progress before `fin`, so flushing here guarantees no
                // `notifications/progress` for this call is written after its response (MCP spec).
                flush_progress(&progress_rx, in_flight, writer)?;
                if let Some(pos) = in_flight.iter().position(|c| c.id == fin.id) {
                    in_flight.remove(pos);
                }
                // A cancelled request gets no response (MCP spec).
                if !fin.cancel.load(Ordering::Relaxed) {
                    if let Err(e) = write_msg(writer, &tool_result(fin.id, &fin.outcome)) {
                        cancel_all(in_flight);
                        return Err(e);
                    }
                }
                Ok(())
            };

        loop {
            flush_progress(&progress_rx, &in_flight, &writer)?;
            for fin in done_rx.try_iter() {
                finish_one(fin, &mut in_flight, &writer)?;
            }
            while stdin_open {
                match line_rx.try_recv() {
                    Ok(item) => handle_incoming_fast(item, &in_flight, &mut queue, &mut roots, &writer)?,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => stdin_open = false,
                }
            }

            // Dispatch queued requests in FIFO order, running consecutive read-only tool calls in parallel.
            while let Some(front) = queue.front() {
                match front {
                    Incoming::Oversized => {
                        let _ = queue.pop_front();
                        if let Err(e) = write_msg(
                            &writer,
                            &json_error(
                                Value::Null,
                                -32600,
                                format!("Invalid Request: message exceeds {MAX_LINE_BYTES} byte limit"),
                            ),
                        ) {
                            cancel_all(&in_flight);
                            return Err(e);
                        }
                    }
                    Incoming::Line(l) => {
                        if let Some(call) = parse_tool_call(l) {
                            if roots.waiting_for_roots(stdin_open) {
                                break;
                            }
                            let read_only = registry.is_concurrent_read_only(&call.name, &call.args);
                            let can_start = if read_only {
                                in_flight.len() < MAX_CONCURRENT_READS && in_flight.iter().all(|c| c.is_read_only)
                            } else {
                                in_flight.is_empty()
                            };
                            if !can_start {
                                break;
                            }
                            let _ = queue.pop_front();
                            // Drop call if a pre-queued `notifications/cancelled` already targets it.
                            if let Some(pos) = queue
                                .iter()
                                .position(|queued| matches!(queued, Incoming::Line(ql) if cancels(ql, &call.id)))
                            {
                                queue.remove(pos);
                                continue;
                            }
                            spawn_tool_call(scope, registry, call, read_only, &done_tx, &progress_tx, &mut in_flight);
                        } else {
                            let Some(Incoming::Line(line)) = queue.pop_front() else {
                                unreachable!();
                            };
                            if initialize_supports_roots(&line) {
                                roots.client_supports_roots = true;
                            }
                            if let Some(response) = handle_line(&line, registry) {
                                if let Err(e) = write_msg(&writer, &response) {
                                    cancel_all(&in_flight);
                                    return Err(e);
                                }
                            } else if roots.client_supports_roots {
                                match notification_method(&line).as_deref() {
                                    Some("notifications/initialized") if roots.pending.is_none() => {
                                        roots.request_roots(&writer, &in_flight)?;
                                    }
                                    Some("notifications/roots/list_changed") => {
                                        roots.request_roots(&writer, &in_flight)?;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }

            if !stdin_open && queue.is_empty() && in_flight.is_empty() {
                break;
            }

            if in_flight.is_empty() && stdin_open && !(roots.waiting_for_roots(stdin_open) && !queue.is_empty()) {
                match line_rx.recv() {
                    Ok(item) => handle_incoming_fast(item, &in_flight, &mut queue, &mut roots, &writer)?,
                    Err(_) => stdin_open = false,
                }
            } else if stdin_open {
                match line_rx.recv_timeout(Duration::from_millis(15)) {
                    Ok(item) => handle_incoming_fast(item, &in_flight, &mut queue, &mut roots, &writer)?,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => stdin_open = false,
                }
            } else {
                match done_rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(fin) => finish_one(fin, &mut in_flight, &writer)?,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        }
        reader_handle.join().unwrap_or(Ok(()))
    })
}

fn spawn_tool_call<'scope, 'env>(
    scope: &'scope thread::Scope<'scope, 'env>,
    registry: &'env ToolRegistry,
    call: ToolCall,
    is_read_only: bool,
    done_tx: &mpsc::Sender<FinishedCall>,
    progress_tx: &mpsc::Sender<ProgressEvent>,
    in_flight: &mut Vec<InFlightCall>,
) {
    let mut ctx = CallContext::default();
    if let Some(token) = call.progress_token {
        let tx = progress_tx.clone();
        let counter = AtomicU64::new(0);
        ctx.progress = Some(Arc::new(move |msg: &str| {
            let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = tx.send(ProgressEvent {
                token: token.clone(),
                progress: n,
                message: msg.to_string(),
            });
        }));
    }
    let cancel = Arc::clone(&ctx.cancel);
    in_flight.push(InFlightCall {
        id: call.id.clone(),
        cancel: Arc::clone(&cancel),
        is_read_only,
    });
    let done = done_tx.clone();
    let ToolCall { id, name, args, .. } = call;
    scope.spawn(move || {
        let outcome = catch_unwind(AssertUnwindSafe(|| registry.call_tool_with(&name, &args, &ctx)))
            .unwrap_or_else(|_| ToolCallOutcome::err("tool panicked"));
        let _ = done.send(FinishedCall { id, cancel, outcome });
    });
}

struct ToolCall {
    id: Value,
    name: String,
    args: Value,
    progress_token: Option<Value>,
}

fn parse_tool_call(raw: &str) -> Option<ToolCall> {
    let msg: Value = serde_json::from_str(raw).ok()?;
    if msg.get("method").and_then(Value::as_str) != Some("tools/call") {
        return None;
    }
    let id = msg.get("id").cloned()?;
    let params = msg.get("params")?;
    Some(ToolCall {
        id,
        name: params.get("name")?.as_str()?.to_string(),
        args: params
            .get("arguments")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| json!({})),
        progress_token: params.pointer("/_meta/progressToken").filter(|v| !v.is_null()).cloned(),
    })
}

/// `notifications/cancelled` for request `id`?
fn cancels(raw: &str, id: &Value) -> bool {
    let Ok(msg) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    msg.get("method").and_then(Value::as_str) == Some("notifications/cancelled")
        && msg.pointer("/params/requestId") == Some(id)
}

fn is_ping(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw)
        .ok()
        .is_some_and(|m| m.get("method").and_then(Value::as_str) == Some("ping") && m.get("id").is_some())
}

fn tool_result(id: Value, outcome: &ToolCallOutcome) -> Value {
    // Compact JSON: pretty-printing costs agents ~30% more tokens for nothing.
    let text = serde_json::to_string(&outcome.payload).expect("tool payload serializes");
    json_ok(
        id,
        json!({
            "content": [{ "type": "text", "text": text }],
            "isError": outcome.is_error
        }),
    )
}

fn skill_resource_uri(name: &str) -> String {
    format!("{SKILL_URI_PREFIX}{name}")
}

/// Process one JSON-RPC line and return `Some(response)` for requests, or `None` for notifications.
/// (`tools/call` is executed synchronously here, without cancellation or progress.)
pub fn handle_line(raw: &str, registry: &ToolRegistry) -> Option<Value> {
    let msg: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            return Some(json_error(Value::Null, -32700, format!("Parse error: {e}")));
        }
    };

    let Some(obj) = msg.as_object() else {
        return Some(json_error(Value::Null, -32600, "Invalid Request: expected JSON object"));
    };

    let id = obj.get("id").cloned();
    let method = match obj.get("method").and_then(Value::as_str) {
        Some(m) => m,
        None => {
            // JSON-RPC responses (contain `result` or `error` without `method`) never get a reply.
            if obj.contains_key("result") || obj.contains_key("error") {
                return None;
            }
            // Malformed messages without method: ignore notifications, error if id present.
            return id.map(|id| json_error(id, -32600, "Invalid Request: missing method"));
        }
    };
    let params = obj.get("params").cloned().unwrap_or(Value::Null);

    // Notifications (no `id`) must never receive a response per JSON-RPC 2.0.
    let id = id?;

    match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            let version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                requested
            } else {
                DEFAULT_PROTOCOL_VERSION
            };
            Some(json_ok(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {
                        "tools": {},
                        "resources": {},
                        "prompts": {}
                    },
                    "serverInfo": {
                        "name": "anvil",
                        "version": anvil_core::ANVIL_VERSION
                    },
                    "instructions": INSTRUCTIONS
                }),
            ))
        }
        "ping" => Some(json_ok(id, json!({}))),
        "tools/list" => Some(json_ok(id, json!({ "tools": registry.list_tools() }))),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(json_error(id, -32602, "Invalid params: missing tool `name`"));
            };
            let args = params
                .get("arguments")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| json!({}));
            let outcome = registry.call_tool(name, &args);
            Some(tool_result(id, &outcome))
        }
        "resources/list" => {
            let resources: Vec<Value> = registry
                .skill_catalog()
                .into_iter()
                .map(|(name, title, description)| {
                    json!({
                        "uri": skill_resource_uri(&name),
                        "name": name,
                        "title": title,
                        "description": description,
                        "mimeType": "text/markdown"
                    })
                })
                .collect();
            Some(json_ok(id, json!({ "resources": resources })))
        }
        "resources/templates/list" => Some(json_ok(id, json!({ "resourceTemplates": [] }))),
        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            let skill = uri
                .strip_prefix(SKILL_URI_PREFIX)
                .and_then(|name| registry.read_skill(name));
            match skill {
                Some((_, _, text)) => Some(json_ok(
                    id,
                    json!({ "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": text }] }),
                )),
                None => Some(json_error(id, -32002, format!("Resource not found: {uri}"))),
            }
        }
        "prompts/list" => {
            let prompts: Vec<Value> = registry
                .skill_catalog()
                .into_iter()
                .map(|(name, title, description)| {
                    json!({ "name": name, "title": title, "description": description, "arguments": [] })
                })
                .collect();
            Some(json_ok(id, json!({ "prompts": prompts })))
        }
        "prompts/get" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            match registry.read_skill(name) {
                Some((_, description, text)) => Some(json_ok(
                    id,
                    json!({
                        "description": description,
                        "messages": [{ "role": "user", "content": { "type": "text", "text": text } }]
                    }),
                )),
                None => Some(json_error(id, -32602, format!("Unknown prompt: {name}"))),
            }
        }
        other => Some(json_error(id, -32601, format!("Method not found: {other}"))),
    }
}

fn json_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn json_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anvil_core::{EnvMode, InstallLayout};
    use std::io::Cursor;

    fn test_registry(tmp: &tempfile::TempDir) -> ToolRegistry {
        ToolRegistry::new(
            InstallLayout::new(tmp.path().join("anvil")),
            tmp.path().to_path_buf(),
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        )
    }

    #[test]
    fn initialize_negotiates_latest_supported_version() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);

        // Supported older version is echoed back.
        let r1 = handle_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
            &reg,
        )
        .unwrap();
        assert_eq!(r1["result"]["protocolVersion"], "2024-11-05");

        // Newer unknown version negotiates to latest supported ("2025-06-18"), not oldest.
        let r2 = handle_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
            &reg,
        )
        .unwrap();
        assert_eq!(r2["result"]["protocolVersion"], "2025-06-18");
    }

    #[test]
    fn serve_stdio_handles_parallel_read_only_batch_and_mutating_barrier() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);
        let mut input = Vec::new();
        // Batch of 4 read-only calls followed by a mutating call and another read-only call.
        for id in 1..=4 {
            input.extend_from_slice(
                format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/call\",\"params\":{{\"name\":\"guide_list\",\"arguments\":{{}}}}}}\n"
                )
                .as_bytes(),
            );
        }
        input.extend_from_slice(
            br#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"run_program","arguments":{"program":"C:\\Windows\\System32\\cmd.exe","args":["/C","echo barrier"]}}}
{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"guide_read","arguments":{"name":"rust-systems"}}}
"#,
        );

        let mut reader = Cursor::new(input);
        let mut out = Vec::new();
        serve_stdio(&mut reader, &mut out, &reg).unwrap();
        let msgs: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(msgs.len(), 6, "{msgs:?}");
        let ids: Vec<i64> = msgs.iter().filter_map(|m| m["id"].as_i64()).collect();
        // Ids 1..=4 must all finish BEFORE the mutating barrier id 5, and id 6 after id 5.
        let pos5 = ids.iter().position(|&id| id == 5).unwrap();
        let pos6 = ids.iter().position(|&id| id == 6).unwrap();
        assert_eq!(
            pos5, 4,
            "barrier id 5 must wait for all 4 preceding read-only calls: {ids:?}"
        );
        assert_eq!(pos6, 5, "post-barrier call id 6 must run after id 5: {ids:?}");
    }

    #[test]
    fn serve_stdio_requests_roots_and_updates_default_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let initial_ws = tmp.path().join("initial");
        let root_a = tmp.path().join("root_a");
        let root_b = tmp.path().join("root_b");
        std::fs::create_dir_all(&initial_ws).unwrap();
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let reg = ToolRegistry::new(
            InstallLayout::new(tmp.path().join("anvil")),
            initial_ws.clone(),
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        );

        let root_a_uri = anvil_lsp::path_to_uri(&root_a).unwrap();
        let root_b_uri = anvil_lsp::path_to_uri(&root_b).unwrap();
        let input = format!(
            "{}\n{}\n{}\n{}\n{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "roots": { "listChanged": true } }
                }
            }),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({
                "jsonrpc": "2.0",
                "id": "anvil-roots-1",
                "result": { "roots": [{ "uri": root_a_uri, "name": "root_a" }] }
            }),
            json!({ "jsonrpc": "2.0", "method": "notifications/roots/list_changed" }),
            json!({
                "jsonrpc": "2.0",
                "id": "anvil-roots-2",
                "result": { "roots": [{ "uri": root_b_uri, "name": "root_b" }] }
            }),
        );
        let mut reader = Cursor::new(input.into_bytes());
        let mut out = Vec::new();
        serve_stdio(&mut reader, &mut out, &reg).unwrap();
        let msgs: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let roots_reqs: Vec<&Value> = msgs
            .iter()
            .filter(|m| m.get("method").and_then(Value::as_str) == Some("roots/list"))
            .collect();
        assert_eq!(roots_reqs.len(), 2, "expected 2 roots/list requests: {msgs:?}");
        assert_eq!(reg.default_workspace(), root_b);
    }

    #[test]
    fn json_rpc_response_without_method_gets_no_error_reply() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = test_registry(&tmp);
        assert!(handle_line(r#"{"jsonrpc":"2.0","id":"anvil-roots-9","result":{"roots":[]}}"#, &reg).is_none());
        assert!(handle_line(
            r#"{"jsonrpc":"2.0","id":"anvil-roots-9","error":{"code":-32601,"message":"no"}}"#,
            &reg
        )
        .is_none());
    }

    #[test]
    fn stale_roots_response_does_not_overwrite_newer_roots_and_null_arguments_work() {
        let tmp = tempfile::tempdir().unwrap();
        let initial_ws = tmp.path().join("initial");
        let root_a = tmp.path().join("root_a");
        let root_b = tmp.path().join("root_b");
        std::fs::create_dir_all(&initial_ws).unwrap();
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let reg = ToolRegistry::new(
            InstallLayout::new(tmp.path().join("anvil")),
            initial_ws,
            EnvMode::Sandbox(tmp.path().join("sandbox")),
        );
        let mut state = RootsState::new();
        let a_uri = anvil_lsp::path_to_uri(&root_a).unwrap();
        let b_uri = anvil_lsp::path_to_uri(&root_b).unwrap();
        assert!(try_handle_roots_response(
            &json!({"jsonrpc":"2.0","id":"anvil-roots-2","result":{"roots":[{"uri": b_uri}]}}).to_string(),
            &reg,
            &mut state
        ));
        assert_eq!(reg.default_workspace(), root_b);
        // Out-of-order older response (seq 1 < 2) must be ignored.
        assert!(try_handle_roots_response(
            &json!({"jsonrpc":"2.0","id":"anvil-roots-1","result":{"roots":[{"uri": a_uri}]}}).to_string(),
            &reg,
            &mut state
        ));
        assert_eq!(reg.default_workspace(), root_b);

        // Null `arguments` normalizes to `{}`.
        let call = parse_tool_call(
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"guide_list","arguments":null}}"#,
        )
        .unwrap();
        assert!(call.args.is_object());
    }
}
