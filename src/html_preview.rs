//! Read-only web documents on a separate loopback origin, never on the authenticated application origin.
//!
//! Port of upstream `html_preview.py`. Upstream uses `http.server.ThreadingHTTPServer`; this port serves the
//! same contract (grant URLs, Host check, hidden-component and traversal rejection, per-suffix content types,
//! size cap, sandboxed CSP) from a small std-TCP accept loop, so no new dependency is needed.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const HTML_FILES: [&str; 2] = [".html", ".htm"];

pub const TYPES: [(&str, &str); 22] = [
    (".html", "text/html; charset=utf-8"),
    (".htm", "text/html; charset=utf-8"),
    (".css", "text/css; charset=utf-8"),
    (".js", "text/javascript; charset=utf-8"),
    (".mjs", "text/javascript; charset=utf-8"),
    (".json", "application/json"),
    (".png", "image/png"),
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".gif", "image/gif"),
    (".webp", "image/webp"),
    (".svg", "image/svg+xml"),
    (".ico", "image/x-icon"),
    (".avif", "image/avif"),
    (".woff", "font/woff"),
    (".woff2", "font/woff2"),
    (".ttf", "font/ttf"),
    (".otf", "font/otf"),
    (".mp4", "video/mp4"),
    (".webm", "video/webm"),
    (".mp3", "audio/mpeg"),
    (".wav", "audio/wav"),
];

/// Content type for *suffix* (lowercase, with dot), as upstream's `TYPES` map.
pub fn content_type(suffix: &str) -> Option<&'static str> {
    static MAP: std::sync::OnceLock<HashMap<&'static str, &'static str>> = std::sync::OnceLock::new();
    MAP.get_or_init(|| TYPES.iter().cloned().collect()).get(suffix).copied()
}

pub const ASSET_MAX: usize = 30_000_000;
const MAX_ROOTS: usize = 128;

struct State {
    /// (grant, root) in minting order; the oldest is evicted past MAX_ROOTS.
    roots: Vec<(String, PathBuf)>,
    port: Option<u16>,
    stop: Option<Arc<AtomicBool>>,
}

/// Read-only document previews on their own loopback origin. The listener starts lazily on the first
/// `url()` call and `close()` shuts it down and forgets every grant.
pub struct HTMLPreviews {
    state: Arc<Mutex<State>>,
    pub asset_max: Arc<AtomicUsize>,
}

impl Default for HTMLPreviews {
    fn default() -> Self {
        Self::new()
    }
}

impl HTMLPreviews {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(State { roots: Vec::new(), port: None, stop: None })),
            asset_max: Arc::new(AtomicUsize::new(ASSET_MAX)),
        }
    }

    /// The loopback port the preview server is on, if it has started.
    pub fn port(&self) -> Option<u16> {
        self.state.lock().unwrap().port
    }

    pub fn grants(&self) -> usize {
        self.state.lock().unwrap().roots.len()
    }

    /// Only the authenticated file endpoints mint a grant, after resolving the session's allowed roots.
    pub fn url(&self, path: &Path) -> String {
        let mut state = self.state.lock().unwrap();
        if state.port.is_none() {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind preview listener on loopback");
            let port = listener.local_addr().expect("preview listener addr").port();
            listener.set_nonblocking(true).ok();
            let stop = Arc::new(AtomicBool::new(false));
            let server_state = Arc::clone(&self.state);
            let asset_max = Arc::clone(&self.asset_max);
            let thread_stop = Arc::clone(&stop);
            std::thread::spawn(move || serve_loop(listener, server_state, asset_max, thread_stop));
            state.port = Some(port);
            state.stop = Some(stop);
        }
        let port = state.port.unwrap();
        let root = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let grant = match state.roots.iter().find(|(_, r)| *r == root) {
            Some((g, _)) => g.clone(),
            None => {
                let grant = token_urlsafe_24();
                if state.roots.len() >= MAX_ROOTS {
                    state.roots.remove(0);
                }
                state.roots.push((grant.clone(), root));
                grant
            }
        };
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        format!("http://127.0.0.1:{}/{}/{}", port, grant, quote_segment(&name))
    }

    pub fn close(&self) {
        let mut state = self.state.lock().unwrap();
        let stop = state.stop.take();
        state.port = None;
        state.roots.clear();
        drop(state);
        if let Some(stop) = stop {
            stop.store(true, Ordering::SeqCst);
        }
    }
}

