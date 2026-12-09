//! Private, lifetime-bound MCP connections supplied by an ACP client (port of upstream
//! `acp_mcp.py`).
//!
//! Only names and a socket address are persisted (`.state/acp-mcp.json`); connection details
//! travel over private pipes, never argv or config. A separate process group per server lets
//! cancellation stop HTTP requests as well as stdio server descendants: each [`Slot`] owns a
//! worker subprocess (`acp_mcp_worker` binary, sibling of the main executable) that holds the
//! real [`crate::mcp::Client`], and [`Broker::cancel`] kills those groups.
//!
//! Unix-only, like upstream (`fcntl.flock`, `AF_UNIX`, `killpg`).

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::mcp::{self, McpError};

pub const MAX_BYTES: usize = 16 * 1024 * 1024;
pub const MARKER: &str = ".state/acp-mcp.json";

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    name.len() <= 128
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~' | b'-')
        })
}

fn valid_url(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    (u.scheme() == "http" || u.scheme() == "https")
        && u.host_str().is_some_and(|h| !h.is_empty())
        && !matches!(u.fragment(), Some(f) if !f.is_empty())
        && u.username().is_empty()
        && u.password().is_none()
        && u.port() != Some(0)
}

/// Validate client-supplied MCP server specs against the global settings names, returning the
/// specs to hand to a worker. Every spec gets `"_literal": true`: `${...}` in env/headers is
/// the client's literal value, never expanded from this process's environment.
pub fn validate(raw: &Value, cwd: &Path) -> std::result::Result<Map<String, Value>, String> {
    let globals: BTreeSet<String> = mcp::servers(&crate::session::load_settings())
        .into_iter().map(|(k, _)| k).collect();
    validate_with_globals(raw, cwd, &globals)
}

pub fn validate_with_globals(
    raw: &Value,
    cwd: &Path,
    global_names: &BTreeSet<String>,
) -> std::result::Result<Map<String, Value>, String> {
    let fail = |m: &str| Err(m.to_string());
    let items = match raw.as_array() {
        Some(a) if a.len() <= 64 => a,
        _ => return fail("mcpServers must be a list of at most 64 servers."),
    };
    let mut out = Map::new();
    for item in items {
        let Some(item) = item.as_object() else {
            return fail("Each MCP server must be an object.");
        };
        let name = match item.get("name").and_then(Value::as_str) {
            Some(n) if valid_name(n) => n.to_string(),
            _ => return fail("MCP names must use letters, digits, underscore, dot or hyphen."),
        };
        if out.contains_key(&name) || global_names.contains(&name) {
            return fail("MCP server names must be unique and must not shadow global servers.");
        }
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("stdio");
        let field = if kind == "http" { "headers" } else { "env" };
        let pairs = match item.get(field).and_then(Value::as_array) {
            Some(p) => p,
            None => return fail("MCP env/headers must be lists of name/value pairs."),
        };
        let mut values = Map::new();
        for pair in pairs {
            let pair_obj = pair.as_object();
            let pname = pair_obj.and_then(|p| p.get("name")).and_then(Value::as_str);
            let pvalue = pair_obj.and_then(|p| p.get("value")).and_then(Value::as_str);
            let bad_pair = match (pname, pvalue) {
                (Some(n), Some(v)) => {
                    n.is_empty()
                        || values.contains_key(n)
                        || n.contains('\0')
                        || v.contains('\0')
                }
                _ => true,
            };
            if bad_pair {
                return fail("Invalid MCP env/header pair.");
            }
            let (n, v) = (pname.unwrap(), pvalue.unwrap());
            if kind == "http" && (!valid_header_name(n) || v.contains(['\r', '\n'])) {
                return fail("Invalid MCP HTTP header.");
            }
            values.insert(n.to_string(), json!(v));
        }
        let mut spec = Map::new();
        if kind == "http" {
            let url = match item.get("url").and_then(Value::as_str) {
                Some(u) => u.to_string(),
                None => return fail("MCP HTTP servers require a URL."),
            };
            if !valid_url(&url) {
                return fail("MCP URLs must use HTTP(S), without userinfo or fragments.");
            }
            spec.insert("url".to_string(), json!(url));
            spec.insert("headers".to_string(), Value::Object(values));
        } else if kind == "stdio" {
            let command = item.get("command").and_then(Value::as_str);
            let args = item.get("args").and_then(Value::as_array);
            let bad = match (command, args) {
                (Some(c), Some(a)) => {
                    c.is_empty()
                        || c.contains('\0')
                        || a.iter().any(|x| x.as_str().is_none_or(|s| s.contains('\0')))
                        || values.keys().any(|k| k.contains('='))
                }
                _ => true,
            };
            if bad {
                return fail("MCP stdio servers require command, args and env.");
            }
            spec.insert("command".to_string(), json!(command.unwrap()));
            spec.insert("args".to_string(), json!(args.unwrap()));
            spec.insert("env".to_string(), Value::Object(values));
            spec.insert("cwd".to_string(), json!(cwd.to_string_lossy()));
        } else {
            return fail("Only MCP stdio and Streamable HTTP are supported, not legacy SSE.");
        }
        spec.insert("_literal".to_string(), json!(true));
        out.insert(name, Value::Object(spec));
    }
    Ok(out)
}

