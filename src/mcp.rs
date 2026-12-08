/// MCP servers, reached from the command line: `freehand mcp tools <server>`, `freehand mcp call <server> <tool>`.
///
/// Freehand gives the model one tool, bash, and that does not change here. A session whose person has set up MCP
/// servers is told their names and these two commands in its first message; the model lists a server's tools when it
/// wants them and calls one like any other command. No tool schema is in the context until the model asks for it.
///
/// Servers are named under "mcp_servers" in ~/.freehand/config.json:
///
/// ```json
/// {"mcp_servers": {"files": {"command": "npx", "args": ["-y", "some-mcp-server"], "env": {"TOKEN": "${MY_TOKEN}"}},
///                  "docs":  {"url": "https://example.com/mcp", "headers": {"Authorization": "Bearer ${DOCS_TOKEN}"}}}}
/// ```
///
/// A server with "command" is started for each call and spoken to over its standard input and output; one with "url" is
/// spoken to over HTTP (the streamable HTTP transport: a POST per message, answered as JSON or as an event stream).
/// `${NAME}` in env and headers is taken from the environment, so no secret has to be in the file. A repository cannot
/// add servers: like every setting, they are the person's own.
///
/// Standard library only (plus reqwest for HTTP). This client asks for tools and nothing else: a server's own requests
/// (sampling, roots, elicitation) are answered "not supported".
use anyhow::{bail, Context, Result};
use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio as ProcessStdio};
use std::sync::mpsc;
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::Duration;

pub const PROTOCOL: &str = "2025-06-18";
pub const TIMEOUT_S: f64 = 120.0;
pub const DAEMON_IDLE_S: f64 = 300.0;

/// What went wrong with a server, in words for whoever ran the command.
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("could not start `{cmd}` ({err})")]
    Start { cmd: String, err: String },
    #[error("the server stopped{said}")]
    Stopped { said: String },
    #[error("no answer from the server in {timeout} seconds{said}")]
    Timeout { timeout: f64, said: String },
    #[error("the server answered HTTP {code}{detail}")]
    Http { code: u16, detail: String },
    #[error("could not reach {url} ({reason})")]
    Unreachable { url: String, reason: String },
    #[error("the server's answer did not hold the reply that was asked for")]
    NoReply,
    #[error("the server returned an invalid or repeated tools/list cursor")]
    BadCursor,
    #[error("the server's tool list exceeded 50 pages; the list is incomplete")]
    TooManyPages,
    #[error("{msg}")]
    Other { msg: String },
}

/// `${NAME}` from the environment; a name that is not set becomes nothing.
pub fn expand(value: &str) -> String {
    let mut out = String::new();
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            let mut j = i + 2;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'}' {
                let name = std::str::from_utf8(&bytes[i + 2..j]).unwrap_or("");
                out.push_str(&std::env::var(name).unwrap_or_default());
                i = j + 1;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Upstream: `value = str if spec.get("_literal") else expand` — ACP-supplied specs keep
/// `${...}` text literal instead of expanding it from the environment.
pub fn is_literal(spec: &Value) -> bool {
    match spec.get("_literal") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Null) => false,
        Some(v) => !(v.as_str() == Some("") || v.as_array().is_some_and(|a| a.is_empty())),
        None => false,
    }
}

/// One JSON-line request/response over a Unix socket (upstream `_sock_call`). The reply's
/// `error` field, when present, becomes the error message; callers that must not leak server
/// text sanitize it themselves (acp_mcp::Remote does).
#[cfg(unix)]
pub fn sock_call(sock_path: &std::path::Path, payload: &Value, timeout: f64) -> Result<Value> {
    use std::io::Read as _;
    use std::os::unix::net::UnixStream;
    let timeout = if timeout.is_finite() && timeout > 0.0 { timeout } else { 120.0 };
    let dur = Duration::from_secs_f64(timeout);
    let mut stream = UnixStream::connect(sock_path)
        .map_err(|e| McpError::Other { msg: format!("could not reach the MCP socket ({e})") })?;
    stream.set_read_timeout(Some(dur)).ok();
    stream.set_write_timeout(Some(dur)).ok();
    let mut line = serde_json::to_vec(payload)?;
    line.push(b'\n');
    stream.write_all(&line).map_err(|e| McpError::Other { msg: format!("could not write to the MCP socket ({e})") })?;
    stream.shutdown(std::net::Shutdown::Write).ok();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).map_err(|e| McpError::Other { msg: format!("could not read from the MCP socket ({e})") })?;
    let raw = raw.trim();
    if raw.is_empty() {
        bail!(McpError::Other { msg: "the persistent MCP proxy closed without answering".to_string() });
    }
    let data: Value = serde_json::from_str(raw)?;
    match data.get("error") {
        Some(Value::String(s)) if !s.is_empty() => bail!(McpError::Other { msg: s.clone() }),
        Some(v) if !v.is_null() => bail!(McpError::Other { msg: v.to_string() }),
        _ => Ok(data),
    }
}

