//! `freehand web`: the sessions of this machine in a browser window, and what the desktop app shows.
//!
//! Port of upstream `server.py` (plus the workbench actions of `workbench.py`): a small HTTP server on the
//! loopback interface, hand-rolled over `std::net` (no HTTP server crate in this build), serving the page in
//! `web/` embedded at compile time and a JSON API over the same sessions the terminal interface uses
//! (`control::Controller` runs them), with one server-sent-events stream per session.
//!
//! Whoever can call this API can run commands as you, so three things keep it to the person who started it:
//! - it listens on 127.0.0.1 only;
//! - every request needs the token made at startup. The address `freehand web` opens carries it once; the page then
//!   holds it in a cookie that other sites cannot send (SameSite=Strict) or read (HttpOnly);
//! - the Host header must be this server's own, so a foreign name that was pointed at 127.0.0.1 (DNS rebinding) is
//!   refused, and a request that changes something must come from this server's own page (Origin).
//!
//! Deviations from upstream, all noted in PARITY.md: the ChatGPT/Copilot browser sign-ins are stubs
//! that point at `freehand login` (no OAuth listener in this build); workbench UI state (`workbench_state.py`,
//! SQLite upstream) is kept in a JSON file under the Freehand home instead.

use crate::config;
use crate::control::{history, ControlError, Controller, IMAGES_MAX};
use crate::workbench::WorkbenchError;
use crate::{auth, connections, export, gitflow, html_preview, mcp, modelicons, provider, session, terminals, ui, usercommands};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

pub const PING_S: f64 = 15.0;
pub const BODY_MAX: usize = 64_000_000;
pub const IMAGE_MAX: usize = 4_000_000;
pub const FILES_MAX: usize = 20000;
pub const MAX_LISTED: usize = 60;
const DOWNLOAD_MAX: u64 = 100_000_000;
const TEXT_PREVIEW_MAX: usize = 2_000_000;
const PDF_PREVIEW_MAX: u64 = 30_000_000;

pub const PAGE_COMMANDS: &[&str] = &[
    "new", "model", "effort", "diff", "undo", "rewind", "context", "rename", "export", "copy", "mcp", "skills",
    "login", "settings", "help", "pin", "archive",
];

/// What the page may change in config.json, and the values each takes (None: back to the default).
pub fn settings_spec() -> Vec<(&'static str, Vec<Value>)> {
    vec![
        ("show_thinking", vec![Value::Null, json!("titles"), json!("full"), json!("off")]),
        ("web_theme", vec![Value::Null, json!("system"), json!("light"), json!("dark")]),
        ("notify", vec![Value::Null, json!("bell"), json!("system"), json!("off")]),
        ("progress_updates", vec![Value::Null, json!(false), json!(true)]),
        ("next_question", vec![Value::Null, json!(false), json!(true)]),
    ]
}

const PREVIEW_FILES: &[&str] = &[".pdf", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".tif", ".tiff", ".bmp", ".heic"];
const OPEN_FILES_EXTRA: &[&str] = &[
    ".txt", ".md", ".csv", ".tsv", ".json", ".log", ".rtf", ".docx", ".xlsx", ".pptx", ".odt", ".ods", ".odp", ".svg",
];
const EDITOR_FILES: &[&str] = &[
    ".txt", ".md", ".markdown", ".json", ".jsonl", ".log", ".csv", ".tsv", ".yaml", ".yml", ".toml", ".ini", ".cfg",
    ".xml", ".svg", ".css", ".scss", ".less", ".js", ".mjs", ".cjs", ".jsx", ".ts", ".tsx", ".py", ".pyi", ".rb",
    ".go", ".rs", ".java", ".c", ".h", ".cpp", ".hpp", ".cs", ".swift", ".kt", ".sh", ".bash", ".zsh", ".sql", ".r",
    ".vue", ".svelte",
];

fn static_asset(path: &str) -> Option<(&'static [u8], &'static str)> {
    Some(match path {
        "/" => (include_bytes!("../web/index.html"), "text/html; charset=utf-8"),
        "/app.js" => (include_bytes!("../web/app.js"), "text/javascript; charset=utf-8"),
        "/app.css" => (include_bytes!("../web/app.css"), "text/css; charset=utf-8"),
        "/favicon.svg" => (include_bytes!("../web/favicon.svg"), "image/svg+xml"),
        "/file-icons.css" => (include_bytes!("../web/file-icons.css"), "text/css; charset=utf-8"),
        "/file-icons.js" => (include_bytes!("../web/file-icons.js"), "text/javascript; charset=utf-8"),
        "/i18n.js" => (include_bytes!("../web/i18n.js"), "text/javascript; charset=utf-8"),
        "/logo-on-dark.svg" => (include_bytes!("../web/logo-on-dark.svg"), "image/svg+xml"),
        "/logo-on-light.svg" => (include_bytes!("../web/logo-on-light.svg"), "image/svg+xml"),
        "/md.js" => (include_bytes!("../web/md.js"), "text/javascript; charset=utf-8"),
        "/panels.css" => (include_bytes!("../web/panels.css"), "text/css; charset=utf-8"),
        "/panels.js" => (include_bytes!("../web/panels.js"), "text/javascript; charset=utf-8"),
        "/pen.js" => (include_bytes!("../web/pen.js"), "text/javascript; charset=utf-8"),
        "/splash.js" => (include_bytes!("../web/splash.js"), "text/javascript; charset=utf-8"),
        "/splash.svg" => (include_bytes!("../web/splash.svg"), "image/svg+xml"),
        "/state.js" => (include_bytes!("../web/state.js"), "text/javascript; charset=utf-8"),
        "/suggestions.js" => (include_bytes!("../web/suggestions.js"), "text/javascript; charset=utf-8"),
        "/terminal.js" => (include_bytes!("../web/terminal.js"), "text/javascript; charset=utf-8"),
        "/timeline.js" => (include_bytes!("../web/timeline.js"), "text/javascript; charset=utf-8"),
        "/welcome-motion.js" => (include_bytes!("../web/welcome-motion.js"), "text/javascript; charset=utf-8"),
        "/welcome-tagline.svg" => (include_bytes!("../web/welcome-tagline.svg"), "image/svg+xml"),
        "/workbench.css" => (include_bytes!("../web/workbench.css"), "text/css; charset=utf-8"),
        "/workbench.js" => (include_bytes!("../web/workbench.js"), "text/javascript; charset=utf-8"),
        _ => return None,
    })
}

fn themed(page: &[u8]) -> Vec<u8> {
    let theme = session::load_settings().get("web_theme").and_then(Value::as_str).unwrap_or("dark").to_string();
    if theme != "light" && theme != "dark" {
        return page.to_vec();
    }
    let needle: &[u8] = b"<html lang=\"en\">";
    if let Some(pos) = page.windows(needle.len()).position(|w| w == needle) {
        let mut out = Vec::with_capacity(page.len() + 32);
        out.extend_from_slice(&page[..pos]);
        out.extend_from_slice(b"<html lang=\"en\" data-theme=\"");
        out.extend_from_slice(theme.as_bytes());
        out.extend_from_slice(b"\">");
        out.extend_from_slice(&page[pos + needle.len()..]);
        out
    } else {
        page.to_vec()
    }
}

// ---- errors ----------------------------------------------------------------------------------------------------------- #

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub payload: Value,
}

impl ApiError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        ApiError { status, payload: json!({"error": message.into(), "code": "error"}) }
    }
    pub fn with_code(status: u16, message: impl Into<String>, code: &str) -> Self {
        ApiError { status, payload: json!({"error": message.into(), "code": code}) }
    }
    pub fn with_extra(status: u16, message: impl Into<String>, code: &str, extra: Value) -> Self {
        let mut payload = json!({"error": message.into(), "code": code});
        if let (Some(p), Some(e)) = (payload.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                p.insert(k.clone(), v.clone());
            }
        }
        ApiError { status, payload }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.payload.get("error").and_then(Value::as_str).unwrap_or("error"))
    }
}
impl std::error::Error for ApiError {}

pub type ApiResult<T> = Result<T, ApiError>;

fn ctrl_err(e: ControlError) -> ApiError {
    ApiError { status: 409, payload: json!({"error": e.message, "code": "refused", "detail": e.detail}) }
}

fn api_from_anyhow(e: anyhow::Error) -> ApiError {
    if let Some(wb) = e.downcast_ref::<WorkbenchError>() {
        return ApiError { status: wb.status, payload: json!({"error": wb.message, "code": wb.code}) };
    }
    if let Some(ce) = e.downcast_ref::<ControlError>() {
        return ctrl_err(ce.clone());
    }
    ApiError { status: 500, payload: unexpected_payload(&*e) }
}

trait IntoApi {
    fn into_api(self) -> ApiError;
}
impl IntoApi for anyhow::Error {
    fn into_api(self) -> ApiError { api_from_anyhow(self) }
}
impl IntoApi for std::io::Error {
    fn into_api(self) -> ApiError { api_from_anyhow(self.into()) }
}
impl IntoApi for serde_json::Error {
    fn into_api(self) -> ApiError { api_from_anyhow(self.into()) }
}
impl IntoApi for String {
    fn into_api(self) -> ApiError {
        ApiError {
            status: 500,
            payload: json!({
                "error": "Something went wrong in Freehand's local service. Try again; if it happens again, Service health in Settings has diagnostics to copy.",
                "detail": self.chars().take(2000).collect::<String>(),
                "code": "error",
            }),
        }
    }
}
fn any_err<E: IntoApi>(e: E) -> ApiError { e.into_api() }

fn unexpected_payload(e: &dyn std::error::Error) -> Value {
    let text = format!("{e}");
    json!({
        "error": "Something went wrong in Freehand's local service. Try again; if it happens again, Service health in Settings has diagnostics to copy.",
        "detail": text.chars().take(2000).collect::<String>(),
        "code": "error",
    })
}

// ---- small helpers ---------------------------------------------------------------------------------------------------- #

fn now_s() -> f64 {
    ui::now_secs()
}

fn truthy(v: &Value) -> bool {
    export::py_truthy(v)
}

fn data_str(data: &Map<String, Value>, key: &str) -> String {
    data.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn data_bool(data: &Map<String, Value>, key: &str) -> bool {
    data.get(key).is_some_and(truthy)
}

fn resolve(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn within(path: &Path, root: &Path) -> bool {
    path == root || path.ancestors().any(|a| a == root)
}

fn suffix_of(path: &Path) -> String {
    path.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default()
}

fn is_hex(s: &str, min: usize, max: usize) -> bool {
    s.len() >= min && s.len() <= max && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn picture_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 9
        && bytes[..4].iter().all(|b| b.is_ascii_digit())
        && bytes[4] == b'.'
        && matches!(&s[5..], "png" | "jpg" | "gif" | "webp")
}

fn name_chars(s: &str, first_alnum: bool) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() || (!first_alnum && c == '_') => {}
        _ => return false,
    }
    s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn percent_decode(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(qs: &str) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        out.entry(percent_decode(k, true)).or_insert_with(|| percent_decode(v, true));
    }
    out
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u32;
    for i in 0..a.len().min(b.len()) {
        diff |= (a[i] ^ b[i]) as u32;
    }
    diff == 0
}

fn make_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

fn parse_csv(text: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut chars = text.chars().peekable();
    let mut in_quotes = false;
    let mut field_started = false;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
        } else if c == '"' && field.is_empty() && !field_started {
            in_quotes = true;
            field_started = true;
        } else if c == delimiter {
            row.push(std::mem::take(&mut field));
            field_started = false;
        } else if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            row.push(std::mem::take(&mut field));
            field_started = false;
            rows.push(std::mem::take(&mut row));
        } else if c == '\n' {
            row.push(std::mem::take(&mut field));
            field_started = false;
            rows.push(std::mem::take(&mut row));
        } else {
            field.push(c);
            field_started = true;
        }
    }
    if field_started || !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

// ---- linked files (replies) ------------------------------------------------------------------------------------------- #

fn linked_file(c: &Controller, raw: &str) -> ApiResult<PathBuf> {
    if raw.is_empty() || raw.chars().any(|ch| (ch as u32) < 32) {
        return Err(ApiError::new(400, "That is not a local file path."));
    }
    let mut raw = raw.to_string();
    if raw.to_lowercase().starts_with("file:") {
        let parsed = url::Url::parse(&raw).map_err(|_| ApiError::new(400, "That is not a local file path."))?;
        if !parsed.host_str().map(|h| h.is_empty() || h == "localhost").unwrap_or(false) && parsed.host_str().is_some() {
            return Err(ApiError::new(400, "That is not a local file path."));
        }
        if !parsed.path().starts_with('/') {
            return Err(ApiError::new(400, "That is not a local file path."));
        }
        raw = parsed.path().to_string();
        #[cfg(windows)]
        {
            let bytes = raw.as_bytes();
            if bytes.len() > 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' && bytes[3] == b'/' {
                raw = raw[1..].to_string();
            }
        }
    } else if raw.contains(':') {
        let scheme_ok = {
            let mut it = raw.chars();
            let first_ok = it.next().is_some_and(|c| c.is_ascii_alphabetic());
            let rest_ok = it.take_while(|&c| c != ':').all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'));
            first_ok && rest_ok && raw.find(':').is_some()
        };
        #[cfg(not(windows))]
        let windows_drive = false;
        #[cfg(windows)]
        let windows_drive = {
            let b = raw.as_bytes();
            b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\')
        };
        if scheme_ok && !windows_drive {
            return Err(ApiError::new(400, "That is not a local file path."));
        }
    }
    let raw = percent_decode(&raw, false);
    if raw.starts_with("//") || raw.starts_with('\\') || raw.chars().any(|ch| (ch as u32) < 32) {
        return Err(ApiError::new(400, "That is not a local file path."));
    }
    let workdir = resolve(&c.workdir());
    let roots = [
        workdir.clone(),
        resolve(c.dir()),
        resolve(&std::env::temp_dir()),
        resolve(Path::new("/tmp")),
    ];
    let expanded = expand_user(&raw);
    let path = resolve_plain(if Path::new(&expanded).is_absolute() {
        PathBuf::from(&expanded)
    } else {
        workdir.join(&expanded)
    });
    if !roots.iter().any(|r| within(&path, r)) && !crate::workbench::in_related_worktree(&workdir, &path) {
        return Err(ApiError::new(
            404,
            "This file is outside the session's working directory, its Git worktrees, and the session or temporary directories.",
        ));
    }
    if !path.is_file() {
        return Err(ApiError::new(404, "This file no longer exists, or is not a regular file."));
    }
    Ok(path)
}

fn expand_user(raw: &str) -> String {
    let home = dirs::home_dir().map(|p| p.display().to_string()).unwrap_or_default();
    if raw == "~" {
        return home;
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return format!("{home}/{rest}");
    }
    raw.to_string()
}

fn resolve_plain(path: PathBuf) -> PathBuf {
    resolve(&path)
}

fn openable(suffix: &str) -> bool {
    PREVIEW_FILES.contains(&suffix) || OPEN_FILES_EXTRA.contains(&suffix)
}

fn linked_file_info(path: &Path) -> Value {
    let suffix = suffix_of(path);
    #[cfg(windows)]
    let executable = false;
    #[cfg(not(windows))]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    };
    let can_open = openable(&suffix) && !executable;
    let is_html = html_preview::HTML_FILES.contains(&suffix.as_str());
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let can_edit = EDITOR_FILES.contains(&suffix.as_str()) || name == "Makefile" || name == "Dockerfile";
    json!({
        "path": path.display().to_string(),
        "name": name,
        "can_open": can_open,
        "can_browse": is_html,
        "can_edit": can_edit,
        "can_preview": can_open && cfg!(target_os = "macos") && PREVIEW_FILES.contains(&suffix.as_str()),
        "reveal_label": if cfg!(target_os = "macos") { "Show in Finder" } else { "Show in folder" },
    })
}

fn file_preview(path: &Path) -> ApiResult<Value> {
    let info = linked_file_info(path);
    let suffix = suffix_of(path);
    let image = matches!(suffix.as_str(), ".png" | ".jpg" | ".jpeg" | ".gif" | ".webp");
    if matches!(suffix.as_str(), ".docx" | ".xlsx" | ".pptx" | ".odt" | ".ods" | ".odp" | ".zip") {
        return Err(ApiError::with_extra(
            415,
            "This document type has no inline preview. Download it or open it with an app instead.",
            "error",
            json!({"file": info}),
        ));
    }
    if suffix == ".pdf" {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if size > PDF_PREVIEW_MAX {
            return Err(ApiError::with_extra(
                413,
                "PDF preview is limited to 30 MB. Use Download or Open in app.",
                "error",
                json!({"file": info}),
            ));
        }
        let head = std::fs::read(path).map(|b| b.iter().take(5).cloned().collect::<Vec<u8>>()).unwrap_or_default();
        if head != b"%PDF-" {
            return Err(ApiError::with_extra(415, "This file does not look like a PDF.", "error", json!({"file": info})));
        }
        let mut out = info.as_object().cloned().unwrap_or_default();
        out.insert("kind".into(), json!("pdf"));
        out.insert("size".into(), json!(size));
        return Ok(Value::Object(out));
    }
    let limit = if image { IMAGE_MAX } else { TEXT_PREVIEW_MAX };
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if size > limit as u64 {
        return Err(ApiError::with_extra(
            413,
            format!("This file is too large to preview (limit {} MB). Download it or open it with an app instead.", limit / 1_000_000),
            "error",
            json!({"file": info}),
        ));
    }
    if image {
        let mut out = info.as_object().cloned().unwrap_or_default();
        out.insert("kind".into(), json!("image"));
        out.insert("size".into(), json!(size));
        return Ok(Value::Object(out));
    }
    let data = std::fs::read(path).map_err(|_| ApiError::new(404, "This file could not be found or read."))?;
    if data.len() > limit {
        return Err(ApiError::with_extra(
            413,
            "This file grew beyond the preview limit. Download it instead.",
            "error",
            json!({"file": info}),
        ));
    }
    let text = String::from_utf8_lossy(&data).strip_prefix('\u{feff}').unwrap_or(&String::from_utf8_lossy(&data)).to_string();
    if !matches!(std::str::from_utf8(&data), Ok(s) if !s.chars().any(|ch| (ch as u32) < 32 && !matches!(ch, '\n' | '\r' | '\t' | '\u{c}'))) {
        return Err(ApiError::with_extra(
            415,
            "This is a binary file or not UTF-8 text. Download it or open it with an app instead.",
            "error",
            json!({"file": info}),
        ));
    }
    let text = if data.starts_with(&[0xEF, 0xBB, 0xBF]) { text } else { text };
    if suffix == ".csv" || suffix == ".tsv" {
        let delimiter = if suffix == ".tsv" { '\t' } else { ',' };
        let mut rows = parse_csv(&text, delimiter);
        for r in rows.iter_mut() {
            r.truncate(100);
        }
        let cut = rows.len() > 1000;
        rows.truncate(1000);
        let mut out = info.as_object().cloned().unwrap_or_default();
        out.insert("kind".into(), json!("csv"));
        out.insert("size".into(), json!(data.len()));
        out.insert("rows".into(), json!(rows));
        out.insert("cut".into(), json!(cut));
        return Ok(Value::Object(out));
    }
    let mut out = info.as_object().cloned().unwrap_or_default();
    let is_html = html_preview::HTML_FILES.contains(&suffix.as_str());
    out.insert("kind".into(), json!(if is_html { "html" } else { "text" }));
    out.insert("size".into(), json!(data.len()));
    out.insert("text".into(), json!(text));
    Ok(Value::Object(out))
}

