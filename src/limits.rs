//! How much of a plan is left, for the services that can say.
//!
//! Port of upstream `limits.py`. One reader per service, keyed by the row ID of `Hub.credentials()`; a reader
//! returns the same shape whatever is behind it, so the page draws every service the same way:
//!
//! ```json
//! {"state": "ok", "plan": "plus", "source": "Codex CLI",
//!  "windows": [{"id": "primary", "minutes": 300, "used_percent": 4.0, "resets_at": 1796487151}]}
//! ```
//!
//! or a state that says why there is nothing: "missing" (the program that knows is not installed),
//! "signed_out" or "error", each with a `detail` the page can show. Nothing is estimated: a service without a
//! reader has no row. ChatGPT's limits are asked of the Codex CLI's app server
//! (`account/rateLimits/read`), exactly as upstream.
//!
//! Seams mirror upstream tests monkeypatching `find_codex`/`find_npm`/`_rpc`/`subprocess.run` and mutating
//! `PATH`: `find_*_with` take an explicit PATH (and home), `chatgpt_with`/`install_codex_with` take
//! find/run closures, and `LimitsCache` is an explicit instance of the module cache so tests never touch the
//! global cache, the real PATH, or the environment.

use crate::auth;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const CODEX_TIMEOUT_S: f64 = 15.0;
pub const INSTALL_TIMEOUT_S: f64 = 300.0;
pub const CACHE_S: f64 = 60.0; // the page may be opened often; the service is asked at most this often
pub const CODEX_INSTALL: &str = "npm install -g @openai/codex";
pub const CODEX_LOGIN: &str = "codex login";

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else { return false };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn which_in(name: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn node_dir(path_var: Option<&OsStr>) -> Option<PathBuf> {
    let node = which_in("node", path_var)?;
    let resolved = std::fs::canonicalize(&node).unwrap_or(node);
    resolved.parent().map(Path::to_path_buf)
}

/// The Codex CLI: on PATH, or where npm puts global programs, which a server started from the desktop (with the
/// short PATH of a graphical session) would not find by PATH alone.
pub fn find_codex() -> Option<String> {
    let home = dirs::home_dir().unwrap_or_default();
    find_codex_with(std::env::var_os("PATH").as_deref(), &home)
}

pub fn find_codex_with(path_var: Option<&OsStr>, home: &Path) -> Option<String> {
    if let Some(found) = which_in("codex", path_var) {
        return Some(found.to_string_lossy().into_owned());
    }
    let mut places: Vec<PathBuf> = vec![
        home.join(".local").join("bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    if let Some(dir) = node_dir(path_var) {
        places.insert(0, dir);
    }
    for place in places {
        let candidate = place.join("codex");
        if is_executable_file(&candidate) {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

pub fn find_npm() -> Option<String> {
    find_npm_with(std::env::var_os("PATH").as_deref())
}

pub fn find_npm_with(path_var: Option<&OsStr>) -> Option<String> {
    if let Some(found) = which_in("npm", path_var) {
        return Some(found.to_string_lossy().into_owned());
    }
    let beside = node_dir(path_var).map(|dir| dir.join("npm"))?;
    is_executable_file(&beside).then(|| beside.to_string_lossy().into_owned())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Captured {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    Timeout,
    Os(String),
}

fn run_capture(program: &str, args: &[&str], timeout_s: f64) -> Result<Captured, RunError> {
    // Files, not pipes: a child writing a lot to a pipe nobody drains yet would deadlock (see hooks.rs).
    let mut stdout_file = tempfile::NamedTempFile::new().map_err(|err| RunError::Os(err.to_string()))?;
    let mut stderr_file = tempfile::NamedTempFile::new().map_err(|err| RunError::Os(err.to_string()))?;
    let stdout_handle = stdout_file.as_file().try_clone().map_err(|err| RunError::Os(err.to_string()))?;
    let stderr_handle = stderr_file.as_file().try_clone().map_err(|err| RunError::Os(err.to_string()))?;

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_handle))
        .stderr(Stdio::from(stderr_handle))
        .spawn()
        .map_err(|err| RunError::Os(err.to_string()))?;
    let start = Instant::now();
    let timeout = Duration::from_secs_f64(timeout_s.max(0.0));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(RunError::Timeout);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(RunError::Os(err.to_string())),
        }
    };
    let read_from_start = |file: &mut tempfile::NamedTempFile| -> String {
        let _ = file.flush();
        let _ = file.seek(SeekFrom::Start(0));
        let mut text = String::new();
        let _ = file.read_to_string(&mut text);
        text
    };
    Ok(Captured {
        code: status.code().unwrap_or(-1),
        stdout: read_from_start(&mut stdout_file),
        stderr: read_from_start(&mut stderr_file),
    })
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn install_tail(captured: &Captured) -> String {
    let source = if !captured.stderr.is_empty() {
        captured.stderr.as_str()
    } else {
        captured.stdout.as_str()
    };
    let lines: Vec<&str> = source.trim().lines().collect();
    let tail = &lines[lines.len().saturating_sub(6)..];
    truncate_chars(&tail.join("\n"), 600)
}

/// Install the Codex CLI with npm, as the person asked with the page's button. The command is fixed: nothing the
/// page sends becomes part of it.
pub fn install_codex() -> Value {
    install_codex_with(find_npm(), |npm| {
        run_capture(npm, &["install", "-g", "@openai/codex"], INSTALL_TIMEOUT_S)
    }, find_codex)
}

pub fn install_codex_with<F, G>(npm: Option<String>, run: F, find_after: G) -> Value
where
    F: FnOnce(&str) -> Result<Captured, RunError>,
    G: FnOnce() -> Option<String>,
{
    let Some(npm) = npm else {
        return json!({"ok": false, "detail": "npm was not found. Install Node.js first, then try again."});
    };
    let captured = match run(&npm) {
        Ok(captured) => captured,
        Err(RunError::Timeout) => {
            return json!({"ok": false, "detail": "The installation did not finish in time."});
        }
        Err(RunError::Os(err)) => {
            return json!({"ok": false, "detail": truncate_chars(&err, 300)});
        }
    };
    let tail = install_tail(&captured);
    json!({"ok": captured.code == 0 && find_after().is_some(), "detail": tail})
}

fn rpc_reply(reader: &mut BufReader<ChildStdout>, want: i64) -> Result<Value, String> {
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line).map_err(|err| err.to_string())?;
        if read == 0 {
            return Err("the app server closed before it answered".to_string());
        }
        let Ok(data) = serde_json::from_str::<Value>(&line) else { continue };
        let id_matches = data
            .get("id")
            .is_some_and(|id| id.as_i64() == Some(want) || id.as_u64() == Some(want as u64) && want >= 0 || id.as_f64() == Some(want as f64));
        if data.is_object() && id_matches {
            return Ok(data);
        }
    }
}

/// Run an app server over standard input and output (a JSON object a line) and return the reply to each call.
pub fn rpc(command: &[String], calls: &[(&str, Option<Value>)], timeout_s: f64) -> Result<Vec<Value>, String> {
    let Some((program, args)) = command.split_first() else {
        return Err("empty command".to_string());
    };
    let mut process = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| err.to_string())?;
    let mut stdin = process.stdin.take().ok_or_else(|| "no stdin".to_string())?;
    let stdout = process.stdout.take().ok_or_else(|| "no stdout".to_string())?;
    let child = Arc::new(Mutex::new(process));
    let done = Arc::new(AtomicBool::new(false));
    {
        let child = Arc::clone(&child);
        let done = Arc::clone(&done);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs_f64(timeout_s.max(0.0)));
            if !done.load(Ordering::SeqCst) {
                if let Ok(mut guard) = child.lock() {
                    // A server that never answers must not hold the request.
                    let _ = guard.kill();
                }
            }
        });
    }

    let result = (|| {
        let mut reader = BufReader::new(stdout);
        let mut send = |obj: &Value| -> Result<(), String> {
            writeln!(stdin, "{}", serde_json::to_string(obj).unwrap_or_default()).map_err(|err| err.to_string())?;
            stdin.flush().map_err(|err| err.to_string())
        };
        let mut initialize = Map::new();
        initialize.insert("id".to_string(), json!(0));
        initialize.insert("method".to_string(), json!("initialize"));
        let mut params = Map::new();
        params.insert("clientInfo".to_string(), json!({"name": "freehand", "title": "Freehand", "version": crate::VERSION}));
        initialize.insert("params".to_string(), Value::Object(params));
        send(&Value::Object(initialize))?;
        rpc_reply(&mut reader, 0)?;
        send(&json!({"method": "initialized"}))?;

        let mut out = Vec::new();
        for (n, (method, params)) in calls.iter().enumerate() {
            let mut message = Map::new();
            message.insert("id".to_string(), json!(n as i64 + 1));
            message.insert("method".to_string(), json!(*method));
            if let Some(params) = params {
                message.insert("params".to_string(), params.clone());
            }
            send(&Value::Object(message))?;
            out.push(rpc_reply(&mut reader, n as i64 + 1)?);
        }
        Ok(out)
    })();

    done.store(true, Ordering::SeqCst);
    if let Ok(mut guard) = child.lock() {
        let _ = guard.kill();
    }
    if let Ok(mut guard) = child.lock() {
        let _ = guard.wait();
    }
    result
}