/// Stable Unix socket path for a persistent stdio server (changes when its command, args or env change).
#[cfg(unix)]
pub fn socket_path(name: &str, spec: &Value) -> PathBuf {
    use sha2::{Digest, Sha256};
    use std::os::unix::ffi::OsStrExt;

    let mut env = Map::new();
    if let Some(obj) = spec.get("env").filter(|v| crate::export::py_truthy(v)).and_then(Value::as_object) {
        let mut entries: Vec<(&String, &Value)> = obj.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        for (k, v) in entries {
            let expanded = expand(&crate::export::py_str_value(v));
            env.insert(k.clone(), json!(expanded));
        }
    }
    // json.dumps(..., sort_keys=True) with default separators: keys inserted sorted.
    let mut payload = Map::new();
    payload.insert(
        "args".to_string(),
        spec.get("args").filter(|v| crate::export::py_truthy(v)).cloned().unwrap_or_else(|| json!([])),
    );
    payload.insert("command".to_string(), spec.get("command").cloned().unwrap_or(Value::Null));
    payload.insert("cwd".to_string(), spec.get("cwd").cloned().unwrap_or(Value::Null));
    payload.insert("env".to_string(), Value::Object(env));
    let digest = Sha256::digest(crate::export::py_json_dumps(&Value::Object(payload)).as_bytes());
    let sig: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();

    let root = crate::config::home().join("mcp");
    {
        use std::os::unix::fs::DirBuilderExt;
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&root);
    }
    // Unix socket paths are limited (~104 bytes on macOS), so keep the basename short.
    let short: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') { c } else { '_' })
        .take(20)
        .collect();
    let path = root.join(format!("{short}-{sig}.sock"));
    if path.as_os_str().as_bytes().len() > 96 {
        let uid = unsafe { libc::getuid() };
        std::env::temp_dir().join(format!("fh-mcp-{uid}-{sig}.sock"))
    } else {
        path
    }
}

fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::String(s) => format!("'{s}'"),
        other => crate::export::py_json_dumps(other),
    }
}

