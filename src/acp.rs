//! ACP v1 over newline-delimited JSON-RPC on stdio; no changes to the agent's tools or loop
//! (upstream `acp.py`).
//!
//! `Conversation` drives a session through the `Controller` trait seam: the concrete
//! `control.Controller` (worker thread, journal watching) is not yet ported, so `Server::open`
//! takes a `ControllerFactory`. Everything else — wire protocol, prompt content decoding,
//! session/update translation, cancellation, the bounded stdio writer — is a faithful port.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Map, Value};

use crate::acp_mcp;
use crate::control;
use crate::export::{py_json_dumps_utf8, py_str_value, py_truthy};
use crate::inputs;
use crate::mcp;
use crate::session;

pub const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_SESSIONS: usize = 64;

/// A JSON-RPC protocol error: `code` and `message` go straight onto the wire.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        RpcError { code, message: message.into() }
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for RpcError {}

/// How a dispatch failure is reported, mirroring `Server.receive`'s exception mapping.
enum AcpError {
    Rpc(RpcError),
    /// ValueError upstream: "Invalid session or MCP configuration."
    InvalidConfig,
    /// control.ControlError upstream: "Session is busy or unavailable."
    Busy,
    /// Anything else: diagnostics must not echo client/provider secrets.
    Generic,
}

impl AcpError {
    fn reply(&self) -> Value {
        match self {
            AcpError::Rpc(e) => json!({"error": {"code": e.code, "message": e.message}}),
            AcpError::InvalidConfig => json!({"error": {"code": -32602, "message": "Invalid session or MCP configuration."}}),
            AcpError::Busy => json!({"error": {"code": -32000, "message": "Session is busy or unavailable."}}),
            AcpError::Generic => json!({"error": {"code": -32603, "message": "Freehand could not complete the request."}}),
        }
    }
}

impl From<RpcError> for AcpError {
    fn from(e: RpcError) -> Self {
        AcpError::Rpc(e)
    }
}

/// Why a controller could not be created for a session directory.
#[derive(Debug, Clone, PartialEq)]
pub enum CreateError {
    Busy,
    Other,
}

/// The program-side session a `Conversation` drives. The concrete implementation arrives with
/// the `control.Controller` port; every method here is one `Conversation`/`Server.open` uses.
pub trait Controller: Send + Sync {
    fn session_dir(&self) -> &Path;
    fn session_name(&self) -> String {
        self.session_dir()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
    fn add_listener(&self, id: u64, listener: Arc<dyn Fn(&Value) + Send + Sync>);
    fn remove_listener(&self, id: u64);
    /// Queue a user turn. `Busy` is upstream's ControlError.
    fn send(&self, text: &str, images: &[(String, Vec<u8>)]) -> Result<(), CreateError>;
    fn interrupt(&self);
    /// Wait for the turn worker to finish (upstream `ctl.worker.join()`).
    fn join_worker(&self);
    fn credentials_problem(&self) -> bool;
    fn locked_elsewhere(&self) -> bool;
    fn fresh(&self) -> bool;
    fn set_mcp_names(&self, names: Vec<String>);
    fn set_mcp_refresh(&self, note: String);
    fn set_closed(&self);
    fn suggestions_cancel(&self);
    fn stop_tail(&self);
    /// (bytes, mime) for a stored picture; an error aborts a load's replay.
    fn image_file(&self, path: &str) -> Result<(Vec<u8>, String), String>;
}

/// Creates the `Controller` for a session directory in `Server.open` / `run`.
pub trait ControllerFactory: Send + Sync {
    fn create(&self, directory: &Path, cwd: &Path) -> Result<Arc<dyn Controller>, CreateError>;
}

pub type WriteFn = Arc<dyn Fn(Value) + Send + Sync>;
pub type FinishFn = Arc<dyn Fn(Value, Value) + Send + Sync>;

pub fn string(obj: &Map<String, Value>, key: &str) -> Result<String, RpcError> {
    match obj.get(key) {
        Some(Value::String(s)) if !s.is_empty() && !s.contains('\0') => Ok(s.clone()),
        _ => Err(RpcError::new(-32602, format!("{key} must be a nonempty string."))),
    }
}

/// Decode ACP prompt content blocks into (text, [(label, image bytes)]).
pub fn content(blocks: &Value) -> Result<(String, Vec<(String, Vec<u8>)>), RpcError> {
    let blocks = match blocks.as_array() {
        Some(b) if !b.is_empty() => b,
        _ => {
            return Err(RpcError::new(
                -32602,
                "prompt must be a nonempty list of content blocks.",
            ))
        }
    };
    let mut texts: Vec<String> = Vec::new();
    let mut images: Vec<(String, Vec<u8>)> = Vec::new();
    for block in blocks {
        let block = match block.as_object() {
            Some(b) => b,
            None => return Err(RpcError::new(-32602, "Content blocks must be objects.")),
        };
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => match block.get("text") {
                Some(Value::String(t)) => texts.push(t.clone()),
                _ => return Err(RpcError::new(-32602, "Text content must be a string.")),
            },
            "resource_link" => {
                texts.push(format!("{}: {}", string(block, "name")?, string(block, "uri")?));
            }
            "image" | "resource" => {
                let resource: &Map<String, Value> = if kind == "image" {
                    block
                } else {
                    match block.get("resource").and_then(Value::as_object) {
                        Some(r) => r,
                        None => return Err(RpcError::new(-32602, "resource must be an object.")),
                    }
                };
                let label = if kind == "image" {
                    "image".to_string()
                } else {
                    string(resource, "uri")?
                };
                if kind == "resource" {
                    if let Some(Value::String(t)) = resource.get("text") {
                        texts.push(format!("{label}:\n{t}"));
                        continue;
                    }
                }
                let encoded = string(resource, if kind == "image" { "data" } else { "blob" })?;
                let data = match base64::engine::general_purpose::STANDARD.decode(encoded.as_bytes()) {
                    Ok(d) => d,
                    Err(_) => return Err(RpcError::new(-32602, "Invalid base64 content.")),
                };
                let mime = resource.get("mimeType").and_then(Value::as_str).unwrap_or("");
                if mime.starts_with("image/") {
                    let part = inputs::image_part(&data);
                    let ok = match &part {
                        Some(p) => p
                            .get("image_url")
                            .and_then(Value::as_str)
                            .map(|u| u.starts_with(&format!("data:{mime};")))
                            .unwrap_or(false),
                        None => false,
                    };
                    if !ok {
                        return Err(RpcError::new(
                            -32602,
                            "Unsupported image format or mismatched MIME type.",
                        ));
                    }
                    images.push((label, data));
                } else if kind == "resource" {
                    match String::from_utf8(data) {
                        Ok(t) => texts.push(format!("{label}:\n{t}")),
                        Err(_) => {
                            return Err(RpcError::new(
                                -32602,
                                "Binary resources other than images are not supported.",
                            ))
                        }
                    }
                } else {
                    return Err(RpcError::new(
                        -32602,
                        "Image content requires a supported image MIME type.",
                    ));
                }
            }
            _ => return Err(RpcError::new(-32602, "Unsupported prompt content type.")),
        }
    }
    let text = texts.join("\n\n");
    if images.len() > control::IMAGES_MAX || (text.trim().is_empty() && images.is_empty()) {
        return Err(RpcError::new(
            -32602,
            "The prompt is empty or contains too many images (maximum 8).",
        ));
    }
    Ok((text, images))
}