/// `session.json` in the session directory, or `{}` when absent.
pub fn metadata(directory: &Path) -> std::result::Result<Value, String> {
    match std::fs::read(directory.join("session.json")) {
        Ok(bytes) => {
            let data: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            if !data.is_object() {
                return Err("session.json is not an object".to_string());
            }
            Ok(data)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e.to_string()),
    }
}

fn unreadable() -> McpError {
    McpError::Other { msg: "The session MCP binding is unreadable; reconnect the ACP client.".to_string() }
}

/// The persisted binding (`names` currently supplied, `removed` tombstones, `socket`), with
/// `removed` recomputed as every ever-bound name not currently supplied. `None` when the
/// session has never had an ACP binding. Any corruption fails closed with `unreadable`.
pub fn binding(directory: &Path, reconnect: bool) -> std::result::Result<Option<Value>, McpError> {
    let info = metadata(directory).map_err(|_| unreadable())?;
    let historic_present = info.get("acp_mcp_names").is_some();
    let historic: Vec<Value> = match info.get("acp_mcp_names") {
        None => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return Err(unreadable()),
    };
    let mut data: Value = match std::fs::read(directory.join(MARKER)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| unreadable())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !historic_present {
                return Ok(None);
            }
            if !reconnect {
                return Err(unreadable());
            }
            json!({"names": [], "removed": historic, "socket": ""})
        }
        Err(_) => return Err(unreadable()),
    };
    let obj = match data.as_object_mut() {
        Some(o) => o,
        None => return Err(unreadable()),
    };
    let names = match obj.get("names") {
        Some(Value::Array(a)) => a.clone(),
        _ => return Err(unreadable()),
    };
    if !matches!(obj.get("socket"), Some(Value::String(_))) {
        return Err(unreadable());
    }
    let removed_old: Vec<Value> = match obj.get("removed") {
        None => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return Err(unreadable()),
    };
    let mut all: Vec<Value> = Vec::new();
    all.extend(names.iter().cloned());
    all.extend(removed_old.iter().cloned());
    all.extend(historic.iter().cloned());
    if all.iter().any(|n| n.as_str().is_none_or(|s| !valid_name(s))) {
        return Err(unreadable());
    }
    let current: BTreeSet<String> = names.iter().filter_map(|n| n.as_str().map(String::from)).collect();
    let removed: Vec<String> = all.iter()
        .filter_map(|n| n.as_str().map(String::from))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|n| !current.contains(n))
        .collect();
    obj.insert("removed".to_string(), json!(removed));
    Ok(Some(data))
}

/// Global servers plus ACP tombstone entries (`_acp_socket` / `_acp_removed`) shadowing any
/// global server of the same name, so a removed client server can never silently fall back
/// to a global one on a later load.
pub fn servers(settings: &Value, directory: &Path) -> std::result::Result<Map<String, Value>, McpError> {
    let mut known = Map::new();
    for (k, v) in mcp::servers(settings) {
        known.insert(k, v);
    }
    if let Some(bound) = binding(directory, false)? {
        let names: Vec<String> = bound.get("names").and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let removed: Vec<String> = bound.get("removed").and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let socket = bound.get("socket").and_then(Value::as_str).unwrap_or("").to_string();
        for name in names.iter().chain(removed.iter()).collect::<BTreeSet<_>>() {
            known.insert(name.clone(), json!({
                "_acp_socket": socket,
                "_acp_removed": !names.contains(name),
            }));
        }
    }
    Ok(known)
}