/// Keep one stdio MCP server alive behind a 0600 Unix domain socket until idle for *idle_s* seconds.
#[cfg(unix)]
pub fn serve_daemon(name: &str, spec: &Value, idle_s: f64) -> i32 {
    use std::io::Read as _;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let sock_path = socket_path(name, spec);
    let _ = std::fs::remove_file(&sock_path);
    let old_umask = unsafe { libc::umask(0o177) };
    let bind_result = UnixListener::bind(&sock_path);
    if bind_result.is_ok() {
        let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
    }
    unsafe { libc::umask(old_umask) };
    let listener = match bind_result {
        Ok(l) => l,
        Err(_) => return 1,
    };
    if listener.set_nonblocking(true).is_err() {
        let _ = std::fs::remove_file(&sock_path);
        return 1;
    }
    let mut owned_spec = spec.as_object().cloned().unwrap_or_default();
    owned_spec.insert("persistent".to_string(), json!(false));
    let mut client = match Client::new(name, &Value::Object(owned_spec), None) {
        Ok(c) => c,
        Err(_) => {
            let _ = std::fs::remove_file(&sock_path);
            return 1;
        }
    };

    let idle = Duration::from_secs_f64(if idle_s.is_finite() && idle_s > 0.0 { idle_s } else { DAEMON_IDLE_S });
    let mut last_active = std::time::Instant::now();
    'serve: while last_active.elapsed() < idle {
        let mut conn = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        last_active = std::time::Instant::now();
        let _ = conn.set_read_timeout(Some(Duration::from_secs_f64(TIMEOUT_S)));
        let _ = conn.set_write_timeout(Some(Duration::from_secs_f64(TIMEOUT_S)));
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 65536];
        while !buf.ends_with(b"\n") {
            match conn.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
        }
        let text = String::from_utf8_lossy(&buf);
        let parsed: std::result::Result<Value, String> = if text.is_empty() {
            serde_json::from_str("{}").map_err(|e| e.to_string())
        } else {
            serde_json::from_str(&text).map_err(|e| e.to_string())
        };
        let mut stop = false;
        let reply: Value = match parsed {
            Err(e) => json!({"error": if e.is_empty() { "Error".to_string() } else { e }}),
            Ok(req) => {
                let op = req.get("op").cloned().unwrap_or(Value::Null);
                let call_reply = |client: &mut Client, req: &Value| -> Value {
                    let tool = req
                        .get("tool")
                        .filter(|v| crate::export::py_truthy(v))
                        .map(crate::export::py_str_value)
                        .unwrap_or_default();
                    let arguments = req.get("arguments").filter(|v| crate::export::py_truthy(v));
                    match arguments {
                        None => match client.call(&tool, &json!({})) {
                            Ok(result) => json!({"result": result}),
                            Err(e) => json!({"error": e.to_string()}),
                        },
                        Some(a) if a.is_object() => match client.call(&tool, a) {
                            Ok(result) => json!({"result": result}),
                            Err(e) => json!({"error": e.to_string()}),
                        },
                        Some(_) => json!({"error": "arguments must be an object"}),
                    }
                };
                match op.as_str() {
                    Some("ping") => json!({"ok": true}),
                    Some("tools") => match client.tools() {
                        Ok(tools) => json!({"tools": tools}),
                        Err(e) => json!({"error": e.to_string()}),
                    },
                    Some("call") => call_reply(&mut client, &req),
                    Some("stop") => {
                        let _ = conn.write_all(b"{\"ok\":true}\n");
                        stop = true;
                        json!({})
                    }
                    _ => json!({"error": format!("unknown op {}", py_repr(&op))}),
                }
            }
        };
        if stop {
            break 'serve;
        }
        let mut line = crate::export::py_json_dumps_utf8(&reply);
        line.push('\n');
        let _ = conn.write_all(line.as_bytes());
        last_active = std::time::Instant::now();
    }
    client.close();
    drop(listener);
    let _ = std::fs::remove_file(&sock_path);
    0
}

/// Talks to a persistent stdio MCP daemon (starting it on demand); same interface as Client.
#[cfg(unix)]
pub struct PersistentClient {
    name: String,
    timeout: f64,
    sock: PathBuf,
    ensured: bool,
}

#[cfg(unix)]
impl PersistentClient {
    pub fn new(name: &str, spec: &Value, timeout: Option<f64>) -> Self {
        PersistentClient {
            name: name.to_string(),
            timeout: timeout.unwrap_or(TIMEOUT_S),
            sock: socket_path(name, spec),
            ensured: false,
        }
    }

    pub fn socket(&self) -> &PathBuf {
        &self.sock
    }

    fn ping_ok(&self) -> bool {
        sock_call(&self.sock, &json!({"op": "ping"}), 2.0).is_ok()
    }