struct ConvState {
    active: bool,
    cancelled: bool,
    status: String,
    tool: Option<String>,
    output: String,
}

static NEXT_LISTENER: AtomicU64 = AtomicU64::new(1);

/// One ACP session: translates controller events into `session/update` notifications and runs
/// prompts to their `session/prompt` reply on a wait thread.
pub struct Conversation {
    ctl: Arc<dyn Controller>,
    broker: Arc<Mutex<acp_mcp::Broker>>,
    write: WriteFn,
    listener_id: u64,
    state: Mutex<ConvState>,
    cancel_set: Mutex<bool>,
    cancel_cond: Condvar,
    finished: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Conversation {
    pub fn new(ctl: Arc<dyn Controller>, broker: Arc<Mutex<acp_mcp::Broker>>, write: WriteFn) -> Arc<Self> {
        let conv = Arc::new(Conversation {
            ctl,
            broker,
            write,
            listener_id: NEXT_LISTENER.fetch_add(1, Ordering::SeqCst),
            state: Mutex::new(ConvState {
                active: false,
                cancelled: false,
                status: "error".to_string(),
                tool: None,
                output: String::new(),
            }),
            cancel_set: Mutex::new(true),
            cancel_cond: Condvar::new(),
            finished: Mutex::new(None),
        });
        let weak = Arc::downgrade(&conv);
        let listener_id = conv.listener_id;
        conv.ctl.add_listener(
            listener_id,
            Arc::new(move |event: &Value| {
                if let Some(c) = weak.upgrade() {
                    c.event(event);
                }
            }),
        );
        conv
    }

    fn set_cancel_gate(&self, value: bool) {
        *self.cancel_set.lock().unwrap() = value;
        if value {
            self.cancel_cond.notify_all();
        }
    }

    fn update(&self, update: Value) {
        let mut params = Map::new();
        params.insert("sessionId".to_string(), json!(self.ctl.session_name()));
        params.insert("update".to_string(), update);
        (self.write)(json!({"jsonrpc": "2.0", "method": "session/update", "params": params}));
    }

    fn text(&self, kind: &str, text: &str) {
        if !text.is_empty() {
            self.update(json!({
                "sessionUpdate": kind,
                "content": {"type": "text", "text": text},
            }));
        }
    }

    fn start_tool_locked(&self, st: &mut ConvState, event: &Value) {
        st.tool = Some(uuid::Uuid::new_v4().simple().to_string());
        st.output = String::new();
        let empty = Map::new();
        let args = event
            .get("args")
            .filter(|a| py_truthy(a))
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let name = event.get("name").cloned().unwrap_or_else(|| json!("tool"));
        let title = match args.get("description") {
            Some(v) if py_truthy(v) => py_str_value(v),
            _ => py_str_value(&name),
        };
        let id = st.tool.clone().unwrap_or_default();
        self.update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": title,
            "kind": if name == json!("bash") { "execute" } else { "other" },
            "status": "in_progress",
            "rawInput": args.clone(),
        }));
    }

    fn tool_update_locked(&self, st: &ConvState, text: &str, status: &str) {
        if let Some(id) = &st.tool {
            self.update(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "status": status,
                "content": [{"type": "content", "content": {"type": "text", "text": text}}],
            }));
        }
    }

    /// Controller event sink; registered as a listener at construction.
    pub fn event(&self, event: &Value) {
        let mut st = self.state.lock().unwrap();
        if !st.active {
            return;
        }
        let kind = match event.get("type").and_then(Value::as_str) {
            Some(k) => k,
            None => return,
        };
        match kind {
            "text" | "reasoning" => {
                let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
                let chunk = if kind == "text" { "agent_message_chunk" } else { "agent_thought_chunk" };
                self.text(chunk, delta);
            }
            "retry" | "transport_fallback" => {
                // ACP chunks cannot be retracted; separate a restarted response from its partial predecessor.
                self.text("agent_message_chunk", "\n\n[Retrying the model request; partial output may repeat.]\n\n");
            }
            "tool_start" => self.start_tool_locked(&mut st, event),
            "tool_output" if st.tool.is_some() => {
                let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
                let mut out = std::mem::take(&mut st.output);
                out.push_str(delta);
                st.output = out.chars().take(control::OUTPUT_MAX).collect();
                let snapshot = st.output.clone();
                self.tool_update_locked(&st, &snapshot, "in_progress");
            }
            "tool_end" => {
                let output = event.get("output").and_then(Value::as_str).unwrap_or("");
                let ok = event.get("ok").map(py_truthy).unwrap_or(false);
                self.tool_update_locked(&st, output, if ok { "completed" } else { "failed" });
                st.tool = None;
            }
            "turn_end" => {
                st.status = event
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if !matches!(st.status.as_str(), "replied" | "interrupted" | "error") {
                    let summary = event.get("summary").and_then(Value::as_str).unwrap_or("");
                    self.text("agent_message_chunk", summary);
                }
            }
            _ => {}
        }
    }

    pub fn prompt(self: &Arc<Self>, rid: Value, blocks: &Value, finish: FinishFn) -> Result<(), AcpError> {
        let (text, images) = content(blocks)?;
        {
            let mut st = self.state.lock().unwrap();
            if st.active {
                return Err(RpcError::new(-32000, "A prompt is already running in this session.").into());
            }
            if self.ctl.credentials_problem() {
                return Err(RpcError::new(
                    -32000,
                    "Authentication required. Run `freehand login` in a terminal first.",
                )
                .into());
            }
            st.active = true;
            st.cancelled = false;
            st.status = "error".to_string();
        }
        if let Err(e) = self.ctl.send(&text, &images) {
            self.state.lock().unwrap().active = false;
            return Err(match e {
                CreateError::Busy => AcpError::Busy,
                CreateError::Other => AcpError::Generic,
            });
        }
        let this = Arc::clone(self);
        let handle = std::thread::Builder::new()
            .name("freehand-acp-prompt".to_string())
            .spawn(move || this.wait_then_finish(rid, finish))
            .map_err(|_| AcpError::Generic)?;
        *self.finished.lock().unwrap() = Some(handle);
        Ok(())
    }

    fn wait_then_finish(&self, rid: Value, finish: FinishFn) {
        self.ctl.join_worker();
        loop {
            {
                let mut gate = self.cancel_set.lock().unwrap();
                while !*gate {
                    gate = self.cancel_cond.wait(gate).unwrap();
                }
            }
            let mut st = self.state.lock().unwrap();
            if !*self.cancel_set.lock().unwrap() {
                continue;
            }
            if st.tool.is_some() {
                let output = st.output.clone();
                self.tool_update_locked(&st, &output, "failed");
                st.tool = None;
            }
            let reply = if st.cancelled || st.status == "interrupted" {
                json!({"result": {"stopReason": "cancelled"}})
            } else {
                match st.status.as_str() {
                    "replied" | "done" => json!({"result": {"stopReason": "end_turn"}}),
                    "stopped_refusal" => json!({"result": {"stopReason": "refusal"}}),
                    "stopped_max_turns" => json!({"result": {"stopReason": "max_tool_turn_requests"}}),
                    "context_full" => json!({"result": {"stopReason": "max_tokens"}}),
                    _ => json!({"error": {"code": -32603, "message": "The Freehand turn failed or reached a usage limit."}}),
                }
            };
            st.active = false;
            finish(rid, reply);
            return;
        }
    }

    pub fn cancel(&self) {
        {
            let mut st = self.state.lock().unwrap();
            if !st.active {
                return;
            }
            st.cancelled = true;
            *self.cancel_set.lock().unwrap() = false;
        }
        self.ctl.interrupt();
        self.broker.lock().unwrap().cancel();
        self.set_cancel_gate(true);
    }

    pub fn is_active(&self) -> bool {
        self.state.lock().unwrap().active
    }

    pub fn replay(&self) -> Result<(), AcpError> {
        let mut st = self.state.lock().unwrap();
        for event in control::history(self.ctl.session_dir()) {
            let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
            match kind {
                "user" | "assistant" | "thought" => {
                    let chunk = match kind {
                        "user" => "user_message_chunk",
                        "assistant" => "agent_message_chunk",
                        _ => "agent_thought_chunk",
                    };
                    let text = event.get("text").and_then(Value::as_str).unwrap_or("");
                    self.text(chunk, text);
                    if let Some(pictures) = event.get("pictures").and_then(Value::as_array) {
                        for name in pictures {
                            let name = name.as_str().unwrap_or("");
                            let path = self
                                .ctl
                                .session_dir()
                                .join("images")
                                .join(name)
                                .to_string_lossy()
                                .into_owned();
                            let (data, mime) = self.ctl.image_file(&path).map_err(|_| AcpError::Generic)?;
                            self.update(json!({
                                "sessionUpdate": "user_message_chunk",
                                "content": {
                                    "type": "image",
                                    "mimeType": mime,
                                    "data": base64::engine::general_purpose::STANDARD.encode(&data),
                                },
                            }));
                        }
                    }
                }
                "tool" => {
                    self.start_tool_locked(&mut st, &event);
                    let output = event.get("output").and_then(Value::as_str).unwrap_or("");
                    let ok = event.get("ok").map(py_truthy).unwrap_or(false);
                    self.tool_update_locked(&st, output, if ok { "completed" } else { "failed" });
                    st.tool = None;
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn close(&self) {
        self.cancel();
        self.ctl.set_closed();
        self.ctl.suggestions_cancel();
        self.ctl.stop_tail();
        if let Some(handle) = self.finished.lock().unwrap().take() {
            // upstream joins the wait thread for up to 10s
            let deadline = Instant::now() + Duration::from_secs(10);
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            drop(handle);
        }
        self.broker.lock().unwrap().close();
        self.ctl.remove_listener(self.listener_id);
    }
}

/// The ACP server: one stdio connection, up to 64 sessions.
pub struct Server {
    write: WriteFn,
    overrides: Option<Value>,
    factory: Arc<dyn ControllerFactory>,
    initialized: AtomicBool,
    sessions: Mutex<HashMap<String, Arc<Conversation>>>,
    pending: Mutex<HashSet<Value>>,
}

impl Server {
    pub fn new(write: WriteFn, overrides: Option<Value>, factory: Arc<dyn ControllerFactory>) -> Self {
        Server {
            write,
            overrides,
            factory,
            initialized: AtomicBool::new(false),
            sessions: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashSet::new()),
        }
    }

    fn finish_fn(self: &Arc<Self>) -> FinishFn {
        let weak = Arc::downgrade(self);
        Arc::new(move |rid, reply| {
            if let Some(s) = weak.upgrade() {
                s.finish(&rid, &reply);
            }
        })
    }

    pub fn finish(&self, rid: &Value, reply: &Value) {
        let mut pending = self.pending.lock().unwrap();
        let mut msg = Map::new();
        msg.insert("jsonrpc".to_string(), json!("2.0"));
        msg.insert("id".to_string(), rid.clone());
        if let Value::Object(r) = reply {
            for (k, v) in r {
                msg.insert(k.clone(), v.clone());
            }
        }
        (self.write)(Value::Object(msg));
        pending.remove(rid);
    }

    pub fn receive(self: &Arc<Self>, raw: &[u8]) {
        let msg: Value = match serde_json::from_slice(raw) {
            Ok(m) => m,
            Err(_) => {
                (self.write)(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}}));
                return;
            }
        };
        let valid_id = |m: &Map<String, Value>| match m.get("id") {
            None => true,
            Some(Value::Null) | Some(Value::String(_)) => true,
            Some(Value::Number(n)) => n.is_i64() || n.is_u64(),
            Some(_) => false,
        };
        let shape_ok = match &msg {
            Value::Object(m) => {
                m.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
                    && m.get("method").map(|v| v.is_string()).unwrap_or(false)
                    && valid_id(m)
            }
            _ => false,
        };
        if !shape_ok {
            (self.write)(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "Invalid request"}}));
            return;
        }
        let msg = msg.as_object().unwrap().clone();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
        let has_id = msg.contains_key("id");
        let rid = msg.get("id").cloned().unwrap_or(Value::Null);
        let notification = !has_id;
        if notification && method != "session/cancel" {
            return;
        }
        if !notification {
            let mut pending = self.pending.lock().unwrap();
            if pending.contains(&rid) {
                // Do not send a second response bearing the id of the still-running request.
                drop(pending);
                (self.write)(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "Duplicate outstanding request id"}}));
                return;
            }
            pending.insert(rid.clone());
        }
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
        let outcome: Result<Value, AcpError> = if !params.is_object() {
            Err(RpcError::new(-32602, "params must be an object.").into())
        } else {
            self.dispatch(&method, &params, &rid)
        };
        let reply = match outcome {
            Ok(result) => {
                if method == "session/prompt" {
                    return; // answered later by the conversation's wait thread
                }
                json!({"result": result})
            }
            Err(e) => e.reply(),
        };
        if !notification {
            self.finish(&rid, &reply);
        }
    }

    fn dispatch(self: &Arc<Self>, method: &str, params: &Value, rid: &Value) -> Result<Value, AcpError> {
        let params = params.as_object().unwrap();
        if method == "initialize" {
            if self.initialized.load(Ordering::SeqCst) {
                return Err(RpcError::new(-32600, "Already initialized.").into());
            }
            let version_ok = match params.get("protocolVersion") {
                Some(Value::Number(n)) => n.is_i64() && n.as_i64().map(|v| v >= 1).unwrap_or(false),
                _ => false,
            };
            if !version_ok {
                return Err(RpcError::new(-32602, "protocolVersion must be a positive integer.").into());
            }
            match params.get("clientCapabilities") {
                None | Some(Value::Object(_)) => {}
                Some(_) => {
                    return Err(RpcError::new(-32602, "clientCapabilities must be an object.").into())
                }
            }
            self.initialized.store(true, Ordering::SeqCst);
            return Ok(json!({
                "protocolVersion": 1,
                "agentInfo": {"name": "freehand", "version": crate::VERSION},
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": {"image": true, "embeddedContext": true},
                    "mcpCapabilities": {"http": true, "sse": false},
                },
                "authMethods": [],
            }));
        }
        if !self.initialized.load(Ordering::SeqCst) {
            return Err(RpcError::new(-32600, "Initialize the connection first.").into());
        }
        if method == "session/new" || method == "session/load" {
            return self.open(params, method == "session/load");
        }
        if method != "session/prompt" && method != "session/cancel" {
            return Err(RpcError::new(-32601, "Method not found").into());
        }
        let sid = string(params, "sessionId")?;
        let conv = {
            let sessions = self.sessions.lock().unwrap();
            sessions.get(&sid).cloned()
        };
        let conv = match conv {
            Some(c) => c,
            None => {
                return Err(RpcError::new(-32602, "Unknown sessionId; create or load the session first.").into())
            }
        };
        if method == "session/cancel" {
            conv.cancel();
        } else {
            let prompt = params.get("prompt").cloned().unwrap_or(Value::Null);
            conv.prompt(rid.clone(), &prompt, self.finish_fn())?;
        }
        Ok(json!({}))
    }

    fn open(self: &Arc<Self>, params: &Map<String, Value>, load: bool) -> Result<Value, AcpError> {
        {
            let sessions = self.sessions.lock().unwrap();
            let known = match params.get("sessionId") {
                Some(Value::String(s)) => sessions.contains_key(s),
                _ => false,
            };
            if sessions.len() >= MAX_SESSIONS && (!load || !known) {
                return Err(RpcError::new(-32001, "Too many open sessions; start another ACP connection.").into());
            }
        }
        let cwd_raw = string(params, "cwd")?;
        let cwd = PathBuf::from(&cwd_raw);
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(RpcError::new(-32602, "cwd must be an existing absolute directory.").into());
        }
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        let specs_raw = params.get("mcpServers").cloned().unwrap_or(Value::Null);
        let specs = acp_mcp::validate(&specs_raw, &cwd).map_err(|_| AcpError::InvalidConfig)?;

        let directory: PathBuf = if load {
            let sid = string(params, "sessionId")?;
            if !valid_session_id(&sid) {
                return Err(RpcError::new(-32602, "Invalid sessionId.").into());
            }
            let directory = session::sessions_dir().join(&sid);
            let symlink = directory.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false);
            if symlink || !directory.join("config.json").is_file() {
                return Err(RpcError::new(-32602, "Session not found.").into());
            }
            let config_text = std::fs::read_to_string(directory.join("config.json"))
                .map_err(|_| AcpError::Generic)?;
            let config: Value = serde_json::from_str(&config_text).map_err(|_| AcpError::InvalidConfig)?;
            let workdir = match config.get("workdir").and_then(Value::as_str) {
                Some(w) => PathBuf::from(w),
                None => return Err(AcpError::Generic),
            };
            let resolved = workdir.canonicalize().unwrap_or(workdir);
            if resolved != cwd {
                return Err(RpcError::new(-32602, "cwd does not match the saved session directory.").into());
            }
            let old = {
                let sessions = self.sessions.lock().unwrap();
                sessions.get(&sid).cloned()
            };
            if let Some(old) = &old {
                if old.is_active() {
                    return Err(RpcError::new(-32000, "Cannot load a session while a prompt is running.").into());
                }
            }
            if let Some(old) = old {
                self.sessions.lock().unwrap().remove(&sid);
                old.close();
            }
            directory
        } else {
            session::create(Some(&cwd), true, self.overrides.as_ref(), true, None)
                .map_err(|_| AcpError::Generic)?
        };

        let broker = acp_mcp::Broker::new(&directory, &specs).map_err(|_| AcpError::Generic)?;
        let broker = Arc::new(Mutex::new(broker));
        let ctl = match self.factory.create(&directory, &cwd) {
            Ok(c) => c,
            Err(CreateError::Busy) => {
                broker.lock().unwrap().close();
                return Err(AcpError::Busy);
            }
            Err(CreateError::Other) => {
                broker.lock().unwrap().close();
                return Err(AcpError::Generic);
            }
        };
        // From here upstream's try/except closes broker, marks ctl closed and cancels
        // suggestions on any failure.
        let fail = |ctl: &Arc<dyn Controller>, broker: &Arc<Mutex<acp_mcp::Broker>>, err: AcpError| -> AcpError {
            ctl.set_closed();
            ctl.suggestions_cancel();
            broker.lock().unwrap().close();
            err
        };
        if ctl.locked_elsewhere() {
            return Err(fail(
                &ctl,
                &broker,
                RpcError::new(-32000, "Session is running in another Freehand process.").into(),
            ));
        }
        let known = match acp_mcp::servers(&session::load_settings(), &directory) {
            Ok(k) => k,
            Err(_) => return Err(fail(&ctl, &broker, AcpError::Generic)),
        };
        let names: Vec<String> = known
            .iter()
            .filter(|(_, spec)| !spec.get("_acp_removed").map(py_truthy).unwrap_or(false))
            .map(|(name, _)| name.clone())
            .collect();
        ctl.set_mcp_names(names.clone());
        if load && !ctl.fresh() {
            let note = if names.is_empty() {
                "No MCP servers.".to_string()
            } else {
                mcp::note(&names, &format!("{} mcp", session::own_command()))
            };
            ctl.set_mcp_refresh(format!(
                "<context>\nMCP connections have been refreshed for this session. \
                 The current server list replaces the earlier list.\n{note}\n</context>"
            ));
        }
        let conv = Conversation::new(ctl.clone(), broker.clone(), self.write.clone());
        if load {
            if let Err(e) = conv.replay() {
                return Err(fail(&ctl, &broker, e));
            }
        }
        let name = directory
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.sessions.lock().unwrap().insert(name.clone(), conv);
        if load {
            Ok(json!({}))
        } else {
            Ok(json!({"sessionId": name}))
        }
    }

    pub fn close(&self) {
        let convs: Vec<Arc<Conversation>> = self.sessions.lock().unwrap().values().cloned().collect();
        for conv in &convs {
            conv.cancel();
        }
        for conv in &convs {
            conv.close();
        }
    }
}