fn serve_loop(listener: TcpListener, state: Arc<Mutex<State>>, asset_max: Arc<AtomicUsize>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                // Accepted sockets can inherit O_NONBLOCK from the listener (macOS/BSD); handlers expect blocking I/O.
                let _ = stream.set_nonblocking(false);
                let state = Arc::clone(&state);
                let asset_max = Arc::clone(&asset_max);
                std::thread::spawn(move || handle_connection(stream, state, asset_max));
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
}

fn handle_connection(mut stream: TcpStream, state: Arc<Mutex<State>>, asset_max: Arc<AtomicUsize>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    // Read the request head (request line + headers), capped.
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > 64 * 1024 {
                    return;
                }
            }
            Err(_) => return,
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let mut host: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("host") {
                host = Some(v.trim().to_string());
            }
        }
    }

    let port = state.lock().unwrap().port.unwrap_or(0);
    if host.as_deref() != Some(format!("127.0.0.1:{}", port).as_str()) {
        respond(&mut stream, 403, b"Not a local preview address.", "text/plain; charset=utf-8", port, "");
        return;
    }
    if method != "GET" {
        respond(&mut stream, 501, b"Unsupported method.", "text/plain; charset=utf-8", port, "");
        return;
    }
    let (status, body, kind, grant) = preview_response(target, &state, asset_max.load(Ordering::SeqCst), port);
    respond(&mut stream, status, &body, kind, port, &grant);
}

/// The GET contract, minus the Host/method checks done by the caller:
/// (status, body, content-type, grant-for-CSP).
fn preview_response(target: &str, state: &Arc<Mutex<State>>, asset_max: usize, _port: u16) -> (u16, Vec<u8>, &'static str, String) {
    let not_found = || (404u16, b"Preview file not found.".to_vec(), "text/plain; charset=utf-8", String::new());
    let path_part = target.split(['?', '#']).next().unwrap_or("");
    let decoded = percent_decode(path_part);
    let parts: Vec<&str> = decoded.split('/').collect();
    let grant = if parts.len() > 2 { parts[1].to_string() } else { String::new() };
    let relative: Vec<&str> = if parts.len() > 2 { parts[2..].to_vec() } else { Vec::new() };
    let root = {
        let guard = state.lock().unwrap();
        guard.roots.iter().find(|(g, _)| *g == grant).map(|(_, r)| r.clone())
    };
    let root = match root {
        Some(r) => r,
        None => return not_found(),
    };
    // Hidden folders may hold credentials, not page assets.
    if relative.is_empty()
        || relative.iter().any(|p| p.is_empty() || p.starts_with('.') || p.contains('\\') || p.chars().any(|c| (c as u32) < 32))
    {
        return not_found();
    }
    // Recheck symlinks after files change on disk: resolve both sides, require strict containment.
    let joined: PathBuf = relative.iter().collect::<PathBuf>();
    let resolved_root = fs_canonical(&root);
    let resolved = fs_canonical(&root.join(&joined));
    let (root_cmp, path_cmp) = match (resolved_root, resolved) {
        (Some(r), Some(p)) => (r, p),
        _ => return not_found(),
    };
    if path_cmp == root_cmp || !path_cmp.starts_with(&root_cmp) {
        return not_found();
    }
    let suffix = path_cmp
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    let kind = match content_type(&suffix) {
        Some(k) => k,
        None => return not_found(),
    };
    if !path_cmp.is_file() {
        return not_found();
    }
    let size = path_cmp.metadata().map(|m| m.len() as usize).unwrap_or(usize::MAX);
    if size > asset_max {
        return (413, b"This preview asset is too large.".to_vec(), "text/plain; charset=utf-8", String::new());
    }
    match std::fs::read(&path_cmp) {
        Ok(body) if body.len() <= asset_max => (200u16, body, kind, grant),
        Ok(_) => (413, b"This preview asset is too large.".to_vec(), "text/plain; charset=utf-8", String::new()),
        Err(_) => not_found(),
    }
}