fn linked_file_action(path: &Path, action: &str, browser_url: &str, editor: &str) -> ApiResult<()> {
    let info = linked_file_info(path);
    if !matches!(action, "open" | "reveal" | "preview" | "browser" | "editor") {
        return Err(ApiError::new(400, "Unknown file action."));
    }
    let can = |k: &str| info.get(k).and_then(Value::as_bool).unwrap_or(false);
    if action == "open" && !can("can_open") {
        return Err(ApiError::new(415, "This type of file is not opened automatically. Use Show in folder or Download instead."));
    }
    if action == "preview" && !can("can_preview") {
        return Err(ApiError::new(415, "Preview is available for PDFs and images on macOS."));
    }
    if action == "browser" && (!can("can_browse") || browser_url.is_empty()) {
        return Err(ApiError::new(415, "Open in browser is available for HTML pages."));
    }
    if action == "editor" && (!can("can_edit") || !matches!(editor, "code" | "cursor" | "windsurf" | "zed")) {
        return Err(ApiError::new(415, "Choose a supported editor and a text or code file."));
    }
    let target = if action == "browser" { browser_url.to_string() } else { path.display().to_string() };
    let mut args: Vec<String> = Vec::new();
    if action == "editor" {
        let apps = |e: &str| match e {
            "code" => "Visual Studio Code",
            "cursor" => "Cursor",
            "windsurf" => "Windsurf",
            _ => "Zed",
        };
        if cfg!(target_os = "macos") {
            args = vec!["/usr/bin/open".into(), "-a".into(), apps(editor).into(), target.clone()];
        } else if cfg!(windows) {
            args = vec![editor.into(), target.clone()];
        } else {
            args = vec![editor.into(), target.clone()];
        }
    } else if cfg!(target_os = "macos") {
        args = vec!["/usr/bin/open".into()];
        match action {
            "reveal" => args.push("-R".into()),
            "preview" => args.extend(["-a".into(), "Preview".into()]),
            _ => {}
        }
        args.push(target.clone());
    } else if cfg!(windows) {
        args = vec!["explorer.exe".into(), "/select,".into(), path.display().to_string()];
    } else {
        args = vec![
            "xdg-open".into(),
            if action == "reveal" {
                path.parent().map(|p| p.display().to_string()).unwrap_or_else(|| target.clone())
            } else {
                target.clone()
            },
        ];
    }
    let mut command = std::process::Command::new(&args[0]);
    command
        .args(&args[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    match command.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Err(ApiError::new(409, "The system could not open this file. Check that a suitable application is installed.")),
        Err(_) => Err(ApiError::new(409, "The system could not open this file. Use Download or Copy path instead.")),
    }
}

// ---- Hub ---------------------------------------------------------------------------------------------------------------- #

/// What one server process holds: the token, the folder it was started in, and the sessions it has open.
pub struct Hub {
    pub cwd: PathBuf,
    pub token: String,
    port: Mutex<u16>,
    controllers: Mutex<HashMap<String, Arc<Controller>>>,
    build: Mutex<String>,
    active: Mutex<f64>,
    pub started: f64,
    signin: Mutex<Value>,
    on_shutdown: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    pub html_previews: html_preview::HTMLPreviews,
    terminals: Mutex<HashMap<String, Arc<terminals::Terminal>>>,
    wb_lock: Mutex<()>,
}

fn key_services() -> Vec<(String, String, String, String)> {
    // (name, label, provider, api_key_env) for every preset a key can be saved for.
    let mut rows: Vec<(String, String, String, String)> = session::services()
        .iter()
        .filter_map(|(name, spec)| {
            let env = spec.get("api_key_env").and_then(Value::as_str)?;
            Some((
                name.to_string(),
                spec.get("label").and_then(Value::as_str).unwrap_or(name).to_string(),
                spec.get("provider").and_then(Value::as_str).unwrap_or("").to_string(),
                env.to_string(),
            ))
        })
        .collect();
    rows.sort();
    rows
}

impl Hub {
    pub fn new(cwd: &Path) -> Hub {
        Hub {
            cwd: resolve(cwd),
            token: make_token(),
            port: Mutex::new(0),
            controllers: Mutex::new(HashMap::new()),
            build: Mutex::new(String::new()),
            active: Mutex::new(now_s()),
            started: now_s(),
            signin: Mutex::new(json!({})),
            on_shutdown: Mutex::new(None),
            html_previews: html_preview::HTMLPreviews::new(),
            terminals: Mutex::new(HashMap::new()),
            wb_lock: Mutex::new(()),
        }
    }

    pub fn set_port(&self, port: u16) {
        *self.port.lock().unwrap() = port;
    }
    pub fn port(&self) -> u16 {
        *self.port.lock().unwrap()
    }
    pub fn set_build(&self, build: String) {
        *self.build.lock().unwrap() = build;
    }
    pub fn build(&self) -> String {
        self.build.lock().unwrap().clone()
    }
    pub fn cookie_name(&self) -> String {
        format!("freehand_token_{}", self.port())
    }
    pub fn own_origins(&self) -> [String; 2] {
        let p = self.port();
        [format!("http://127.0.0.1:{p}"), format!("http://localhost:{p}")]
    }
    pub fn touch(&self) {
        *self.active.lock().unwrap() = now_s();
    }
    pub fn set_on_shutdown(&self, f: Arc<dyn Fn() + Send + Sync>) {
        *self.on_shutdown.lock().unwrap() = Some(f);
    }
    pub fn on_shutdown(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        self.on_shutdown.lock().unwrap().clone()
    }

    pub fn busy(&self) -> bool {
        self.controllers.lock().unwrap().values().any(|c| c.busy())
    }

    pub fn terminals_running(&self) -> bool {
        self.terminals.lock().unwrap().values().any(|t| t.is_running())
    }

    pub fn idle_for(&self) -> f64 {
        let watched = self.controllers.lock().unwrap().values().any(|c| c.listeners_count() > 0);
        if self.busy() || watched || self.terminals_running() {
            self.touch();
            return 0.0;
        }
        now_s() - *self.active.lock().unwrap()
    }

    pub fn folder(&self, raw: Option<&Value>) -> ApiResult<PathBuf> {
        let path = match raw {
            Some(v) if truthy(v) => {
                let s = v.as_str().map(|s| s.to_string()).unwrap_or_else(|| v.to_string());
                PathBuf::from(expand_user(&s))
            }
            _ => self.cwd.clone(),
        };
        if !path.exists() {
            return Err(ApiError::new(400, format!("{} does not exist.", path.display())));
        }
        if !path.is_dir() {
            return Err(ApiError::new(400, format!("{} is not a folder.", path.display())));
        }
        Ok(resolve(&path))
    }

    /// An explicit No project selection is different from omitting cwd (the server's launch folder).
    pub fn location(&self, data: &Map<String, Value>) -> ApiResult<Option<PathBuf>> {
        let no_project = data.get("no_project").is_some_and(|v| *v == json!(true) || v.as_str() == Some("1"));
        if no_project || (data.contains_key("project") && data.get("project") == Some(&Value::Null)) {
            return Ok(None);
        }
        Ok(Some(self.folder(data.get("cwd"))?))
    }

    /// `location` over query strings (GET routes carry the folder there).
    pub fn location_q(&self, query: &BTreeMap<String, String>) -> ApiResult<Option<PathBuf>> {
        let mut data: Map<String, Value> = Map::new();
        if let Some(v) = query.get("no_project") {
            data.insert("no_project".into(), json!(v));
        }
        if let Some(v) = query.get("cwd") {
            data.insert("cwd".into(), json!(v));
        }
        if query.get("no_project").map(|v| v.as_str()) == Some("1") {
            data.insert("no_project".into(), json!(true));
        }
        self.location(&data)
    }

    pub fn controller(&self, sid: &str) -> ApiResult<Arc<Controller>> {
        if let Some(c) = self.controllers.lock().unwrap().get(sid) {
            return Ok(c.clone());
        }
        let d = session::sessions_dir().join(sid);
        if sid.contains('/') || sid == "." || sid == ".." || !d.join("session.json").is_file() {
            return Err(ApiError::new(404, "No such session."));
        }
        let cwd = session::info(&d)
            .get("cwd")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| self.cwd.clone());
        let c = Controller::new(&d, &cwd).map_err(ctrl_err)?;
        let arc = Arc::new(c);
        self.controllers.lock().unwrap().insert(sid.to_string(), arc.clone());
        Ok(arc)
    }

    pub fn controller_ids(&self) -> Vec<String> {
        self.controllers.lock().unwrap().keys().cloned().collect()
    }

    pub fn listed_sessions(&self) -> Vec<Value> {
        let mut found = session::all_sessions();
        for s in found.iter_mut() {
            ensure_session_id(s);
        }
        let known: HashSet<String> = found.iter().filter_map(|s| s.get("id").and_then(Value::as_str).map(str::to_string)).collect();
        let starting: Vec<Arc<Controller>> = self
            .controllers
            .lock()
            .unwrap()
            .values()
            .filter(|c| c.busy() && !known.contains(&c.dir().file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()))
            .cloned()
            .collect();
        for c in starting {
            let mut s = session::info(c.dir());
            if s.as_object().is_some_and(|o| !o.is_empty()) {
                ensure_session_id(&mut s);
                let asked = c.asked_at();
                if let Some(obj) = s.as_object_mut() {
                    obj.insert("asked".into(), if asked > 0.0 { json!(asked) } else { obj.get("asked").cloned().unwrap_or(json!(0.0)) });
                }
                found.push(s);
            }
        }
        found.sort_by(|a, b| {
            let asked = |s: &Value| s.get("asked").and_then(Value::as_f64).unwrap_or(0.0);
            asked(b).partial_cmp(&asked(a)).unwrap_or(std::cmp::Ordering::Equal)
        });
        found
    }

    pub fn row(&self, s: &Value) -> Value {
        let id = session_id_of(s);
        let c = self.controllers.lock().unwrap().get(&id).cloned();
        let folder = session::project_path(s);
        json!({
            "id": id,
            "title": s.get("title").and_then(Value::as_str).unwrap_or(""),
            "updated": s.get("updated").cloned().unwrap_or(json!(0.0)),
            "asked": s.get("asked").cloned().unwrap_or(json!(0.0)),
            "project": folder.as_deref().map(|f| Path::new(f).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| f.to_string())).unwrap_or_else(|| "No project".into()),
            "branch": s.get("worktree").and_then(|w| w.get("branch")).and_then(Value::as_str).unwrap_or(""),
            "calls": s.get("turns").cloned().unwrap_or_else(|| s.get("turn").cloned().unwrap_or(json!(0))),
            "busy": c.as_ref().is_some_and(|c| c.busy() || c.elsewhere()),
            "pinned": truthy(s.get("pinned").unwrap_or(&Value::Null)),
            "archived": truthy(s.get("archived").unwrap_or(&Value::Null)),
        })
    }

    pub fn projects(&self, cwd: Option<&Path>, limit: usize, every: &[Option<String>], found: Option<Vec<Value>>) -> Vec<Value> {
        let saved = session::load_settings().get("web_projects").cloned().unwrap_or(json!({}));
        let found = found.unwrap_or_else(|| self.listed_sessions());
        let mut rows: HashMap<String, Vec<Value>> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        let mut archived: HashMap<String, i64> = HashMap::new();
        for s in &found {
            if !truthy(s.get("interactive").unwrap_or(&Value::Null)) {
                continue;
            }
            let Some(folder) = session::project_path(s) else { continue };
            if !rows.contains_key(&folder) && !archived.contains_key(&folder) {
                rows.insert(folder.clone(), Vec::new());
                order.push(folder.clone());
            }
            if truthy(s.get("archived").unwrap_or(&Value::Null)) {
                *archived.entry(folder).or_insert(0) += 1;
                continue;
            }
            rows.entry(folder).or_default().push(self.row(s));
        }
        for listed in rows.values_mut() {
            listed.sort_by_key(|r| std::cmp::Reverse(truthy(r.get("pinned").unwrap_or(&Value::Null))));
        }
        let cwd_str = cwd.map(|p| p.display().to_string());
        let mut fresh_src: Vec<String> = Vec::new();
        if let Some(c) = &cwd_str {
            fresh_src.push(c.clone());
        }
        let added: Vec<String> = saved
            .get("added")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        for p in added.iter().rev() {
            if !fresh_src.contains(p) {
                fresh_src.push(p.clone());
            }
        }
        let fresh: Vec<String> = fresh_src.into_iter().filter(|p| !rows.contains_key(p) && Path::new(p).is_dir()).collect();
        let mut hidden: HashSet<String> = saved
            .get("hidden")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        if let Some(c) = &cwd_str {
            hidden.remove(c);
        }
        let every_set: HashSet<String> = every.iter().filter_map(|e| e.clone()).collect();
        let mut shown: Vec<String> = order.clone();
        for p in &fresh {
            if !shown.contains(p) {
                shown.push(p.clone());
            }
        }
        shown.retain(|p| !hidden.contains(p));
        let names: Vec<String> = shown
            .iter()
            .map(|p| Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty()).unwrap_or_else(|| p.clone()))
            .collect();
        let mut counts: HashMap<String, usize> = HashMap::new();
        for n in &names {
            *counts.entry(n.clone()).or_insert(0) += 1;
        }
        let twice: HashSet<String> = counts.into_iter().filter(|(_, c)| *c > 1).map(|(n, _)| n).collect();
        shown
            .iter()
            .zip(names.iter())
            .take(limit.max(1))
            .map(|(p, n)| {
                let display_name = if twice.contains(n) {
                    let parent = Path::new(p).parent().and_then(|par| par.file_name()).map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
                    if parent.is_empty() { n.clone() } else { format!("{parent}/{n}") }
                } else {
                    n.clone()
                };
                let sessions = rows.get(p).cloned().unwrap_or_default();
                json!({
                    "path": p,
                    "name": display_name,
                    "missing": !Path::new(p).is_dir(),
                    "sessions": if every_set.contains(p) { sessions.clone() } else { sessions.into_iter().take(MAX_LISTED).collect::<Vec<_>>() },
                    "count": rows.get(p).map(|r| r.len()).unwrap_or(0),
                    "archived": archived.get(p).copied().unwrap_or(0),
                })
            })
            .collect()
    }

    pub fn flag(&self, sid: &str, name: &str, on: bool) -> ApiResult<()> {
        let c = self.controller(sid)?;
        let path = c.dir().join("session.json");
        let mut data: Value = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(json!({}));
        if let Some(obj) = data.as_object_mut() {
            if on {
                obj.insert(name.to_string(), json!(true));
            } else {
                obj.remove(name);
            }
            if name == "archived" && on {
                obj.remove("pinned");
            }
        }
        session::atomic_write_json(&path, &data).map_err(any_err)?;
        c.emit(json!({"type": "flags", "state": c.state()}));
        Ok(())
    }

    pub fn search(&self, q: &str, limit: usize) -> Vec<Value> {
        let needle = q.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut hits = Vec::new();
        for s in session::all_sessions() {
            if !(truthy(s.get("interactive").unwrap_or(&Value::Null)) && s.get("cwd").is_some_and(truthy)) {
                continue;
            }
            let title = s.get("title").and_then(Value::as_str).unwrap_or("").to_string();
            let mut line = String::new();
            let project = self.row(&s).get("project").and_then(Value::as_str).unwrap_or("").to_string();
            if !title.to_lowercase().contains(&needle) && !project.to_lowercase().contains(&needle) {
                let id = session_id_of(&s);
                let d = session::sessions_dir().join(&id);
                let raw = match std::fs::read(d.join("log").join("journal.jsonl")) {
                    Ok(b) => String::from_utf8_lossy(&b).into_owned(),
                    Err(_) => continue,
                };
                if !raw.to_lowercase().contains(&needle) {
                    continue;
                }
                let said: Vec<String> = export::timeline(&d)
                    .iter()
                    .filter(|e| matches!(e.get("kind").and_then(Value::as_str), Some("user" | "assistant")))
                    .map(|e| e.get("text").and_then(Value::as_str).unwrap_or("").to_string())
                    .collect();
                line = said
                    .iter()
                    .flat_map(|t| t.lines())
                    .map(str::trim)
                    .find(|ln| ln.to_lowercase().contains(&needle))
                    .unwrap_or("")
                    .to_string();
                if line.is_empty() {
                    continue;
                }
                let lower = line.to_lowercase();
                if let Some(at) = lower.find(&needle) {
                    let prefix = if at > 40 { "…" } else { "" };
                    let start = at.saturating_sub(40);
                    let end = (at + 80).min(line.len());
                    let mut s2 = String::from(prefix);
                    s2.push_str(&line[start.min(line.len())..end]);
                    line = s2;
                }
            }
            let mut hit = self.row(&s).as_object().cloned().unwrap_or_default();
            hit.insert("line".into(), json!(line));
            hits.push(Value::Object(hit));
            if hits.len() >= limit {
                break;
            }
        }
        hits
    }

    pub fn list_project(&self, raw: Option<&Value>, listed: bool) -> ApiResult<String> {
        let path = if listed {
            self.folder(raw)?.display().to_string()
        } else {
            raw.and_then(Value::as_str).unwrap_or("").to_string()
        };
        if path.is_empty() {
            return Err(ApiError::new(400, "Which folder?"));
        }
        let saved = session::load_settings().get("web_projects").cloned().unwrap_or(json!({}));
        let keep = |key: &str| -> Vec<String> {
            saved
                .get(key)
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).filter(|p| p != &path).collect())
                .unwrap_or_default()
        };
        let mut added = keep("added");
        let mut hidden = keep("hidden");
        if listed {
            added.push(path.clone());
        } else {
            hidden.push(path.clone());
        }
        session::save_setting("web_projects", json!({"added": added, "hidden": hidden})).map_err(any_err)?;
        Ok(path)
    }

    pub fn found_projects(&self, q: &str, cwd: Option<&Path>) -> Vec<Value> {
        let needle = q.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        self.projects(cwd, 1_000_000, &[], None)
            .into_iter()
            .filter(|p| {
                p.get("name").and_then(Value::as_str).is_some_and(|n| n.to_lowercase().contains(&needle))
                    && !truthy(p.get("missing").unwrap_or(&Value::Null))
            })
            .take(10)
            .map(|p| json!({"path": p.get("path").cloned().unwrap_or(Value::Null), "name": p.get("name").cloned().unwrap_or(Value::Null), "count": p.get("count").cloned().unwrap_or(json!(0))}))
            .collect()
    }

    pub fn overview(&self, cwd: Option<&Path>, limit: usize, every: &[Option<String>]) -> ApiResult<Value> {
        let found = self.listed_sessions();
        let projects_all = self.projects(cwd, 1_000_000, every, Some(found.clone()));
        let listed: HashSet<String> = projects_all.iter().filter_map(|p| p.get("path").and_then(Value::as_str).map(str::to_string)).collect();
        let mut loose_sessions: Vec<Value> = found
            .iter()
            .filter(|s| truthy(s.get("interactive").unwrap_or(&Value::Null)) && session::project_path(s).is_none() && !truthy(s.get("archived").unwrap_or(&Value::Null)))
            .map(|s| self.row(s))
            .collect();
        loose_sessions.sort_by_key(|r| std::cmp::Reverse(truthy(r.get("pinned").unwrap_or(&Value::Null))));
        let loose_archived = found
            .iter()
            .filter(|s| truthy(s.get("interactive").unwrap_or(&Value::Null)) && session::project_path(s).is_none() && truthy(s.get("archived").unwrap_or(&Value::Null)))
            .count();
        let no_project_sessions: Vec<Value> = if every.contains(&None) {
            loose_sessions.clone()
        } else {
            loose_sessions.iter().take(MAX_LISTED).cloned().collect()
        };
        let no_project = json!({
            "path": Value::Null, "name": "No project", "missing": false,
            "sessions": no_project_sessions, "count": loose_sessions.len(), "archived": loose_archived,
        });
        let pinned: Vec<Value> = found
            .iter()
            .filter(|s| {
                truthy(s.get("interactive").unwrap_or(&Value::Null))
                    && truthy(s.get("pinned").unwrap_or(&Value::Null))
                    && !truthy(s.get("archived").unwrap_or(&Value::Null))
                    && (session::project_path(s).is_none() || session::project_path(s).is_some_and(|p| listed.contains(&p)))
            })
            .map(|s| self.row(s))
            .collect();
        let total = projects_all.len();
        let projects: Vec<Value> = projects_all.into_iter().take(limit.max(1)).collect();
        let rows: Vec<Value> = match cwd {
            Some(c) => projects
                .iter()
                .find(|p| p.get("path").and_then(Value::as_str) == Some(c.display().to_string().as_str()))
                .and_then(|p| p.get("sessions").and_then(Value::as_array).cloned())
                .unwrap_or_default(),
            None => no_project.get("sessions").and_then(Value::as_array).cloned().unwrap_or_default(),
        };
        let settings = session::load_settings();
        let fresh = session::new_config(cwd.unwrap_or(&self.cwd), true, None);
        let cwd_json = cwd.map(|c| json!(c.display().to_string())).unwrap_or(Value::Null);
        Ok(json!({
            "version": crate::VERSION,
            "message_modes": ["steer", "queue"],
            "cwd": cwd_json,
            "no_project": no_project,
            "home": dirs::home_dir().map(|p| p.display().to_string()).unwrap_or_default(),
            "sessions": rows,
            "model": fresh.get("model").cloned().unwrap_or(Value::Null),
            "reasoning_effort": fresh.get("reasoning_effort").cloned().unwrap_or(Value::Null),
            "models_scope": ui::models_scope(&fresh),
            "service": ui::service_text(&fresh, ""),
            "connection": fresh.get("connection_id").cloned().filter(|v| truthy(v)).unwrap_or_else(|| json!("current")),
            "projects": projects,
            "projects_total": total,
            "pinned": pinned,
            "trust": cwd.map(|c| session::trust(c).map(|b| json!(b)).unwrap_or(Value::Null)).unwrap_or(Value::Null),
            "project": cwd.map(|c| json!(session::project_key(c))).unwrap_or(Value::Null),
            "efforts": session::model_efforts(&fresh, None),
            "default_efforts": ui::EFFORTS,
            "theme": settings.get("web_theme").cloned().filter(|v| truthy(v)).unwrap_or_else(|| json!("dark")),
            "show_thinking": settings.get("show_thinking").cloned().filter(|v| truthy(v)).unwrap_or_else(|| json!("full")),
            "ready": self.ready(&settings),
            "git": cwd.is_some_and(|c| session::git_root(c).is_some()),
        }))
    }

    pub fn ready(&self, settings: &Value) -> bool {
        if truthy(settings.get("gateway").unwrap_or(&Value::Null)) {
            return true;
        }
        if truthy(settings.get("active_connection").unwrap_or(&Value::Null)) {
            return connections::credential(settings).get("ready").and_then(Value::as_bool).unwrap_or(false);
        }
        let mut cfg: Map<String, Value> = Map::new();
        for k in ["provider", "api_base", "api_key_env", "auth"] {
            if let Some(v) = settings.get(k).filter(|v| !v.is_null()) {
                cfg.insert(k.to_string(), v.clone());
            }
        }
        session::credentials_problem(&Value::Object(cfg)).is_none()
    }

    pub fn credentials(&self) -> Vec<Value> {
        let store = auth::read_store();
        let acct = auth::active_account();
        let signed_in = acct.as_ref().is_some_and(|a| !a.refresh_token.is_empty());
        let mut rows = vec![json!({
            "id": "chatgpt", "label": "ChatGPT", "name": "ChatGPT",
            "present": signed_in, "source": if signed_in { "sign-in" } else { "" },
            "detail": if signed_in { acct.as_ref().map(|a| if !a.email.is_empty() { a.email.clone() } else { String::new() }).unwrap_or_default() } else { String::new() },
            "primary": true,
        })];
        let copilot_ready = std::env::var_os("COPILOT_GITHUB_TOKEN").is_some();
        rows.push(json!({
            "id": "copilot", "name": "GitHub Copilot", "label": "GitHub Copilot",
            "present": copilot_ready, "source": if copilot_ready { "sign-in" } else { "" },
            "detail": "", "provider": provider::COPILOT, "primary": true,
        }));
        for (name, label, prov, env) in key_services() {
            let source = if std::env::var_os(&env).is_some() {
                "environment"
            } else if store.api_keys().contains_key(&env) {
                "saved"
            } else {
                ""
            };
            rows.push(json!({
                "id": name, "label": format!("{label} API key"), "name": label,
                "present": !source.is_empty(), "source": source, "detail": env,
                "provider": prov, "primary": name == "openai" || name == "anthropic",
            }));
        }
        let google = auth::google_problem().is_none();
        for (name, spec) in session::services().iter() {
            if spec.get("auth").and_then(Value::as_str) == Some("google") {
                rows.push(json!({
                    "id": name, "label": spec.get("label").cloned().unwrap_or(Value::Null),
                    "name": spec.get("label").cloned().unwrap_or(Value::Null),
                    "present": google, "source": if google { "sign-in" } else { "" },
                    "detail": "Google Cloud sign-in", "provider": spec.get("provider").cloned().unwrap_or(Value::Null),
                    "primary": false,
                }));
            }
        }
        rows
    }

    pub fn current_service(&self, s: &Value) -> Option<String> {
        if truthy(s.get("gateway").unwrap_or(&Value::Null)) {
            return None;
        }
        let name = s.get("provider").and_then(Value::as_str).unwrap_or(provider::RESPONSES);
        let own = provider::get(name).api_base.trim_end_matches('/').to_string();
        let base = s.get("api_base").and_then(Value::as_str).unwrap_or(&own).trim_end_matches('/').to_string();
        if name == provider::COPILOT {
            return Some("copilot".into());
        }
        if name == provider::RESPONSES && base == own {
            return Some(if ui::plan_signs(s) { "chatgpt" } else { "openai" }.into());
        }
        session::service_of(name, &base).map(str::to_string)
    }

    pub fn settings(&self, cwd: Option<&Path>) -> ApiResult<Value> {
        let s = session::load_settings();
        let here = cwd.unwrap_or(&self.cwd);
        let mut values: Map<String, Value> = Map::new();
        for (key, _) in settings_spec() {
            values.insert(key.to_string(), s.get(key).cloned().unwrap_or(Value::Null));
        }
        let project_trusted = cwd.is_some_and(|c| session::trust(c) == Some(true));
        let skills: Vec<Value> = session::skills(here, project_trusted)
            .iter()
            .map(|sk| json!({"name": sk.name, "description": sk.description, "path": sk.path}))
            .collect();
        let mcp_rows: Vec<Value> = mcp::servers(&s)
            .iter()
            .map(|(n, spec)| json!({"name": n, "target": mcp::describe(spec), "kind": if spec.get("url").is_some() { "url" } else { "command" }}))
            .collect();
        Ok(json!({
            "credentials": self.credentials(),
            "signin": self.signin_subset(),
            "provider": s.get("provider").cloned().filter(|v| truthy(v)).unwrap_or_else(|| json!(provider::RESPONSES)),
            "model": session::new_config(here, true, None).get("model").cloned().unwrap_or(Value::Null),
            "current": self.current_service(&s).map(|v| json!(v)).unwrap_or(Value::Null),
            "gateway": truthy(s.get("gateway").unwrap_or(&Value::Null)),
            "api_base": s.get("api_base").cloned().unwrap_or(Value::Null),
            "connection_name": s.get("connections").and_then(|c| c.get(s.get("active_connection").and_then(Value::as_str).unwrap_or(""))).and_then(|p| p.get("name")).cloned().unwrap_or(Value::Null),
            "connection_credential": connections::credential(&s),
            "values": values,
            "mcp": mcp_rows,
            "skills": skills,
            "instructions": session::user_file().map(|p| json!(p.display().to_string())).unwrap_or(Value::Null),
            "home": config::home().display().to_string(),
            "version": crate::VERSION,
            "paths": {"config": session::settings_path().display().to_string(), "sessions": session::sessions_dir().display().to_string()},
        }))
    }

    fn signin_subset(&self) -> Value {
        let st = self.signin.lock().unwrap().clone();
        let mut out: Map<String, Value> = Map::new();
        for k in ["url", "error", "done", "code", "service"] {
            out.insert(k.to_string(), st.get(k).cloned().unwrap_or(Value::Null));
        }
        Value::Object(out)
    }

    pub fn preset(&self, service: &str) -> ApiResult<Value> {
        if service == "chatgpt" {
            return Ok(json!({"auth": "auto"}));
        }
        if service == "openai" {
            return Ok(json!({"auth": "api_key"}));
        }
        if let Some(spec) = session::services().get(service) {
            let api_base = spec.get("api_base").and_then(Value::as_str).unwrap_or("");
            if api_base.contains("{resource}") {
                return Err(ApiError::new(400, "An Azure resource name is needed first. Add it in Settings → Models."));
            }
        }
        Ok(session::service_settings(service))
    }

    pub fn save_key(&self, service: &str, key: &str, make_default: bool) -> ApiResult<()> {
        let Some((_, _, prov, env)) = key_services().into_iter().find(|(n, _, _, _)| n == service) else {
            return Err(ApiError::new(400, "No key was given."));
        };
        if key.trim().is_empty() {
            return Err(ApiError::new(400, "No key was given."));
        }
        let mut store = auth::read_store();
        let copilot_ready = std::env::var_os("COPILOT_GITHUB_TOKEN").is_some();
        let others = store.has_login()
            || copilot_ready
            || key_services().iter().any(|(_, _, _, e)| std::env::var_os(e).is_some());
        let preset = if make_default || !others { Some(self.preset(service)?) } else { None };
        store.set_api_key(&env, Some(key.trim())).map_err(any_error)?;
        if let Some(p) = preset {
            session::set_default_provider(&prov, Some(&p)).map_err(any_error)?;
        }
        Ok(())
    }

    pub fn use_service(&self, service: &str) -> ApiResult<()> {
        if service == "copilot" {
            session::set_default_provider(provider::COPILOT, None).map_err(any_error)?;
            return Ok(());
        }
        if service == "chatgpt" {
            let preset = self.preset(service)?;
            session::set_default_provider(provider::RESPONSES, Some(&preset)).map_err(any_error)?;
            return Ok(());
        }
        let Some((_, _, prov, _)) = key_services().into_iter().find(|(n, _, _, _)| n == service) else {
            return Err(ApiError::new(400, format!("Unknown service {service:?}.")));
        };
        let preset = self.preset(service)?;
        session::set_default_provider(&prov, Some(&preset)).map_err(any_error)?;
        Ok(())
    }

    pub fn sign_out(&self, service: &str) -> ApiResult<()> {
        if let Some((_, _, _, env)) = key_services().into_iter().find(|(n, _, _, _)| n == service) {
            let mut store = auth::read_store();
            store.set_api_key(&env, None).map_err(any_error)?;
            return Ok(());
        }
        match service {
            "copilot" => Ok(()), // no Copilot SDK sign-out in this build; the token lives outside Freehand
            "chatgpt" => {
                let mut store = auth::read_store();
                store.active = None;
                auth::write_store(&store).map_err(any_error)?;
                Ok(())
            }
            _ => Err(ApiError::new(400, "There is no such credential.")),
        }
    }

    /// Browser sign-ins need an OAuth listener this build does not have; `freehand login` is the way in.
    pub fn sign_in(&self, service: &str) -> Value {
        let state = json!({
            "url": Value::Null, "code": Value::Null, "service": service,
            "error": format!("Sign in with `freehand login` in a terminal; this build has no browser sign-in."),
            "done": false,
        });
        *self.signin.lock().unwrap() = state.clone();
        state
    }

    pub fn remove(&self, sid: &str) -> ApiResult<()> {
        let c = self.controller(sid)?;
        c.idle().map_err(ctrl_err)?;
        if c.locked_elsewhere() {
            return Err(ApiError::new(409, "This session is working in another process. Stop it before deleting it."));
        }
        {
            let mut all = self.terminals.lock().unwrap();
            let owned: Vec<String> = all
                .values()
                .filter(|t| t.owner() == sid)
                .map(|t| t.id().to_string())
                .collect();
            if owned.iter().any(|id| all.get(id).is_some_and(|t| t.is_running())) {
                return Err(ApiError::new(
                    409,
                    "Close this conversation's integrated terminals before deleting it.",
                ));
            }
            for id in &owned {
                all.remove(id);
            }
        }
        c.emit(json!({"type": "deleted"}));
        c.set_closed();
        c.cancel_suggestions();
        self.controllers.lock().unwrap().remove(sid);
        let trash = config::home().join("trash");
        std::fs::create_dir_all(&trash).map_err(any_error)?;
        let mut target = trash.join(sid);
        if target.exists() {
            target = trash.join(format!("{sid}-{}", now_s() as i64));
        }
        let _ = std::fs::File::create(c.dir().join(session::TRASHED_AT));
        move_path(c.dir(), &target).map_err(any_error)?;
        Ok(())
    }

    pub fn files(&self, cwd: &Path, q: &str) -> Vec<String> {
        let mut names: Option<Vec<String>> = None;
        let git_args: Vec<String> = crate::workbench::GIT.iter().map(|s| s.to_string()).collect();
        if let Ok(out) = std::process::Command::new(&git_args[0])
            .args(&git_args[1..])
            .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard"])
            .current_dir(cwd)
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout).into_owned();
                names = Some(text.split('\0').filter(|n| !n.is_empty()).map(str::to_string).collect());
            }
        }
        let names = names.unwrap_or_else(|| {
            let mut acc = Vec::new();
            let mut stack = vec![cwd.to_path_buf()];
            while let Some(dir) = stack.pop() {
                let Ok(entries) = std::fs::read_dir(&dir) else { continue };
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        if !name.starts_with('.') && name != "node_modules" && name != "__pycache__" {
                            stack.push(p);
                        }
                    } else if let Ok(rel) = p.strip_prefix(cwd) {
                        acc.push(rel.display().to_string());
                        if acc.len() > FILES_MAX {
                            break;
                        }
                    }
                }
                if acc.len() > FILES_MAX {
                    break;
                }
            }
            acc
        });
        let q = q.to_lowercase();
        let mut hits: Vec<String> = names.into_iter().take(FILES_MAX).filter(|n| n.to_lowercase().contains(&q)).collect();
        hits.sort_by_key(|n| {
            let base = Path::new(n).file_name().map(|b| b.to_string_lossy().to_lowercase()).unwrap_or_default();
            (!base.contains(&q), !base.starts_with(&q), n.len())
        });
        hits.truncate(30);
        hits
    }

    pub fn commands(&self, cwd: Option<&Path>, c: Option<&Controller>) -> Vec<Value> {
        let project = match c {
            Some(c) => c.cfg_value().get("project_instructions").map(|v| *v != json!(false)).unwrap_or(true),
            None => cwd.is_some_and(|p| session::trust(p) == Some(true)),
        };
        let dir: PathBuf = match c {
            Some(c) => c.cwd().to_path_buf(),
            None => cwd.map(Path::to_path_buf).unwrap_or_else(|| config::home()),
        };
        usercommands::available(&dir, project, PAGE_COMMANDS)
            .iter()
            .map(|cmd| json!({"name": cmd.name, "description": cmd.description, "kind": cmd.kind}))
            .collect()
    }

    pub fn expand(&self, c: &Controller, text: &str) -> String {
        if !text.trim_start().starts_with('/') {
            return text.to_string();
        }
        let project = c.cfg_value().get("project_instructions").map(|v| *v != json!(false)).unwrap_or(true);
        usercommands::expand(c.cwd(), text, project, PAGE_COMMANDS).unwrap_or_else(|| text.to_string())
    }

    pub fn pictures(&self, c: &Controller, names: Option<&Value>) -> ApiResult<Vec<(String, Vec<u8>)>> {
        let mut found = Vec::new();
        let Some(list) = names.and_then(Value::as_array) else { return Ok(found) };
        for name in list.iter().take(IMAGES_MAX) {
            let name = name.as_str().unwrap_or("");
            let path = c.dir().join("images").join(name);
            if !picture_name(name) || !path.is_file() {
                return Err(ApiError::new(404, "An image of that message is no longer there."));
            }
            let bytes = std::fs::read(&path).map_err(|_| ApiError::new(404, "An image of that message is no longer there."))?;
            found.push((name.to_string(), bytes));
        }
        Ok(found)
    }

    pub fn config_problem(&self) -> Option<String> {
        session::read_settings().err().map(|e| format!("{e}"))
    }

    pub fn create(&self, cwd: Option<&Path>, worktree: Option<&Value>) -> ApiResult<Arc<Controller>> {
        if self.config_problem().is_some() {
            return Err(ApiError::new(409, "Fix the invalid configuration in Service health before starting a conversation."));
        }
        if let (Some(cwd), Some(_)) = (cwd, worktree) {
            let _ = cwd;
        }
        if cwd.is_some_and(|p| session::trust(p).is_none()) {
            let project = session::project_key(cwd.unwrap());
            return Err(ApiError::with_extra(409, "Do you trust the files in this folder?", "needs_trust", json!({"project": project})));
        }
        let wt_truthy = worktree.is_some_and(truthy);
        let dir: PathBuf = if wt_truthy && cwd.is_some() {
            let wt = worktree.unwrap();
            let Some(obj) = wt.as_object() else {
                return Err(ApiError::new(400, "Invalid worktree."));
            };
            let base = obj.get("base").and_then(Value::as_str).unwrap_or("").to_string();
            let branch = obj.get("branch").cloned().unwrap_or(Value::Null);
            let target = gitflow::new_worktree(cwd.unwrap(), branch.as_str().unwrap_or(""), &base).map_err(any_error)?;
            let info_wt = json!({"project": cwd.unwrap().display().to_string(), "branch": branch, "base": base});
            session::create_with_web(Some(&target), true, None, true, Some(&info_wt), true).map_err(any_error)?
        } else {
            session::create_with_web(cwd, true, None, cwd.is_some(), None, true).map_err(any_error)?
        };
        if let Some(cwd) = cwd {
            let hidden: Vec<String> = session::load_settings()
                .get("web_projects")
                .and_then(|w| w.get("hidden"))
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            if hidden.iter().any(|p| p == &cwd.display().to_string()) {
                let _ = self.list_project(Some(&json!(cwd.display().to_string())), true);
            }
        }
        let sid = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let session_cwd = session::info(&dir).get("cwd").and_then(Value::as_str).map(PathBuf::from).unwrap_or_else(|| cwd.map(Path::to_path_buf).unwrap_or_else(|| self.cwd.clone()));
        let arc = Arc::new(Controller::new(&dir, &session_cwd).map_err(ctrl_err)?);
        self.controllers.lock().unwrap().insert(sid, arc.clone());
        Ok(arc)
    }

    pub fn close(&self) {
        let controllers: Vec<Arc<Controller>> = self.controllers.lock().unwrap().values().cloned().collect();
        for c in &controllers {
            c.set_closed();
            c.cancel_suggestions();
            c.interrupt();
        }
        for c in &controllers {
            c.join_worker();
        }
        let running: Vec<Arc<terminals::Terminal>> = self.terminals.lock().unwrap().values().cloned().collect();
        for term in &running {
            term.close();
        }
        self.html_previews.close();
    }
}

