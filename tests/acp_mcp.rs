//! Broker/worker integration tests mirroring upstream `tests/test_acp_mcp.py`:
//! client-injected MCP connections never become global config or survive their ACP owner.
#![cfg(unix)]

use freehand::acp_mcp::{self, Broker};
use freehand::mcp;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn worker_cmd() -> Vec<String> {
    vec![env!("CARGO_BIN_EXE_acp_mcp_worker").to_string()]
}

struct FixtureState {
    seen: Mutex<Vec<(String, Vec<(String, String)>)>>,
    entered: AtomicBool,
    release: AtomicBool,
    secret: String,
    label: String,
    slow: bool,
    fail: bool,
}

struct HttpFixture {
    state: Arc<FixtureState>,
    port: u16,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HttpFixture {
    fn start(label: &str, slow: bool, fail: bool) -> Self {
        let state = Arc::new(FixtureState {
            seen: Mutex::new(Vec::new()),
            entered: AtomicBool::new(false),
            release: AtomicBool::new(false),
            secret: format!("test-{}-${{LITERAL}}", label),
            label: label.to_string(),
            slow,
            fail,
        });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let thread_state = state.clone();
        let thread = std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(stream) = conn else { continue };
                let s = thread_state.clone();
                std::thread::spawn(move || handle_conn(stream, s));
            }
        });
        Self { state, port, thread: Some(thread) }
    }

    fn spec(&self) -> Value {
        json!({"name": "host", "type": "http",
               "url": format!("http://127.0.0.1:{}/mcp", self.port),
               "headers": [{"name": "Authorization", "value": self.state.secret}]})
    }

    fn initialize_count(&self) -> usize {
        self.state.seen.lock().unwrap().iter().filter(|(m, _)| m == "initialize").count()
    }

    fn last_header(&self, name: &str) -> Option<String> {
        self.state.seen.lock().unwrap().last()
            .and_then(|(_, headers)| headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
    }
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        self.state.release.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            // The accept thread is parked in incoming(); leak it rather than block the test.
            std::mem::forget(t);
        }
    }
}