    pub fn ensure(&mut self) -> Result<()> {
        if self.sock.exists() {
            if self.ping_ok() {
                self.ensured = true;
                return Ok(());
            }
            let _ = std::fs::remove_file(&self.sock);
        }
        let exe = std::env::current_exe().context("could not find this executable to start the MCP daemon")?;
        let mut cmd = Command::new(exe);
        cmd.arg("mcp")
            .arg("_daemon")
            .arg(&self.name)
            .stdin(ProcessStdio::null())
            .stdout(ProcessStdio::null())
            .stderr(ProcessStdio::null());
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0); // upstream: start_new_session=True
        }
        cmd.spawn().context("could not start the persistent MCP daemon")?;
        let wait_s = self.timeout.min(15.0).max(0.0);
        let deadline = std::time::Instant::now() + Duration::from_secs_f64(wait_s);
        loop {
            if self.sock.exists() && self.ping_ok() {
                self.ensured = true;
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        bail!(McpError::Other { msg: "the persistent server did not start in time".to_string() })
    }

    fn ensure_once(&mut self) -> Result<()> {
        if self.ensured {
            Ok(())
        } else {
            self.ensure()
        }
    }

    pub fn tools(&mut self) -> Result<Vec<Value>> {
        self.ensure_once()?;
        let reply = sock_call(&self.sock, &json!({"op": "tools"}), self.timeout)?;
        Ok(reply.get("tools").and_then(Value::as_array).cloned().unwrap_or_default())
    }

    pub fn call(&mut self, tool: &str, arguments: &Value) -> Result<Value> {
        self.ensure_once()?;
        let reply = sock_call(&self.sock, &json!({"op": "call", "tool": tool, "arguments": arguments}), self.timeout)?;
        match reply.get("result") {
            Some(v) if v.is_object() => Ok(v.clone()),
            _ => Ok(json!({})),
        }
    }
}

pub fn servers(settings: &Value) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    if let Some(found) = settings.get("mcp_servers").and_then(Value::as_object) {
        for (k, v) in found {
            if v.is_object() && (v.get("command").is_some() || v.get("url").is_some()) {
                out.push((k.clone(), v.clone()));
            }
        }
    }
    out
}

pub fn describe(spec: &Value) -> String {
    if let Some(url) = spec.get("url").and_then(Value::as_str) {
        return url.to_string();
    }
    let command = spec.get("command").and_then(Value::as_str).unwrap_or("");
    let args: Vec<String> = spec
        .get("args")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    std::iter::once(command.to_string())
        .chain(args)
        .collect::<Vec<_>>()
        .join(" ")
}

/// A tool's result as text: its text parts, and for anything else (an image, a resource) where it was saved or
/// what it is.
pub fn result_text(result: &Value, save_dir: Option<&PathBuf>) -> String {
    let mut out: Vec<String> = Vec::new();
    if let Some(parts) = result.get("content").and_then(Value::as_array) {
        for part in parts {
            if !part.is_object() {
                continue;
            }
            match part.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    out.push(part.get("text").and_then(Value::as_str).unwrap_or("").to_string());
                }
                "image" | "audio" => {
                    let kind = part.get("type").and_then(Value::as_str).unwrap_or("part");
                    if let Some(data) = part.get("data").and_then(Value::as_str) {
                        let mime = part.get("mimeType").and_then(Value::as_str).unwrap_or("application/octet-stream");
                        let subtype = mime.split('/').nth(1).unwrap_or(mime);
                        let raw_ext = subtype.split('+').next().unwrap_or(subtype).split(';').next().unwrap_or(subtype).trim().to_lowercase();
                        let ext = if raw_ext.chars().all(|c| c.is_ascii_alphanumeric()) && !raw_ext.is_empty() && raw_ext.len() <= 10 {
                            raw_ext
                        } else {
                            "bin".to_string()
                        };
                        let folder = save_dir.cloned().unwrap_or_else(|| {
                            PathBuf::from(std::env::temp_dir()).join(format!("freehand-mcp-{}", uuid::Uuid::new_v4().simple()))
                        });
                        let _ = std::fs::create_dir_all(&folder);
                        let path = folder.join(format!("{kind}-{}.{ext}", out.len() + 1));
                        match base64::engine::general_purpose::STANDARD.decode(data) {
                            Ok(bytes) => {
                                if std::fs::write(&path, &bytes).is_ok() {
                                    out.push(format!("[{kind} ({mime}) saved to {}]", path.display()));
                                } else {
                                    out.push(format!("[{kind} ({mime}) could not be saved: write failed]"));
                                }
                            }
                            Err(_) => {
                                out.push(format!("[{kind} ({mime}) could not be saved: bad base64]"));
                            }
                        }
                    }
                }
                "resource" => {
                    if let Some(res) = part.get("resource").and_then(Value::as_object) {
                        if let Some(text) = res.get("text").and_then(Value::as_str) {
                            out.push(text.to_string());
                        } else if let Some(uri) = res.get("uri").and_then(Value::as_str) {
                            out.push(format!("[resource {uri}]"));
                        }
                    }
                }
                "resource_link" => {
                    if let Some(uri) = part.get("uri").and_then(Value::as_str) {
                        out.push(format!("[resource {uri}]"));
                    }
                }
                _ => {
                    out.push(serde_json::to_string(part).unwrap_or_default());
                }
            }
        }
    }
    if out.is_empty() {
        if let Some(sc) = result.get("structuredContent") {
            if !sc.is_null() {
                out.push(serde_json::to_string_pretty(sc).unwrap_or_default());
            }
        }
    }
    out.join("\n")
}