fn session_id_of(s: &Value) -> String {
    if let Some(id) = s.get("id").and_then(Value::as_str) {
        return id.to_string();
    }
    s.get("path")
        .and_then(Value::as_str)
        .and_then(|p| Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

fn ensure_session_id(s: &mut Value) {
    if s.get("id").is_none() {
        let id = session_id_of(s);
        if !id.is_empty() {
            if let Some(obj) = s.as_object_mut() {
                obj.insert("id".into(), json!(id));
            }
        }
    }
}

fn any_error<E: IntoApi>(e: E) -> ApiError { e.into_api() }

pub fn move_path(src: &Path, dst: &Path) -> std::io::Result<()> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_path(src, dst, true)?;
    remove_path(src)
}

pub fn remove_path(path: &Path) -> std::io::Result<()> {
    if path.is_dir() && !path.is_symlink() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Copy a tree without following links; `.git` directories are left behind when `skip_git`.
pub fn copy_path(src: &Path, dst: &Path, skip_git: bool) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(src)?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, dst)?;
        }
        #[cfg(not(unix))]
        {
            let _ = target;
            return Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "symlink copy unsupported"));
        }
        return Ok(());
    }
    if meta.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)?.flatten() {
            let p = entry.path();
            if skip_git && p.file_name().map(|n| n == ".git").unwrap_or(false) && p.is_dir() {
                continue;
            }
            copy_path(&p, &dst.join(p.file_name().unwrap_or_default()), skip_git)?;
        }
        return Ok(());
    }
    std::fs::copy(src, dst)?;
    Ok(())
}