/// Client side of the broker socket: one short-lived connection per request. Server error
/// text never crosses (it can carry authorization headers or URLs).
pub struct Remote {
    name: String,
    spec: Value,
    timeout: f64,
}

impl Remote {
    pub fn new(name: &str, spec: &Value, timeout: f64) -> Self {
        Self { name: name.to_string(), spec: spec.clone(), timeout }
    }

    pub fn request(&self, method: &str, params: &Value) -> Result<Value> {
        let removed = match self.spec.get("_acp_removed") {
            Some(Value::Bool(b)) => *b,
            Some(v) => !v.is_null(),
            None => false,
        };
        if removed {
            bail!(McpError::Other { msg: "This MCP server is no longer supplied by the ACP client.".to_string() });
        }
        let sanitized = || McpError::Other { msg: "Session MCP request failed or disconnected; reconnect the ACP client.".to_string() };
        let mut payload = json!({"name": self.name, "method": method, "timeout": self.timeout});
        if let Some(extra) = params.as_object() {
            for (k, v) in extra {
                payload[k] = v.clone();
            }
        }
        let socket = self.spec.get("_acp_socket").and_then(Value::as_str).ok_or_else(sanitized)?;
        let reply = mcp::sock_call(Path::new(socket), &payload, self.timeout + 2.0).map_err(|_| sanitized())?;
        reply.get("result").cloned().ok_or_else(|| anyhow::anyhow!(sanitized()))
    }

    pub fn tools(&self) -> Result<Vec<Value>> {
        Ok(self.request("tools", &json!({}))?.as_array().cloned().unwrap_or_default())
    }

    pub fn call(&self, tool: &str, arguments: &Value) -> Result<Value> {
        self.request("call", &json!({"tool": tool, "arguments": arguments}))
    }
}

/// `mcp.open_client`: a `_acp_socket` spec goes through the broker, a `persistent` stdio spec
/// on a POSIX host goes through the persistent daemon, anything else is a direct client.
pub enum OpenClient {
    Remote(Remote),
    #[cfg(unix)]
    Persistent(mcp::PersistentClient),
    Direct(mcp::Client),
}

pub fn open_client(name: &str, spec: &Value, timeout: f64) -> Result<OpenClient> {
    if spec.get("_acp_socket").is_some() {
        Ok(OpenClient::Remote(Remote::new(name, spec, timeout)))
    } else {
        #[cfg(unix)]
        {
            let persistent = spec.get("persistent").map(crate::export::py_truthy).unwrap_or(false);
            let has_url = spec.get("url").map(crate::export::py_truthy).unwrap_or(false);
            if persistent && !has_url {
                return Ok(OpenClient::Persistent(mcp::PersistentClient::new(name, spec, Some(timeout))));
            }
        }
        Ok(OpenClient::Direct(mcp::Client::new(name, spec, Some(timeout))?))
    }
}

impl OpenClient {
    pub fn tools(&mut self) -> Result<Vec<Value>> {
        match self {
            OpenClient::Remote(r) => r.tools(),
            #[cfg(unix)]
            OpenClient::Persistent(c) => c.tools(),
            OpenClient::Direct(c) => c.tools(),
        }
    }
    pub fn call(&mut self, tool: &str, arguments: &Value) -> Result<Value> {
        match self {
            OpenClient::Remote(r) => r.call(tool, arguments),
            #[cfg(unix)]
            OpenClient::Persistent(c) => c.call(tool, arguments),
            OpenClient::Direct(c) => c.call(tool, arguments),
        }
    }
    pub fn close(&mut self) {
        match self {
            OpenClient::Direct(c) => c.close(),
            // Upstream's PersistentClient exit is a no-op (the daemon idles out); Remote has
            // no close either.
            _ => {}
        }
    }
}

// ---------------------------------------------------------------- worker slots