fn fs_canonical(path: &Path) -> Option<PathBuf> {
    path.canonicalize().ok()
}

fn respond(stream: &mut TcpStream, status: u16, body: &[u8], kind: &str, port: u16, grant: &str) {
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        501 => "Not Implemented",
        _ => "Unknown",
    };
    let source = if grant.is_empty() {
        "'none'".to_string()
    } else {
        format!("http://127.0.0.1:{}/{}/", port, grant)
    };
    let csp = format!(
        "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' {source}; \
         style-src 'unsafe-inline' {source}; img-src data: blob: {source}; font-src data: {source}; \
         media-src {source}; connect-src {source}; base-uri 'none'; form-action 'none'; object-src 'none'"
    );
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nAccess-Control-Allow-Origin: *\r\n\
         Content-Security-Policy: {}\r\nConnection: close\r\n\r\n",
        status,
        reason,
        kind,
        body.len(),
        csp
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// `urllib.parse.quote(s, safe='')`: unreserved bytes pass, everything else is %XX of its UTF-8 bytes.
pub fn quote_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// `urllib.parse.unquote(s)`: %XX decoded as UTF-8 (lossy); `+` stays a plus in a path.
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `secrets.token_urlsafe(24)`: 24 random bytes, base64url without padding.
fn token_urlsafe_24() -> String {
    let mut raw = [0u8; 24];
    match std::fs::File::open("/dev/urandom").and_then(|mut f| {
        use std::io::Read as _;
        f.read_exact(&mut raw)
    }) {
        Ok(()) => {}
        Err(_) => {
            // Fallback only if urandom is unavailable: a xorshift seeded from time and pid.
            let seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x9e3779b97f4a7c15)
                ^ (std::process::id() as u64).wrapping_mul(0x2545F4914F6CDD1D);
            let mut x = seed | 1;
            for b in raw.iter_mut() {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *b = (x >> 32) as u8;
            }
        }
    }
    base64url(&raw)
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(ALPHABET[(b[0] >> 2) as usize] as char);
        out.push(ALPHABET[(((b[0] & 0x3) << 4) | (b[1] >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(((b[1] & 0xf) << 2) | (b[2] >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(b[2] & 0x3f) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fetch(url: &str, host: Option<&str>, method: &str) -> (u16, HashMap<String, String>, Vec<u8>) {
        let rest = url.strip_prefix("http://").unwrap();
        let (authority, path) = rest.split_once('/').unwrap();
        let mut stream = TcpStream::connect(authority).unwrap();
        let host = host.unwrap_or(authority);
        let request = format!("{} /{} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", method, path, host);
        stream.write_all(request.as_bytes()).unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let mut lines = head.lines();
        let status: u16 = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_lowercase(), v.trim().to_string());
            }
        }
        (status, headers, body.as_bytes().to_vec())
    }

    #[test]
    fn quote_and_decode_roundtrip() {
        assert_eq!(quote_segment("a b#c&d.txt"), "a%20b%23c%26d.txt");
        assert_eq!(quote_segment("keep-_.~9"), "keep-_.~9");
        assert_eq!(percent_decode("%2e%2e/%2fetc"), "..//etc");
        assert_eq!(percent_decode("a+b"), "a+b");
        assert_eq!(percent_decode("%zz"), "%zz");
    }

    #[test]
    fn content_types_match_upstream() {
        assert_eq!(content_type(".html"), Some("text/html; charset=utf-8"));
        assert_eq!(content_type(".css"), Some("text/css; charset=utf-8"));
        assert_eq!(content_type(".woff2"), Some("font/woff2"));
        assert_eq!(content_type(".txt"), None);
        assert_eq!(HTML_FILES, [".html", ".htm"]);
    }

    #[test]
    fn serves_document_with_sandbox_headers() {
        let previews = HTMLPreviews::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("页面 #1 & draft.HTML");
        let body = b"<!doctype html><h1>Document</h1>";
        std::fs::write(&file, body).unwrap();

        let url = previews.url(&file);
        assert!(url.starts_with("http://127.0.0.1:"), "{url}");
        assert!(url.contains("%E9%A1%B5"), "quoted name in {url}");

        let (status, headers, got) = fetch(&url, None, "GET");
        assert_eq!(status, 200);
        assert_eq!(got, body);
        assert_eq!(headers.get("content-type").map(|s| s.as_str()), Some("text/html; charset=utf-8"));
        let csp = headers.get("content-security-policy").unwrap();
        assert!(csp.contains("sandbox allow-scripts; default-src 'none'"), "{csp}");
        assert!(!csp.contains("allow-same-origin"));
        assert!(csp.contains("base-uri 'none'") && csp.contains("form-action 'none'"));
        assert_eq!(headers.get("access-control-allow-origin").map(|s| s.as_str()), Some("*"));
        assert_eq!(headers.get("referrer-policy").map(|s| s.as_str()), Some("no-referrer"));
        assert_eq!(headers.get("cache-control").map(|s| s.as_str()), Some("no-store"));
        assert_eq!(headers.get("x-content-type-options").map(|s| s.as_str()), Some("nosniff"));
        assert!(!headers.contains_key("set-cookie"));

        assert_eq!(fetch(&url, Some("foreign.example"), "GET").0, 403);
        assert_eq!(fetch(&url, None, "POST").0, 501);
        previews.close();
        assert_eq!(previews.port(), None);
        assert_eq!(previews.grants(), 0);
    }

    #[test]
    fn assets_served_other_files_not() {
        let previews = HTMLPreviews::new();
        let dir = tempfile::tempdir().unwrap();
        let site = dir.path().join("site");
        let assets = site.join("assets");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(site.join("index.html"), b"<h1>x</h1>").unwrap();
        for name in ["style.css", "main.js", "module.mjs", "data.json", "picture.png", "font.woff2", "other.htm"] {
            std::fs::write(assets.join(name), b"local resource").unwrap();
        }
        std::fs::write(dir.path().join("outside.css"), b"must not be served").unwrap();
        std::fs::write(site.join("private.txt"), b"must not be served").unwrap();
        std::fs::create_dir_all(site.join(".hidden-dir")).unwrap();
        std::fs::write(site.join(".hidden-dir").join("data.json"), b"{}").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path().join("outside.css"), site.join("secret.css")).unwrap();

        let url = previews.url(&site.join("index.html"));
        let base = url.rsplit_once('/').unwrap().0.to_string() + "/";
        for name in ["assets/style.css", "assets/module.mjs", "assets/data.json", "assets/other.htm"] {
            let (status, _, body) = fetch(&format!("{base}{name}?v=2"), None, "GET");
            assert_eq!(status, 200, "{name}");
            assert_eq!(body, b"local resource", "{name}");
        }
        for path in [
            "../outside.css", "%2e%2e/outside.css", "%2fetc/hosts", "secret.css", "private.txt",
            "assets/%2e%2e/%2e%2e/outside.css", "%00.css", "..%5coutside.css", "", "assets/",
            "/etc/hosts", "missing.css", ".hidden-dir/data.json",
        ] {
            assert_eq!(fetch(&format!("{base}{path}"), None, "GET").0, 404, "{path}");
        }
        let origin: Vec<&str> = url.splitn(4, '/').collect();
        let other_origin = format!("{}//{}/unknown/index.html", origin[0], origin[2]);
        assert_eq!(fetch(&other_origin, None, "GET").0, 404);

        previews.asset_max.store(2, Ordering::SeqCst);
        assert_eq!(fetch(&format!("{base}assets/main.js"), None, "GET").0, 413);
        previews.close();
    }

    #[test]
    fn grant_reused_for_same_root_and_starts_lazily() {
        let previews = HTMLPreviews::new();
        assert_eq!(previews.port(), None);
        let dir = tempfile::tempdir().unwrap();
        let a = previews.url(&dir.path().join("a.html"));
        let b = previews.url(&dir.path().join("b.html"));
        let grant_of = |u: &str| u.split('/').nth(3).unwrap().to_string();
        assert_eq!(grant_of(&a), grant_of(&b));
        assert_eq!(previews.grants(), 1);
        assert!(previews.port().is_some());
        previews.close();
    }
}