fn valid_session_id(sid: &str) -> bool {
    // re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", sid)
    let mut chars = sid.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Bounded output, so a client that stops reading cannot block cancellation or exhaust memory.
pub struct Stdio {
    tx: mpsc::SyncSender<Vec<u8>>,
    stopped: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Stdio {
    pub fn new() -> Arc<Self> {
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(128);
        let stopped = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let thread = {
            let stopped = stopped.clone();
            let done = done.clone();
            std::thread::Builder::new()
                .name("freehand-acp-stdout".to_string())
                .spawn(move || write_loop(rx, stopped, done))
                .expect("spawn acp stdout writer")
        };
        Arc::new(Stdio {
            tx,
            stopped,
            done,
            thread: Mutex::new(Some(thread)),
        })
    }

    pub fn send(&self, msg: &Value) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let mut line = py_json_dumps_utf8(msg);
        line.push('\n');
        if self.tx.try_send(line.into_bytes()).is_err() {
            self.stopped.store(true, Ordering::SeqCst);
        }
    }

    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// Signal completion and join the writer for up to 6s (upstream `wire.thread.join(6)`).
    pub fn finish(&self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.lock().unwrap().take() {
            let deadline = Instant::now() + Duration::from_secs(6);
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            drop(handle);
        }
    }
}

fn poll_fd(fd: i32, events: i16, timeout_ms: i32) -> bool {
    let mut pfd = libc::pollfd { fd, events, revents: 0 };
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    rc > 0 && (pfd.revents & (events | libc::POLLERR | libc::POLLHUP)) != 0
}

fn write_loop(rx: mpsc::Receiver<Vec<u8>>, stopped: Arc<AtomicBool>, done: Arc<AtomicBool>) {
    // Non-blocking stdout so a client that stops reading cannot wedge the writer.
    let fd = 1;
    let saved_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if saved_flags >= 0 {
        unsafe { libc::fcntl(fd, libc::F_SETFL, saved_flags | libc::O_NONBLOCK) };
    }
    'outer: while !stopped.load(Ordering::SeqCst) {
        let data = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(d) => d,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if done.load(Ordering::SeqCst) {
                    break;
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut sent = 0usize;
        while sent < data.len() {
            if stopped.load(Ordering::SeqCst) {
                break 'outer;
            }
            if Instant::now() > deadline {
                stopped.store(true, Ordering::SeqCst);
                break 'outer;
            }
            if poll_fd(fd, libc::POLLOUT, 100) {
                let rc = unsafe {
                    libc::write(
                        fd,
                        data.as_ptr().add(sent) as *const libc::c_void,
                        data.len() - sent,
                    )
                };
                if rc > 0 {
                    sent += rc as usize;
                } else if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::WouldBlock {
                        continue;
                    }
                    stopped.store(true, Ordering::SeqCst);
                    break 'outer;
                }
            }
        }
    }
    if saved_flags >= 0 {
        unsafe { libc::fcntl(fd, libc::F_SETFL, saved_flags) };
    }
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigterm(_sig: i32) {
    STOP.store(true, Ordering::SeqCst);
}

/// Serve ACP over stdio until EOF or SIGTERM. Upstream's `run(overrides)`; the factory stands
/// in for the not-yet-ported `control.Controller` constructor.
pub fn run(overrides: Option<Value>, factory: Arc<dyn ControllerFactory>) -> i32 {
    let wire = Stdio::new();
    let sender_wire = wire.clone();
    let write: WriteFn = Arc::new(move |msg: Value| sender_wire.send(&msg));
    let server = Arc::new(Server::new(write, overrides, factory));

    STOP.store(false, Ordering::SeqCst);
    let previous = unsafe { libc::signal(libc::SIGTERM, on_sigterm as usize) };

    let mut buffer: Vec<u8> = Vec::new();
    let mut read_buf = [0u8; 65536];
    let mut oversize: Option<RpcError> = None;
    'read: while !wire.stopped() {
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        if !poll_fd(0, libc::POLLIN, 100) {
            continue;
        }
        let n = unsafe {
            libc::read(
                0,
                read_buf.as_mut_ptr() as *mut libc::c_void,
                read_buf.len(),
            )
        };
        if n == 0 {
            break; // EOF
        }
        if n < 0 {
            if STOP.load(Ordering::SeqCst) {
                break;
            }
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break; // broken pipe / read error: upstream swallows it and closes
        }
        buffer.extend_from_slice(&read_buf[..n as usize]);
        while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = buffer.drain(..=pos).collect();
            let raw = &raw[..raw.len() - 1];
            if raw.len() > MAX_BYTES {
                oversize = Some(RpcError::new(-32600, "ACP message exceeds 16 MiB."));
                break 'read;
            }
            server.receive(raw);
        }
        if buffer.len() > MAX_BYTES {
            oversize = Some(RpcError::new(-32600, "ACP message exceeds 16 MiB."));
            break;
        }
    }
    if let Some(e) = oversize {
        wire.send(&json!({"jsonrpc": "2.0", "id": null, "error": {"code": e.code, "message": e.message}}));
    }
    server.close();
    wire.finish();
    unsafe { libc::signal(libc::SIGTERM, previous) };
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    // 1x1 transparent PNG
    const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII=";

    fn png_bytes() -> Vec<u8> {
        base64::engine::general_purpose::STANDARD.decode(PNG_B64).unwrap()
    }

    struct FakeController {
        dir: PathBuf,
        listeners: Mutex<HashMap<u64, Arc<dyn Fn(&Value) + Send + Sync>>>,
        sent: Mutex<Vec<(String, usize)>>,
        join_gate: Arc<(Mutex<bool>, Condvar)>,
        credentials: AtomicBool,
        interrupted: AtomicBool,
    }

    impl FakeController {
        fn new(dir: PathBuf) -> Arc<Self> {
            Arc::new(FakeController {
                dir,
                listeners: Mutex::new(HashMap::new()),
                sent: Mutex::new(Vec::new()),
                join_gate: Arc::new((Mutex::new(false), Condvar::new())),
                credentials: AtomicBool::new(false),
                interrupted: AtomicBool::new(false),
            })
        }

        fn set_credentials(&self, v: bool) {
            self.credentials.store(v, Ordering::SeqCst);
        }

        fn emit(&self, event: &Value) {
            let listeners: Vec<_> = self.listeners.lock().unwrap().values().cloned().collect();
            for l in listeners {
                l(event);
            }
        }

        fn release_join(&self) {
            let (lock, cond) = &*self.join_gate;
            *lock.lock().unwrap() = true;
            cond.notify_all();
        }
    }

    impl Controller for FakeController {
        fn session_dir(&self) -> &Path {
            &self.dir
        }
        fn add_listener(&self, id: u64, listener: Arc<dyn Fn(&Value) + Send + Sync>) {
            self.listeners.lock().unwrap().insert(id, listener);
        }
        fn remove_listener(&self, id: u64) {
            self.listeners.lock().unwrap().remove(&id);
        }
        fn send(&self, text: &str, images: &[(String, Vec<u8>)]) -> Result<(), CreateError> {
            self.sent.lock().unwrap().push((text.to_string(), images.len()));
            Ok(())
        }
        fn interrupt(&self) {
            self.interrupted.store(true, Ordering::SeqCst);
        }
        fn join_worker(&self) {
            let (lock, cond) = &*self.join_gate;
            let mut g = lock.lock().unwrap();
            while !*g {
                g = cond.wait(g).unwrap();
            }
        }
        fn credentials_problem(&self) -> bool {
            self.credentials.load(Ordering::SeqCst)
        }
        fn locked_elsewhere(&self) -> bool {
            false
        }
        fn fresh(&self) -> bool {
            true
        }
        fn set_mcp_names(&self, _names: Vec<String>) {}
        fn set_mcp_refresh(&self, _note: String) {}
        fn set_closed(&self) {}
        fn suggestions_cancel(&self) {}
        fn stop_tail(&self) {}
        fn image_file(&self, _path: &str) -> Result<(Vec<u8>, String), String> {
            Ok((png_bytes(), "image/png".to_string()))
        }
    }

    struct FakeFactory {
        make: Box<dyn Fn(&Path) -> Arc<dyn Controller> + Send + Sync>,
    }

    impl ControllerFactory for FakeFactory {
        fn create(&self, directory: &Path, _cwd: &Path) -> Result<Arc<dyn Controller>, CreateError> {
            Ok((self.make)(directory))
        }
    }

    fn collector() -> (WriteFn, Arc<Mutex<Vec<Value>>>) {
        let out: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = out.clone();
        (Arc::new(move |msg: Value| sink.lock().unwrap().push(msg)), out)
    }

    fn wait_for(out: &Arc<Mutex<Vec<Value>>>, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let found = out.lock().unwrap().iter().find(|m| pred(m)).cloned();
            if let Some(m) = found {
                return m;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}; got {:?}", out.lock().unwrap());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn test_server(out: Arc<Mutex<Vec<Value>>>) -> Arc<Server> {
        let sink = out.clone();
        let write: WriteFn = Arc::new(move |msg: Value| sink.lock().unwrap().push(msg));
        Arc::new(Server::new(
            write,
            None,
            Arc::new(FakeFactory {
                make: Box::new(|dir: &Path| FakeController::new(dir.to_path_buf())),
            }),
        ))
    }

    fn initialize(server: &Arc<Server>) {
        server.receive(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}");
    }

    fn insert_session(server: &Arc<Server>, ctl: &Arc<FakeController>, dir: &Path, sid: &str) {
        let broker = Arc::new(Mutex::new(acp_mcp::Broker::new(dir, &Map::new()).unwrap()));
        let conv_controller: Arc<dyn Controller> = ctl.clone();
        let conv = Conversation::new(conv_controller, broker, server.write.clone());
        server.sessions.lock().unwrap().insert(sid.to_string(), conv);
    }

    #[test]
    fn content_decodes_text_links_images_and_resources() {
        let (text, images) = content(&json!([
            {"type": "text", "text": "look"},
            {"type": "resource_link", "name": "doc", "uri": "file:///x"},
            {"type": "image", "data": PNG_B64, "mimeType": "image/png"},
            {"type": "resource", "resource": {"uri": "f.txt", "text": "notes"}},
            {"type": "resource", "resource": {"uri": "g.txt", "blob": "aGVsbG8="}},
        ]))
        .unwrap();
        assert_eq!(text, "look\n\ndoc: file:///x\n\nf.txt:\nnotes\n\ng.txt:\nhello");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].0, "image");
        assert_eq!(images[0].1, png_bytes());
    }

    #[test]
    fn content_rejects_bad_shapes() {
        let code = |v: &Value| content(v).unwrap_err().code;
        assert_eq!(code(&json!([])), -32602);
        assert_eq!(code(&json!("nope")), -32602);
        assert_eq!(code(&json!([{"type": "audio"}])), -32602);
        assert_eq!(code(&json!([{"type": "text", "text": 3}])), -32602);
        assert_eq!(code(&json!([{"type": "image", "data": "!!not-base64!!", "mimeType": "image/png"}])), -32602);
        assert_eq!(code(&json!([{"type": "image", "data": PNG_B64}])), -32602, "no mimeType");
        assert_eq!(code(&json!([{"type": "text", "text": "   "}])), -32602, "whitespace-only prompt");
        let nine: Vec<Value> = (0..9).map(|_| json!({"type": "image", "data": PNG_B64, "mimeType": "image/png"})).collect();
        let err = content(&Value::Array(nine)).unwrap_err();
        assert_eq!(err.message, "The prompt is empty or contains too many images (maximum 8).");
    }

    #[test]
    fn initialize_and_protocol_errors() {
        let out = Arc::new(Mutex::new(Vec::new()));
        let server = test_server(out.clone());
        // before initialize
        server.receive(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"session/prompt\",\"params\":{}}");
        let m = wait_for(&out, "uninitialized error", |m| m.get("id") == Some(&json!(9)));
        assert_eq!(m["error"]["message"], "Initialize the connection first.");
        // parse error
        server.receive(b"not json");
        let m = wait_for(&out, "parse error", |m| m["error"]["code"] == json!(-32700));
        assert_eq!(m["id"], Value::Null);
        // invalid request shape
        server.receive(b"{\"jsonrpc\":\"1.0\",\"id\":2,\"method\":\"initialize\"}");
        let m = wait_for(&out, "invalid request", |m| m["error"]["message"] == json!("Invalid request"));
        assert_eq!(m["error"]["code"], json!(-32600));
        // bad protocolVersion
        server.receive(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"initialize\",\"params\":{\"protocolVersion\":0}}");
        let m = wait_for(&out, "bad version", |m| m.get("id") == Some(&json!(3)));
        assert_eq!(m["error"]["code"], json!(-32602));
        // good initialize
        initialize(&server);
        let m = wait_for(&out, "initialize result", |m| m.get("id") == Some(&json!(1)));
        assert_eq!(m["result"]["protocolVersion"], 1);
        assert_eq!(m["result"]["agentInfo"]["name"], "freehand");
        assert_eq!(m["result"]["agentCapabilities"]["mcpCapabilities"]["sse"], false);
        // again
        server.receive(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}");
        let m = wait_for(&out, "already initialized", |m| m.get("id") == Some(&json!(4)));
        assert_eq!(m["error"]["message"], "Already initialized.");
        // unknown method
        server.receive(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"bogus\",\"params\":{}}");
        let m = wait_for(&out, "method not found", |m| m.get("id") == Some(&json!(5)));
        assert_eq!(m["error"]["code"], json!(-32601));
        // unknown session prompt
        server.receive(b"{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"nope\",\"prompt\":[{\"type\":\"text\",\"text\":\"hi\"}]}}");
        let m = wait_for(&out, "unknown session", |m| m.get("id") == Some(&json!(6)));
        assert_eq!(m["error"]["code"], json!(-32602));
    }

    #[test]
    fn session_open_validates_cwd_and_mcp_servers() {
        let out = Arc::new(Mutex::new(Vec::new()));
        let server = test_server(out.clone());
        initialize(&server);
        let dir = tempfile::tempdir().unwrap();
        // relative cwd
        let req = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/new\",\"params\":{{\"cwd\":\"relative/path\",\"mcpServers\":[]}}}}"
        );
        server.receive(req.as_bytes());
        let m = wait_for(&out, "cwd error", |m| m.get("id") == Some(&json!(1)) && m.get("error").is_some());
        assert_eq!(m["error"]["message"], "cwd must be an existing absolute directory.");
        // missing mcpServers: upstream validate() rejects a non-list too
        let req = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{{\"cwd\":\"{}\"}}}}", dir.path().display()
        );
        server.receive(req.as_bytes());
        let m = wait_for(&out, "mcp error", |m| m.get("id") == Some(&json!(2)) && m.get("error").is_some());
        assert_eq!(m["error"]["message"], "Invalid session or MCP configuration.");
        // load unknown session
        let req = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/load\",\"params\":{{\"sessionId\":\"nope1\",\"cwd\":\"{}\",\"mcpServers\":[]}}}}",
            dir.path().display()
        );
        server.receive(req.as_bytes());
        let m = wait_for(&out, "not found", |m| m.get("id") == Some(&json!(3)) && m.get("error").is_some());
        assert_eq!(m["error"]["message"], "Session not found.");
    }

    #[test]
    fn prompt_lifecycle_duplicate_id_active_and_reply() {
        let out = Arc::new(Mutex::new(Vec::new()));
        let server = test_server(out.clone());
        initialize(&server);
        let dir = tempfile::tempdir().unwrap();
        let ctl = FakeController::new(dir.path().to_path_buf());
        insert_session(&server, &ctl, dir.path(), "s1");

        server.receive(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"s1\",\"prompt\":[{\"type\":\"text\",\"text\":\"hi\"}]}}");
        // join_worker is gated: no reply yet, second prompt with same id is a duplicate
        server.receive(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}");
        let m = wait_for(&out, "duplicate id", |m| m["error"]["message"] == json!("Duplicate outstanding request id"));
        assert_eq!(m["id"], Value::Null);
        // second prompt, different id: already running
        server.receive(b"{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"s1\",\"prompt\":[{\"type\":\"text\",\"text\":\"again\"}]}}");
        let m = wait_for(&out, "already running", |m| m.get("id") == Some(&json!(8)));
        assert_eq!(m["error"]["code"], json!(-32000));
        assert_eq!(ctl.sent.lock().unwrap().len(), 1, "only the first prompt reached send");
        assert_eq!(ctl.sent.lock().unwrap()[0].0, "hi");

        // tool events become session/updates
        ctl.emit(&json!({"type": "tool_start", "name": "bash", "args": {"command": "ls"}}));
        ctl.emit(&json!({"type": "tool_output", "delta": "a.txt"}));
        ctl.emit(&json!({"type": "tool_end", "ok": true, "output": "a.txt"}));
        ctl.emit(&json!({"type": "turn_end", "status": "replied"}));
        ctl.release_join();
        let m = wait_for(&out, "prompt reply", |m| m.get("id") == Some(&json!(7)));
        assert_eq!(m["result"]["stopReason"], "end_turn");
        let updates: Vec<Value> = out.lock().unwrap().iter().filter(|m| m["method"] == json!("session/update")).cloned().collect();
        assert!(updates.iter().any(|u| u["params"]["update"]["sessionUpdate"] == json!("tool_call")), "tool_call update: {updates:?}");
        assert!(updates.iter().any(|u| u["params"]["update"]["status"] == json!("completed")), "tool completed: {updates:?}");
    }

    #[test]
    fn prompt_cancel_and_credentials_gate() {
        let out = Arc::new(Mutex::new(Vec::new()));
        let server = test_server(out.clone());
        initialize(&server);
        let dir = tempfile::tempdir().unwrap();

        // credentials gate fires before send
        let dir2 = dir.path().join("s2");
        std::fs::create_dir_all(&dir2).unwrap();
        let ctl = FakeController::new(dir2.clone());
        ctl.set_credentials(true);
        insert_session(&server, &ctl, &dir2, "s2");
        server.receive(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"s2\",\"prompt\":[{\"type\":\"text\",\"text\":\"hi\"}]}}");
        let m = wait_for(&out, "auth error", |m| m.get("id") == Some(&json!(1)) && m.get("error").is_some());
        assert_eq!(m["error"]["code"], json!(-32000));
        assert!(m["error"]["message"].as_str().unwrap().contains("freehand login"));
        assert_eq!(ctl.sent.lock().unwrap().len(), 0);

        // cancel: notification, then the wait thread reports cancelled
        let dir3 = dir.path().join("s3");
        std::fs::create_dir_all(&dir3).unwrap();
        let ctl = FakeController::new(dir3.clone());
        insert_session(&server, &ctl, &dir3, "s3");
        server.receive(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"s3\",\"prompt\":[{\"type\":\"text\",\"text\":\"hi\"}]}}");
        server.receive(b"{\"jsonrpc\":\"2.0\",\"method\":\"session/cancel\",\"params\":{\"sessionId\":\"s3\"}}");
        assert!(ctl.interrupted.load(Ordering::SeqCst));
        ctl.release_join();
        let m = wait_for(&out, "cancelled reply", |m| m.get("id") == Some(&json!(2)));
        assert_eq!(m["result"]["stopReason"], "cancelled");
    }
}