// ---- workbench UI state (upstream workbench_state.py; SQLite there, JSON here) --------------------------------------- #

const WB_STATE_KEYS: &[&str] = &["folded", "next", "theme", "sidebar", "drawer", "codeWrap", "wide", "noside"];
const WB_VALUE_MAX: usize = 48_000_000;

struct WbState {
    ui: Map<String, Value>,
    rev: BTreeMap<String, i64>,
}

fn wb_state_path() -> PathBuf {
    config::home().join("workbench-state.json")
}

fn wb_state_load() -> WbState {
    let raw: Value = std::fs::read(wb_state_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(json!({}));
    let ui = raw.get("ui").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut rev: BTreeMap<String, i64> = BTreeMap::new();
    if let Some(r) = raw.get("rev").and_then(Value::as_object) {
        for (k, v) in r {
            rev.insert(k.clone(), v.as_i64().unwrap_or(0));
        }
    }
    WbState { ui, rev }
}

fn wb_state_store(state: &WbState) -> ApiResult<()> {
    let _ = std::fs::create_dir_all(config::home());
    session::atomic_write_json(&wb_state_path(), &json!({"ui": state.ui, "rev": state.rev})).map_err(any_err)
}

pub fn wb_state_read() -> Value {
    Value::Object(wb_state_load().ui)
}

pub fn wb_state_size() -> u64 {
    std::fs::metadata(wb_state_path()).map(|m| m.len()).unwrap_or(0)
}

fn wb_state_patch(changes: Option<&Value>, client: &str, seq: Option<&Value>) -> ApiResult<Value> {
    let Some(changes) = changes.and_then(Value::as_object) else {
        return Err(ApiError::new(400, "Invalid UI state patch."));
    };
    if changes.len() > 100 || client.chars().count() > 80 {
        return Err(ApiError::new(400, "Invalid UI state patch."));
    }
    let seq: i64 = match seq {
        Some(v) => v.as_i64().filter(|n| *n >= 0).ok_or_else(|| ApiError::new(400, "Invalid draft revision."))?,
        None => 0,
    };
    let mut state = wb_state_load();
    let mut newer = |key: &str, state: &mut WbState| -> bool {
        if client.is_empty() {
            return true;
        }
        let rk = format!("{client}\u{1f}{key}");
        if state.rev.get(&rk).is_some_and(|old| *old >= seq) {
            return false;
        }
        state.rev.insert(rk, seq);
        true
    };
    for (key, value) in changes {
        if key.chars().count() > 200 || !(key.starts_with("freehand.") || WB_STATE_KEYS.contains(&key.as_str())) {
            return Err(ApiError::new(400, "Unknown UI state key."));
        }
        if let Some(fields) = value.as_object() {
            let mut merged: Map<String, Value> = state
                .ui
                .get(key)
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            for (name, item) in fields {
                if !newer(&format!("{key}\u{1f}{name}"), &mut state) {
                    continue;
                }
                if item.is_null() {
                    merged.remove(name);
                } else {
                    merged.insert(name.clone(), item.clone());
                }
            }
            let text = serde_json::to_string(&Value::Object(merged)).unwrap_or_default();
            state.ui.insert(key.clone(), json!(text));
            continue;
        }
        if !newer(key, &mut state) {
            continue;
        }
        match value {
            Value::Null => {
                state.ui.remove(key);
            }
            Value::String(s) if s.len() <= WB_VALUE_MAX => {
                state.ui.insert(key.clone(), json!(s));
            }
            _ => return Err(ApiError::new(400, "UI state is too large or invalid.")),
        }
    }
    let total: usize = state.ui.values().map(|v| v.as_str().map(|s| s.len()).unwrap_or(0)).sum();
    if total > 96_000_000 {
        return Err(ApiError::new(400, "Saved drafts exceed 96 MB. Remove some attachments before saving more."));
    }
    wb_state_store(&state)?;
    Ok(json!({"ok": true}))
}

// ---- workbench helpers (upstream workbench.py) ------------------------------------------------------------------------- #

fn wb_err(message: impl Into<String>, status: u16) -> ApiError {
    ApiError { status, payload: json!({"error": message.into(), "code": "workbench"}) }
}

fn wb_require(condition: bool, message: &str, status: u16) -> ApiResult<()> {
    if condition {
        Ok(())
    } else {
        Err(wb_err(message, status))
    }
}

fn inside(root: &Path, raw: &str, exists: bool) -> ApiResult<PathBuf> {
    if raw.chars().any(|c| (c as u32) < 32) {
        return Err(wb_err("Invalid path.", 400));
    }
    let root = resolve(root);
    let path = resolve(&root.join(raw));
    wb_require(path == root || path.ancestors().any(|a| a == root), "That path is outside this working folder.", 403)?;
    wb_require(!exists || path.exists(), "That path no longer exists.", 404)?;
    Ok(path)
}

fn inventory(root: &Path) -> (u64, usize, bool) {
    let (mut size, mut count) = (0u64, 0usize);
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(p);
            } else {
                size += meta.len();
                count += 1;
                if count >= 200_000 {
                    return (size, count, true);
                }
            }
        }
    }
    (size, count, false)
}

fn all_records(trash: bool) -> Vec<Value> {
    let root = config::home().join(if trash { "trash" } else { "sessions" });
    let Ok(entries) = std::fs::read_dir(&root) else { return Vec::new() };
    let mut out = Vec::new();
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir() && !p.is_symlink() && p.join("session.json").is_file()).collect();
    dirs.sort();
    for p in dirs {
        let mut s = session::info(&p);
        if let Some(obj) = s.as_object_mut() {
            obj.insert("id".into(), json!(p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
            obj.insert("trash".into(), json!(trash));
        }
        out.push(s);
    }
    out
}

fn locked(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        if let Ok(f) = std::fs::OpenOptions::new().read(true).open(path.join(".state").join("session.lock")) {
            let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
                return false;
            }
            return true;
        }
        false
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

fn read_json_path(path: &Path) -> Value {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn wb_git(cwd: &Path, args: &[&str], timeout_s: u64) -> ApiResult<String> {
    crate::workbench::git(cwd, args, timeout_s).map_err(any_err)
}

fn wb_git_root(cwd: &Path) -> ApiResult<PathBuf> {
    crate::workbench::git_root(cwd).map_err(any_err)
}

fn git_status(cwd: &Path) -> ApiResult<Value> {
    let root = wb_git_root(cwd)?;
    let raw = wb_git(&root, &["status", "--porcelain=v1", "-z", "--untracked-files=normal"], 20)?;
    let mut fields: Vec<&str> = raw.split('\0').collect();
    let mut rows: Vec<Value> = Vec::new();
    while !fields.is_empty() {
        let row = fields.remove(0);
        if row.is_empty() {
            continue;
        }
        let bytes = row.as_bytes();
        let old = if bytes.len() > 1 && (bytes[0] == b'R' || bytes[0] == b'C' || bytes[1] == b'R' || bytes[1] == b'C') {
            if fields.is_empty() { None } else { Some(fields.remove(0).to_string()) }
        } else {
            None
        };
        rows.push(json!({
            "index": bytes.first().map(|b| (*b as char).to_string()).unwrap_or_default(),
            "worktree": bytes.get(1).map(|b| (*b as char).to_string()).unwrap_or_default(),
            "path": row.chars().skip(3).collect::<String>(),
            "from": old,
        }));
    }
    let branch = wb_git(&root, &["branch", "--show-current"], 20)?.trim().to_string();
    let branches: Vec<String> = wb_git(&root, &["for-each-ref", "--format=%(refname:short)", "refs/heads"], 20)
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default();
    let mut worktrees = Vec::new();
    if let Ok(listing) = wb_git(&root, &["worktree", "list", "--porcelain"], 20) {
        for block in listing.trim().split("\n\n") {
            let mut entry: Map<String, Value> = Map::new();
            for line in block.lines() {
                if let Some((k, v)) = line.split_once(' ') {
                    entry.insert(k.to_string(), json!(v));
                } else {
                    entry.insert(line.to_string(), json!(""));
                }
            }
            if entry.contains_key("worktree") {
                worktrees.push(Value::Object(entry));
            }
        }
    }
    let log = if branches.is_empty() {
        String::new()
    } else {
        wb_git(&root, &["log", "-30", "--format=%h%x09%an%x09%ar%x09%s"], 20).unwrap_or_default()
    };
    let (mut upstream, mut ahead, mut behind) = (String::new(), 0i64, 0i64);
    if let Ok(up) = wb_git(&root, &["rev-parse", "--abbrev-ref", "@{upstream}"], 20) {
        upstream = up.trim().to_string();
        if let Ok(counts) = wb_git(&root, &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"], 20) {
            let parts: Vec<&str> = counts.split_whitespace().collect();
            if parts.len() == 2 {
                ahead = parts[0].parse().unwrap_or(0);
                behind = parts[1].parse().unwrap_or(0);
            }
        }
    }
    Ok(json!({
        "root": root.display().to_string(), "branch": branch, "branches": branches, "files": rows, "log": log,
        "upstream": upstream, "ahead": ahead, "behind": behind, "worktrees": worktrees,
        "remotes": wb_git(&root, &["remote"], 20).map(|s| s.lines().map(str::to_string).collect::<Vec<_>>()).unwrap_or_default(),
        "stashes": wb_git(&root, &["stash", "list"], 20).map(|s| s.lines().map(str::to_string).collect::<Vec<_>>()).unwrap_or_default(),
    }))
}

fn scripts(project: Option<&str>) -> Vec<Value> {
    let saved = session::load_settings().get("project_scripts").cloned().unwrap_or(Value::Null);
    match project {
        Some(p) => match saved.get(p) {
            Some(Value::Array(items)) => items.iter().filter(|i| i.is_object()).cloned().collect(),
            _ => Vec::new(),
        },
        None => Vec::new(),
    }
}

fn save_scripts(project: &str, items: Option<&Value>) -> ApiResult<Vec<Value>> {
    let Some(list) = items.and_then(Value::as_array) else {
        return Err(wb_err("Save up to 30 scripts.", 400));
    };
    wb_require(list.len() <= 30, "Save up to 30 scripts.", 400)?;
    let mut clean = Vec::new();
    for item in list {
        wb_require(item.is_object(), "Invalid script.", 400)?;
        let name = item.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let command = item.get("command").and_then(Value::as_str).unwrap_or("").trim().to_string();
        wb_require(
            !name.is_empty() && !command.is_empty() && name.chars().count() <= 60 && command.chars().count() <= 4000 && !command.contains('\n'),
            "Each script needs a name (up to 60 characters) and one command line.",
            400,
        )?;
        clean.push(json!({"name": name, "command": command, "setup": truthy(item.get("setup").unwrap_or(&Value::Null))}));
    }
    let mut saved_map: Map<String, Value> = match session::load_settings().get("project_scripts") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    if clean.is_empty() {
        saved_map.remove(project);
    } else {
        saved_map.insert(project.to_string(), json!(clean));
    }
    session::save_setting("project_scripts", Value::Object(saved_map)).map_err(any_err)?;
    Ok(clean)
}

fn shlex_split(input: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                started = true;
                match chars.next() {
                    Some(next) => cur.push(next),
                    None => cur.push('\\'),
                }
            }
            '\'' => {
                started = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(other) => cur.push(other),
                        None => return Err("No closing quotation".to_string()),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.peek() {
                            Some(&'"') | Some(&'\\') | Some(&'$') | Some(&'`') => {
                                cur.push(chars.next().unwrap());
                            }
                            _ => cur.push('\\'),
                        },
                        Some(other) => cur.push(other),
                        None => return Err("No closing quotation".to_string()),
                    }
                }
            }
            c if c.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            other => {
                started = true;
                cur.push(other);
            }
        }
    }
    if started {
        out.push(cur);
    }
    Ok(out)
}

fn parse_mcp(command: &str, pairs: &str) -> ApiResult<(Vec<String>, Vec<(String, String)>)> {
    let map_err = |e: String| wb_err(format!("Check the quotes: {e}"), 400);
    let argv = shlex_split(command).map_err(map_err)?;
    let entries = shlex_split(pairs).map_err(map_err)?;
    let mut out = Vec::new();
    for item in entries {
        match item.split_once('=') {
            Some((k, v)) if !k.is_empty() => out.push((k.to_string(), v.to_string())),
            _ => return Err(wb_err("Use NAME=VALUE for each entry.", 400)),
        }
    }
    Ok((argv, out))
}

fn disk_free(path: &Path) -> u64 {
    #[cfg(unix)]
    {
        let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap_or_else(|_| std::ffi::CString::new(".").unwrap());
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) } == 0 {
            return (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
        }
    }
    0
}

impl Hub {
    fn wb_context(&self, data: &Map<String, Value>) -> ApiResult<(Arc<Controller>, PathBuf)> {
        let sid = data.get("session").and_then(Value::as_str).unwrap_or("");
        wb_require(!sid.is_empty(), "Open or create a conversation first.", 409)?;
        let c = self.controller(sid)?;
        let cwd = resolve(&c.workdir());
        wb_require(
            cwd.is_dir(),
            "The working folder is missing. Restore it or start a conversation in another folder.",
            409,
        )?;
        Ok((c, cwd))
    }

    fn wb_place(&self, data: &Map<String, Value>) -> ApiResult<(Option<Arc<Controller>>, PathBuf, Option<String>)> {
        if data.get("session").is_some_and(truthy) {
            let (c, cwd) = self.wb_context(data)?;
            let project = session::project_path(&session::info(c.dir()));
            return Ok((Some(c), cwd, project));
        }
        let raw = data.get("folder").and_then(Value::as_str).unwrap_or("").to_string();
        wb_require(!raw.is_empty(), "Choose a project first.", 409)?;
        let folder = resolve(Path::new(&expand_user(&raw)));
        let listed: HashSet<String> = self
            .projects(Some(&self.cwd), 1_000_000, &[], None)
            .iter()
            .filter_map(|p| p.get("path").and_then(Value::as_str).map(|s| resolve(Path::new(s)).display().to_string()))
            .collect();
        wb_require(listed.contains(&folder.display().to_string()) && folder.is_dir(), "That folder is not a project of the sidebar.", 404)?;
        Ok((None, folder.clone(), Some(folder.display().to_string())))
    }

