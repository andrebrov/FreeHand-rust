//! The browser interface's server kept running in the background, for the desktop app.
//!
//! Port of upstream `daemon.py`'s client side: `state_path`, `build_id`, `read_state`, `call`/`ping`, and
//! `ensure` (reuse a running server of this build, keep an older busy one, replace an older idle one, otherwise
//! spawn `freehand web --daemon` in its own session and wait for it to write `web.json`).
//!
//! `serve()` runs the server (`server::WebServer` on an ephemeral port), publishes `web.json`, ends itself
//! after `IDLE_S` idle, and on the way out stops every controller so each transcript is left closed and removes
//! its state file. `write_state_at`/`clear_state_at` are the state-file halves of it that tests exercise directly.
//! Seams mirror upstream tests monkeypatching `daemon._call`, `daemon.read_state` and `subprocess.Popen`:
//! `ensure_with` takes the home dir, build and version explicitly plus call/spawn closures, and `*_at`
//! variants root filesystem access at explicit homes so tests never touch the real one or mutate env.

use crate::config;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a spawned server may take to write `web.json` and answer a ping.
pub const START_TIMEOUT_S: f64 = 45.0;
/// How long to wait for a replaced idle server to stop answering.
pub const SHUTDOWN_WAIT_S: f64 = 10.0;
const CALL_TIMEOUT_S: f64 = 3.0;

/// A server with nothing running and no page open this long ends (`FREEHAND_WEB_IDLE_S`: for tests).
pub fn idle_s() -> f64 {
    match std::env::var("FREEHAND_WEB_IDLE_S") {
        Ok(raw) if !raw.is_empty() => raw.trim().parse().unwrap_or(600.0),
        _ => 600.0,
    }
}