struct SlotInner {
    proc: Option<Child>,
    stdin: Option<ChildStdin>,
    replies: Option<Arc<Mutex<mpsc::Receiver<Vec<u8>>>>>,
}

/// One server's worker process: lazy-spawned on first request, serialized by a try-lock,
/// owned by its process group so [`Slot::stop`] takes down server descendants too.
pub struct Slot {
    name: String,
    spec: Value,
    lock: Mutex<()>,
    guard: Mutex<SlotInner>,
    active: AtomicBool,
    worker_cmd: Vec<String>,
}

impl Slot {
    pub fn new(name: &str, spec: &Value, worker_cmd: Vec<String>) -> Self {
        Self {
            name: name.to_string(),
            spec: spec.clone(),
            lock: Mutex::new(()),
            guard: Mutex::new(SlotInner { proc: None, stdin: None, replies: None }),
            active: AtomicBool::new(false),
            worker_cmd,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    pub fn proc_pid(&self) -> Option<i32> {
        self.guard.lock().unwrap().proc.as_ref().map(|c| c.id() as i32)
    }

    pub fn stop(&self) {
        let mut inner = self.guard.lock().unwrap();
        if let Some(mut child) = inner.proc.take() {
            // Killing the whole group also closes any descendants the server started.
            unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
            let _ = child.wait();
        }
        inner.stdin.take();
        inner.replies.take();
    }

    fn spawn_worker(&self, inner: &mut SlotInner) -> Result<()> {
        let mut cmd = Command::new(&self.worker_cmd[0]);
        cmd.args(&self.worker_cmd[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = cmd.spawn()
            .map_err(|e| McpError::Other { msg: format!("could not start the MCP worker ({e})") })?;
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        stdin.write_all((json!({"name": self.name, "spec": self.spec}).to_string() + "\n").as_bytes())?;
        stdin.flush()?;
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(1);
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut buf = Vec::new();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(buf).is_err() {
                            return;
                        }
                    }
                }
            }
            let _ = tx.send(Vec::new());
        });
        inner.proc = Some(child);
        inner.stdin = Some(stdin);
        inner.replies = Some(Arc::new(Mutex::new(rx)));
        Ok(())
    }

    /// Do not execute queued tool calls after their CLI process has timed out or its turn
    /// was cancelled: `allowed` is re-checked under the guard before anything is written.
    pub fn request(&self, msg: &Value, allowed: &dyn Fn() -> bool) -> Result<Value> {
        let _lock = self.lock.try_lock()
            .map_err(|_| McpError::Other { msg: "This session MCP server is busy.".to_string() })?;
        let result = self.request_inner(msg, allowed);
        if result.is_err() {
            self.stop();
        }
        self.active.store(false, Ordering::SeqCst);
        result
    }

    fn request_inner(&self, msg: &Value, allowed: &dyn Fn() -> bool) -> Result<Value> {
        let failed = || McpError::Other { msg: "Session MCP request failed.".to_string() };
        let timeout = msg.get("timeout").and_then(Value::as_f64).unwrap_or(120.0).clamp(0.1, 120.0);
        {
            let mut inner = self.guard.lock().unwrap();
            if !allowed() {
                bail!(McpError::Other { msg: "Session MCP request cancelled.".to_string() });
            }
            self.active.store(true, Ordering::SeqCst);
            if inner.proc.is_none() {
                self.spawn_worker(&mut inner)?;
            }
            let line = serde_json::to_vec(msg).map_err(|_| failed())?;
            let stdin = inner.stdin.as_mut().ok_or_else(failed)?;
            stdin.write_all(&line).and_then(|_| stdin.write_all(b"\n")).and_then(|_| stdin.flush())
                .map_err(|_| failed())?;
        }
        // Upstream releases the guard before blocking on the reply queue, so stop()/cancel
        // can kill the worker while a request is in flight: take the receiver out, then wait.
        let rx = {
            let inner = self.guard.lock().unwrap();
            inner.replies.clone().ok_or_else(failed)?
        };
        let raw = rx.lock().unwrap().recv_timeout(Duration::from_secs_f64(timeout)).map_err(|_| failed())?;
        if raw.is_empty() {
            bail!(failed());
        }
        let result: Value = serde_json::from_slice(&raw).map_err(|_| failed())?;
        if result.get("error").is_some() {
            bail!(failed());
        }
        result.get("result").cloned().ok_or_else(|| anyhow::anyhow!(failed()))
    }
}