pub fn note(names: &[String], command: &str) -> String {
    let mut s = String::from("<mcp_servers>\nMCP servers the person has set up, reached from bash: ");
    s.push_str(&format!("`{command} tools <server>` lists a server's tools, `{command} tools <server> <tool>` shows one with its input schema, and `{command} call <server> <tool> '<JSON arguments>'` calls it.\n"));
    for n in names {
        s.push_str(&format!("- {n}\n"));
    }
    s.push_str("</mcp_servers>");
    s
}

// ---------------------------------------------------------------- transports

trait Transport: Send {
    fn send(&mut self, message: &Value) -> Result<()>;
    fn receive(&mut self, timeout: f64) -> Result<Value>;
    fn close(&mut self);
}

/// A server started as a process: one JSON message per line, in and out.
struct StdioSession {
    proc: Option<ChildStdioGuard>,
    receiver: mpsc::Receiver<Option<Value>>,
    errors: VecDeque<String>,
}

struct ChildStdioGuard {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
}

impl ChildStdioGuard {
    fn stdin_mut(&mut self) -> Option<&mut std::process::ChildStdin> {
        self.stdin.as_mut()
    }
}

impl StdioSession {
    fn new(spec: &Value) -> Result<Self> {
        let command = spec.get("command").and_then(Value::as_str).ok_or_else(|| McpError::Other { msg: "mcp server spec has no command".into() })?;
        let args: Vec<String> = spec
            .get("args")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let literal = is_literal(spec);
        let env: Vec<(String, String)> = spec
            .get("env")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|obj| obj.iter())
            .map(|(k, v)| {
                let raw = v.as_str().unwrap_or("");
                (k.clone(), if literal { raw.to_string() } else { expand(raw) })
            })
            .collect();
        let mut cmd = Command::new(command);
        cmd.args(&args)
            .stdin(ProcessStdio::piped())
            .stdout(ProcessStdio::piped())
            .stderr(ProcessStdio::piped());
        for (k, v) in &env {
            cmd.env(k, v);
        }
        if let Some(cwd) = spec.get("cwd").and_then(Value::as_str) {
            cmd.current_dir(cwd);
        }
        let mut proc = cmd.spawn().map_err(|e| McpError::Start {
            cmd: format!("{command} {}", args.join(" ")),
            err: e.to_string(),
        })?;
        let stdout = proc.stdout.take().ok_or_else(|| McpError::Other { msg: "could not capture stdout".into() })?;
        let stderr = proc.stderr.take().ok_or_else(|| McpError::Other { msg: "could not capture stderr".into() })?;
        let stdin = proc.stdin.take().ok_or_else(|| McpError::Other { msg: "could not capture stdin".into() })?;
        let (sender, receiver) = mpsc::channel();
        let sender_out = sender.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let line = match line {
                    Ok(l) => l,
                    Err(_) => break,
                };
                let trimmed = line.trim();
                if trimmed.is_empty() { continue; }
                let msg = if let Ok(m) = serde_json::from_str::<Value>(trimmed) { m } else { json!(trimmed) };
                let _ = sender_out.send(Some(msg));
            }
            let _ = sender_out.send(None);
        });
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines() {
                if let Ok(l) = line {
                    let _ = sender.send(Some(json!({"__stderr__": l})));
                } else { break; }
            }
        });
        Ok(Self {
            proc: Some(ChildStdioGuard { child: proc, stdin: Some(stdin) }),
            receiver,
            errors: VecDeque::with_capacity(40),
        })
    }

    fn said(&self) -> String {
        if self.errors.is_empty() { return String::new(); }
        let tail: String = self.errors.iter().rev().take(40).rev().cloned().collect::<Vec<_>>().join("\n");
        let tail = if tail.len() > 2000 { &tail[tail.len() - 2000..] } else { &tail };
        if tail.is_empty() { String::new() } else { format!("; it said:\n{tail}") }
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let said = self.said();
        let stdin = self.proc.as_mut().and_then(|g| g.stdin_mut()).ok_or_else(|| McpError::Stopped { said: said.clone() })?;
        let line = serde_json::to_string(message)? + "\n";
        stdin.write_all(line.as_bytes()).map_err(|_| McpError::Stopped { said: said.clone() })?;
        stdin.flush().map_err(|_| McpError::Stopped { said })?;
        Ok(())
    }

    fn receive(&mut self, timeout: f64) -> Result<Value> {
        loop {
            match self.receiver.recv_timeout(Duration::from_secs_f64(timeout)) {
                Ok(Some(msg)) => {
                    if msg.get("__stderr__").is_some() {
                        if let Some(s) = msg.as_str() {
                            self.errors.push_back(s.to_string());
                            if self.errors.len() > 40 { self.errors.pop_front(); }
                        }
                        continue;
                    }
                    return Ok(msg);
                }
                Ok(None) => bail!(McpError::Stopped { said: self.said() }),
                Err(RecvTimeoutError::Timeout) => bail!(McpError::Timeout { timeout, said: self.said() }),
                Err(RecvTimeoutError::Disconnected) => bail!(McpError::Stopped { said: self.said() }),
            }
        }
    }

    fn close(&mut self) {
        if let Some(mut guard) = self.proc.take() {
            drop(guard.stdin.take());
            if guard.child.try_wait().map(|o| o.is_none()).unwrap_or(false) {
                let _ = guard.child.kill();
            }
        }
    }
}