    pub fn idle_folder(&self, cwd: &Path, terminals: bool) -> ApiResult<()> {
        let target = resolve(cwd);
        if terminals {
            let any_running = self
                .terminals
                .lock()
                .unwrap()
                .values()
                .any(|t| resolve(Path::new(t.cwd())) == target && t.is_running());
            wb_require(
                !any_running,
                "Close terminals in this working folder before moving or removing it.",
                409,
            )?;
        }
        let controllers: Vec<Arc<Controller>> = self.controllers.lock().unwrap().values().cloned().collect();
        for c in controllers {
            if resolve(&c.workdir()) == target {
                c.idle().map_err(ctrl_err)?;
            }
        }
        for record in all_records(false) {
            let record_cwd = record.get("cwd").and_then(Value::as_str).unwrap_or("/").to_string();
            if resolve(Path::new(&record_cwd)) == target {
                let path = PathBuf::from(record.get("path").and_then(Value::as_str).unwrap_or(""));
                wb_require(!locked(&path), "A session is working in this folder.", 409)?;
            }
        }
        Ok(())
    }

    pub fn wb_get(&self, action: &str, data: &Map<String, Value>) -> ApiResult<Value> {
        let q = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        match action {
            "connections" => return connections::overview().map_err(any_err),
            "state" => return Ok(wb_state_read()),
            "health" => {
                let problem = self.config_problem();
                return Ok(json!({
                    "version": crate::VERSION, "pid": std::process::id(), "started": self.started,
                    "busy": self.busy(), "build": self.build(), "home": config::home().display().to_string(),
                    "git": which("git"), "disk_free": disk_free(&config::home()),
                    "ui_bytes": wb_state_size(), "terminals": self.terminals.lock().unwrap().len(),
                    "config_ok": problem.is_none(), "config_error": problem,
                }));
            }
            "trash" => {
                let items: Vec<Value> = all_records(true)
                    .iter()
                    .map(|s| json!({"id": s.get("id").cloned().unwrap_or(Value::Null), "title": s.get("title").cloned().unwrap_or(Value::Null), "cwd": s.get("cwd").cloned().unwrap_or(Value::Null), "updated": s.get("updated").cloned().unwrap_or(Value::Null)}))
                    .collect();
                return Ok(json!({"items": items}));
            }
            "workspaces" => {
                let root = config::home().join("workspaces");
                let records = [all_records(false), all_records(true)].concat();
                let mut rows: Vec<Value> = Vec::new();
                if let Ok(entries) = std::fs::read_dir(&root) {
                    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir() && !p.is_symlink()).collect();
                    paths.sort();
                    for path in paths {
                        let (size, count, cut) = inventory(&path);
                        let owners: Vec<Value> = records
                            .iter()
                            .filter(|s| resolve(Path::new(s.get("cwd").and_then(Value::as_str).unwrap_or("/"))) == resolve(&path))
                            .map(|s| json!({"id": s.get("id").cloned().unwrap_or(Value::Null), "title": s.get("title").cloned().unwrap_or(Value::Null), "trash": s.get("trash").cloned().unwrap_or(json!(false))}))
                            .collect();
                        rows.push(json!({"id": path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "path": path.display().to_string(), "bytes": size, "files": count, "partial": cut, "owners": owners}));
                    }
                }
                return Ok(json!({"items": rows, "free": disk_free(&config::home())}));
            }
            "usage" | "tasks" => {
                let seen_raw = wb_state_read().get("freehand.seen").and_then(Value::as_str).unwrap_or("{}").to_string();
                let seen: Map<String, Value> = serde_json::from_str::<Value>(&seen_raw).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
                let mut rows: Vec<Value> = Vec::new();
                for s in self.listed_sessions() {
                    let mut row = self.row(&s).as_object().cloned().unwrap_or_default();
                    let id = session_id_of(&s);
                    let path = PathBuf::from(s.get("path").and_then(Value::as_str).unwrap_or(""));
                    let meta = s.get("meta").cloned().unwrap_or(json!({}));
                    let busy = truthy(row.get("busy").unwrap_or(&Value::Null)) || locked(&path);
                    let ended = read_json_path(&path.join(".state").join("workbench.json"));
                    let outcome = ended.get("outcome").and_then(Value::as_str).map(str::to_string);
                    let meta_status = meta.get("status").and_then(Value::as_str).unwrap_or("").to_string();
                    let mut state = outcome.clone().unwrap_or_else(|| meta_status.clone());
                    if !busy && meta_status == "running" {
                        state = "interrupted".into();
                    }
                    let config = read_json_path(&path.join("config.json"));
                    let service = ui::service_text(&config, meta.get("auth").and_then(Value::as_str).unwrap_or(""));
                    row.insert("busy".into(), json!(busy));
                    row.insert("updated".into(), s.get("updated").cloned().unwrap_or(json!(0.0)));
                    row.insert("cost".into(), meta.get("cost_usd").cloned().unwrap_or(json!(0)));
                    row.insert("cost_known".into(), meta.get("cost_known").cloned().unwrap_or(json!(true)));
                    row.insert("model".into(), config.get("model").cloned().unwrap_or(json!("")));
                    row.insert("service".into(), json!(service));
                    row.insert("plan".into(), json!(ui::PLAN_SERVICES.contains(&service.as_str())));
                    row.insert("input".into(), meta.get("input_tokens").cloned().unwrap_or(json!(0)));
                    row.insert("output".into(), meta.get("output_tokens").cloned().unwrap_or(json!(0)));
                    row.insert("status".into(), json!(state));
                    row.insert("seen".into(), seen.get(&id).cloned().unwrap_or(json!(0)));
                    row.insert("summary".into(), json!(if outcome.as_deref() == Some(state.as_str()) { ended.get("summary").and_then(Value::as_str).unwrap_or("") } else { "" }));
                    if busy {
                        let c = self.controllers.lock().unwrap().get(&id).cloned();
                        row.insert("since".into(), json!(c.as_ref().and_then(|c| if c.asked_at() > 0.0 { Some(c.asked_at()) } else { c.elsewhere_since() }).or_else(|| s.get("asked").and_then(Value::as_f64)).unwrap_or_else(|| s.get("updated").and_then(Value::as_f64).unwrap_or(0.0))));
                        row.insert("doing".into(), c.as_ref().filter(|c| c.busy()).and_then(|c| c.doing()).unwrap_or(Value::Null));
                        row.insert("steps".into(), meta.get("model_calls").cloned().unwrap_or(json!(0)));
                        row.insert("commands".into(), meta.get("bash_calls").cloned().unwrap_or(json!(0)));
                    }
                    rows.push(Value::Object(row));
                }
                return Ok(json!({"items": rows, "note": "Local session estimates, not a provider bill or remaining subscription quota."}));
            }
            "limits" => {
                let mut rows: Vec<Value> = Vec::new();
                for cred in self.credentials() {
                    let id = cred.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    let present = truthy(cred.get("present").unwrap_or(&Value::Null));
                    let found = if present { crate::limits::read(&id, q("fresh") == "1") } else { None };
                    if let Some(found) = found {
                        let mut row = json!({"id": id, "name": cred.get("name").cloned().unwrap_or(Value::Null)});
                        if let (Some(r), Some(f)) = (row.as_object_mut(), found.as_object()) {
                            for (k, v) in f {
                                r.insert(k.clone(), v.clone());
                            }
                        }
                        rows.push(row);
                    }
                }
                return Ok(json!({"items": rows}));
            }
            "model-metadata" => {
                let model = q("model");
                wb_require(model.chars().count() <= 500, "Invalid model ID.", 400)?;
                return Ok(json!({"model": model, "metadata": session::model_metadata(&model, None)}));
            }
            "advanced" => {
                let settings = session::read_settings().map_err(any_err)?;
                let mut values: Map<String, Value> = Map::new();
                if let Some(obj) = settings.as_object() {
                    for (k, v) in obj {
                        if crate::workbench::ADVANCED.contains(&k.as_str()) {
                            values.insert(k.clone(), v.clone());
                        }
                    }
                }
                let mut models: Map<String, Value> = Map::new();
                for (k, v) in session::default_models().iter() {
                    models.insert(k.to_string(), json!(v));
                }
                return Ok(json!({
                    "values": values,
                    "defaults": {"models": models, "reasoning_effort": session::DEFAULT_REASONING_EFFORT},
                    "providers": ["openai-responses", "openai-chat", "anthropic", "copilot"],
                }));
            }
            "skills" => {
                let root = config::home().join("skills");
                let mut rows: Vec<Value> = Vec::new();
                if let Ok(entries) = std::fs::read_dir(&root) {
                    let mut files: Vec<PathBuf> = Vec::new();
                    for entry in entries.flatten() {
                        let candidate = entry.path().join("SKILL.md");
                        if candidate.is_file() {
                            files.push(candidate);
                        }
                    }
                    files.sort();
                    for path in files {
                        let parent_link = path.parent().is_some_and(|p| p.is_symlink());
                        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                        if path.is_symlink() || parent_link || size > 1_000_000 {
                            continue;
                        }
                        if let Ok(text) = std::fs::read_to_string(&path) {
                            rows.push(json!({"name": path.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "text": text, "path": path.display().to_string()}));
                        }
                    }
                }
                return Ok(json!({"items": rows}));
            }
            "git-summary" | "scripts" => {
                let (_, cwd, project) = self.wb_place(data)?;
                if action == "scripts" {
                    return Ok(json!({"items": scripts(project.as_deref()), "project": project}));
                }
                return gitflow::summary(&cwd, q("pr") != "0").map_err(any_err);
            }
            _ => {}
        }
        let (c, cwd) = self.wb_context(data)?;
        match action {
            "files" => {
                let base = if q("root") == "session" { c.dir().to_path_buf() } else { cwd.clone() };
                let folder = inside(&base, &if q("path").is_empty() { ".".to_string() } else { q("path") }, true)?;
                wb_require(folder.is_dir(), "Select a directory.", 400)?;
                let base_resolved = resolve(&base);
                let mut rows: Vec<Value> = Vec::new();
                let mut paths: Vec<PathBuf> = std::fs::read_dir(&folder).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default();
                paths.sort_by_key(|p| (p.is_file(), p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()));
                for path in paths {
                    if rows.len() >= 2000 {
                        break;
                    }
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    if name == ".git" || !within(&resolve(&path), &base_resolved) {
                        continue;
                    }
                    if let Ok(meta) = std::fs::metadata(&path) {
                        let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or(0.0);
                        rows.push(json!({"name": name, "path": path.display().to_string(), "directory": path.is_dir(), "bytes": meta.len(), "modified": modified, "symlink": path.is_symlink()}));
                    }
                }
                Ok(json!({"root": base.display().to_string(), "folder": folder.display().to_string(), "items": rows, "cut": rows.len() == 2000}))
            }
            "git" => git_status(&cwd),
            "git-commit" => {
                let revision = q("commit");
                wb_require(is_hex(&revision, 4, 64), "Invalid commit ID.", 400)?;
                let root = wb_git_root(&cwd)?;
                let patch = wb_git(&root, &["show", "--no-ext-diff", "--no-textconv", "--no-color", &revision, "--"], 20)?;
                Ok(json!({"patch": patch.chars().take(400_000).collect::<String>(), "cut": patch.chars().count() > 400_000}))
            }
            "git-diff" => {
                let root = wb_git_root(&cwd)?;
                let path = inside(&root, &if q("path").is_empty() { ".".into() } else { q("path") }, false)?
                    .strip_prefix(&root)
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                let staged = q("staged") == "1";
                let patch = if q("untracked") == "1" {
                    let file = inside(&root, &path, true)?;
                    wb_require(file.is_file() && std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0) <= 1_000_000, "This file is too large to show as a diff.", 400)?;
                    match std::fs::read_to_string(&file) {
                        Ok(text) => text.lines().map(|l| format!("+{l}")).collect::<Vec<_>>().join("\n"),
                        Err(_) => "Binary file. Open the file preview instead.".to_string(),
                    }
                } else {
                    let mut args: Vec<&str> = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color"];
                    if staged {
                        args.push("--cached");
                    }
                    args.extend(["--", &path]);
                    wb_git(&root, &args, 20)?
                };
                Ok(json!({"patch": patch.chars().take(400_000).collect::<String>(), "cut": patch.chars().count() > 400_000, "path": path}))
            }
            "terminals" => {
                let owner = c.dir().file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let after = data
                    .get("after")
                    .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                    .unwrap_or(0);
                let only = data.get("id").and_then(Value::as_str).unwrap_or("");
                let items: Vec<Value> = self
                    .terminals
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|t| t.owner() == owner && (only.is_empty() || only == t.id()))
                    .map(|t| t.read(after))
                    .collect();
                Ok(json!({"items": items}))
            }
            "csv" => {
                let path = inside(&cwd, &q("path"), true)?;
                wb_require(path.is_file() && std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) <= 2_000_000, "CSV preview is limited to 2 MB.", 400)?;
                let text = String::from_utf8_lossy(&std::fs::read(&path).map_err(any_err)?).into_owned();
                let delimiter = if suffix_of(&path) == ".tsv" { '\t' } else { ',' };
                let mut rows = parse_csv(&text.strip_prefix('\u{feff}').unwrap_or(&text), delimiter);
                for r in rows.iter_mut() {
                    r.truncate(100);
                }
                let cut = rows.len() > 1000;
                rows.truncate(1000);
                Ok(json!({"rows": rows, "cut": cut, "path": path.display().to_string()}))
            }
            _ => Err(wb_err("Not found.", 404)),
        }
    }
}

fn which(prog: &str) -> bool {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path_var) {
        if dir.join(prog).is_file() {
            return true;
        }
    }
    false
}

impl Hub {
    pub fn wb_post(&self, action: &str, data: &Map<String, Value>) -> ApiResult<Value> {
        // Actions that do not take the shared workbench lock upstream.
        if matches!(action, "state" | "endpoint-key" | "advanced" | "connection" | "connection-models" | "limits-install") {
            return self.wb_post_inner(action, data);
        }
        let _guard = self.wb_lock.lock().unwrap();
        self.wb_post_inner(action, data)
    }