// ---------------------------------------------------------------- broker

struct Semaphore {
    permits: Mutex<usize>,
}

impl Semaphore {
    fn try_acquire(&self) -> bool {
        let mut n = self.lock();
        if *n == 0 {
            return false;
        }
        *n -= 1;
        true
    }
    fn release(&self) {
        *self.lock() += 1;
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, usize> {
        self.permits.lock().unwrap()
    }
}

struct BrokerInner {
    slots: BTreeMap<String, Arc<Slot>>,
    closed: AtomicBool,
    epoch: AtomicU64,
    capacity: Semaphore,
}

struct CapacityGuard(Arc<BrokerInner>);

impl Drop for CapacityGuard {
    fn drop(&mut self) {
        self.0.capacity.release();
    }
}

/// Sibling `acp_mcp_worker` binary next to the running executable (installed side by side);
/// the default worker command for slots.
pub fn default_worker_cmd() -> Vec<String> {
    let exe = std::env::current_exe().unwrap_or_default();
    vec![exe.with_file_name("acp_mcp_worker").to_string_lossy().into_owned()]
}

/// Owns the session's broker socket and workers for its lifetime: one flock lease per
/// session directory, tombstones persisted before the socket goes live.
pub struct Broker {
    inner: Arc<BrokerInner>,
    lease: Option<File>,
    root: Option<tempfile::TempDir>,
    thread: Option<thread::JoinHandle<()>>,
    pub path: PathBuf,
}

impl Broker {
    pub fn new(directory: &Path, specs: &Map<String, Value>) -> std::result::Result<Self, String> {
        Self::new_with_cmd(directory, specs, default_worker_cmd())
    }