impl Transport for StdioSession {
    fn send(&mut self, message: &Value) -> Result<()> { StdioSession::send(self, message) }
    fn receive(&mut self, timeout: f64) -> Result<Value> { StdioSession::receive(self, timeout) }
    fn close(&mut self) { StdioSession::close(self); }
}

/// A server at a URL: each message is a POST; its answer is one JSON message, or an event stream of them.
struct HttpSession {
    url: String,
    headers: Vec<(String, String)>,
    session: Option<String>,
    version: Option<String>,
    inbox: VecDeque<Value>,
    client: reqwest::blocking::Client,
}

impl HttpSession {
    fn new(spec: &Value) -> Result<Self> {
        let url = spec.get("url").and_then(Value::as_str).ok_or_else(|| McpError::Other { msg: "mcp server spec has no url".into() })?;
        let literal = is_literal(spec);
        let headers: Vec<(String, String)> = spec
            .get("headers")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|obj| obj.iter())
            .map(|(k, v)| {
                let raw = v.as_str().unwrap_or("");
                (k.clone(), if literal { raw.to_string() } else { expand(raw) })
            })
            .collect();
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs_f64(TIMEOUT_S))
            .build()
            .context("build http client")?;
        Ok(Self {
            url: url.to_string(),
            headers,
            session: None,
            version: None,
            inbox: VecDeque::new(),
            client,
        })
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::CONTENT_TYPE, reqwest::header::HeaderValue::from_static("application/json"));
        headers.insert(reqwest::header::ACCEPT, reqwest::header::HeaderValue::from_static("application/json, text/event-stream"));
        headers.insert(reqwest::header::USER_AGENT, reqwest::header::HeaderValue::from_str(&format!("freehand/{}", crate::VERSION)).unwrap());
        for (k, v) in &self.headers {
            if let Ok(hv) = reqwest::header::HeaderValue::from_str(v) {
                if let Ok(hn) = k.parse::<reqwest::header::HeaderName>() {
                    headers.insert(hn, hv);
                }
            }
        }
        if let Some(s) = &self.session {
            headers.insert("Mcp-Session-Id".parse::<reqwest::header::HeaderName>().unwrap(), reqwest::header::HeaderValue::from_str(s).unwrap());
        }
        if let Some(v) = &self.version {
            headers.insert("MCP-Protocol-Version".parse::<reqwest::header::HeaderName>().unwrap(), reqwest::header::HeaderValue::from_str(v).unwrap());
        }
        let body = serde_json::to_vec(message)?;
        let resp = self.client.post(&self.url).headers(headers).body(body).send()
            .map_err(|e| McpError::Unreachable { url: self.url.clone(), reason: e.to_string() })?;
        self.session = resp.headers().get("Mcp-Session-Id").and_then(|v| v.to_str().ok().map(String::from)).or(self.session.take());
        let kind = resp.headers().get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if kind == "text/event-stream" {
            let wanted = message.get("id").and_then(Value::as_u64);
            let mut data: Vec<String> = Vec::new();
            let mut found_wanted = false;
            let bytes = resp.bytes().context("read sse body")?;
            for line in bytes.split(|b| *b == b'\n') {
                let line = String::from_utf8_lossy(&line).trim_end().trim_end_matches('\r').to_string();
                if line.starts_with("data:") {
                    data.push(line[5..].trim_start().to_string());
                } else if line.is_empty() && !data.is_empty() {
                    self.take(&data.join("\n"));
                    data.clear();
                    if let Some(w) = wanted {
                        for m in &self.inbox {
                            if m.get("id").and_then(Value::as_u64) == Some(w) && m.get("method").is_none() && (m.get("result").is_some() || m.get("error").is_some()) {
                                found_wanted = true;
                                break;
                            }
                        }
                        if found_wanted { break; }
                    }
                }
            }
            if !data.is_empty() {
                self.take(&data.join("\n"));
            }
        } else {
            let body = resp.bytes().context("read response body")?;
            if !body.is_empty() {
                self.take(&String::from_utf8_lossy(&body));
            }
        }
        Ok(())
    }

    fn take(&mut self, text: &str) {
        if let Ok(parsed) = serde_json::from_str::<Value>(text) {
            let msgs: Vec<Value> = if parsed.is_array() {
                parsed.as_array().unwrap().clone()
            } else {
                vec![parsed]
            };
            for m in msgs {
                if m.is_object() { self.inbox.push_back(m); }
            }
        }
    }

    fn receive(&mut self, _timeout: f64) -> Result<Value> {
        self.inbox.pop_front().ok_or_else(|| anyhow::anyhow!(McpError::NoReply))
    }

    fn close(&mut self) {}
}