    fn wb_post_inner(&self, action: &str, data: &Map<String, Value>) -> ApiResult<Value> {
        let ds = |key: &str| data_str(data, key);
        let confirm = data.get("confirm").is_some_and(truthy);
        match action {
            "connection" => return connections::mutate(&Value::Object(data.clone())).map_err(any_err),
            "connection-models" => return connections::models(&Value::Object(data.clone()), &self.cwd).map_err(any_err),
            "limits-install" => {
                wb_require(confirm, "Confirm the installation first.", 400)?;
                return Ok(crate::limits::install(&ds("service")));
            }
            "state" => {
                let client = data.get("client").and_then(Value::as_str).unwrap_or("").to_string();
                return wb_state_patch(data.get("changes"), &client, data.get("seq"));
            }
            "restore" => {
                let name = ds("id");
                wb_require(!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')), "Invalid trash entry.", 400)?;
                let source = inside(&config::home().join("trash"), &name, true)?;
                wb_require(source.is_dir() && source.join("session.json").is_file(), "Not a session.", 400)?;
                let target = session::sessions_dir().join(&name);
                wb_require(!target.exists(), "A session already has this name; nothing was overwritten.", 409)?;
                move_path(&source, &target).map_err(any_err)?;
                return Ok(json!({"id": name}));
            }
            "cleanup" => {
                let root = config::home().join("workspaces");
                let path = inside(&root, &ds("id"), true)?;
                wb_require(path.parent() == Some(resolve(&root).as_path()) && path.is_dir(), "Select a workspace.", 400)?;
                let id_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                wb_require(data.get("confirm").and_then(Value::as_str) == Some(id_name.as_str()), "Type the workspace ID to confirm removal.", 400)?;
                let refs: Vec<Value> = [all_records(false), all_records(true)]
                    .concat()
                    .into_iter()
                    .filter(|s| resolve(Path::new(s.get("cwd").and_then(Value::as_str).unwrap_or("/"))) == resolve(&path))
                    .collect();
                wb_require(refs.is_empty(), "This workspace is still owned by sessions (including Trash). Restore or remove them first.", 409)?;
                self.idle_folder(&path, true)?;
                remove_path(&path).map_err(any_err)?;
                return Ok(json!({"ok": true}));
            }
            "purge" => {
                let name = ds("id");
                wb_require(!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')), "Invalid trash entry.", 400)?;
                wb_require(data.get("confirm").and_then(Value::as_str) == Some(name.as_str()), "Type the session ID to permanently delete it.", 400)?;
                let path = inside(&config::home().join("trash"), &name, true)?;
                wb_require(path.join("session.json").is_file(), "Not a session.", 400)?;
                remove_path(&path).map_err(any_err)?;
                return Ok(json!({"ok": true}));
            }
            "endpoint-key" => {
                let name = ds("name");
                let valid_name = {
                    let mut chars = name.chars();
                    matches!(chars.next(), Some(c) if c.is_ascii_uppercase() || c == '_')
                        && name.chars().count() <= 101
                        && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                };
                wb_require(valid_name, "Use an uppercase environment-variable name, such as CUSTOM_API_KEY.", 400)?;
                let key = data.get("key");
                let key_ok = match key {
                    Some(Value::Null) | None => true,
                    Some(Value::String(s)) => !s.trim().is_empty() && s.trim().chars().count() <= 20000,
                    _ => false,
                };
                wb_require(key_ok, "Invalid API key.", 400)?;
                let trimmed = key.and_then(Value::as_str).map(|s| s.trim().to_string());
                let mut store = auth::read_store();
                store.set_api_key(&name, trimmed.as_deref()).map_err(any_err)?;
                return Ok(json!({"ok": true}));
            }
            "advanced" => {
                let Some(values) = data.get("values").and_then(Value::as_object) else {
                    return Err(wb_err("Unknown advanced setting.", 400));
                };
                wb_require(values.keys().all(|k| crate::workbench::ADVANCED.contains(&k.as_str())), "Unknown advanced setting.", 400)?;
                let encoded = serde_json::to_string(&Value::Object(values.clone())).unwrap_or_default();
                wb_require(encoded.len() <= 100_000, "Settings are too large.", 400)?;
                let map: BTreeMap<String, Value> = values.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                crate::workbench::validate_advanced(&map).map_err(any_err)?;
                let unlock = session::_settings_lock();
                let mut settings = session::read_settings().map_err(any_err)?;
                if let Some(obj) = settings.as_object_mut() {
                    for (key, value) in values.iter() {
                        if value.is_null() {
                            obj.remove(key);
                        } else {
                            obj.insert(key.clone(), value.clone());
                        }
                    }
                }
                session::sync_connection(&mut settings);
                let written = session::write_settings(&settings).map_err(any_err);
                unlock();
                written?;
                return Ok(json!({"ok": true}));
            }
            "skill" => {
                let name = ds("name");
                let valid = !name.is_empty()
                    && name.chars().count() <= 81
                    && name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
                wb_require(valid, "Use letters, numbers, dots, underscores or dashes for the skill name.", 400)?;
                let root = config::home().join("skills");
                let path = inside(&root, &name, false)?;
                wb_require(path.parent() == Some(resolve(&root).as_path()) && !path.is_symlink(), "Invalid skill folder.", 400)?;
                let target = path.join("SKILL.md");
                wb_require(!target.is_symlink(), "A linked skill cannot be edited here.", 400)?;
                if data.get("remove").is_some_and(truthy) {
                    wb_require(confirm, "Confirm removal.", 400)?;
                    std::fs::remove_file(&target).map_err(any_err)?;
                } else {
                    let text = ds("text");
                    wb_require(!text.is_empty() && text.len() <= 1_000_000, "Skill text is empty or too large.", 400)?;
                    wb_require(!target.exists() || data.get("replace").is_some_and(truthy), "This skill exists. Confirm replacement.", 409)?;
                    std::fs::create_dir_all(&path).map_err(any_err)?;
                    let tmp = path.join(".SKILL.md.tmp");
                    std::fs::write(&tmp, &text).map_err(any_err)?;
                    std::fs::rename(&tmp, &target).map_err(any_err)?;
                }
                return Ok(json!({"ok": true}));
            }
            "repair-config" => {
                wb_require(confirm && self.config_problem().is_some(), "Only an invalid config can be reset here.", 400)?;
                let path = session::settings_path();
                let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
                let backup = path.with_file_name(format!("config.recovery-{nanos}.json"));
                std::fs::rename(&path, &backup).map_err(any_err)?;
                session::write_settings(&json!({})).map_err(any_err)?;
                return Ok(json!({"backup": backup.display().to_string()}));
            }
            "scripts" => {
                let (_, _, project) = self.wb_place(data)?;
                let Some(project) = project else {
                    return Err(wb_err("Project scripts belong to a project; this conversation has none.", 409));
                };
                let items = save_scripts(&project, data.get("items"))?;
                return Ok(json!({"items": items}));
            }
            _ => {}
        }

        let (c, cwd) = self.wb_context(data)?;
        match action {
            "terminal" => {
                let operation = data.get("action").and_then(Value::as_str).unwrap_or("");
                let owner = c.dir().file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                if operation == "start" {
                    wb_require(
                        self.terminals.lock().unwrap().len() < 12,
                        "Close a terminal before opening another (maximum 12).",
                        409,
                    )?;
                    let command = data.get("command");
                    wb_require(
                        command.is_none()
                            || command.is_some_and(|v| v.as_str().is_some_and(|s| s.chars().count() <= 4000)),
                        "A script is one command line of up to 4000 characters.",
                        400,
                    )?;
                    let term = Arc::new(
                        terminals::Terminal::new(&cwd, &owner).map_err(|e| wb_err(e, 400))?,
                    );
                    let name = data
                        .get("name")
                        .and_then(Value::as_str)
                        .map(|s| s.chars().take(60).collect::<String>())
                        .unwrap_or_default();
                    term.set_name(name);
                    self.terminals.lock().unwrap().insert(term.id().to_string(), term.clone());
                    if let Some(script) = command.and_then(Value::as_str) {
                        if !script.is_empty() {
                            term.write(&format!("{}\r", script.trim())).map_err(|e| wb_err(e, 400))?;
                        }
                    }
                    return Ok(term.read(0));
                }
                let id = data.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                let term = self.terminals.lock().unwrap().get(&id).cloned();
                let term = match term {
                    Some(t) if t.owner() == owner => t,
                    _ => return Err(wb_err("No such terminal in this session.", 404)),
                };
                match operation {
                    "input" => {
                        wb_require(
                            data.get("text").is_some_and(|v| v.is_string()),
                            "Terminal input must be text.",
                            400,
                        )?;
                        term.write(data.get("text").and_then(Value::as_str).unwrap_or(""))
                            .map_err(|e| wb_err(e, 400))?;
                    }
                    "resize" => {
                        let rows = data.get("rows").and_then(Value::as_i64).unwrap_or(30);
                        let cols = data.get("cols").and_then(Value::as_i64).unwrap_or(100);
                        term.resize(rows, cols);
                    }
                    "close" => {
                        term.close();
                        self.terminals.lock().unwrap().remove(&id);
                    }
                    _ => return Err(wb_err("Unknown terminal operation.", 400)),
                }
                Ok(json!({"ok": true}))
            }
            "open-folder" => {
                let prog = if cfg!(target_os = "macos") { "/usr/bin/open" } else { "xdg-open" };
                crate::workbench::run(&cwd, &[prog.to_string(), cwd.display().to_string()], 20).map_err(any_err)?;
                Ok(json!({"ok": true}))
            }
            "editor" => {
                let editor = if ds("editor").is_empty() { "code".to_string() } else { ds("editor") };
                wb_require(matches!(editor.as_str(), "code" | "cursor" | "windsurf" | "zed"), "Choose a supported editor.", 400)?;
                let target = inside(&cwd, &if ds("path").is_empty() { ".".into() } else { ds("path") }, true)?;
                let line: i64 = data.get("line").and_then(Value::as_i64).unwrap_or(1);
                let mut args: Vec<String> = vec![editor.clone()];
                if target.is_file() && editor != "zed" {
                    args.push("--goto".into());
                    args.push(format!("{}:{}", target.display(), line.max(1)));
                } else {
                    args.push(target.display().to_string());
                }
                crate::workbench::run(&cwd, &args, 20).map_err(any_err)?;
                Ok(json!({"ok": true}))
            }
            "save-as" | "promote" => {
                self.idle_folder(&cwd, false)?;
                let source = inside(&cwd, &if ds("path").is_empty() { ".".into() } else { ds("path") }, true)?;
                let raw = ds("destination");
                wb_require(raw.starts_with('/') || raw.starts_with('~'), "Choose an absolute destination path.", 400)?;
                let target = resolve(Path::new(&expand_user(&raw)));
                wb_require(!target.exists(), "The destination already exists. Choose a new name; nothing was overwritten.", 409)?;
                wb_require(target.parent().is_some_and(|p| p.is_dir()), "The destination's parent folder does not exist.", 400)?;
                wb_require(target != source && !source.ancestors().any(|a| a == target), "Choose a destination outside the source.", 400)?;
                if action == "promote" {
                    wb_require(session::project_path(&session::info(c.dir())).is_none(), "Only No project workspaces can be moved here.", 400)?;
                    wb_require(source == cwd, "Move the whole workspace, not a subdirectory.", 400)?;
                }
                if action == "promote" && data.get("move").is_some_and(truthy) {
                    self.idle_folder(&cwd, true)?;
                    wb_require(confirm, "Confirm moving the files; the old conversation stays in place.", 400)?;
                    let refs: Vec<Value> = [all_records(false), all_records(true)]
                        .concat()
                        .into_iter()
                        .filter(|s| resolve(Path::new(s.get("cwd").and_then(Value::as_str).unwrap_or("/"))) == cwd)
                        .collect();
                    wb_require(refs.len() == 1, "This workspace is shared with another conversation or Trash entry. Copy it instead, so the other conversation keeps its files.", 409)?;
                    wb_require(!cwd.join(".git").is_file(), "This is a linked worktree. Manage its location in Git instead.", 400)?;
                    move_path(&cwd, &target).map_err(any_err)?;
                    let _ = std::fs::create_dir_all(&cwd);
                    let _ = self.list_project(Some(&json!(target.display().to_string())), true);
                    return Ok(json!({"path": target.display().to_string(), "needs_trust": true, "original_kept": false}));
                }
                if source.is_dir() {
                    copy_path(&source, &target, true).map_err(any_err)?;
                } else {
                    std::fs::copy(&source, &target).map_err(any_err)?;
                }
                if action == "promote" {
                    let _ = self.list_project(Some(&json!(target.display().to_string())), true);
                    return Ok(json!({"path": target.display().to_string(), "needs_trust": true, "original_kept": true}));
                }
                Ok(json!({"path": target.display().to_string()}))
            }
            "git" => {
                self.idle_folder(&cwd, false)?;
                let root = wb_git_root(&cwd)?;
                let operation = ds("action");
                let paths_raw = data.get("paths").cloned().unwrap_or(json!([]));
                wb_require(
                    paths_raw.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
                    "Invalid paths.",
                    400,
                )?;
                let mut paths: Vec<String> = Vec::new();
                for p in paths_raw.as_array().unwrap() {
                    let inside_path = inside(&root, p.as_str().unwrap_or(""), false)?;
                    paths.push(inside_path.strip_prefix(&root).map(|x| x.display().to_string()).unwrap_or_default());
                }
                let ref_name = ds("branch");
                let git = |args: &[&str], timeout: u64| wb_git(&root, args, timeout);
                let mut out = String::new();
                match operation.as_str() {
                    "stage" | "unstage" | "discard" => {
                        wb_require(!paths.is_empty(), "Select at least one file.", 400)?;
                        let refs: Vec<&str> = paths.iter().map(|s| s.as_str()).collect();
                        out = match operation.as_str() {
                            "stage" => {
                                let mut a: Vec<&str> = vec!["add", "--"];
                                a.extend(refs.iter().copied());
                                git(&a, 20)?
                            }
                            "unstage" => {
                                if git(&["rev-parse", "--verify", "HEAD"], 20).is_ok() {
                                    let mut a: Vec<&str> = vec!["restore", "--staged", "--"];
                                    a.extend(refs.iter().copied());
                                    git(&a, 20)?
                                } else {
                                    let mut a: Vec<&str> = vec!["rm", "--cached", "--"];
                                    a.extend(refs.iter().copied());
                                    git(&a, 20)?
                                }
                            }
                            _ => {
                                wb_require(confirm, "Confirm discarding these unstaged changes.", 400)?;
                                let mut a: Vec<&str> = vec!["restore", "--worktree", "--"];
                                a.extend(refs.iter().copied());
                                git(&a, 20)?
                            }
                        };
                        Ok(json!({"output": out}))
                    }
                    "commit-all" | "commit-push" | "push-auto" | "create-pr" | "merge-back" => {
                        wb_require(operation == "commit-all" || confirm, "Confirm the push.", 400)?;
                        if operation == "commit-all" || operation == "commit-push" {
                            out = gitflow::commit_all(&root, &ds("message")).map_err(any_err)?;
                        }
                        if operation == "commit-push" || operation == "push-auto" {
                            out.push_str(&gitflow::push(&root).map_err(any_err)?);
                        }
                        if operation == "create-pr" {
                            if !ds("message").trim().is_empty() {
                                out = gitflow::commit_all(&root, &ds("message")).map_err(any_err)?;
                            }
                            let mut result = gitflow::create_pr(&root, &ds("title"), &ds("body")).map_err(any_err)?;
                            if let Some(obj) = result.as_object_mut() {
                                obj.insert("commit".into(), json!(out));
                            }
                            return Ok(result);
                        }
                        if operation == "merge-back" {
                            return gitflow::merge_back(&root).map_err(any_err);
                        }
                        Ok(json!({"output": out}))
                    }
                    "commit" => {
                        let message = ds("message");
                        wb_require(!message.trim().is_empty(), "Write a commit message.", 400)?;
                        let truncated: String = message.chars().take(10_000).collect();
                        out = git(&["commit", "-m", &truncated], 120)?;
                        Ok(json!({"output": out}))
                    }
                    "remote-add" | "remote-remove" => {
                        let name = ds("name");
                        wb_require(!name.is_empty() && name_chars(&name, true), "Choose a valid remote name.", 400)?;
                        wb_require(confirm, "Confirm the remote configuration change.", 400)?;
                        if operation == "remote-add" {
                            let url = ds("url");
                            let valid = url.starts_with("https://")
                                || {
                                    // user@host:path shaped Git URL
                                    let scp = url.split_once('@').and_then(|(_, rest)| rest.split_once(':'));
                                    scp.is_some_and(|(host, path)| {
                                        !host.is_empty()
                                            && host.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
                                            && !path.is_empty()
                                            && path.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '/' | '+'))
                                    })
                                };
                            wb_require(valid, "Use an HTTPS or user@host:repository Git URL.", 400)?;
                            if url.starts_with("https://") {
                                crate::workbench::endpoint(&json!(url)).map_err(any_err)?;
                            }
                            out = git(&["remote", "add", &name, &url], 20)?;
                        } else {
                            out = git(&["remote", "remove", &name], 20)?;
                        }
                        Ok(json!({"output": out}))
                    }
                    "branch-delete" => {
                        git(&["check-ref-format", "--branch", &ref_name], 20)?;
                        wb_require(confirm && !ref_name.starts_with('-'), "Confirm deleting the merged branch.", 400)?;
                        out = git(&["branch", "--delete", "--", &ref_name], 20)?;
                        Ok(json!({"output": out}))
                    }
                    "fetch" | "pull" | "push" => {
                        wb_require(confirm, "Confirm the remote operation.", 400)?;
                        let mut extra: Vec<String> = Vec::new();
                        if operation == "pull" {
                            extra.push("--ff-only".into());
                        }
                        if operation == "push" && data.get("upstream").is_some_and(truthy) {
                            let remote = ds("upstream");
                            let remotes = git(&["remote"], 20)?;
                            wb_require(remotes.lines().any(|l| l == remote), "Choose a configured remote.", 400)?;
                            let branch = git(&["branch", "--show-current"], 20)?.trim().to_string();
                            wb_require(!branch.is_empty(), "Switch to a branch before setting its upstream.", 400)?;
                            extra = vec!["--set-upstream".into(), remote, branch];
                        }
                        let mut args: Vec<&str> = vec![operation.as_str()];
                        args.extend(extra.iter().map(|s| s.as_str()));
                        out = git(&args, 120)?;
                        Ok(json!({"output": out}))
                    }
                    "switch" | "branch" | "merge" | "worktree-add" => {
                        git(&["check-ref-format", "--branch", &ref_name], 20)?;
                        wb_require(!ref_name.starts_with('-'), "Invalid branch.", 400)?;
                        if operation == "worktree-add" {
                            let parent = config::home().join("worktrees");
                            std::fs::create_dir_all(&parent).map_err(any_err)?;
                            let sanitized: String = ref_name.chars().map(|ch| if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-') { ch } else { '-' }).take(60).collect();
                            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
                            let target = parent.join(format!("{sanitized}-{nanos}"));
                            out = git(&["worktree", "add", "-b", &ref_name, target.to_str().unwrap_or("")], 20)?;
                            let _ = self.list_project(Some(&json!(target.display().to_string())), true);
                            return Ok(json!({"output": out, "path": target.display().to_string()}));
                        }
                        let args: Vec<&str> = match operation.as_str() {
                            "switch" => vec!["switch", &ref_name],
                            "branch" => vec!["switch", "-c", &ref_name],
                            _ => vec!["merge", "--no-edit", &ref_name],
                        };
                        out = git(&args, 120)?;
                        Ok(json!({"output": out}))
                    }
                    "worktree-remove" => {
                        let raw = ds("path");
                        wb_require(!raw.is_empty(), "Select a worktree.", 400)?;
                        let target = resolve(Path::new(&raw));
                        let status = git_status(&root)?;
                        let known = status
                            .get("worktrees")
                            .and_then(Value::as_array)
                            .is_some_and(|ws| ws.iter().any(|w| resolve(Path::new(w.get("worktree").and_then(Value::as_str).unwrap_or(""))) == target));
                        wb_require(known, "Unknown worktree.", 400)?;
                        wb_require(target != root, "Cannot remove the current worktree.", 400)?;
                        wb_require(confirm, "Confirm removing the clean worktree.", 400)?;
                        self.idle_folder(&target, true)?;
                        let in_use = all_records(false)
                            .iter()
                            .any(|s| resolve(Path::new(s.get("cwd").and_then(Value::as_str).unwrap_or("/"))) == target);
                        wb_require(!in_use, "Move active conversations to Trash before removing their worktree.", 409)?;
                        out = git(&["worktree", "remove", "--", target.to_str().unwrap_or("")], 20)?;
                        Ok(json!({"output": out}))
                    }
                    "stash" | "stash-pop" => {
                        let args: Vec<&str> = if operation == "stash" { vec!["stash", "push", "-u"] } else { vec!["stash", "pop"] };
                        out = git(&args, 20)?;
                        Ok(json!({"output": out}))
                    }
                    _ => Err(wb_err("Unknown Git operation.", 400)),
                }
            }
            _ => Err(wb_err("Not found.", 404)),
        }
    }
}

// ---- HTTP transport --------------------------------------------------------------------------------------------------- #

enum Outcome {
    Bytes { status: u16, body: Vec<u8>, content_type: String, headers: Vec<(String, String)> },
    Events { controller: Arc<Controller>, after: Option<i64> },
}

impl Outcome {
    fn json(value: Value) -> Outcome {
        Outcome::Bytes {
            status: 200,
            body: serde_json::to_vec(&value).unwrap_or_default(),
            content_type: "application/json; charset=utf-8".to_string(),
            headers: Vec::new(),
        }
    }
    fn bytes(status: u16, body: Vec<u8>, content_type: &str, headers: Vec<(String, String)>) -> Outcome {
        Outcome::Bytes { status, body, content_type: content_type.to_string(), headers }
    }
}

type RouteResult = Result<Outcome, ApiError>;

struct Request {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    fn query_str(&self, name: &str) -> String {
        self.query.get(name).cloned().unwrap_or_default()
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        303 => "See Other",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        _ => "OK",
    }
}

fn write_reply(writer: &mut TcpStream, status: u16, body: &[u8], content_type: &str, headers: &[(String, String)]) -> bool {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n",
        status,
        reason_phrase(status),
        content_type,
        body.len()
    );
    for (key, value) in headers {
        head.push_str(&format!("{key}: {value}\r\n"));
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes()).is_ok() && writer.write_all(body).is_ok() && writer.flush().is_ok()
}

fn write_api_error(writer: &mut TcpStream, err: ApiError) -> bool {
    let body = serde_json::to_vec(&err.payload).unwrap_or_default();
    write_reply(writer, err.status, &body, "application/json; charset=utf-8", &[])
}

fn unexpected_api(detail: &str) -> ApiError {
    ApiError {
        status: 500,
        payload: json!({
            "error": "Something went wrong in Freehand's local service. Try again; if it happens again, Service health in Settings has diagnostics to copy.",
            "detail": detail.chars().take(2000).collect::<String>(),
            "code": "error",
        }),
    }
}