    pub fn new_with_cmd(
        directory: &Path,
        specs: &Map<String, Value>,
        worker_cmd: Vec<String>,
    ) -> std::result::Result<Self, String> {
        let state = directory.join(".state");
        std::fs::create_dir_all(&state).map_err(|e| e.to_string())?;
        let lease = OpenOptions::new().create(true).append(true)
            .open(state.join("acp.lock")).map_err(|e| e.to_string())?;
        // A flock lives on the open file description, and a just-forked worker
        // briefly holds a duplicate of this fd, so the lock can outlive the
        // previous broker's close() by a few milliseconds; flock can also be
        // interrupted (Python's fcntl.flock retries EINTR per PEP 475). Retry
        // briefly on both, then report upstream's error.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        let flocked = loop {
            let rc = unsafe {
                libc::flock({
                    use std::os::unix::io::AsRawFd;
                    lease.as_raw_fd()
                }, libc::LOCK_EX | libc::LOCK_NB)
            };
            if rc == 0 {
                break rc;
            }
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EWOULDBLOCK) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                _ => break rc,
            }
        };
        if flocked != 0 {
            return Err("This session is already connected to another ACP client.".to_string());
        }
        match Self::setup(directory, specs, worker_cmd, lease) {
            Ok(broker) => Ok(broker),
            Err(e) => Err(e), // lease/root locals inside setup were dropped on the way out
        }
    }

    fn setup(
        directory: &Path,
        specs: &Map<String, Value>,
        worker_cmd: Vec<String>,
        lease: File,
    ) -> std::result::Result<Self, String> {
        // Everything fallible happens before the serve thread starts; on error the TempDir
        // and lease file drop here, releasing the socket root and the flock.
        let old = binding(directory, true).map_err(|e| e.to_string())?;
        let root = tempfile::Builder::new().prefix("freehand-acp-").tempdir_in("/tmp")
            .map_err(|e| e.to_string())?;
        let path = root.path().join("mcp.sock");
        let listener = UnixListener::bind(&path).map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;

        let old_names: BTreeSet<String> = ["names", "removed"].iter()
            .flat_map(|k| {
                old.as_ref()
                    .and_then(|o| o.get(*k))
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect::<Vec<_>>())
                    .unwrap_or_default()
            })
            .collect();
        let spec_names: BTreeSet<String> = specs.keys().cloned().collect();
        let removed: Vec<String> = old_names.difference(&spec_names).cloned().collect();
        // Keep names outside transient state too: losing the socket marker must not enable
        // global fallback.
        let mut info = metadata(directory)?;
        let mut historic: BTreeSet<String> = removed.iter().cloned().collect();
        historic.extend(spec_names.iter().cloned());
        info["acp_mcp_names"] = json!(historic.into_iter().collect::<Vec<_>>());
        crate::util::write_json(&directory.join("session.json"), &info).map_err(|e| e.to_string())?;
        crate::util::write_json(&directory.join(MARKER), &json!({
            "socket": path.to_string_lossy(),
            "names": specs.keys().collect::<Vec<_>>(),
            "removed": removed,
        })).map_err(|e| e.to_string())?;

        let slots: BTreeMap<String, Arc<Slot>> = specs.iter()
            .map(|(name, spec)| (name.clone(), Arc::new(Slot::new(name, spec, worker_cmd.clone()))))
            .collect();
        let inner = Arc::new(BrokerInner {
            slots,
            closed: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            capacity: Semaphore { permits: Mutex::new(32) },
        });
        let serve_inner = inner.clone();
        let thread = thread::spawn(move || Self::serve(listener, serve_inner));
        Ok(Self { inner, lease: Some(lease), root: Some(root), thread: Some(thread), path })
    }

    fn serve(listener: UnixListener, inner: Arc<BrokerInner>) {
        while !inner.closed.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((conn, _)) => {
                    if !inner.capacity.try_acquire() {
                        drop(conn);
                        continue;
                    }
                    let epoch = inner.epoch.load(Ordering::SeqCst);
                    let handler_inner = inner.clone();
                    thread::spawn(move || Self::handle(handler_inner, conn, epoch));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(100));
                }
                Err(_) => break,
            }
        }
    }

    fn handle(inner: Arc<BrokerInner>, mut conn: UnixStream, epoch: u64) {
        let _capacity = CapacityGuard(inner.clone());
        let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = conn.set_write_timeout(Some(Duration::from_secs(5)));
        let answer: Value = (|| {
            let mut reader = BufReader::new(&conn);
            let mut buf = Vec::new();
            reader.read_until(b'\n', &mut buf).map_err(|e| e.to_string())?;
            if buf.len() > MAX_BYTES + 1 {
                return Err("oversized".to_string());
            }
            let msg: Value = serde_json::from_slice(&buf).map_err(|e| e.to_string())?;
            if inner.closed.load(Ordering::SeqCst) {
                return Err("closed".to_string());
            }
            let name = msg.get("name").and_then(Value::as_str).ok_or("no name")?.to_string();
            let slot = inner.slots.get(&name).ok_or("unknown server")?.clone();
            let closed = inner.clone();
            let result = slot.request(&msg, &move || {
                !closed.closed.load(Ordering::SeqCst) && closed.epoch.load(Ordering::SeqCst) == epoch
            }).map_err(|e| e.to_string())?;
            Ok(json!({"result": result}))
        })().unwrap_or_else(|_| json!({"error": "Session MCP request failed."}));
        // Servers can put authorization headers or URLs in their errors. Never echo those.
        let mut line = serde_json::to_vec(&answer).unwrap_or_default();
        line.push(b'\n');
        let _ = conn.write_all(&line);
    }

    /// Invalidate queued work and stop every active worker (turns cancelled).
    pub fn cancel(&self) {
        self.inner.epoch.fetch_add(1, Ordering::SeqCst);
        for slot in self.inner.slots.values() {
            if slot.is_active() {
                slot.stop();
            }
        }
    }

    pub fn slot_pid(&self, name: &str) -> Option<i32> {
        self.inner.slots.get(name).and_then(|s| s.proc_pid())
    }

    pub fn close(&mut self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        for slot in self.inner.slots.values() {
            slot.stop();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.root.take(); // removes the socket directory
        self.lease.take(); // releases the flock
    }
}

impl std::fmt::Debug for Broker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Broker")
            .field("path", &self.path)
            .field("servers", &self.inner.slots.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.close();
        }
    }
}