/// What a call to the running server can fail with: an HTTP status, or anything else (unreachable,
/// truncated, unparseable). Upstream `ping` swallows both; `ensure` propagates HTTP statuses from the
/// shutdown call but treats transport failures as "already gone".
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CallError {
    #[error("HTTP {0}")]
    Http(u16),
    #[error("{0}")]
    Transport(String),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DaemonError {
    #[error("HTTP {0}")]
    Http(u16),
    #[error("{message}")]
    StartFailed { message: String },
    #[error("{0}")]
    Spawn(String),
}

impl From<CallError> for DaemonError {
    fn from(err: CallError) -> Self {
        match err {
            CallError::Http(status) => DaemonError::Http(status),
            CallError::Transport(message) => DaemonError::StartFailed { message },
        }
    }
}

pub fn state_path() -> PathBuf {
    state_path_at(&config::home())
}

pub fn state_path_at(home: &Path) -> PathBuf {
    home.join("web.json")
}

/// What this installation's code is: changes with any file of the package, unlike the version number.
pub fn build_id() -> String {
    if let Ok(build) = std::env::var("FREEHAND_WEB_BUILD") {
        if !build.is_empty() {
            return build;
        }
    }
    // The Rust equivalent of hashing the package (and the frozen binary): hash this build's executable.
    // `build_id_at` below is the direct port of upstream's tree hash, for a source tree.
    if let Ok(exe) = std::env::current_exe() {
        if let Ok(bytes) = std::fs::read(&exe) {
            return hex16(&bytes);
        }
    }
    build_id_at(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"))
}

fn hex16(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Upstream's hash over a tree: for each file (sorted, no `__pycache__`, no `.pyc`), its relative path
/// then its bytes; the first 16 hex chars of the SHA-256.
pub fn build_id_at(root: &Path) -> String {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.is_file() {
                    let excluded = path
                        .components()
                        .any(|part| part.as_os_str() == "__pycache__")
                        || path.extension().is_some_and(|ext| ext == "pyc");
                    if !excluded {
                        files.push(path);
                    }
                }
            }
        }
    }
    files.sort();
    let mut hasher = Sha256::new();
    for path in &files {
        if let Ok(relative) = path.strip_prefix(root) {
            hasher.update(relative.to_string_lossy().as_bytes());
        }
        if let Ok(bytes) = std::fs::read(path) {
            hasher.update(&bytes);
        }
    }
    hasher.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect()
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64().is_some_and(|n| n != 0) || n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

pub fn read_state() -> Option<Value> {
    read_state_at(&config::home())
}

pub fn read_state_at(home: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(state_path_at(home)).ok()?;
    let state: Value = serde_json::from_str(&text).ok()?;
    let valid = state.is_object()
        && state.get("url").is_some_and(json_truthy)
        && state.get("token").is_some_and(json_truthy);
    valid.then_some(state)
}

fn ensure_private_dir(home: &Path) -> std::io::Result<()> {
    if !home.exists() {
        std::fs::create_dir_all(home)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

/// Write the server's state file the way `serve()` does: private temp file in the home dir, fsync, atomic
/// replace, mode 0600 (it holds the token).
pub fn write_state_at(home: &Path, state: &Value) -> std::io::Result<PathBuf> {
    ensure_private_dir(home)?;
    let path = state_path_at(home);
    let tmp = home.join(format!(".web.json.{}.tmp", std::process::id()));
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(serde_json::to_string(state).unwrap_or_default().as_bytes())?;
        file.flush()?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, &path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(path)
}

/// Remove the state file, but only when it still names *pid* (a newer server may have replaced ours).
pub fn clear_state_at(home: &Path, pid: i64) -> bool {
    let mine = read_state_at(home)
        .and_then(|state| state.get("pid").and_then(Value::as_i64))
        .is_some_and(|state_pid| state_pid == pid);
    mine && std::fs::remove_file(state_path_at(home)).is_ok()
}

/// One call to the running server: GET when *body* is `None`, else POST JSON, bearer-authenticated.
pub fn call(state: &Value, path: &str, body: Option<&Value>, timeout: f64) -> Result<Value, CallError> {
    let url_text = state
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.contains(['\r', '\n']))
        .ok_or_else(|| CallError::Transport("state has no url".to_string()))?;
    let token = state
        .get("token")
        .and_then(Value::as_str)
        .filter(|token| !token.contains(['\r', '\n']))
        .ok_or_else(|| CallError::Transport("state has no token".to_string()))?;
    let base = url_text.split("/?").next().unwrap_or(url_text);
    let full = format!("{base}{path}");
    let url = url::Url::parse(&full).map_err(|err| CallError::Transport(err.to_string()))?;
    if url.scheme() != "http" {
        return Err(CallError::Transport(format!("non-http server url: {full}")));
    }
    let host = url.host_str().unwrap_or("").to_string();
    let port = url.port_or_known_default().unwrap_or(80);
    let timeout = Duration::from_secs_f64(timeout.max(0.0));
    let mut stream = TcpStream::connect((host.as_str(), port))
        .map_err(|err| CallError::Transport(err.to_string()))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let body_bytes: Vec<u8> = body.map(|body| serde_json::to_vec(body).unwrap_or_default()).unwrap_or_default();
    let method = if body.is_some() { "POST" } else { "GET" };
    let mut request = format!(
        "{method} {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nConnection: close\r\n",
        url.path()
    );
    if body.is_some() {
        request.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    request.push_str("\r\n");
    use std::io::Read as _;
    stream.write_all(request.as_bytes()).map_err(|err| CallError::Transport(err.to_string()))?;
    if body.is_some() {
        stream.write_all(&body_bytes).map_err(|err| CallError::Transport(err.to_string()))?;
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|err| CallError::Transport(err.to_string()))?;

    let head_end = find_double_crlf(&raw).ok_or_else(|| CallError::Transport("incomplete response".to_string()))?;
    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| CallError::Transport("unparseable response".to_string()))?;
    if !(200..300).contains(&status) {
        return Err(CallError::Http(status));
    }
    let mut payload = raw[head_end..].to_vec();
    if head.to_lowercase().contains("transfer-encoding: chunked") {
        payload = decode_chunked(&payload);
    }
    if payload.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&payload).map_err(|err| CallError::Transport(err.to_string()))
}

fn find_double_crlf(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|w| w == b"\r\n\r\n").map(|pos| pos + 4)
}

fn decode_chunked(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = payload;
    loop {
        let Some(end) = rest.windows(2).position(|w| w == b"\r\n") else { break };
        let Ok(size) = usize::from_str_radix(String::from_utf8_lossy(&rest[..end]).trim(), 16) else { break };
        rest = &rest[end + 2..];
        if size == 0 || rest.len() < size {
            break;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size..];
        if rest.starts_with(b"\r\n") {
            rest = &rest[2..];
        }
    }
    out
}

/// The running server's answer (its build, whether it works), or `None` when nothing answers there.
pub fn ping(state: &Value) -> Option<Value> {
    ping_with(state, |state, path, body, timeout| call(state, path, body, timeout))
}