impl Transport for HttpSession {
    fn send(&mut self, message: &Value) -> Result<()> { HttpSession::send(self, message) }
    fn receive(&mut self, timeout: f64) -> Result<Value> { HttpSession::receive(self, timeout) }
    fn close(&mut self) { HttpSession::close(self); }
}

// ---------------------------------------------------------------- client

pub struct Client {
    #[allow(dead_code)]
    name: String,
    timeout: f64,
    n: u64,
    transport: Box<dyn Transport>,
    http_version: Option<String>,
}

impl Client {
    pub fn new(name: &str, spec: &Value, timeout: Option<f64>) -> Result<Self> {
        let timeout = timeout.unwrap_or(TIMEOUT_S);
        let transport: Box<dyn Transport> = if spec.get("url").is_some() {
            Box::new(HttpSession::new(spec)?)
        } else {
            Box::new(StdioSession::new(spec)?)
        };
        let mut client = Self { name: name.to_string(), timeout, n: 0, transport, http_version: None };
        let hello = client.request("initialize", Some(json!({
            "protocolVersion": PROTOCOL,
            "capabilities": {},
            "clientInfo": { "name": "freehand", "version": crate::VERSION }
        })))?;
        if let Some(pv) = hello.get("protocolVersion").and_then(Value::as_str) {
            client.http_version = Some(pv.to_string());
        }
        client.transport.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        Ok(client)
    }