fn python_number(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

pub fn codex_windows(snapshot: &Value) -> Vec<Value> {
    let mut windows = Vec::new();
    for key in ["primary", "secondary"] {
        let Some(window) = snapshot.get(key).filter(|window| window.is_object()) else { continue };
        let Some(used) = window.get("usedPercent").and_then(python_number) else { continue };
        let minutes = window
            .get("windowDurationMins")
            .and_then(python_number)
            .filter(|minutes| *minutes > 0.0)
            .map(|minutes| json!(minutes as i64));
        let resets_at = window
            .get("resetsAt")
            .and_then(python_number)
            .filter(|resets| *resets > 0.0)
            .map(|resets| json!(resets));
        let mut out = Map::new();
        out.insert("id".to_string(), json!(key));
        out.insert("used_percent".to_string(), json!(used.clamp(0.0, 100.0)));
        out.insert("minutes".to_string(), minutes.unwrap_or(Value::Null));
        out.insert("resets_at".to_string(), resets_at.unwrap_or(Value::Null));
        windows.push(Value::Object(out));
    }
    windows
}

fn py_str_or_empty(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Number(n)) if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) => String::new(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn base_row() -> Map<String, Value> {
    let mut out = Map::new();
    // "service" is the name ui.service_text gives a session on this plan: how the page pairs the two.
    out.insert("source".to_string(), json!("Codex CLI"));
    out.insert("manage".to_string(), json!(auth::USAGE_URL));
    out.insert("service".to_string(), json!("ChatGPT plan"));
    Value::Object(out).as_object().unwrap().clone()
}

/// The ChatGPT plan's limits as the Codex CLI reports them.
pub fn chatgpt() -> Value {
    chatgpt_with(find_codex, find_npm, |command, calls, timeout| rpc(command, calls, timeout))
}

pub fn chatgpt_with<C, N, R>(find_codex: C, find_npm: N, rpc: R) -> Value
where
    C: FnOnce() -> Option<String>,
    N: FnOnce() -> Option<String>,
    R: FnOnce(&[String], &[(&str, Option<Value>)], f64) -> Result<Vec<Value>, String>,
{
    let mut out = base_row();
    let Some(codex) = find_codex() else {
        out.insert("state".to_string(), json!("missing"));
        out.insert("install".to_string(), json!(CODEX_INSTALL));
        out.insert("login".to_string(), json!(CODEX_LOGIN));
        out.insert("can_install".to_string(), json!(find_npm().is_some()));
        return Value::Object(out);
    };
    let calls: [(&str, Option<Value>); 2] = [
        ("account/read", Some(json!({"refreshToken": true}))),
        ("account/rateLimits/read", None),
    ];
    let replies = match rpc(&[codex, "app-server".to_string()], &calls, CODEX_TIMEOUT_S) {
        Ok(mut replies) if replies.len() >= 2 => std::mem::take(&mut replies),
        Ok(_) => {
            out.insert("state".to_string(), json!("error"));
            out.insert("detail".to_string(), json!("the app server closed before it answered"));
            return Value::Object(out);
        }
        Err(err) => {
            out.insert("state".to_string(), json!("error"));
            out.insert("detail".to_string(), json!(truncate_chars(&err, 200)));
            return Value::Object(out);
        }
    };
    // account/read first: it refreshes a token that has expired since Codex was last used. Its reply is
    // consumed for that side effect; only the rate-limits reply decides the row.
    let limits = &replies[1];
    if limits.get("error").is_some() {
        let message = limits
            .get("error")
            .and_then(Value::as_object)
            .map(|error| py_str_or_empty(error.get("message")))
            .unwrap_or_default();
        let lowered = message.to_lowercase();
        let signed_out = ["401", "unauthorized", "not logged in", "auth"].iter().any(|word| lowered.contains(word));
        out.insert("state".to_string(), json!(if signed_out { "signed_out" } else { "error" }));
        out.insert("login".to_string(), json!(CODEX_LOGIN));
        let first_line = message.lines().next().unwrap_or("").to_string();
        out.insert("detail".to_string(), json!(truncate_chars(&first_line, 200)));
        return Value::Object(out);
    }
    let empty = Map::new();
    let result = limits.get("result").filter(|result| json_truthy(result)).and_then(Value::as_object).unwrap_or(&empty);
    let by_limit = result.get("rateLimitsByLimitId").filter(|value| json_truthy(value));
    let snapshot = by_limit
        .and_then(|by_limit| by_limit.get("codex"))
        .filter(|snapshot| json_truthy(snapshot))
        .or_else(|| result.get("rateLimits").filter(|snapshot| json_truthy(snapshot)))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let windows = codex_windows(&snapshot);
    if windows.is_empty() {
        out.insert("state".to_string(), json!("error"));
        out.insert("detail".to_string(), json!("Codex returned no limits for this account."));
        return Value::Object(out);
    }
    out.insert("state".to_string(), json!("ok"));
    out.insert("plan".to_string(), json!(py_str_or_empty(snapshot.get("planType"))));
    out.insert("windows".to_string(), Value::Array(windows));
    Value::Object(out)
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

/// The reader/instal­ler registry: only ChatGPT has one, so every other service has no row.
pub fn has_reader(service: &str) -> bool {
    service == "chatgpt"
}

#[derive(Default)]
pub struct LimitsCache {
    inner: Mutex<BTreeMap<String, (f64, Value)>>,
}

impl LimitsCache {
    pub const fn new() -> Self {
        Self { inner: Mutex::new(BTreeMap::new()) }
    }

    pub fn clear(&self, service: &str) {
        self.inner.lock().unwrap().remove(service);
    }

    /// The limits of one service, or `None` when nothing can report them. Cached for a minute unless *fresh*.
    pub fn read_with<F>(&self, service: &str, fresh: bool, now: f64, reader: F) -> Option<Value>
    where
        F: FnOnce() -> Value,
    {
        if !has_reader(service) {
            return None;
        }
        {
            let cache = self.inner.lock().unwrap();
            if let Some((checked_at, value)) = cache.get(service) {
                if !fresh && now - checked_at < CACHE_S {
                    return Some(value.clone());
                }
            }
        }
        let mut value = reader();
        if let Value::Object(map) = &mut value {
            map.insert("checked".to_string(), json!(now));
        }
        self.inner.lock().unwrap().insert(service.to_string(), (now, value.clone()));
        Some(value)
    }

    /// Install the program that reports *service*'s limits, then forget what was read before it was there.
    pub fn install_with<F>(&self, service: &str, installer: F) -> Value
    where
        F: FnOnce() -> Value,
    {
        if !has_reader(service) {
            return json!({"ok": false, "detail": "Nothing to install for this service."});
        }
        let result = installer();
        self.clear(service);
        result
    }
}

static CACHE: LimitsCache = LimitsCache::new();

pub fn read(service: &str, fresh: bool) -> Option<Value> {
    CACHE.read_with(service, fresh, crate::util::now(), chatgpt)
}

/// Install the program that reports *service*'s limits, then forget what was read before it was there.
pub fn install(service: &str) -> Value {
    CACHE.install_with(service, install_codex)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    const SNAPSHOT: &str = r#"{"limitId":"codex","planType":"plus","primary":{"usedPercent":4,"windowDurationMins":300,"resetsAt":1796487151},"secondary":{"usedPercent":41.5,"windowDurationMins":10080,"resetsAt":1797074431}}"#;

    fn limits_reply(extra: Value) -> Vec<Value> {
        vec![json!({"id": 1, "result": {}}), extra]
    }

    fn chatgpt_with_reply(reply: Value) -> Value {
        chatgpt_with(
            || Some("/fake/codex".to_string()),
            || None,
            move |_command, _calls, _timeout| Ok(limits_reply(reply.clone())),
        )
    }

    #[test]
    fn chatgpt_limits_come_from_the_codex_app_server() {
        let snapshot: Value = serde_json::from_str(SNAPSHOT).unwrap();
        let found = chatgpt_with_reply(json!({
            "id": 2,
            "result": {"rateLimits": {}, "rateLimitsByLimitId": {"codex": snapshot}}
        }));
        assert_eq!(found.get("state"), Some(&json!("ok")));
        assert_eq!(found.get("plan"), Some(&json!("plus")));
        assert_eq!(found.get("source"), Some(&json!("Codex CLI")));
        assert_eq!(found.get("service"), Some(&json!("ChatGPT plan")));
        assert_eq!(found.get("manage"), Some(&json!("https://chatgpt.com/settings/usage")));
        assert_eq!(
            found.get("windows"),
            Some(&json!([
                {"id": "primary", "used_percent": 4.0, "minutes": 300, "resets_at": 1796487151.0},
                {"id": "secondary", "used_percent": 41.5, "minutes": 10080, "resets_at": 1797074431.0},
            ]))
        );
    }

    #[test]
    fn chatgpt_limits_fall_back_to_rate_limits_and_clamp_windows() {
        let found = chatgpt_with_reply(json!({
            "id": 2,
            "result": {"rateLimits": {"planType": 0, "primary": {"usedPercent": 140, "windowDurationMins": 0, "resetsAt": -1},
                                      "secondary": {"usedPercent": "lots"}}}
        }));
        assert_eq!(found.get("state"), Some(&json!("ok")));
        assert_eq!(found.get("plan"), Some(&json!("")));
        assert_eq!(
            found.get("windows"),
            Some(&json!([{"id": "primary", "used_percent": 100.0, "minutes": null, "resets_at": null}]))
        );
    }

    #[test]
    fn an_expired_codex_sign_in_asks_for_a_login() {
        let found = chatgpt_with_reply(json!({
            "id": 2,
            "error": {"code": -32603, "message": "failed to fetch codex rate limits: 401 Unauthorized; body=..."}
        }));
        assert_eq!(found.get("state"), Some(&json!("signed_out")));
        assert_eq!(found.get("login"), Some(&json!("codex login")));
        assert!(found.get("windows").is_none());
        let other = chatgpt_with_reply(json!({"id": 2, "error": {"message": "boom\nsecond line"}}));
        assert_eq!(other.get("state"), Some(&json!("error")));
        assert_eq!(other.get("detail"), Some(&json!("boom")));
    }

    #[test]
    fn without_codex_the_row_says_how_to_get_it() {
        let missing = chatgpt_with(|| None, || Some("/fake/npm".to_string()), |_c, _calls, _t| {
            panic!("rpc must not run without codex")
        });
        assert_eq!(missing.get("state"), Some(&json!("missing")));
        assert_eq!(missing.get("install"), Some(&json!("npm install -g @openai/codex")));
        assert_eq!(missing.get("can_install"), Some(&json!(true)));
        assert_eq!(missing.get("manage"), Some(&json!("https://chatgpt.com/settings/usage")));
        let no_npm = chatgpt_with(|| None, || None, |_c, _calls, _t| panic!("rpc must not run"));
        assert_eq!(no_npm.get("can_install"), Some(&json!(false)));
        let cache = LimitsCache::new();
        assert_eq!(cache.read_with("anthropic", true, 0.0, || panic!("no reader")), None);
    }

    #[test]
    fn rpc_errors_and_empty_limits_are_reported_not_invented() {
        let failed = chatgpt_with(|| Some("/fake/codex".to_string()), || None, |_c, _calls, _t| {
            Err("x".repeat(250))
        });
        assert_eq!(failed.get("state"), Some(&json!("error")));
        assert_eq!(failed.get("detail").and_then(Value::as_str).map(str::len), Some(200));
        let empty = chatgpt_with_reply(json!({"id": 2, "result": {"rateLimits": {}}}));
        assert_eq!(empty.get("detail"), Some(&json!("Codex returned no limits for this account.")));
    }

    #[test]
    fn read_caches_for_a_minute_unless_fresh() {
        let cache = LimitsCache::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let reader = {
            let calls = Arc::clone(&calls);
            move || {
                calls.fetch_add(1, AtomicOrdering::SeqCst);
                json!({"state": "missing"})
            }
        };
        let first = cache.read_with("chatgpt", false, 1000.0, reader).unwrap();
        assert_eq!(first.get("checked"), Some(&json!(1000.0)));
        let calls2 = Arc::clone(&calls);
        let again = cache
            .read_with("chatgpt", false, 1030.0, move || {
                calls2.fetch_add(1, AtomicOrdering::SeqCst);
                json!({"state": "error"})
            })
            .unwrap();
        assert_eq!(again, first);
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
        let calls3 = Arc::clone(&calls);
        let fresh = cache
            .read_with("chatgpt", true, 1030.0, move || {
                calls3.fetch_add(1, AtomicOrdering::SeqCst);
                json!({"state": "error"})
            })
            .unwrap();
        assert_eq!(fresh.get("state"), Some(&json!("error")));
        assert_eq!(fresh.get("checked"), Some(&json!(1030.0)));
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);
    }

    #[test]
    fn install_unknown_service_and_cache_invalidation() {
        let cache = LimitsCache::new();
        let unknown = cache.install_with("anthropic", || panic!("no installer"));
        assert_eq!(unknown, json!({"ok": false, "detail": "Nothing to install for this service."}));
        cache.read_with("chatgpt", false, 10.0, || json!({"state": "missing"})).unwrap();
        let installed = cache.install_with("chatgpt", || json!({"ok": true, "detail": ""}));
        assert_eq!(installed.get("ok"), Some(&json!(true)));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = Arc::clone(&calls);
        cache
            .read_with("chatgpt", false, 20.0, move || {
                calls2.fetch_add(1, AtomicOrdering::SeqCst);
                json!({"state": "ok"})
            })
            .unwrap();
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1, "install must forget the cached row");
    }

    #[test]
    fn install_codex_outcomes() {
        let no_npm = install_codex_with(None, |_npm| panic!("run must not happen"), || None);
        assert_eq!(no_npm.get("ok"), Some(&json!(false)));
        assert!(no_npm.get("detail").and_then(Value::as_str).unwrap().contains("npm was not found"));
        let timed_out = install_codex_with(
            Some("/fake/npm".to_string()),
            |_npm| Err(RunError::Timeout),
            || panic!("find must not happen"),
        );
        assert_eq!(timed_out.get("detail"), Some(&json!("The installation did not finish in time.")));
        let failed_run = install_codex_with(
            Some("/fake/npm".to_string()),
            |_npm| {
                Ok(Captured {
                    code: 3,
                    stdout: "out".to_string(),
                    stderr: "e1\ne2\ne3\ne4\ne5\ne6\ne7".to_string(),
                })
            },
            || Some("/fake/codex".to_string()),
        );
        assert_eq!(failed_run.get("ok"), Some(&json!(false)));
        assert_eq!(failed_run.get("detail"), Some(&json!("e2\ne3\ne4\ne5\ne6\ne7")));
        let ok_but_missing = install_codex_with(
            Some("/fake/npm".to_string()),
            |_npm| Ok(Captured { code: 0, stdout: String::new(), stderr: String::new() }),
            || None,
        );
        assert_eq!(ok_but_missing.get("ok"), Some(&json!(false)));
    }

    fn make_executable(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn find_codex_and_npm_search_path_then_fallback_places() {
        let bin = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let path = bin.path().as_os_str().to_owned();
        assert_eq!(find_codex_with(Some(&path), home.path()), None);
        make_executable(&bin.path().join("codex"), "#!/bin/sh\nexit 0\n");
        assert_eq!(
            find_codex_with(Some(&path), home.path()).as_deref(),
            Some(bin.path().join("codex").to_str().unwrap())
        );
        assert_eq!(find_npm_with(Some(&path)), None);
        make_executable(&bin.path().join("npm"), "#!/bin/sh\nexit 0\n");
        assert_eq!(find_npm_with(Some(&path)).as_deref(), Some(bin.path().join("npm").to_str().unwrap()));
    }

    #[test]
    fn rpc_talks_to_a_scripted_codex_app_server() {
        let dir = tempfile::tempdir().unwrap();
        let reply_path = dir.path().join("reply.json");
        let snapshot: Value = serde_json::from_str(SNAPSHOT).unwrap();
        std::fs::write(
            &reply_path,
            serde_json::json!({"result": {"rateLimits": {}, "rateLimitsByLimitId": {"codex": snapshot}}}).to_string(),
        )
        .unwrap();
        let script = dir.path().join("codex");
        make_executable(
            &script,
            &format!(
                "#!/usr/bin/env python3\n\
                 import json, sys\n\
                 reply = json.load(open('{}'))\n\
                 for line in sys.stdin:\n\
                 \x20   msg = json.loads(line)\n\
                 \x20   if 'id' not in msg:\n\
                 \x20       continue\n\
                 \x20   if msg['method'] == 'account/rateLimits/read':\n\
                 \x20       print(json.dumps({{'id': msg['id'], **reply}}), flush=True)\n\
                 \x20   else:\n\
                 \x20       print(json.dumps({{'method': 'noise'}}), flush=True)\n\
                 \x20       print(json.dumps({{'id': msg['id'], 'result': {{}}}}), flush=True)\n",
                reply_path.display()
            ),
        );
        let found = chatgpt_with(
            || Some(script.to_string_lossy().into_owned()),
            || None,
            |command, calls, timeout| rpc(command, calls, timeout),
        );
        assert_eq!(found.get("state"), Some(&json!("ok")), "{found}");
        assert_eq!(found.get("plan"), Some(&json!("plus")));

        std::fs::write(
            &reply_path,
            serde_json::json!({"error": {"code": -32603, "message": "failed: 401 Unauthorized"}}).to_string(),
        )
        .unwrap();
        let signed_out = chatgpt_with(
            || Some(script.to_string_lossy().into_owned()),
            || None,
            |command, calls, timeout| rpc(command, calls, timeout),
        );
        assert_eq!(signed_out.get("state"), Some(&json!("signed_out")));
    }

    #[test]
    fn install_runs_the_fixed_npm_command() {
        let bin = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let log = bin.path().join("npm.log");
        let codex = bin.path().join("codex");
        let npm = bin.path().join("npm");
        make_executable(
            &npm,
            &format!(
                "#!/usr/bin/env python3\n\
                 import sys, pathlib\n\
                 pathlib.Path({:?}).write_text(' '.join(sys.argv[1:]))\n\
                 c = pathlib.Path({:?})\n\
                 c.write_text('#!/bin/sh\\n')\n\
                 c.chmod(0o755)\n",
                log.to_string_lossy(),
                codex.to_string_lossy()
            ),
        );
        let path = bin.path().as_os_str().to_owned();
        let result = install_codex_with(
            find_npm_with(Some(&path)),
            |npm| run_capture(npm, &["install", "-g", "@openai/codex"], INSTALL_TIMEOUT_S),
            || find_codex_with(Some(&path), home.path()),
        );
        assert_eq!(result.get("ok"), Some(&json!(true)), "{result}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "install -g @openai/codex");
        assert_eq!(find_codex_with(Some(&path), home.path()).as_deref(), Some(codex.to_str().unwrap()));
    }
}
