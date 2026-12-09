//! The web server on an ephemeral port: auth (token redirect, cookie, bearer, foreign Host), the embedded
//! page, the JSON API, one SSE stream, and the daemon's serve/shutdown round trip.

use freehand::daemon;
use freehand::server::WebServer;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::tempdir;

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn read_response(reader: &mut BufReader<TcpStream>) -> Response {
    let mut status_line = String::new();
    reader.read_line(&mut status_line).unwrap();
    let status: u16 = status_line.split_whitespace().nth(1).unwrap().parse().unwrap();
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    let len: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).unwrap();
    Response { status, headers, body }
}

fn request(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Response {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let mut head = format!("{method} {path} HTTP/1.1\r\n");
    if !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("host")) {
        head.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    head.push_str("Connection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(bytes) = body {
        head.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    if let Some(bytes) = body {
        stream.write_all(bytes).unwrap();
    }
    let mut reader = BufReader::new(stream);
    read_response(&mut reader)
}

fn json_body(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

/// Both tests mutate process env (`FREEHAND_HOME`/`SHELL`) for the in-process server; serialize them.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_env() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn ephemeral_server_auth_static_api_sse_and_daemon_round_trip() {
    let _env_guard = lock_env();
    let home = tempdir().unwrap();
    std::env::set_var("FREEHAND_HOME", home.path().join("home"));
    let project = tempdir().unwrap();
    let project_path = project.path().to_path_buf();

    let server = Arc::new(WebServer::bind(&project_path, 0).unwrap());
    assert_ne!(server.port(), 0, "port 0 must become a real ephemeral port");
    let port = server.port();
    let token = server.hub.token.clone();
    let bearer = format!("Bearer {token}");
    let handle = server.clone().spawn();

    // No sign-in carried: refused, whatever the route.
    let refused = request(port, "GET", "/api/ping", &[], None);
    assert_eq!(refused.status, 403);
    assert!(refused.text().contains("carries no sign-in"));

    // A foreign Host (DNS rebinding) is refused even with the token.
    let foreign = request(port, "GET", "/api/ping", &[("Authorization", &bearer), ("Host", "evil.example.com")], None);
    assert_eq!(foreign.status, 403);

    // The printed address trades its token for a cookie and a clean URL.
    let redirect = request(port, "GET", &format!("/?token={token}"), &[], None);
    assert_eq!(redirect.status, 303);
    assert_eq!(redirect.header("location"), Some("/"));
    let cookie = redirect.header("set-cookie").unwrap().to_string();
    assert!(cookie.starts_with(&format!("freehand_token_{port}={token}")), "{cookie}");
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"), "{cookie}");
    let cookie_pair = cookie.split(';').next().unwrap().to_string();

    // Bearer and cookie both sign in; ping answers this build.
    let ping = request(port, "GET", "/api/ping", &[("Authorization", &bearer)], None);
    assert_eq!(ping.status, 200);
    assert_eq!(ping.json().get("version"), Some(&json!(freehand::VERSION)));
    assert_eq!(ping.json().get("pid"), Some(&json!(std::process::id())));
    let ping_cookie = request(port, "GET", "/api/ping", &[("Cookie", &cookie_pair)], None);
    assert_eq!(ping_cookie.status, 200);

    // The embedded page, with its CSP.
    let page = request(port, "GET", "/", &[("Authorization", &bearer)], None);
    assert_eq!(page.status, 200);
    assert!(page.text().contains("<html"), "the page itself is served");
    assert!(page.header("content-security-policy").is_some_and(|csp| csp.contains("frame-ancestors 'none'")));

    // A changing request must be JSON from this page.
    let plain = json!({"key": "show_thinking", "value": "off"});
    let refused_post = request(
        port,
        "POST",
        "/api/settings",
        &[("Authorization", &bearer), ("Content-Type", "text/plain")],
        Some(&json_body(&plain)),
    );
    assert_eq!(refused_post.status, 403);

    let bogus = json!({"key": "show_thinking", "value": "bogus"});
    let bad = request(port, "POST", "/api/settings", &[("Authorization", &bearer), ("Content-Type", "application/json")], Some(&json_body(&bogus)));
    assert_eq!(bad.status, 400);

    let good = json!({"key": "show_thinking", "value": "titles"});
    let saved = request(port, "POST", "/api/settings", &[("Authorization", &bearer), ("Content-Type", "application/json")], Some(&json_body(&good)));
    assert_eq!(saved.status, 200);
    let reset = json!({"key": "show_thinking", "value": null});
    let cleared = request(port, "POST", "/api/settings", &[("Authorization", &bearer), ("Content-Type", "application/json")], Some(&json_body(&reset)));
    assert_eq!(cleared.status, 200);

    // Foreground servers have no shutdown hook (only the background daemon's server does).
    let no_hook = request(port, "POST", "/api/shutdown", &[("Authorization", &bearer), ("Content-Type", "application/json")], Some(b"{}"));
    assert_eq!(no_hook.status, 404);

    // Trust the folder, create a session, read it back.
    let trust = json!({"cwd": project_path.display().to_string(), "trusted": true});
    let trusted = request(port, "POST", "/api/trust", &[("Authorization", &bearer), ("Content-Type", "application/json")], Some(&json_body(&trust)));
    assert_eq!(trusted.status, 200);
    let create = json!({"cwd": project_path.display().to_string()});
    let created = request(port, "POST", "/api/sessions", &[("Authorization", &bearer), ("Content-Type", "application/json")], Some(&json_body(&create)));
    assert_eq!(created.status, 200, "{}", created.text());
    let sid = created.json().get("id").unwrap().as_str().unwrap().to_string();

    let detail = request(port, "GET", &format!("/api/sessions/{sid}"), &[("Authorization", &bearer)], None);
    assert_eq!(detail.status, 200);
    assert_eq!(detail.json().get("state").and_then(|s| s.get("id")).and_then(Value::as_str), Some(sid.as_str()));
    assert!(detail.json().get("history").is_some_and(Value::is_array));

    // SSE: headers, then a hello carrying the state.
    {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        stream
            .write_all(format!("GET /api/sessions/{sid}/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: {bearer}\r\nConnection: close\r\n\r\n").as_bytes())
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut head = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            head.push_str(&line);
            if line.trim().is_empty() {
                break;
            }
        }
        assert!(head.contains("200"), "{head}");
        assert!(head.to_lowercase().contains("text/event-stream"), "{head}");
        let mut id_line = String::new();
        reader.read_line(&mut id_line).unwrap();
        let mut data_line = String::new();
        reader.read_line(&mut data_line).unwrap();
        assert!(id_line.starts_with("id: "), "{id_line}");
        assert!(data_line.contains("\"hello\""), "{data_line}");
        assert!(data_line.contains("\"resumed\":false"), "{data_line}");
        // Drop the stream: the server's next write fails and its thread ends.
    }

    // Flag validation, workbench UI state, unknown routes.
    let pin = json!({"name": "pinned", "on": true});
    let pinned = request(port, "POST", &format!("/api/sessions/{sid}/flag"), &[("Authorization", &bearer), ("Content-Type", "application/json")], Some(&json_body(&pin)));
    assert_eq!(pinned.status, 200);
    let bad_flag = json!({"name": "bogus", "on": true});
    let refused_flag = request(port, "POST", &format!("/api/sessions/{sid}/flag"), &[("Authorization", &bearer), ("Content-Type", "application/json")], Some(&json_body(&bad_flag)));
    assert_eq!(refused_flag.status, 400);

    let patch = json!({"client": "test", "seq": 1, "changes": {"freehand.probe": {"x": 1}}});
    let stored = request(port, "POST", "/api/workbench/state", &[("Authorization", &bearer), ("Content-Type", "application/json")], Some(&json_body(&patch)));
    assert_eq!(stored.status, 200, "{}", stored.text());
    let bootstrap = request(port, "GET", "/api/workbench/bootstrap.js", &[("Authorization", &bearer)], None);
    assert_eq!(bootstrap.status, 200);
    assert!(bootstrap.text().contains("window.freehandSavedState="), "{}", bootstrap.text());
    assert!(bootstrap.text().contains("freehand.probe"), "{}", bootstrap.text());

    let missing = request(port, "GET", "/api/nope", &[("Authorization", &bearer)], None);
    assert_eq!(missing.status, 404);

    // Delete to Trash, then stop the foreground server.
    let deleted = request(port, "POST", &format!("/api/sessions/{sid}/delete"), &[("Authorization", &bearer), ("Content-Type", "application/json")], Some(b"{}"));
    assert_eq!(deleted.status, 200);
    server.shutdown();
    handle.join().unwrap();
    server.close();

    // The daemon's serve(): publishes web.json, answers ping, stops on /api/shutdown and cleans up.
    let daemon_home = home.path().join("home");
    let daemon_thread = std::thread::spawn({
        let cwd = project_path.clone();
        move || daemon::serve(&cwd)
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    let state = loop {
        if let Some(state) = daemon::read_state_at(&daemon_home) {
            break state;
        }
        assert!(Instant::now() < deadline, "the daemon never published web.json");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(state.get("build").and_then(Value::as_str), Some(daemon::build_id().as_str()));
    assert_eq!(state.get("pid").and_then(Value::as_i64), Some(i64::from(std::process::id())));
    let answer = daemon::ping(&state).expect("the daemon answers ping");
    assert_eq!(answer.get("build"), Some(&json!(daemon::build_id())));
    let stopped = daemon::call(&state, "/api/shutdown", Some(&json!({})), 5.0).expect("shutdown is accepted");
    assert_eq!(stopped.get("ok"), Some(&json!(true)));
    daemon_thread.join().unwrap().unwrap();
    assert_eq!(daemon::read_state_at(&daemon_home), None, "serve removes its state file on the way out");
}

#[test]
fn workbench_terminal_round_trip() {
    let _env_guard = lock_env();
    let home = tempdir().unwrap();
    std::env::set_var("FREEHAND_HOME", home.path().join("home"));
    std::env::set_var("FREEHAND_TERMINAL_CHILD", env!("CARGO_BIN_EXE_terminal_child"));
    std::env::set_var("SHELL", "/bin/sh");
    let project = tempdir().unwrap();
    let project_path = project.path().to_path_buf();

    let server = Arc::new(WebServer::bind(&project_path, 0).unwrap());
    let port = server.port();
    let bearer = format!("Bearer {}", server.hub.token);
    let handle = server.clone().spawn();
    let post = |path: &str, body: &Value| {
        request(port, "POST", path, &[("Authorization", &bearer), ("Content-Type", "application/json")], Some(&json_body(body)))
    };

    let trust = json!({"cwd": project_path.display().to_string(), "trusted": true});
    assert_eq!(post("/api/trust", &trust).status, 200);
    let created = post("/api/sessions", &json!({"cwd": project_path.display().to_string()}));
    assert_eq!(created.status, 200, "{}", created.text());
    let sid = created.json().get("id").unwrap().as_str().unwrap().to_string();

    // Start a terminal in the session's folder.
    let started = post("/api/workbench/terminal", &json!({"session": sid, "action": "start", "name": "build"}));
    assert_eq!(started.status, 200, "{}", started.text());
    let tid = started.json().get("id").unwrap().as_str().unwrap().to_string();
    assert_eq!(started.json().get("name"), Some(&json!("build")));
    assert_eq!(started.json().get("owner"), Some(&json!(sid.as_str())));
    assert_eq!(started.json().get("exit"), Some(&Value::Null));

    // Unknown terminal id is a 404 in upstream's words.
    let bogus = post("/api/workbench/terminal", &json!({"session": sid, "action": "input", "id": "nope", "text": "x"}));
    assert_eq!(bogus.status, 404, "{}", bogus.text());
    assert!(bogus.text().contains("No such terminal in this session."), "{}", bogus.text());

    // Type into it; the echo comes back through the terminals list.
    let input = post(
        "/api/workbench/terminal",
        &json!({"session": sid, "action": "input", "id": tid, "text": "echo wb-$((20+22))\r"}),
    );
    assert_eq!(input.status, 200, "{}", input.text());
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let listed = request(port, "GET", &format!("/api/workbench/terminals?session={sid}"), &[("Authorization", &bearer)], None);
        assert_eq!(listed.status, 200, "{}", listed.text());
        let items = listed.json().get("items").unwrap().as_array().unwrap().clone();
        assert_eq!(items.len(), 1);
        if items[0]["output"].as_str().unwrap_or("").contains("wb-42") {
            break;
        }
        assert!(Instant::now() < deadline, "terminal output never arrived: {items:?}");
        std::thread::sleep(Duration::from_millis(50));
    }

    // A running terminal blocks deleting the conversation (upstream's 409).
    let blocked = post(&format!("/api/sessions/{sid}/delete"), &json!({}));
    assert_eq!(blocked.status, 409, "{}", blocked.text());
    assert!(blocked.text().contains("Close this conversation's integrated terminals"), "{}", blocked.text());

    let resized = post("/api/workbench/terminal", &json!({"session": sid, "action": "resize", "id": tid, "rows": 12, "cols": 48}));
    assert_eq!(resized.status, 200);

    let closed = post("/api/workbench/terminal", &json!({"session": sid, "action": "close", "id": tid}));
    assert_eq!(closed.status, 200, "{}", closed.text());
    let listed = request(port, "GET", &format!("/api/workbench/terminals?session={sid}"), &[("Authorization", &bearer)], None);
    assert_eq!(listed.json().get("items").and_then(Value::as_array).map(Vec::len), Some(0));

    // An exited shell stays listed with its exit code and no longer blocks the delete.
    let started = post("/api/workbench/terminal", &json!({"session": sid, "action": "start"}));
    assert_eq!(started.status, 200, "{}", started.text());
    let tid2 = started.json().get("id").unwrap().as_str().unwrap().to_string();
    assert_eq!(
        post("/api/workbench/terminal", &json!({"session": sid, "action": "input", "id": tid2, "text": "exit 3\r"})).status,
        200
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let listed = request(port, "GET", &format!("/api/workbench/terminals?session={sid}&id={tid2}"), &[("Authorization", &bearer)], None);
        let items = listed.json().get("items").unwrap().as_array().unwrap().clone();
        assert_eq!(items.len(), 1);
        if items[0].get("exit").is_some_and(|e| !e.is_null()) {
            assert_eq!(items[0]["exit"], 3);
            break;
        }
        assert!(Instant::now() < deadline, "terminal never exited: {items:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let deleted = post(&format!("/api/sessions/{sid}/delete"), &json!({}));
    assert_eq!(deleted.status, 200, "{}", deleted.text());

    server.shutdown();
    handle.join().unwrap();
    server.close();
}