fn handle_conn(mut stream: TcpStream, state: Arc<FixtureState>) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    loop {
        let mut request_line = String::new();
        match reader.read_line(&mut request_line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let mut headers: Vec<(String, String)> = Vec::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim().to_lowercase();
                let v = v.trim().to_string();
                if k == "content-length" {
                    content_length = v.parse().unwrap_or(0);
                }
                headers.push((k, v));
            }
        }
        let mut body = vec![0u8; content_length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let msg: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
        state.seen.lock().unwrap().push((method.clone(), headers.clone()));
        let auth_ok = headers.iter().any(|(k, v)| k == "authorization" && *v == state.secret);
        let (status, payload): (u16, Option<Value>) = if !auth_ok {
            (401, Some(json!({"error": "bad auth"})))
        } else if method == "initialize" {
            (200, Some(json!({"jsonrpc": "2.0", "id": msg.get("id").cloned().unwrap_or(Value::Null),
                              "result": {"protocolVersion": "2025-03-26", "capabilities": {}}})))
        } else if msg.get("id").is_none() {
            (202, None)
        } else if method == "tools/list" {
            (200, Some(json!({"jsonrpc": "2.0", "id": msg.get("id").cloned().unwrap_or(Value::Null),
                              "result": {"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}})))
        } else {
            state.entered.store(true, Ordering::SeqCst);
            if state.slow {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !state.release.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            if state.fail {
                (200, Some(json!({"jsonrpc": "2.0", "id": msg.get("id").cloned().unwrap_or(Value::Null),
                                  "error": {"code": -32000, "message": state.secret}})))
            } else {
                (200, Some(json!({"jsonrpc": "2.0", "id": msg.get("id").cloned().unwrap_or(Value::Null),
                                  "result": {"content": [{"type": "text", "text": state.label}]}})))
            }
        };
        let body = payload.map(|p| serde_json::to_string(&p).unwrap()).unwrap_or_default();
        let response = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nMcp-Session-Id: {}\r\n\r\n{body}",
            body.len(), state.label
        );
        if stream.write_all(response.as_bytes()).is_err() {
            return;
        }
    }
}

fn validate(raw: &Value, cwd: &Path) -> serde_json::Map<String, Value> {
    acp_mcp::validate_with_globals(raw, cwd, &BTreeSet::new()).unwrap()
}

/// fetch the bound spec for `name` from `servers()` and open it the way `mcp.open_client` would
fn remote(directory: &Path, settings: &Value, name: &str) -> acp_mcp::OpenClient {
    let known = acp_mcp::servers(settings, directory).unwrap();
    let spec = known.get(name).unwrap_or_else(|| panic!("no server {name} in {known:?}"));
    acp_mcp::open_client(name, spec, 5.0).unwrap()
}

fn pid_alive(pid: i32) -> bool {
    std::process::Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn wait_dead(pid: i32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    !pid_alive(pid)
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk_files(&path, out);
            } else {
                out.push(path);
            }
        }
    }
}

#[test]
fn two_sessions_same_name_http_auth_and_session_ids_are_isolated() {
    std::env::set_var("LITERAL", "must-not-expand");
    let one_dir = tempfile::tempdir().unwrap();
    let two_dir = tempfile::tempdir().unwrap();
    let one = HttpFixture::start("one", false, false);
    let two = HttpFixture::start("two", false, false);
    let mut b1 = Broker::new_with_cmd(one_dir.path(), &validate(&json!([one.spec()]), one_dir.path()), worker_cmd()).unwrap();
    let mut b2 = Broker::new_with_cmd(two_dir.path(), &validate(&json!([two.spec()]), two_dir.path()), worker_cmd()).unwrap();
    let b1_root = b1.path.parent().unwrap().to_path_buf();
    let b2_root = b2.path.parent().unwrap().to_path_buf();

    let settings = json!({});
    let mut c1 = remote(one_dir.path(), &settings, "host");
    let mut c2 = remote(two_dir.path(), &settings, "host");
    assert_eq!(c1.tools().unwrap()[0]["name"], "echo");
    assert_eq!(c2.tools().unwrap()[0]["name"], "echo");
    assert!(mcp::result_text(&c1.call("echo", &json!({})).unwrap(), None).contains("one"));
    assert!(mcp::result_text(&c2.call("echo", &json!({})).unwrap(), None).contains("two"));
    assert!(mcp::result_text(&c1.call("echo", &json!({})).unwrap(), None).contains("one"));
    c1.close();
    c2.close();

    for (fixture, directory) in [(&one, one_dir.path()), (&two, two_dir.path())] {
        assert_eq!(fixture.initialize_count(), 1, "one worker session per broker");
        assert_eq!(fixture.last_header("mcp-session-id").as_deref(), Some(fixture.state.label.as_str()));
        let mut files = Vec::new();
        walk_files(directory, &mut files);
        for path in files {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            assert!(!text.contains(&one.state.secret), "{} leaks a secret", path.display());
            assert!(!text.contains(&two.state.secret), "{} leaks a secret", path.display());
        }
    }
    b1.close();
    b2.close();
    assert!(!b1_root.exists() && !b2_root.exists(), "socket roots removed on close");

    let mut stale = remote(one_dir.path(), &settings, "host");
    let err = stale.tools().unwrap_err();
    assert!(err.to_string().contains("reconnect"), "{err}");
}

#[test]
fn rebinding_changes_endpoint_and_removed_name_never_falls_back() {
    let dir = tempfile::tempdir().unwrap();
    let old = HttpFixture::start("old", false, false);
    let new = HttpFixture::start("new", false, false);
    let settings = json!({});

    let mut b = Broker::new_with_cmd(dir.path(), &validate(&json!([old.spec()]), dir.path()), worker_cmd()).unwrap();
    let mut c = remote(dir.path(), &settings, "host");
    assert!(mcp::result_text(&c.call("echo", &json!({})).unwrap(), None).contains("old"));
    c.close();
    b.close();

    let mut b = Broker::new_with_cmd(dir.path(), &validate(&json!([new.spec()]), dir.path()), worker_cmd()).unwrap();
    let mut c = remote(dir.path(), &settings, "host");
    assert!(mcp::result_text(&c.call("echo", &json!({})).unwrap(), None).contains("new"));
    c.close();
    b.close();

    let mut b = Broker::new_with_cmd(dir.path(), &serde_json::Map::new(), worker_cmd()).unwrap();
    let global = json!({"mcp_servers": {"host": {"url": new.spec()["url"]}}});
    let mut c = remote(dir.path(), &global, "host");
    let err = c.tools().unwrap_err();
    assert!(err.to_string().contains("no longer supplied"), "{err}");
    b.close();
}

#[test]
fn connection_errors_do_not_echo_host_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let bad = HttpFixture::start("bad", false, true);
    let mut b = Broker::new_with_cmd(dir.path(), &validate(&json!([bad.spec()]), dir.path()), worker_cmd()).unwrap();
    let mut c = remote(dir.path(), &json!({}), "host");
    let err = c.call("echo", &json!({})).unwrap_err();
    assert!(!err.to_string().contains(&bad.state.secret), "{err}");
    b.close();
}

#[test]
fn cancel_stops_a_blocked_http_request_before_returning() {
    let dir = tempfile::tempdir().unwrap();
    let slow = HttpFixture::start("slow", true, false);
    let mut b = Broker::new_with_cmd(dir.path(), &validate(&json!([slow.spec()]), dir.path()), worker_cmd()).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let call_dir = dir.path().to_path_buf();
    let worker = std::thread::spawn(move || {
        let mut c = remote(&call_dir, &json!({}), "host");
        let _ = tx.send(c.call("echo", &json!({})));
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !slow.state.entered.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "call never reached the server");
        std::thread::sleep(Duration::from_millis(20));
    }
    let pid = b.slot_pid("host").expect("worker running");
    b.cancel();
    assert!(wait_dead(pid, Duration::from_secs(2)), "worker pid {pid} still alive after cancel");
    let _ = rx.recv_timeout(Duration::from_secs(5)).expect("call returned after cancel");
    worker.join().unwrap();
    b.close();
}

#[test]
fn stdio_processes_are_reaped_and_owner_cannot_be_stolen() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("server.py");
    std::fs::write(&script, r#"import json, os, sys
for line in sys.stdin:
    msg = json.loads(line)
    if "id" in msg:
        result = {"protocolVersion": "2025-03-26", "capabilities": {}} if msg["method"] == "initialize" else {
            "tools": [{"name": str(os.getpid()), "inputSchema": {"type": "object"}}]}
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
"#).unwrap();
    let spec = json!([{"name": "host", "command": "python3", "args": [script.to_string_lossy()], "env": []}]);
    let mut b = Broker::new_with_cmd(dir.path(), &validate(&spec, dir.path()), worker_cmd()).unwrap();
    let mut c = remote(dir.path(), &json!({}), "host");
    let child: i32 = c.tools().unwrap()[0]["name"].as_str().unwrap().parse().unwrap();
    let worker_pid = b.slot_pid("host").expect("worker running");
    match Broker::new_with_cmd(dir.path(), &serde_json::Map::new(), worker_cmd()) {
        Ok(_) => panic!("second broker stole the session lease"),
        Err(e) => assert!(e.contains("already connected"), "{e}"),
    }
    c.close();
    b.close();
    assert!(wait_dead(worker_pid, Duration::from_secs(2)), "worker outlived its session");
    assert!(wait_dead(child, Duration::from_secs(2)), "MCP subprocess outlived its session");
}

#[test]
fn missing_binding_fails_closed_and_can_be_reconnected() {
    let dir = tempfile::tempdir().unwrap();
    let spec = json!([{"name": "host", "command": "python3", "args": [], "env": []}]);
    let mut b = Broker::new_with_cmd(dir.path(), &validate(&spec, dir.path()), worker_cmd()).unwrap();
    b.close();
    std::fs::remove_file(dir.path().join(acp_mcp::MARKER)).unwrap();

    let global = json!({"mcp_servers": {"host": {"command": "must-not-run"}}});
    let err = acp_mcp::servers(&global, dir.path()).unwrap_err();
    assert!(err.to_string().contains("reconnect"), "{err}");

    let mut b = Broker::new_with_cmd(dir.path(), &serde_json::Map::new(), worker_cmd()).unwrap();
    let mut c = remote(dir.path(), &global, "host");
    let err = c.tools().unwrap_err();
    assert!(err.to_string().contains("no longer supplied"), "{err}");
    b.close();
}

#[test]
fn failed_broker_setup_releases_lease() {
    let dir = tempfile::tempdir().unwrap();
    // The marker path occupied by a directory: binding fails closed during setup.
    std::fs::create_dir_all(dir.path().join(acp_mcp::MARKER)).unwrap();
    let err = Broker::new_with_cmd(dir.path(), &serde_json::Map::new(), worker_cmd()).unwrap_err();
    assert!(err.contains("unreadable"), "{err}");
    std::fs::remove_dir(dir.path().join(acp_mcp::MARKER)).unwrap();
    let mut b = Broker::new_with_cmd(dir.path(), &serde_json::Map::new(), worker_cmd()).unwrap();
    b.close();
}