    pub fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        self.n += 1;
        let wanted = self.n;
        let mut msg = json!({"jsonrpc": "2.0", "id": wanted, "method": method});
        if let Some(p) = params {
            msg.as_object_mut().unwrap().insert("params".to_string(), p);
        }
        self.transport.send(&msg)?;
        loop {
            let message = self.transport.receive(self.timeout)?;
            if message.get("method").is_some() {
                if message.get("id").is_some() {
                    let reply = if message.get("method").and_then(Value::as_str) == Some("ping") {
                        json!({"result": {}})
                    } else {
                        json!({"error": {"code": -32601, "message": "not supported by this client"}})
                    };
                    self.transport.send(&json!({"jsonrpc": "2.0", "id": message.get("id"), "method": "__reply__", "params": reply}))?;
                }
                continue;
            }
            if message.get("id").and_then(Value::as_u64) != Some(wanted) {
                continue;
            }
            if let Some(err) = message.get("error") {
                let msg_text = err.get("message").and_then(Value::as_str).unwrap_or("mcp error").to_string();
                bail!(McpError::Other { msg: msg_text });
            }
            let result = message.get("result").cloned().unwrap_or(json!({}));
            return Ok(if result.is_object() { result } else { json!({}) });
        }
    }

    pub fn tools(&mut self) -> Result<Vec<Value>> {
        let mut found: Vec<Value> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut cursors: Vec<String> = Vec::new();
        for _ in 0..50 {
            let page = self.request("tools/list", cursor.as_ref().map(|c| json!({"cursor": c})))?;
            if let Some(tools) = page.get("tools").and_then(Value::as_array) {
                for t in tools {
                    if t.is_object() && t.get("name").is_some() {
                        found.push(t.clone());
                    }
                }
            }
            cursor = page.get("nextCursor").and_then(Value::as_str).map(String::from);
            if cursor.is_none() { break; }
            let c = cursor.as_ref().unwrap().clone();
            if cursors.contains(&c) {
                bail!(McpError::BadCursor);
            }
            cursors.push(c);
        }
        if cursor.is_some() {
            bail!(McpError::TooManyPages);
        }
        Ok(found)
    }

    pub fn call(&mut self, tool: &str, arguments: &Value) -> Result<Value> {
        self.request("tools/call", Some(json!({ "name": tool, "arguments": arguments })))
    }

    pub fn close(&mut self) {
        self.transport.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_env_var() {
        std::env::set_var("FH_TEST_TOKEN", "secret123");
        assert_eq!(expand("${FH_TEST_TOKEN}"), "secret123");
        assert_eq!(expand("prefix-${FH_TEST_TOKEN}-suffix"), "prefix-secret123-suffix");
        assert_eq!(expand("${UNSET_VAR_XYZ}"), "");
        assert_eq!(expand("no vars here"), "no vars here");
    }

    #[test]
    fn extract_servers() {
        let settings = json!({
            "mcp_servers": {
                "files": { "command": "npx", "args": ["-y", "some-mcp-server"] },
                "docs": { "url": "https://example.com/mcp" },
                "bad": { "no_command_or_url": true }
            }
        });
        let found = servers(&settings);
        assert_eq!(found.len(), 2);
        let names: Vec<&str> = found.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"files"));
        assert!(names.contains(&"docs"));
    }

    #[test]
    fn describe_server() {
        let stdio_spec = json!({ "command": "npx", "args": ["-y", "mcp-server"] });
        assert_eq!(describe(&stdio_spec), "npx -y mcp-server");

        let http_spec = json!({ "url": "https://example.com/mcp" });
        assert_eq!(describe(&http_spec), "https://example.com/mcp");
    }

    #[test]
    fn result_text_extracts_text() {
        let result = json!({
            "content": [
                { "type": "text", "text": "hello world" },
                { "type": "text", "text": "second line" }
            ]
        });
        assert_eq!(result_text(&result, None), "hello world\nsecond line");
    }

    #[test]
    fn result_text_extracts_image() {
        use std::env::temp_dir;
        let result = json!({
            "content": [
                { "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" }
            ]
        });
        let out = result_text(&result, Some(&temp_dir().join("mcp-test")));
        assert!(out.contains("image (image/png) saved to"));
    }

    #[test]
    fn result_text_structured_content_fallback() {
        let result = json!({
            "structuredContent": { "key": "value", "number": 42 }
        });
        let out = result_text(&result, None);
        assert!(out.contains("key"));
        assert!(out.contains("value"));
        assert!(out.contains("42"));
    }

    #[test]
    fn note_lists_servers() {
        let names = vec!["files".to_string(), "docs".to_string()];
        let n = note(&names, "freehand");
        assert!(n.contains("<mcp_servers>"));
        assert!(n.contains("- files"));
        assert!(n.contains("- docs"));
        assert!(n.contains("</mcp_servers>"));
    }
}