// ---------------------------------------------------------------- worker process

/// The worker half, run by the `acp_mcp_worker` binary: read the hello line
/// (`{"name": ..., "spec": ...}`), hold one real client, answer one JSON line per request.
/// Any startup failure exits non-zero; per-request failures get the fixed sanitized error.
pub fn worker() -> std::result::Result<(), String> {
    let stdin = std::io::stdin();
    let mut lines = BufReader::new(stdin.lock());
    let mut hello = String::new();
    if lines.read_line(&mut hello).map_err(|e| e.to_string())? == 0 {
        return Err("no hello".to_string());
    }
    let hello: Value = serde_json::from_str(&hello).map_err(|e| e.to_string())?;
    let name = hello.get("name").and_then(Value::as_str).ok_or("hello has no name")?.to_string();
    let spec = hello.get("spec").cloned().ok_or("hello has no spec")?;
    let mut client = mcp::Client::new(&name, &spec, None).map_err(|e| e.to_string())?;

    let stdout = std::io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let mut line = String::new();
    loop {
        line.clear();
        if lines.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            break;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => {
                let dispatched = if msg.get("method").and_then(Value::as_str) == Some("tools") {
                    client.tools().map(|t| json!(t))
                } else {
                    let tool = msg.get("tool").and_then(Value::as_str).unwrap_or("");
                    let arguments = msg.get("arguments").cloned().unwrap_or(Value::Null);
                    client.call(tool, &arguments)
                };
                match dispatched {
                    Ok(result) => json!({"result": result}),
                    Err(_) => json!({"error": "Session MCP request failed."}),
                }
            }
            Err(_) => json!({"error": "Session MCP request failed."}),
        };
        out.write_all((reply.to_string() + "\n").as_bytes()).map_err(|e| e.to_string())?;
        out.flush().map_err(|e| e.to_string())?;
    }
    client.close();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn globals(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn valid_stdio_and_http_specs_become_literal() {
        let cwd = Path::new("/work/project");
        let raw = json!([
            {"name": "host", "command": "x", "args": ["-y"],
             "env": [{"name": "MULTILINE", "value": "line-one\n${LITERAL}\r\nline-three"}]},
            {"name": "remote", "type": "http", "url": "http://localhost:8080/mcp",
             "headers": [{"name": "Authorization", "value": "Bearer ${TOKEN}"}]},
        ]);
        let out = validate_with_globals(&raw, cwd, &globals(&[])).unwrap();
        assert_eq!(out["host"]["env"]["MULTILINE"], "line-one\n${LITERAL}\r\nline-three");
        assert_eq!(out["host"]["cwd"], "/work/project");
        assert_eq!(out["host"]["_literal"], true);
        assert_eq!(out["remote"]["headers"]["Authorization"], "Bearer ${TOKEN}");
        assert_eq!(out["remote"]["_literal"], true);
    }

    #[test]
    fn invalid_configs_are_rejected() {
        let cwd = Path::new("/tmp");
        let bad_specs = [
            json!([{"name": "bad name", "command": "x", "args": [], "env": []}]),
            json!([{"name": "host", "type": "sse", "url": "http://localhost", "headers": []}]),
            json!([{"name": "host", "type": "http", "url": "file:///etc/hosts", "headers": []}]),
            json!([{"name": "host", "type": "http", "url": "http://user:pass@localhost", "headers": []}]),
            json!([{"name": "host", "command": "x", "args": [7], "env": []}]),
            json!([{"name": "host", "command": "x", "args": [], "env": [{"name": "x=y", "value": "z"}]}]),
            json!([{"name": "host", "type": "http", "url": "http://localhost", "headers": [{"name": "Authorization", "value": "one\r\nX-Injected: two"}]}]),
            json!([{"name": "host", "type": "http", "url": "http://localhost", "headers": [{"name": "Bad Name", "value": "v"}]}]),
            json!([{"name": "host", "type": "http", "url": "http://localhost", "headers": [{"name": "Bad:Name", "value": "x"}]}]),
            json!([{"name": "host", "command": "x", "args": [], "env": [{"name": "A", "value": "1"}, {"name": "A", "value": "2"}]}]),
            json!("not a list"),
            json!({"name": "host"}),
        ];
        for spec in &bad_specs {
            assert!(validate_with_globals(spec, cwd, &globals(&[])).is_err(), "should reject: {spec}");
        }
        // >64 servers
        let many: Vec<Value> = (0..65).map(|i| json!({"name": format!("s{i}"), "command": "x", "args": [], "env": []})).collect();
        assert!(validate_with_globals(&json!(many), cwd, &globals(&[])).is_err());
    }

    #[test]
    fn global_collision_is_rejected() {
        let raw = json!([{"name": "host", "command": "x", "args": [], "env": []}]);
        let err = validate_with_globals(&raw, Path::new("/tmp"), &globals(&["host"])).unwrap_err();
        assert!(err.contains("shadow"), "{err}");
    }

    #[test]
    fn binding_missing_marker_fails_closed_and_reconnects() {
        let dir = tempfile::tempdir().unwrap();
        crate::util::write_json(&dir.path().join("session.json"), &json!({"acp_mcp_names": ["host"]})).unwrap();
        let err = binding(dir.path(), false).unwrap_err();
        assert!(err.to_string().contains("unreadable"), "{err}");
        let bound = binding(dir.path(), true).unwrap().unwrap();
        assert_eq!(bound["names"], json!([]));
        assert_eq!(bound["removed"], json!(["host"]));
        assert_eq!(bound["socket"], "");
    }

    #[test]
    fn binding_never_bound_is_none_and_corruption_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        assert!(binding(dir.path(), false).unwrap().is_none());
        let marker = dir.path().join(MARKER);
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, "not JSON").unwrap();
        let err = binding(dir.path(), false).unwrap_err();
        assert!(err.to_string().contains("unreadable"), "{err}");
    }

    #[test]
    fn servers_tombstones_shadow_globals() {
        let dir = tempfile::tempdir().unwrap();
        crate::util::write_json(&dir.path().join(".state/acp-mcp.json"), &json!({
            "socket": "/tmp/freehand-acp-x/mcp.sock", "names": ["live"], "removed": ["host"]})).unwrap();
        let settings = json!({"mcp_servers": {
            "host": {"command": "must-not-run"},
            "plain": {"command": "ok"}}});
        let known = servers(&settings, dir.path()).unwrap();
        assert_eq!(known["host"]["_acp_socket"], "/tmp/freehand-acp-x/mcp.sock");
        assert_eq!(known["host"]["_acp_removed"], true);
        assert_eq!(known["live"]["_acp_removed"], false);
        assert_eq!(known["plain"]["command"], "ok");
        assert!(known["plain"].get("_acp_socket").is_none());
    }

    #[test]
    fn remote_removed_never_dials_and_errors_are_sanitized() {
        let removed = Remote::new("host", &json!({"_acp_socket": "/nonexistent/sock", "_acp_removed": true}), 3.0);
        let err = removed.tools().unwrap_err();
        assert!(err.to_string().contains("no longer supplied"), "{err}");

        // A fake broker socket that answers with a secret-bearing error.
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("mcp.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let secret = "Bearer do-not-print";
        let handle = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = String::new();
            BufReader::new(&conn).read_line(&mut buf).unwrap();
            conn.write_all(format!("{{\"error\": \"{secret}\"}}\n").as_bytes()).unwrap();
        });
        let remote = Remote::new("host", &json!({"_acp_socket": sock_path.to_string_lossy(), "_acp_removed": false}), 3.0);
        let err = remote.tools().unwrap_err();
        assert!(err.to_string().contains("reconnect the ACP client"), "{err}");
        assert!(!err.to_string().contains("do-not-print"), "{err}");
        handle.join().unwrap();

        // And a fake broker that answers properly.
        std::fs::remove_file(&sock_path).unwrap();
        let listener = UnixListener::bind(&sock_path).unwrap();
        let handle = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = String::new();
            BufReader::new(&conn).read_line(&mut buf).unwrap();
            conn.write_all(b"{\"result\": [{\"name\": \"echo\"}]}\n").unwrap();
        });
        let tools = remote.tools().unwrap();
        assert_eq!(tools[0]["name"], "echo");
        handle.join().unwrap();
    }
}