/// Who is asking: this server's own Host (and Origin, for a changing request), carrying the startup token in the
/// cookie the page was handed or as a bearer token (how the desktop app calls the background server).
fn allowed(hub: &Hub, req: &Request, changing: bool) -> bool {
    let origins = hub.own_origins();
    let host_ok = req.header("host").is_some_and(|host| origins.iter().any(|o| o == &format!("http://{host}")));
    if !host_ok {
        return false;
    }
    if let Some(origin) = req.header("origin") {
        if !origins.iter().any(|o| o == origin) {
            return false;
        }
    }
    if changing {
        let ctype = req.header("content-type").unwrap_or("");
        if ctype.split(';').next().unwrap_or("").trim() != "application/json" {
            return false;
        }
    }
    let mut given = String::new();
    if let Some(cookie_header) = req.header("cookie") {
        for part in cookie_header.split(';') {
            let part = part.trim();
            if let Some((name, value)) = part.split_once('=') {
                if name == hub.cookie_name() {
                    given = value.to_string();
                }
            }
        }
    }
    if let Some(bearer) = req.header("authorization") {
        if let Some(token) = bearer.strip_prefix("Bearer ") {
            given = token.to_string();
        }
    }
    constant_time_eq(given.as_bytes(), hub.token.as_bytes())
}

static SIGNAL_SHUTDOWN: std::sync::OnceLock<Arc<AtomicBool>> = std::sync::OnceLock::new();

#[cfg(unix)]
extern "C" fn on_signal(_sig: libc::c_int) {
    if let Some(flag) = SIGNAL_SHUTDOWN.get() {
        flag.store(true, Ordering::SeqCst);
    }
}

/// Stop serving when the process gets SIGINT/SIGTERM (a terminal's Ctrl-C, a service manager's stop).
#[cfg(unix)]
pub fn install_signal_shutdown(flag: Arc<AtomicBool>) {
    let _ = SIGNAL_SHUTDOWN.set(flag);
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
    }
}

#[cfg(not(unix))]
pub fn install_signal_shutdown(_flag: Arc<AtomicBool>) {}

/// The HTTP server: a loopback listener, one thread per connection. `serve` blocks until `shutdown` is called
/// (by the shutdown route, the idle watcher, or a signal); `spawn` runs it on a thread, which is how the tests
/// and the background daemon drive it.
pub struct WebServer {
    pub hub: Arc<Hub>,
    listener: TcpListener,
    pub addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
}

impl WebServer {
    pub fn bind(cwd: &Path, port: u16) -> std::io::Result<WebServer> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let addr = listener.local_addr()?;
        let hub = Arc::new(Hub::new(cwd));
        hub.set_port(addr.port());
        Ok(WebServer { hub, listener, addr, shutdown: Arc::new(AtomicBool::new(false)) })
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// The address `freehand web` prints/opens: carries the token once; the page exchanges it for a cookie.
    pub fn address(&self) -> String {
        format!("http://127.0.0.1:{}/?token={}", self.addr.port(), self.hub.token)
    }

    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        self.shutdown.clone()
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    pub fn serve(&self) {
        let _ = self.listener.set_nonblocking(true);
        while !self.is_shutdown() {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let hub = self.hub.clone();
                    let flag = self.shutdown.clone();
                    std::thread::spawn(move || handle_connection(hub, flag, stream));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(25)),
            }
        }
    }

    pub fn spawn(self: Arc<Self>) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || self.serve())
    }

    /// Stop what is running so every transcript is left closed (upstream's `server_close`).
    pub fn close(&self) {
        self.hub.close();
    }
}

pub fn make_server(cwd: &Path, port: u16) -> std::io::Result<WebServer> {
    WebServer::bind(cwd, port)
}

pub fn address(server: &WebServer) -> String {
    server.address()
}

fn read_head(reader: &mut std::io::BufReader<TcpStream>) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut buf: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => return None,
            Ok(_) => {
                buf.push(byte[0]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.windows(2).any(|w| w == b"\n\n") {
                    return Some(buf);
                }
                if buf.len() > 65_536 {
                    return Some(buf);
                }
            }
            Err(_) => return None,
        }
    }
}

fn handle_connection(hub: Arc<Hub>, flag: Arc<AtomicBool>, mut stream: TcpStream) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let write_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut writer = write_stream;
    let mut reader = std::io::BufReader::new(stream);

    let Some(head) = read_head(&mut reader) else { return };
    let head_text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = head_text.lines();
    let Some(request_line) = lines.next() else { return };
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        let _ = write_reply(&mut writer, 400, b"Bad request.\n", "text/plain; charset=utf-8", &[]);
        return;
    }
    let method = parts[0].to_string();
    let target = parts[1].to_string();
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_lowercase(), value.trim().to_string()));
        }
    }
    let (path, query_string) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.clone(), String::new()),
    };
    let query = parse_query(&query_string);
    let mut req = Request { method: method.clone(), path: path.clone(), query, headers, body: Vec::new() };

    hub.touch();

    if method == "GET" {
        // The address `freehand web` opened: keep the token, drop it from the address bar.
        if req.path == "/" && req.query.contains_key("token") {
            let origins = hub.own_origins();
            let host_ok = req.header("host").is_some_and(|h| origins.iter().any(|o| o == &format!("http://{h}")));
            let ok = host_ok && constant_time_eq(req.query_str("token").as_bytes(), hub.token.as_bytes());
            if ok {
                let cookie = format!("{}={}; HttpOnly; SameSite=Strict; Path=/", hub.cookie_name(), hub.token);
                let _ = write_reply(
                    &mut writer,
                    303,
                    b"",
                    "text/plain; charset=utf-8",
                    &[("Location".to_string(), "/".to_string()), ("Set-Cookie".to_string(), cookie)],
                );
            } else {
                let _ = write_reply(&mut writer, 403, b"This link is not valid for the running server.\n", "text/plain; charset=utf-8", &[]);
            }
            return;
        }
        if !allowed(&hub, &req, false) {
            let _ = write_reply(
                &mut writer,
                403,
                b"Open Freehand with the address `freehand web` printed; this one carries no sign-in.\n",
                "text/plain; charset=utf-8",
                &[],
            );
            return;
        }
        if let Some((data, kind)) = static_asset(&req.path) {
            let body = if req.path == "/" { themed(data) } else { data.to_vec() };
            let _ = write_reply(
                &mut writer,
                200,
                &body,
                kind,
                &[(
                    "Content-Security-Policy".to_string(),
                    "default-src 'self'; img-src 'self' data: blob: https://www.google.com https://*.gstatic.com; \
                     frame-src 'self' blob: http://localhost:* http://127.0.0.1:*; frame-ancestors 'none'"
                        .to_string(),
                )],
            );
            return;
        }
        let route_parts: Vec<String> = req.path.split('/').filter(|s| !s.is_empty()).map(str::to_string).collect();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hub_get(&hub, &req.path, &route_parts, &req.query)));
        dispatch_outcome(&mut writer, &flag, result);
        return;
    }

    if method == "POST" {
        if !allowed(&hub, &req, true) {
            // The body is not read: the connection cannot carry another request, which would start inside it.
            let _ = write_api_error(
                &mut writer,
                ApiError { status: 403, payload: json!({"error": "This request did not come from Freehand's own page.", "code": "forbidden"}) },
            );
            return;
        }
        // Body: Content-Length bytes of JSON (an empty body is an empty object).
        let length_text = req.header("content-length").unwrap_or("").trim().to_string();
        let length: usize = match length_text.parse() {
            Ok(n) => n,
            Err(_) if length_text.is_empty() => 0,
            Err(_) => {
                let _ = write_api_error(&mut writer, ApiError::new(400, "Invalid Content-Length header."));
                return;
            }
        };
        if length > BODY_MAX {
            let _ = write_api_error(&mut writer, ApiError::new(413, "The request is too large."));
            return;
        }
        let mut body = vec![0u8; length];
        {
            use std::io::Read as _;
            if reader.read_exact(&mut body).is_err() {
                return;
            }
        }
        req.body = body;
        let data: Map<String, Value> = if req.body.is_empty() {
            Map::new()
        } else {
            match serde_json::from_slice::<Value>(&req.body) {
                Ok(Value::Object(map)) => map,
                Ok(_) => {
                    let _ = write_api_error(&mut writer, ApiError::new(400, "The request body must be a JSON object."));
                    return;
                }
                Err(_) => {
                    let _ = write_api_error(&mut writer, ApiError::new(400, "The request body is not JSON."));
                    return;
                }
            }
        };
        let route_parts: Vec<String> = req.path.split('/').filter(|s| !s.is_empty()).map(str::to_string).collect();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hub_post(&hub, &route_parts, &data)));
        dispatch_outcome(&mut writer, &flag, result);
        return;
    }

    let _ = write_api_error(&mut writer, ApiError::new(501, "Unsupported method."));
}

fn dispatch_outcome(writer: &mut TcpStream, flag: &Arc<AtomicBool>, result: Result<RouteResult, Box<dyn std::any::Any + Send>>) {
    match result {
        Ok(Ok(Outcome::Bytes { status, body, content_type, headers })) => {
            let _ = write_reply(writer, status, &body, &content_type, &headers);
        }
        Ok(Ok(Outcome::Events { controller, after })) => {
            stream_events(writer, controller, after, flag);
        }
        Ok(Err(err)) => {
            let _ = write_api_error(writer, err);
        }
        Err(_) => {
            let _ = write_api_error(writer, unexpected_api("the request handler panicked"));
        }
    }
}

/// Server-sent events: the session's state first, then any missed buffered events (Last-Event-ID), then live.
fn stream_events(writer: &mut TcpStream, controller: Arc<Controller>, after: Option<i64>, flag: &Arc<AtomicBool>) {
    let (missed, rx, hello_seq, listener_id) = controller.subscribe(after);
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n";
    if writer.write_all(head.as_bytes()).is_err() {
        controller.remove_listener(listener_id);
        return;
    }
    let _ = writer.flush();
    let mut pending: std::collections::VecDeque<Value> = std::collections::VecDeque::new();
    pending.push_back(json!({"type": "hello", "state": controller.state(), "resumed": missed.is_some(), "seq": hello_seq}));
    for event in missed.unwrap_or_default() {
        pending.push_back(event);
    }
    while !flag.load(Ordering::SeqCst) {
        let event: Option<Value> = if let Some(next) = pending.pop_front() {
            Some(next)
        } else {
            match rx.recv_timeout(Duration::from_secs_f64(PING_S)) {
                Ok(value) => Some(value),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };
        let data = match &event {
            Some(value) => {
                let eid = value.get("seq").map(|seq| format!("id: {seq}\n")).unwrap_or_default();
                format!("{eid}data: {}\n\n", serde_json::to_string(value).unwrap_or_default())
            }
            None => ": ping\n\n".to_string(),
        };
        if writer.write_all(data.as_bytes()).is_err() || writer.flush().is_err() {
            break;
        }
    }
    controller.remove_listener(listener_id);
}

// ---- GET routes ------------------------------------------------------------------------------------------------------- //

fn discovery_failure(err: &crate::ui::ModelsError) -> ApiError {
    let (code, message) = connections::discovery_error(err);
    ApiError::with_code(502, message, &format!("discovery_{code}"))
}

fn is_sha(text: &str) -> bool {
    (7..=64).contains(&text.len()) && text.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

fn dir_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The export file name, cleaned of what a file name cannot hold (upstream's two substitutions, by hand).
fn export_title(title: &str) -> String {
    let filtered: String = title
        .chars()
        .filter(|c| !matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') && (*c as u32) >= 0x20)
        .collect();
    let mut out = String::new();
    let mut last_dash = false;
    for c in filtered.chars() {
        if c.is_whitespace() || c == '.' {
            if !out.is_empty() && !last_dash {
                out.push('-');
                last_dash = true;
            }
        } else {
            out.push(c);
            last_dash = c == '-';
        }
    }
    out.trim_matches(|c| c == '-' || c == '_').chars().take(80).collect()
}

fn hub_get(hub: &Hub, path: &str, parts: &[String], query: &BTreeMap<String, String>) -> RouteResult {
    let q = |key: &str| query.get(key).cloned().unwrap_or_default();
    let seg = parts.get(2).map(|s| s.as_str()).unwrap_or("");

    if parts == ["api", "workbench", "bootstrap.js"] {
        let values = serde_json::to_string(&wb_state_read()).unwrap_or_default().replace('<', "\\u003c");
        let body = format!("window.freehandSavedState={values};");
        return Ok(Outcome::bytes(200, body.into_bytes(), "text/javascript; charset=utf-8", Vec::new()));
    }
    if parts.len() == 3 && parts[..2] == ["api", "workbench"] {
        let data: Map<String, Value> = query.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect();
        return Ok(Outcome::json(hub.wb_get(seg, &data)?));
    }
    if parts.len() == 4 && parts[..2] == ["api", "sessions"] && parts[3] == "pdf" {
        let c = hub.controller(seg)?;
        let file = linked_file(&c, &q("path"))?;
        let info = file_preview(&file)?;
        if info.get("kind").and_then(Value::as_str) != Some("pdf") {
            return Err(ApiError::new(415, "Not a PDF."));
        }
        let mut body = Vec::new();
        {
            use std::io::Read as _;
            let mut stream = std::fs::File::open(&file).map_err(|_| ApiError::new(404, "This file could not be found or read."))?;
            let mut chunk = [0u8; 8192];
            loop {
                let n = stream.read(&mut chunk).map_err(|_| ApiError::new(404, "This file could not be found or read."))?;
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n]);
                if body.len() as u64 > PDF_PREVIEW_MAX {
                    // one byte past the limit decides 413, exactly as the upstream read(30_000_001) does
                    return Err(ApiError::new(413, "PDF is too large."));
                }
            }
        }
        return Ok(Outcome::bytes(
            200,
            body,
            "application/pdf",
            vec![
                ("Content-Disposition".to_string(), "inline".to_string()),
                ("Content-Security-Policy".to_string(), "sandbox; frame-ancestors 'self'".to_string()),
            ],
        ));
    }
    if parts == ["api", "ping"] {
        // Desktop heartbeat and build replacement safety.
        return Ok(Outcome::json(json!({
            "build": hub.build(),
            "version": crate::VERSION,
            "busy": hub.busy() || hub.terminals_running(),
            "pid": std::process::id(),
        })));
    }
    if parts == ["api", "state"] {
        let limit = query
            .get("projects")
            .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
            .and_then(|s| s.parse().ok())
            .unwrap_or(MAX_LISTED);
        let mut every: Vec<Option<String>> = q("all").split('\n').filter(|s| !s.is_empty()).map(|s| Some(s.to_string())).collect();
        if q("all_no_project") == "1" {
            every.push(None);
        }
        let location = hub.location_q(query)?;
        return Ok(Outcome::json(hub.overview(location.as_deref(), limit, &every)?));
    }
    if parts == ["api", "models"] {
        // Before there is a session: what one started here could use.
        let location = hub.location_q(query)?;
        let base = location.clone().unwrap_or_else(|| hub.cwd.clone());
        let cfg = match query.get("connection").filter(|s| !s.is_empty()) {
            Some(cid) => connections::picker_config(cid, &base).map_err(any_err)?,
            None => session::new_config(&base, true, None),
        };
        return Ok(Outcome::json(ui::models_reply(&cfg).map_err(|e| discovery_failure(&e))?));
    }
    if parts.len() == 3 && parts[..2] == ["api", "model-icons"] && seg.ends_with(".svg") {
        let slug = &seg[..seg.len() - 4];
        let Some(body) = modelicons::svg(slug) else {
            return Err(ApiError::new(404, "No such icon."));
        };
        // A fetched SVG is shown as an image only; were it opened, it runs nothing.
        return Ok(Outcome::bytes(
            200,
            body,
            "image/svg+xml",
            vec![
                ("Cache-Control".to_string(), "max-age=604800".to_string()),
                (
                    "Content-Security-Policy".to_string(),
                    "sandbox; default-src 'none'; style-src 'unsafe-inline'".to_string(),
                ),
            ],
        ));
    }
    if parts == ["api", "archived"] {
        // A project's archived sessions, which the list leaves out.
        let project: Option<String> = if q("no_project") == "1" { None } else { Some(q("path")) };
        let hits: Vec<Value> = session::all_sessions()
            .into_iter()
            .filter(|s| truthy(s.get("archived").unwrap_or(&Value::Null)) && truthy(s.get("interactive").unwrap_or(&Value::Null)))
            .filter(|s| session::project_path(s) == project)
            .map(|s| hub.row(&s))
            .collect();
        return Ok(Outcome::json(json!({"hits": hits})));
    }
    if parts == ["api", "commands"] {
        let sid = q("session");
        let location = hub.location_q(query)?;
        let controller = if sid.is_empty() { None } else { Some(hub.controller(&sid)?) };
        return Ok(Outcome::json(json!({"commands": hub.commands(location.as_deref(), controller.as_deref())})));
    }
    if parts == ["api", "settings"] {
        let location = hub.location_q(query)?;
        return Ok(Outcome::json(hub.settings(location.as_deref())?));
    }
    if parts == ["api", "search"] {
        let needle: String = q("q").chars().take(200).collect();
        let location = hub.location_q(query)?;
        return Ok(Outcome::json(json!({
            "hits": hub.search(&needle, 40),
            "projects": hub.found_projects(&needle, location.as_deref()),
        })));
    }
    if parts == ["api", "files"] {
        let location = hub.location_q(query)?;
        let files = location.as_ref().map(|cwd| hub.files(cwd, &q("q"))).unwrap_or_default();
        return Ok(Outcome::json(json!({"files": files})));
    }
    if parts.len() == 4 && parts[..2] == ["api", "mcp"] && parts[3] == "tools" {
        let name = seg;
        let Some(spec) = mcp::servers(&session::load_settings()).into_iter().find(|(n, _)| n == name).map(|(_, s)| s) else {
            return Err(ApiError::new(404, "No such MCP server."));
        };
        let mut client = crate::acp_mcp::open_client(name, &spec, 30.0)
            .map_err(|e| ApiError::new(502, format!("{name}: {e}")))?;
        let listed = client.tools();
        client.close();
        let tools = listed.map_err(|e| ApiError::new(502, format!("{name}: {e}")))?;
        let rows: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.get("name").cloned().unwrap_or(Value::Null),
                    "description": t.get("description").and_then(Value::as_str).unwrap_or("").trim().chars().take(400).collect::<String>(),
                })
            })
            .collect();
        return Ok(Outcome::json(json!({"tools": rows})));
    }
    if parts.len() == 3 && parts[..2] == ["api", "sessions"] {
        let c = hub.controller(seg)?;
        return Ok(Outcome::json(json!({"state": c.state(), "history": history(c.dir())})));
    }
    if parts.len() == 5 && parts[..2] == ["api", "sessions"] && (parts[3] == "images" || parts[3] == "queued-images") {
        if !picture_name(&parts[4]) {
            return Err(ApiError::new(404, "No such image."));
        }
        let mut folder = hub.controller(seg)?.dir().to_path_buf();
        if parts[3] == "queued-images" {
            folder = folder.join(".state").join("queue");
        }
        let path = folder.join("images").join(&parts[4]);
        if !path.is_file() {
            return Err(ApiError::new(404, "No such image."));
        }
        let kind = match suffix_of(Path::new(&parts[4])).as_str() {
            ".png" => "image/png",
            ".jpg" => "image/jpeg",
            ".gif" => "image/gif",
            ".webp" => "image/webp",
            _ => return Err(ApiError::new(404, "No such image.")),
        };
        let body = std::fs::read(&path).map_err(|_| ApiError::new(404, "No such image."))?;
        return Ok(Outcome::bytes(200, body, kind, vec![("Cache-Control".to_string(), "private, max-age=86400".to_string())]));
    }
    if parts.len() == 4 && parts[..2] == ["api", "sessions"] {
        let c = hub.controller(seg)?;
        match parts[3].as_str() {
            "file" => {
                let (data, kind) = c.image_file(&q("path")).map_err(|e| {
                    if e.contains("too large") {
                        ApiError::new(413, e)
                    } else {
                        ApiError::new(404, e)
                    }
                })?;
                return Ok(Outcome::bytes(200, data, &kind, vec![("Cache-Control".to_string(), "no-store".to_string())]));
            }
            "file-info" => {
                let path = linked_file(&c, &q("path"))?;
                return Ok(Outcome::json(linked_file_info(&path)));
            }
            "file-preview" => {
                let path = linked_file(&c, &q("path"))?;
                let mut info = file_preview(&path)?;
                if info.get("kind").and_then(Value::as_str) == Some("html") {
                    let url = hub.html_previews.url(&path);
                    if let Some(obj) = info.as_object_mut() {
                        obj.insert("preview_url".into(), json!(url));
                    }
                }
                return Ok(Outcome::json(info));
            }
            "download" => {
                let path = linked_file(&c, &q("path"))?;
                let body = match std::fs::metadata(&path) {
                    Ok(meta) if meta.len() > DOWNLOAD_MAX => {
                        return Err(ApiError::new(413, "This file is too large to download here. Use Show in folder instead."));
                    }
                    Ok(_) => match std::fs::read(&path) {
                        Ok(bytes) => bytes,
                        Err(_) => return Err(ApiError::new(404, "This file could not be found or read.")),
                    },
                    Err(_) => return Err(ApiError::new(404, "This file could not be found or read.")),
                };
                if body.len() as u64 > DOWNLOAD_MAX {
                    return Err(ApiError::new(413, "This file is too large to download here. Use Show in folder instead."));
                }
                // Never serve model-written HTML/SVG as our page's origin, even when opened outside the UI.
                let disposition = format!(
                    "attachment; filename=download; filename*=UTF-8''{}",
                    percent_encode(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
                );
                return Ok(Outcome::bytes(
                    200,
                    body,
                    "application/octet-stream",
                    vec![
                        ("Content-Disposition".to_string(), disposition),
                        (
                            "Content-Security-Policy".to_string(),
                            "sandbox; default-src 'none'; frame-ancestors 'none'".to_string(),
                        ),
                    ],
                ));
            }
            "changes" => {
                for name in ["commit", "to"] {
                    if let Some(value) = query.get(name) {
                        if !value.is_empty() && !is_sha(value) {
                            return Err(ApiError::new(400, "That is not a checkpoint."));
                        }
                    }
                }
                let done = c
                    .changes(query.get("commit").map(|s| s.as_str()), query.get("to").map(|s| s.as_str()))
                    .map_err(ctrl_err)?;
                return Ok(Outcome::json(done));
            }
            "rewind-preview" => {
                let n = query.get("n").and_then(|s| s.parse::<i64>().ok()).unwrap_or(-1);
                let index = if n < 0 { usize::MAX } else { n as usize };
                let mut preview = c.rewind_preview(index).map_err(ctrl_err)?;
                if hub.idle_folder(&c.workdir(), false).is_err() {
                    preview = json!({
                        "files": [],
                        "off": "Another conversation is working in this folder. Only the conversation will be undone.",
                    });
                }
                return Ok(Outcome::json(preview));
            }
            "context" => return Ok(Outcome::json(c.context())),
            "export" => {
                let md = q("format") == "md";
                let body = if md {
                    session::export_markdown(c.dir())
                } else {
                    export::export_html(c.dir())
                };
                let ext = if md { "md" } else { "html" };
                let raw_title = session::info(c.dir()).get("title").and_then(Value::as_str).unwrap_or("").to_string();
                let title = export_title(&raw_title);
                let fallback = dir_name(c.dir());
                let plain_source = if title.is_empty() { fallback.clone() } else { title.clone() };
                let plain: String = plain_source.chars().filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '-').collect();
                let plain = plain.trim_matches(|ch| ch == '-' || ch == '_');
                let plain = if plain.is_empty() { fallback.as_str() } else { plain };
                let wide_name = format!("freehand-{}.{}", if title.is_empty() { fallback.as_str() } else { title.as_str() }, ext);
                let disposition = format!(
                    "attachment; filename=\"freehand-{plain}.{ext}\"; filename*=UTF-8''{}",
                    percent_encode(&wide_name)
                );
                let kind = if md { "text/markdown; charset=utf-8" } else { "text/html; charset=utf-8" };
                return Ok(Outcome::bytes(
                    200,
                    body.into_bytes(),
                    kind,
                    vec![
                        ("Content-Disposition".to_string(), disposition),
                        ("Content-Security-Policy".to_string(), "sandbox".to_string()),
                    ],
                ));
            }
            "models" => {
                let cfg = c.cfg_value();
                return Ok(Outcome::json(ui::models_reply(&cfg).map_err(|e| discovery_failure(&e))?));
            }
            "events" => {
                let raw_after = q("after");
                let after = if !raw_after.is_empty() && raw_after.chars().all(|ch| ch.is_ascii_digit()) {
                    raw_after.parse::<i64>().ok()
                } else {
                    None
                };
                return Ok(Outcome::Events { controller: c, after });
            }
            _ => {}
        }
    }
    let _ = path;
    Err(ApiError::new(404, "Not found."))
}