pub fn ping_with<F>(state: &Value, call: F) -> Option<Value>
where
    F: Fn(&Value, &str, Option<&Value>, f64) -> Result<Value, CallError>,
{
    call(state, "/api/ping", None, CALL_TIMEOUT_S).ok()
}

fn spawn_background(cwd: &Path, home: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    let log_path = home.join("web.log");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let log = options.open(&log_path).map_err(|err| err.to_string())?;
    let log_err = log.try_clone().map_err(|err| err.to_string())?;
    let mut command = std::process::Command::new(exe);
    command
        .args(["web", "--daemon"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(log_err);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own session: it outlives the app (upstream `start_new_session=True`).
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    command.spawn().map(|_| ()).map_err(|err| err.to_string())
}

fn reused_result(state: &Value, version: Value, stale: bool) -> Value {
    let mut out = Map::new();
    out.insert("url".to_string(), state.get("url").cloned().unwrap_or(Value::Null));
    out.insert("version".to_string(), version);
    out.insert("reused".to_string(), Value::Bool(true));
    out.insert("stale".to_string(), Value::Bool(stale));
    Value::Object(out)
}

/// The address of a background server of this build, started when there is none.
/// `{"url", "version", "reused", "stale"}`: stale when an older build is kept because something is running in it.
pub fn ensure(cwd: &Path) -> Result<Value, DaemonError> {
    ensure_with(
        cwd,
        &config::home(),
        &build_id(),
        crate::VERSION,
        |state, path, body, timeout| call(state, path, body, timeout),
        |cwd, home| spawn_background(cwd, home),
        START_TIMEOUT_S,
        SHUTDOWN_WAIT_S,
    )
}

pub fn ensure_with<C, S>(
    cwd: &Path,
    home: &Path,
    build: &str,
    version: &str,
    call: C,
    spawn: S,
    start_timeout_s: f64,
    shutdown_wait_s: f64,
) -> Result<Value, DaemonError>
where
    C: Fn(&Value, &str, Option<&Value>, f64) -> Result<Value, CallError>,
    S: Fn(&Path, &Path) -> Result<(), String>,
{
    let state = read_state_at(home);
    let answer = state.as_ref().and_then(|state| ping_with(state, &call));
    if let (Some(state), Some(answer)) = (&state, &answer) {
        if answer.get("build").and_then(Value::as_str) == Some(build) {
            return Ok(reused_result(state, Value::String(version.to_string()), false));
        }
        if answer.get("busy").and_then(Value::as_bool) == Some(true) {
            return Ok(reused_result(state, answer.get("version").cloned().unwrap_or(Value::Null), true));
        }
        // Older servers can exit before the shutdown response finishes arriving.
        match call(state, "/api/shutdown", Some(&json!({})), CALL_TIMEOUT_S) {
            Ok(_) => {}
            Err(CallError::Http(409)) => {
                return Ok(reused_result(state, answer.get("version").cloned().unwrap_or(Value::Null), true));
            }
            Err(CallError::Http(status)) => return Err(DaemonError::Http(status)),
            Err(CallError::Transport(_)) => {}
        }
        let end = Instant::now() + Duration::from_secs_f64(shutdown_wait_s.max(0.0));
        while Instant::now() < end && ping_with(state, &call).is_some() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    ensure_private_dir(home).map_err(|err| DaemonError::Spawn(err.to_string()))?;
    let log_path = home.join("web.log");
    if let Ok(metadata) = std::fs::metadata(&log_path) {
        if metadata.len() > 5_000_000 {
            let _ = std::fs::rename(&log_path, home.join("web.log.1"));
        }
    }
    spawn(cwd, home).map_err(DaemonError::Spawn)?;

    let end = Instant::now() + Duration::from_secs_f64(start_timeout_s.max(0.0));
    while Instant::now() < end {
        if let Some(state) = read_state_at(home) {
            if state.get("build").and_then(Value::as_str) == Some(build) && ping_with(&state, &call).is_some() {
                let mut out = Map::new();
                out.insert("url".to_string(), state.get("url").cloned().unwrap_or(Value::Null));
                out.insert("version".to_string(), Value::String(version.to_string()));
                out.insert("reused".to_string(), Value::Bool(false));
                out.insert("stale".to_string(), Value::Bool(false));
                return Ok(Value::Object(out));
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let mut detail = String::new();
    if let Ok(text) = std::fs::read(&log_path) {
        let lossy = String::from_utf8_lossy(&text);
        let all: Vec<&str> = lossy.trim().lines().collect();
        let tail = &all[all.len().saturating_sub(5)..];
        if !tail.is_empty() {
            detail = format!(": {}", tail.join(" | "));
        }
    }
    Err(DaemonError::StartFailed {
        message: format!("the background server did not start; see {}{detail}", log_path.display()),
    })
}


/// Run as the background server: say where in `web.json` (readable by this account only), end when idle.
pub fn serve(cwd: &Path) -> std::io::Result<()> {
    use crate::server::{install_signal_shutdown, WebServer};
    let build = build_id();
    let server = WebServer::bind(cwd, 0)?;
    server.hub.set_build(build.clone());
    let pid = std::process::id();
    let state = json!({
        "url": server.address(),
        "token": server.hub.token,
        "pid": pid,
        "build": build,
        "version": crate::VERSION,
        "started": server.hub.started,
    });
    write_state_at(&config::home(), &state)?;

    install_signal_shutdown(server.shutdown_flag());
    let hub = server.hub.clone();
    let flag = server.shutdown_flag();
    let idle = idle_s();
    let watch_hub = hub.clone();
    let watch_flag = flag.clone();
    std::thread::spawn(move || {
        let nap = Duration::from_secs_f64((idle / 4.0).min(30.0).max(0.05));
        while !watch_flag.load(Ordering::SeqCst) {
            std::thread::sleep(nap);
            if watch_hub.idle_for() >= idle {
                watch_flag.store(true, Ordering::SeqCst);
                return;
            }
        }
    });
    server.hub.set_on_shutdown(Arc::new({
        let flag = server.shutdown_flag();
        move || flag.store(true, Ordering::SeqCst)
    }));

    server.serve();
    server.close();
    clear_state_at(&config::home(), pid as i64);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    fn test_state(url: &str, token: &str, build: &str, version: &str, busy: bool) -> Value {
        json!({
            "url": url, "token": token, "pid": 4242, "build": build, "version": version,
            "started": 1.0, "busy": busy
        })
    }

    fn write_home_state(home: &Path, state: &Value) {
        std::fs::create_dir_all(home).unwrap();
        std::fs::write(state_path_at(home), serde_json::to_string(state).unwrap()).unwrap();
    }

    struct Fake {
        home: PathBuf,
        stopped: Arc<AtomicBool>,
        shutdown_status: Option<u16>,
        truncated: bool,
        shutdown_calls: Arc<Mutex<usize>>,
    }

    impl Fake {
        fn call(&self, _state: &Value, path: &str, _body: Option<&Value>, _timeout: f64) -> Result<Value, CallError> {
            match path {
                "/api/ping" => {
                    let current = read_state_at(&self.home).ok_or_else(|| CallError::Transport("refused".into()))?;
                    if self.stopped.load(Ordering::SeqCst)
                        && current.get("build").and_then(Value::as_str) != Some("build-b")
                    {
                        return Err(CallError::Transport("refused".into()));
                    }
                    Ok(json!({
                        "build": current.get("build").cloned().unwrap_or(Value::Null),
                        "version": current.get("version").cloned().unwrap_or(Value::Null),
                        "busy": current.get("busy").cloned().unwrap_or_else(|| json!(false)),
                        "pid": current.get("pid").cloned().unwrap_or(Value::Null),
                    }))
                }
                "/api/shutdown" => {
                    *self.shutdown_calls.lock().unwrap() += 1;
                    if let Some(status) = self.shutdown_status {
                        return Err(CallError::Http(status));
                    }
                    self.stopped.store(true, Ordering::SeqCst);
                    if self.truncated {
                        Err(CallError::Transport("incomplete read".into()))
                    } else {
                        Ok(json!({"ok": true}))
                    }
                }
                _ => Err(CallError::Transport(format!("unexpected {path}"))),
            }
        }
    }

    fn spawn_new_build(home: PathBuf, stopped: Arc<AtomicBool>, spawned: Arc<AtomicBool>) -> impl Fn(&Path, &Path) -> Result<(), String> {
        move |_cwd, _home| {
            spawned.store(true, Ordering::SeqCst);
            stopped.store(false, Ordering::SeqCst);
            write_home_state(
                &home,
                &test_state("http://127.0.0.1:2/?token=new", "new", "build-b", "0.2", false),
            );
            Ok(())
        }
    }

    #[test]
    fn a_background_server_is_started_reused_and_replaced_by_a_newer_build() {
        for truncated in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let home_path = home.path().to_path_buf();
            let cwd = tempfile::tempdir().unwrap();
            let stopped = Arc::new(AtomicBool::new(false));
            let spawned = Arc::new(AtomicBool::new(false));
            let shutdown_calls = Arc::new(Mutex::new(0usize));
            let fake = Fake {
                home: home_path.clone(),
                stopped: Arc::clone(&stopped),
                shutdown_status: None,
                truncated,
                shutdown_calls: Arc::clone(&shutdown_calls),
            };
            let spawn = spawn_new_build(home_path.clone(), Arc::clone(&stopped), Arc::clone(&spawned));

            // Started: no state yet, spawn writes one, ping answers build-a.
            let first_call = {
                let fake = Fake {
                    home: home_path.clone(),
                    stopped: Arc::clone(&stopped),
                    shutdown_status: None,
                    truncated,
                    shutdown_calls: Arc::clone(&shutdown_calls),
                };
                move |state: &Value, path: &str, body: Option<&Value>, timeout: f64| fake.call(state, path, body, timeout)
            };
            let first_spawn = {
                let home_path = home_path.clone();
                move |cwd: &Path, home_dir: &Path| {
                    spawned.store(true, Ordering::SeqCst);
                    write_home_state(
                        &home_path,
                        &test_state("http://127.0.0.1:1/?token=t1", "t1", "build-a", "0.1", false),
                    );
                    let _ = (cwd, home_dir);
                    Ok(())
                }
            };
            let first = ensure_with(cwd.path(), &home_path, "build-a", "0.1", &first_call, &first_spawn, 2.0, 2.0).unwrap();
            assert_eq!(first.get("reused"), Some(&json!(false)));
            assert_eq!(read_state_at(&home_path).unwrap().get("build"), Some(&json!("build-a")));

            // Reused: the app opened again, same server.
            let again = ensure_with(cwd.path(), &home_path, "build-a", "0.1", &first_call, &first_spawn, 2.0, 2.0).unwrap();
            assert_eq!(again, json!({"url": "http://127.0.0.1:1/?token=t1", "version": "0.1", "reused": true, "stale": false}));
            assert_eq!(ping_with(&read_state_at(&home_path).unwrap(), &first_call).unwrap().get("busy"), Some(&json!(false)));

            // Replaced: an update while idle (with the shutdown response possibly truncated).
            let before = *shutdown_calls.lock().unwrap();
            let second = ensure_with(cwd.path(), &home_path, "build-b", "0.2", |s, p, b, t| fake.call(s, p, b, t), &spawn, 2.0, 2.0).unwrap();
            assert_eq!(second.get("reused"), Some(&json!(false)), "truncated={truncated}");
            assert_ne!(second.get("url"), first.get("url"));
            assert!(*shutdown_calls.lock().unwrap() > before);
            assert_eq!(read_state_at(&home_path).unwrap().get("build"), Some(&json!("build-b")));
        }
    }

    #[test]
    fn an_out_of_date_server_that_is_working_is_kept() {
        let home = tempfile::tempdir().unwrap();
        write_home_state(home.path(), &test_state("http://127.0.0.1:1/?token=t", "t", "old", "0.1", true));
        let spawn_called = Arc::new(AtomicBool::new(false));
        let result = ensure_with(
            Path::new("."),
            home.path(),
            "build-new",
            "0.2",
            |_state, path, _body, _timeout| {
                assert_eq!(path, "/api/ping");
                Ok(json!({"build": "old", "busy": true, "version": "0.1"}))
            },
            |_cwd, _home| {
                spawn_called.store(true, Ordering::SeqCst);
                Ok(())
            },
            1.0,
            1.0,
        )
        .unwrap();
        assert_eq!(
            result,
            json!({"url": "http://127.0.0.1:1/?token=t", "version": "0.1", "reused": true, "stale": true})
        );
        assert!(!spawn_called.load(Ordering::SeqCst));
    }

    #[test]
    fn a_refused_shutdown_never_starts_a_second_server() {
        for status in [409u16, 403, 500] {
            let home = tempfile::tempdir().unwrap();
            write_home_state(home.path(), &test_state("http://127.0.0.1:1/?token=t", "t", "old", "0.1", false));
            let spawn_called = Arc::new(AtomicBool::new(false));
            let spawn_flag = Arc::clone(&spawn_called);
            let result = ensure_with(
                Path::new("."),
                home.path(),
                "build-new",
                "0.2",
                |_state, path, _body, _timeout| {
                    if path == "/api/ping" {
                        Ok(json!({"build": "old", "busy": false, "version": "0.1"}))
                    } else {
                        assert_eq!(path, "/api/shutdown");
                        Err(CallError::Http(status))
                    }
                },
                move |_cwd, _home| {
                    spawn_flag.store(true, Ordering::SeqCst);
                    Ok(())
                },
                1.0,
                1.0,
            );
            if status == 409 {
                assert_eq!(
                    result.unwrap(),
                    json!({"url": "http://127.0.0.1:1/?token=t", "version": "0.1", "reused": true, "stale": true})
                );
            } else {
                assert_eq!(result, Err(DaemonError::Http(status)));
            }
            assert!(!spawn_called.load(Ordering::SeqCst), "status {status}");
        }
    }

    #[test]
    fn ping_treats_any_failure_as_unavailable() {
        assert_eq!(ping_with(&json!({}), |_s, _p, _b, _t| Err(CallError::Transport("incomplete read".into()))), None);
        let dead = test_state("http://127.0.0.1:1/?token=t", "t", "b", "0.1", false);
        assert_eq!(ping(&dead), None);
    }

    #[test]
    fn state_file_is_private_replaced_and_only_cleared_by_its_owner() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(read_state_at(home.path()), None);
        std::fs::write(state_path_at(home.path()), "not json").unwrap();
        assert_eq!(read_state_at(home.path()), None);
        std::fs::write(state_path_at(home.path()), serde_json::json!({"url": "http://x"}).to_string()).unwrap();
        assert_eq!(read_state_at(home.path()), None);

        let state = test_state("http://127.0.0.1:9/?token=t", "t", "b", "0.1", false);
        let path = write_state_at(home.path(), &state).unwrap();
        assert_eq!(read_state_at(home.path()), Some(state));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(!clear_state_at(home.path(), 9999));
        assert!(path.exists());
        assert!(clear_state_at(home.path(), 4242));
        assert!(!path.exists());
    }

    #[test]
    fn build_id_at_hashes_the_tree_and_skips_caches() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("b.txt"), b"two").unwrap();
        std::fs::create_dir_all(root.path().join("sub")).unwrap();
        std::fs::write(root.path().join("sub").join("a.txt"), b"one").unwrap();
        std::fs::create_dir_all(root.path().join("__pycache__")).unwrap();
        std::fs::write(root.path().join("__pycache__").join("junk.txt"), b"junk").unwrap();
        std::fs::write(root.path().join("stale.pyc"), b"junk").unwrap();
        let id = build_id_at(root.path());
        assert_eq!(id.len(), 16);
        assert_eq!(build_id_at(root.path()), id);
        std::fs::write(root.path().join("sub").join("a.txt"), b"changed").unwrap();
        assert_ne!(build_id_at(root.path()), id);
    }

    #[test]
    fn call_speaks_http_to_the_running_server() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&requests);
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = stream.read(&mut chunk).unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&raw).into_owned();
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let want = text
                            .lines()
                            .find_map(|line| line.strip_prefix("Content-Length: "))
                            .and_then(|value| value.parse::<usize>().ok())
                            .unwrap_or(0);
                        if text.len() >= head_end + 4 + want {
                            break;
                        }
                    }
                }
                seen.lock().unwrap().push(String::from_utf8_lossy(&raw).into_owned());
                let body = r#"{"build":"b1","busy":false,"ok":true}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        let state = test_state(&format!("http://127.0.0.1:{port}/?token=sekret"), "sekret", "b1", "0.1", false);
        let answer = call(&state, "/api/ping", None, 5.0).unwrap();
        assert_eq!(answer.get("build"), Some(&json!("b1")));
        assert_eq!(answer.get("busy"), Some(&json!(false)));
        let stopped = call(&state, "/api/shutdown", Some(&json!({})), 5.0).unwrap();
        assert_eq!(stopped.get("ok"), Some(&json!(true)));
        server.join().unwrap();

        let requests = requests.lock().unwrap();
        assert!(requests[0].starts_with("GET /api/ping HTTP/1.1"), "{}", requests[0]);
        assert!(requests[0].contains("Authorization: Bearer sekret"), "{}", requests[0]);
        assert!(requests[1].starts_with("POST /api/shutdown HTTP/1.1"), "{}", requests[1]);
        assert!(requests[1].ends_with("{}"), "{}", requests[1]);
    }
}