// ---- POST routes ------------------------------------------------------------------------------------------------------ //

fn merged(mut base: Value, extra: &[(&str, Value)]) -> Value {
    if let Some(obj) = base.as_object_mut() {
        for (key, value) in extra {
            obj.insert(key.to_string(), value.clone());
        }
    }
    base
}

fn int_n(data: &Map<String, Value>) -> i64 {
    data.get("n").and_then(Value::as_f64).map(|f| f as i64).unwrap_or(-1)
}

fn hub_post(hub: &Hub, parts: &[String], data: &Map<String, Value>) -> RouteResult {
    if parts == ["api", "model-icons"] {
        // The brand icons of model names, asked for in one batch.
        let asked = data.get("models").and_then(Value::as_array).cloned().unwrap_or_default();
        let names: Vec<String> = asked
            .iter()
            .take(1000)
            .filter_map(|n| match n {
                Value::String(s) if !s.is_empty() => Some(s.chars().take(200).collect()),
                Value::Null | Value::Bool(false) => None,
                other => Some(other.to_string().chars().take(200).collect()),
            })
            .collect();
        let refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        return Ok(Outcome::json(json!({"icons": Value::Object(modelicons::icons_for(&refs))})));
    }
    if parts.len() == 3 && parts[..2] == ["api", "workbench"] {
        return Ok(Outcome::json(hub.wb_post(&parts[2], data)?));
    }
    if parts == ["api", "shutdown"] {
        // A background server being replaced by a newer build.
        let Some(hook) = hub.on_shutdown() else {
            return Err(ApiError::new(404, "Not found."));
        };
        if hub.busy() {
            return Err(ApiError::new(409, "Something is running here."));
        }
        hook();
        return Ok(Outcome::json(json!({"ok": true})));
    }
    if parts == ["api", "trust"] {
        let folder = hub.folder(data.get("cwd"))?;
        session::set_trust(&folder, data.get("trusted").is_some_and(truthy)).map_err(any_err)?;
        return Ok(Outcome::json(json!({"ok": true})));
    }
    if parts == ["api", "sessions"] {
        let location = hub.location(data)?;
        let created = hub.create(location.as_deref(), data.get("worktree"))?;
        return Ok(Outcome::json(json!({"id": dir_name(created.dir())})));
    }
    if parts == ["api", "projects"] {
        let listed = !data.get("remove").is_some_and(truthy);
        let path = hub.list_project(data.get("path"), listed)?;
        return Ok(Outcome::json(json!({"path": path})));
    }
    if parts == ["api", "settings"] {
        let key = data_str(data, "key");
        let value = data.get("value").cloned().unwrap_or(Value::Null);
        let known = settings_spec().iter().find(|(name, _)| *name == key.as_str()).map(|(_, values)| values.contains(&value));
        let typed = !matches!(key.as_str(), "progress_updates" | "next_question") || value.is_null() || value.is_boolean();
        if known != Some(true) || !typed {
            return Err(ApiError::new(400, format!("{key} cannot be set to that here.")));
        }
        if value.is_null() {
            let mut kept = session::read_settings().map_err(any_err)?;
            if let Some(obj) = kept.as_object_mut() {
                obj.remove(&key);
            }
            session::write_settings(&kept).map_err(any_err)?;
        } else {
            session::save_setting(&key, value).map_err(any_err)?;
        }
        let location = hub.location(data)?;
        return Ok(Outcome::json(hub.settings(location.as_deref())?));
    }
    if parts == ["api", "login"] {
        let service = data_str(data, "service");
        if service == "chatgpt" || service == "copilot" {
            // No OAuth listener in this build: the stub points at the terminal sign-in.
            return Ok(Outcome::json(json!({"signin": hub.sign_in(&service)})));
        }
        hub.save_key(&service, &data_str(data, "key"), data.get("default").is_some_and(truthy))?;
        let location = hub.location(data)?;
        return Ok(Outcome::json(hub.settings(location.as_deref())?));
    }
    if parts == ["api", "provider"] {
        hub.use_service(&data_str(data, "service"))?;
        let location = hub.location(data)?;
        return Ok(Outcome::json(hub.settings(location.as_deref())?));
    }
    if parts == ["api", "logout"] {
        hub.sign_out(&data_str(data, "service"))?;
        let location = hub.location(data)?;
        return Ok(Outcome::json(hub.settings(location.as_deref())?));
    }
    if parts == ["api", "mcp"] {
        let name = data_str(data, "name");
        let mut raw: Map<String, Value> = session::load_settings()
            .get("mcp_servers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if data.get("remove").is_some_and(truthy) {
            raw.remove(&name);
            session::save_setting("mcp_servers", Value::Object(raw)).map_err(any_err)?;
            let location = hub.location(data)?;
            return Ok(Outcome::json(hub.settings(location.as_deref())?));
        }
        let valid_name = name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
        if !valid_name {
            return Err(ApiError::new(400, "A server's name is letters, digits, `_`, `.` and `-`."));
        }
        let mut data = data.clone();
        if data.contains_key("command_line") || data.contains_key("pairs_line") {
            let (argv, pairs) = parse_mcp(&data_str(&data, "command_line"), &data_str(&data, "pairs_line"))?;
            data.insert("argv".into(), json!(argv));
            data.insert(
                "pairs".into(),
                Value::Object(pairs.into_iter().map(|(k, v)| (k, Value::String(v))).collect()),
            );
        }
        let pairs: Map<String, Value> = data
            .get("pairs")
            .and_then(Value::as_object)
            .map(|o| {
                o.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), Value::String(s.to_string()))))
                    .collect()
            })
            .unwrap_or_default();
        let url = data_str(&data, "url");
        let mut spec: Map<String, Value> = Map::new();
        if url.starts_with("http://") || url.starts_with("https://") {
            spec.insert("url".into(), json!(url));
            if !pairs.is_empty() {
                spec.insert("headers".into(), Value::Object(pairs));
            }
        } else if let Some(argv) = data.get("argv").and_then(Value::as_array).filter(|a| !a.is_empty() && a.iter().all(Value::is_string)) {
            spec.insert("command".into(), argv[0].clone());
            spec.insert("args".into(), Value::Array(argv[1..].to_vec()));
            if !pairs.is_empty() {
                spec.insert("env".into(), Value::Object(pairs));
            }
        } else {
            return Err(ApiError::new(400, "Give the command that starts the server, or its http(s) address."));
        }
        raw.insert(name, Value::Object(spec));
        session::save_setting("mcp_servers", Value::Object(raw)).map_err(any_err)?;
        let location = hub.location(&data)?;
        return Ok(Outcome::json(hub.settings(location.as_deref())?));
    }
    if parts.len() == 4 && parts[..2] == ["api", "sessions"] {
        let c = hub.controller(&parts[2])?;
        let action = parts[3].as_str();
        match action {
            "file-action" => {
                let path = linked_file(&c, &data_str(data, "path"))?;
                let act = data_str(data, "action");
                let editor = data_str(data, "editor");
                let editor = if editor.is_empty() { "code" } else { editor.as_str() };
                let url = if act == "browser" && html_preview::HTML_FILES.contains(&suffix_of(&path).as_str()) {
                    hub.html_previews.url(&path)
                } else {
                    String::new()
                };
                linked_file_action(&path, &act, &url, editor)?;
                return Ok(Outcome::json(json!({"ok": true})));
            }
            "message" => {
                let mut images: Vec<(String, Vec<u8>)> = Vec::new();
                let asked = data.get("images").and_then(Value::as_array).cloned().unwrap_or_default();
                for img in asked.iter().take(IMAGES_MAX) {
                    let encoded = img.get("data").and_then(Value::as_str).unwrap_or("");
                    let raw = B64.decode(encoded).map_err(|_| ApiError::new(400, "An image could not be read."))?;
                    let display = img.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("An image");
                    if raw.len() > IMAGE_MAX {
                        return Err(ApiError::new(413, format!("{display} is larger than 4 MB.")));
                    }
                    let name = img.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("image");
                    images.push((name.to_string(), raw));
                }
                images.extend(hub.pictures(&c, data.get("pictures"))?);
                images.truncate(IMAGES_MAX);
                let mode: String = match data.get("mode") {
                    None => "steer".to_string(),
                    Some(Value::String(s)) => s.clone(),
                    Some(_) => return Err(ApiError::new(400, "Message mode must be steer or queue.")),
                };
                if mode != "steer" && mode != "queue" {
                    return Err(ApiError::new(400, "Message mode must be steer or queue."));
                }
                let result = c.send(&hub.expand(&c, &data_str(data, "text")), &images, &mode).map_err(ctrl_err)?;
                return Ok(Outcome::json(json!({"result": result})));
            }
            "shell" => {
                let share = data.get("share") != Some(&Value::Bool(false));
                return Ok(Outcome::json(c.shell(&data_str(data, "command"), share).map_err(ctrl_err)?));
            }
            "revert-files" => {
                let Some(list) = data.get("paths").and_then(Value::as_array).filter(|a| !a.is_empty() && a.iter().all(Value::is_string)) else {
                    return Err(ApiError::new(400, "Choose the files to put back."));
                };
                let paths: Vec<String> = list.iter().filter_map(|p| p.as_str().map(str::to_string)).collect();
                return Ok(Outcome::json(c.revert_files(&paths).map_err(ctrl_err)?));
            }
            "put-back" => {
                hub.idle_folder(&c.workdir(), false)?;
                let done = c.put_back().map_err(ctrl_err)?;
                return Ok(Outcome::json(merged(done, &[("state", c.state())])));
            }
            "undo" => {
                hub.idle_folder(&c.workdir(), false)?;
                let done = c.undo().map_err(ctrl_err)?;
                return Ok(Outcome::json(merged(done, &[("state", c.state())])));
            }
            "rewind" => {
                c.idle().map_err(ctrl_err)?;
                let what = data_str(data, "what");
                if what == "code" || what == "both" {
                    if hub.idle_folder(&c.workdir(), false).is_err() {
                        return Err(ApiError::with_code(
                            409,
                            "Another conversation is working in this folder. Uncheck ‘Revert file changes’ to undo the conversation only, or stop that conversation first.",
                            "folder_busy",
                        ));
                    }
                }
                let n = int_n(data);
                let index = if n < 0 { usize::MAX } else { n as usize };
                let asked: Vec<Value> = history(c.dir())
                    .into_iter()
                    .filter(|e| {
                        e.get("type").and_then(Value::as_str) == Some("user")
                            && e.get("n").and_then(Value::as_f64).map(|f| f as i64) == Some(n)
                    })
                    .collect();
                let force = data.get("force") == Some(&Value::Bool(true));
                let done = c.rewind(index, &what, force).map_err(ctrl_err)?;
                let pictures = if !asked.is_empty() && done.get("conversation").is_some_and(truthy) {
                    asked[0].get("pictures").cloned().unwrap_or_else(|| json!([]))
                } else {
                    json!([])
                };
                let history_now = history(c.dir());
                let merged = merged(done, &[("pictures", pictures), ("state", c.state()), ("history", Value::Array(history_now))]);
                return Ok(Outcome::json(merged));
            }
            "flag" => {
                let name = data_str(data, "name");
                if name != "pinned" && name != "archived" {
                    return Err(ApiError::new(400, "A session is pinned or archived."));
                }
                hub.flag(&parts[2], &name, data.get("on").is_some_and(truthy))?;
                return Ok(Outcome::json(json!({"state": c.state()})));
            }
            "branch" => {
                let n = int_n(data);
                let index = if n < 0 { usize::MAX } else { n as usize };
                let path = c.branch(index).map_err(ctrl_err)?;
                return Ok(Outcome::json(json!({"id": dir_name(&path)})));
            }
            "delete" => {
                hub.remove(&parts[2])?;
                return Ok(Outcome::json(json!({"ok": true})));
            }
            "interrupt" => {
                c.interrupt();
                return Ok(Outcome::json(json!({"ok": true})));
            }
            "unqueue" => {
                c.unqueue(&data_str(data, "text"), &data_str(data, "queue_id")).map_err(ctrl_err)?;
                return Ok(Outcome::json(json!({"state": c.state()})));
            }
            "suggestion" => {
                let cancel = data.get("cancel") == Some(&Value::Bool(true));
                return Ok(Outcome::json(c.suggest(&data_str(data, "turn"), cancel)));
            }
            "config" => {
                c.configure(&data_str(data, "key"), data.get("value").cloned().unwrap_or(Value::Null)).map_err(ctrl_err)?;
                return Ok(Outcome::json(json!({"state": c.state()})));
            }
            "title" => {
                let normalized: String = data_str(data, "title").split_whitespace().collect::<Vec<_>>().join(" ");
                let truncated: String = normalized.chars().take(200).collect();
                session::set_title(c.dir(), &truncated).map_err(any_err)?;
                let title_now = c.state().get("title").and_then(Value::as_str).unwrap_or("").to_string();
                c.emit(json!({"type": "title", "title": title_now}));
                return Ok(Outcome::json(json!({"state": c.state()})));
            }
            _ => {}
        }
    }
    Err(ApiError::new(404, "Not found."))
}
