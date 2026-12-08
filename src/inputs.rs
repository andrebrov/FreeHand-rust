//! What the person types: slash-command and @file completion, image paths in a message, and `!command`.
//! Port of upstream `inputs.py`.

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::util::truncate_middle;

pub const MAX_FILES: usize = 20000;
pub const SKIP_DIRS: &[&str] = &[
    ".git", "node_modules", ".venv", "venv", "__pycache__", ".mypy_cache", ".pytest_cache", "dist", "build",
    ".tox", ".next", "target",
];

static GENERATED: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(^|/)(__pycache__|\.pytest_cache|\.mypy_cache|\.ruff_cache|node_modules)/|\.py[co]$|\.DS_Store$",
    )
    .unwrap()
});

/// Unquoted, a path runs to the first space a shell would split it at. No-break spaces are not such a
/// space: macOS names screenshots with a narrow no-break space, and a terminal escapes the plain spaces
/// of a dragged-in file but not that one. The upstream trailing lookahead (end or one of `[\s,.;:)!?]`)
/// is checked by the caller: the `regex` crate has no look-around.
static IMAGE_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    let single = r"'([^']+?\.(?:png|jpe?g|gif|webp))'";
    let double = r#""([^"]+?\.(?:png|jpe?g|gif|webp))""#;
    let bare = r#"((?:[^\s'"\\]|[\u{00a0}\u{202f}]|\\.)+\.(?:png|jpe?g|gif|webp))"#;
    regex::Regex::new(&format!("(?i){single}|{double}|{bare}")).unwrap()
});

fn generated(path: &str) -> bool {
    GENERATED.is_match(path)
}

pub fn home_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home);
        }
    }
    #[cfg(unix)]
    {
        let uid = unsafe { libc::getuid() };
        if let Ok(passwd) = std::fs::read_to_string("/etc/passwd") {
            for line in passwd.lines() {
                let fields: Vec<&str> = line.split(':').collect();
                if fields.len() >= 6 && fields[2].parse::<u32>() == Ok(uid) {
                    return PathBuf::from(fields[5]);
                }
            }
        }
    }
    PathBuf::from(".")
}

fn expand_user(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home.join(rest);
    }
    if let Some(rest) = raw.strip_prefix('~') {
        let (user, tail) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx + 1..]),
            None => (rest, ""),
        };
        if !user.is_empty() {
            if let Ok(passwd) = std::fs::read_to_string("/etc/passwd") {
                for line in passwd.lines() {
                    let fields: Vec<&str> = line.split(':').collect();
                    if fields.len() >= 6 && fields[0] == user {
                        let base = PathBuf::from(fields[5]);
                        return if tail.is_empty() { base } else { base.join(tail) };
                    }
                }
            }
        }
    }
    PathBuf::from(raw)
}

fn swap_space_before_ampm(text: &str, from: char, to: char) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    for (i, c) in chars.iter().enumerate() {
        if *c == from && i + 3 < chars.len() {
            let suffix = &chars[i + 1..];
            let word = suffix[3..].iter().all(|c| c.is_alphanumeric() || *c == '_');
            if (suffix[0] == 'A' || suffix[0] == 'P') && suffix[1] == 'M' && suffix[2] == '.' && word && suffix.len() > 3 {
                out.push(to);
                continue;
            }
        }
        out.push(*c);
    }
    out.into_iter().collect()
}

/// The file *raw* names, relative to *cwd* unless absolute; a typed or copied screenshot name with a plain
/// space before AM/PM also finds the file macOS wrote with a narrow no-break space there, and the other
/// way round.
pub fn existing(raw: &str, cwd: &Path) -> Option<PathBuf> {
    existing_with(raw, cwd, &home_dir())
}

fn existing_with(raw: &str, cwd: &Path, home: &Path) -> Option<PathBuf> {
    let path = expand_user(raw, home);
    let path = if path.is_absolute() { path } else { cwd.join(path) };
    if path.is_file() {
        return Some(path);
    }
    for (a, b) in [(' ', '\u{202f}'), ('\u{202f}', ' ')] {
        let other = PathBuf::from(swap_space_before_ampm(&path.to_string_lossy(), a, b));
        if other != path && other.is_file() {
            return Some(other);
        }
    }
    None
}

/// `PureWindowsPath(raw).is_absolute()`: a drive root (`C:\`, `C:/`) or a UNC path (`\\server\share`,
/// `//server/share`). `C:shot.png` is drive-relative and not absolute.
pub fn is_windows_absolute(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    if raw.starts_with("\\\\") || raw.starts_with("//") {
        let segments: Vec<&str> = raw[2..].split(['\\', '/']).filter(|s| !s.is_empty()).collect();
        return segments.len() >= 2;
    }
    false
}

fn shell_unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek() {
                Some(&next) if next != '\n' => {
                    out.push(chars.next().unwrap());
                }
                _ => out.push(c),
            }
        } else {
            out.push(c);
        }
    }
    out
}

type Converter<'a> = &'a dyn Fn(&str) -> Option<String>;

fn wslpath_convert(raw: &str) -> Option<String> {
    let (code, stdout) = run_capture("wslpath", &["-a", "-u", raw], Duration::from_secs(2))?;
    let translated = stdout.trim_end_matches(['\r', '\n']).to_string();
    if code == 0 && translated.starts_with('/') {
        Some(translated)
    } else {
        None
    }
}

fn image_file_seamed(
    raw: &str,
    cwd: &Path,
    shell_escaped: bool,
    linux: bool,
    convert: Converter,
    home: &Path,
) -> Option<PathBuf> {
    // Try the literal filename first: backslashes may be part of a POSIX name or a Windows path separator.
    if let Some(path) = existing_with(raw, cwd, home) {
        return Some(path);
    }
    if is_windows_absolute(raw) {
        // Terminal can paste Windows paths into WSL unchanged; wslpath knows the actual drive and UNC mounts.
        if !linux {
            return None;
        }
        let translated = convert(raw)?;
        if !translated.starts_with('/') {
            return None;
        }
        return existing_with(&translated, cwd, home);
    }
    if shell_escaped {
        let unescaped = shell_unescape(raw);
        if unescaped != raw {
            return existing_with(&unescaped, cwd, home);
        }
    }
    None
}

pub fn image_file(
    raw: &str,
    cwd: &Path,
    shell_escaped: bool,
) -> Option<PathBuf> {
    image_file_seamed(
        raw,
        cwd,
        shell_escaped,
        cfg!(target_os = "linux"),
        &wslpath_convert as &dyn Fn(&str) -> Option<String>,
        &home_dir(),
    )
}

pub fn image_file_with(
    raw: &str,
    cwd: &Path,
    shell_escaped: bool,
    linux: bool,
    convert: Converter,
) -> Option<PathBuf> {
    image_file_seamed(raw, cwd, shell_escaped, linux, convert, &home_dir())
}

/// Run a program capturing stdout to a file (no pipe deadlock), with a timeout kill. Returns (exit code,
/// stdout text lossily decoded); None when the program cannot be started or times out.
fn run_capture(program: &str, args: &[&str], timeout: Duration) -> Option<(i32, String)> {
    let mut outfile = tempfile::NamedTempFile::new().ok()?;
    let handle = outfile.as_file().try_clone().ok()?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(handle))
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    };
    let _ = outfile.flush();
    let _ = outfile.seek(SeekFrom::Start(0));
    let mut text = String::new();
    let _ = outfile.read_to_string(&mut text);
    Some((status.code().unwrap_or(-1), text))
}

/// Supported image MIME sniffed from the leading bytes (upstream `runtime/providers.py:image_mime`).
pub fn image_mime(data: &[u8]) -> &'static str {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if data.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        "image/gif"
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        "image/webp"
    } else {
        ""
    }
}

/// An input_image part for *data*, or None when it is not a png/jpeg/gif/webp image.
pub fn image_part(data: &[u8]) -> Option<Value> {
    use base64::Engine;
    let mime = image_mime(data);
    if mime.is_empty() {
        return None;
    }
    Some(json!({
        "type": "input_image",
        "image_url": format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(data)),
        "detail": "auto",
    }))
}

/// The project's files for @ completion: `git ls-files` (tracked and untracked, not ignored) in a
/// repository, otherwise a walk that skips hidden and dependency directories. Refreshed at most every
/// 15 seconds.
pub struct FileIndex {
    pub root: PathBuf,
    pub files: Vec<String>,
    pub dirs: Vec<String>,
    pub loaded: f64,
}

impl FileIndex {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            files: Vec::new(),
            dirs: Vec::new(),
            loaded: 0.0,
        }
    }

    pub fn list(&mut self) -> Vec<String> {
        if crate::util::now() - self.loaded > 15.0 {
            self.files = self.scan();
            self.loaded = crate::util::now();
            // the folders the files are in, as "src/" ("look at @src/" is asked as often as about one file)
            let mut dirs = BTreeSet::new();
            for f in &self.files {
                let slash_count = f.matches('/').count();
                for i in 1..=slash_count {
                    // prefix up to and including the i-th slash from the right
                    let mut seen = 0;
                    let mut cut = 0;
                    for (idx, ch) in f.char_indices() {
                        if ch == '/' {
                            seen += 1;
                            if seen == slash_count - i + 1 {
                                cut = idx + 1;
                            }
                        }
                    }
                    dirs.insert(f[..cut].to_string());
                }
            }
            self.dirs = dirs.into_iter().collect();
        }
        self.files.clone()
    }

    fn scan(&self) -> Vec<String> {
        // NUL delimiters preserve names that Git otherwise quotes, including tabs, quotes and backslashes.
        if let Ok(out) = Command::new("git")
            .args(["-c", "core.fsmonitor=false", "ls-files", "-z", "-co", "--exclude-standard"])
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                return text
                    .split('\0')
                    .filter(|f| !f.is_empty() && !generated(f))
                    .take(MAX_FILES)
                    .map(str::to_string)
                    .collect();
            }
        }
        let mut found: Vec<String> = Vec::new();
        self.walk(&self.root, "", &mut found);
        found.truncate(MAX_FILES);
        found
    }

    fn walk(&self, dir: &Path, rel: &str, found: &mut Vec<String>) {
        let entries: Vec<_> = match std::fs::read_dir(dir) {
            Ok(entries) => entries.filter_map(Result::ok).collect(),
            Err(_) => return,
        };
        let mut subdirs: Vec<PathBuf> = Vec::new();
        for entry in entries {
            let name = entry.file_name().to_string_lossy().to_string();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                if !SKIP_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                    subdirs.push(entry.path());
                }
            } else {
                let p = if rel.is_empty() { name } else { format!("{rel}/{name}") };
                if !generated(&p) {
                    found.push(p);
                }
            }
        }
        if found.len() >= MAX_FILES {
            return;
        }
        for sub in subdirs {
            let name = sub.file_name().unwrap().to_string_lossy().to_string();
            let child_rel = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            self.walk(&sub, &child_rel, found);
            if found.len() >= MAX_FILES {
                return;
            }
        }
    }

    pub fn matches(&mut self, query: &str, limit: usize) -> Vec<String> {
        let files = self.list();
        let q = query.to_lowercase();
        fn rank(path: &str, q: &str) -> Option<usize> {
            let p = path.to_lowercase();
            let base = p.rsplit('/').next().unwrap_or(&p).to_string();
            if p.starts_with(q) {
                return Some(0);
            }
            if base.starts_with(q) {
                return Some(1);
            }
            if base.contains(q) {
                return Some(2);
            }
            if p.contains(q) {
                return Some(3);
            }
            // the letters in order: a loose fuzzy match
            let mut wanted = q.chars();
            let mut current = wanted.next();
            if current.is_none() {
                return Some(4);
            }
            for ch in p.chars() {
                if Some(ch) == current {
                    current = wanted.next();
                    if current.is_none() {
                        return Some(4);
                    }
                }
            }
            None
        }
        let mut scored: Vec<(usize, usize, String)> = Vec::new();
        for p in files.iter().chain(self.dirs.iter()) {
            let stripped = p.trim_end_matches('/');
            if let Some(r) = rank(stripped, &q) {
                scored.push((r, stripped.len(), p.clone()));
            }
        }
        scored.sort();
        scored.into_iter().take(limit).map(|(_, _, p)| p).collect()
    }
}

/// What was sent, from every folder, in one file (prompt_toolkit FileHistory's format, each entry's
/// comment line naming the folder it was sent from): ↑ and Ctrl-R go through this folder's messages
/// first, newest first, then the rest.
pub struct ProjectHistory {
    pub filename: PathBuf,
    pub cwd: String,
}

impl ProjectHistory {
    pub fn new(filename: &Path, cwd: &Path) -> Self {
        Self {
            filename: filename.to_path_buf(),
            cwd: cwd.to_string_lossy().to_string(),
        }
    }

    pub fn load_history_strings(&self) -> Vec<String> {
        let mut here: Vec<String> = Vec::new();
        let mut elsewhere: Vec<String> = Vec::new();
        let mut lines: Vec<String> = Vec::new();
        let mut where_ = String::new();
        let file = match std::fs::File::open(&self.filename) {
            Ok(file) => file,
            Err(_) => return Vec::new(),
        };
        let mut reader = BufReader::new(file);
        let mut raw: Vec<u8> = Vec::new();
        loop {
            raw.clear();
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&raw).to_string();
            if let Some(rest) = line.strip_prefix('+') {
                lines.push(rest.to_string());
                continue;
            }
            if !lines.is_empty() {
                let mut joined: String = lines.concat();
                joined.pop();
                if where_ == self.cwd {
                    here.push(joined);
                } else {
                    elsewhere.push(joined);
                }
            }
            lines = Vec::new();
            if let Some(rest) = line.strip_prefix("# ") {
                where_ = if line.contains(" \u{00b7} ") {
                    match rest.split_once(" \u{00b7} ") {
                        Some((_, tail)) => tail.trim().to_string(),
                        None => String::new(),
                    }
                } else {
                    String::new()
                };
            }
        }
        if !lines.is_empty() {
            let mut joined: String = lines.concat();
            joined.pop();
            if where_ == self.cwd {
                here.push(joined);
            } else {
                elsewhere.push(joined);
            }
        }
        here.reverse();
        elsewhere.reverse();
        here.extend(elsewhere);
        here
    }

    pub fn store_string(&self, string: &str) -> std::io::Result<()> {
        let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.6f");
        let mut file = std::fs::OpenOptions::new().append(true).create(true).open(&self.filename)?;
        file.write_all(format!("\n# {stamp} \u{00b7} {}\n", self.cwd).as_bytes())?;
        for line in string.split('\n') {
            file.write_all(format!("+{line}\n").as_bytes())?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Completion {
    pub text: String,
    pub start_position: i32,
    pub display: Option<String>,
}

pub struct InputCompleter {
    pub commands: Vec<String>,
    pub files: FileIndex,
}

impl InputCompleter {
    pub fn new(commands: Vec<String>, files: FileIndex) -> Self {
        let mut commands = commands;
        commands.sort();
        Self { commands, files }
    }

    pub fn completions(&mut self, text: &str) -> Vec<Completion> {
        if text.starts_with('/') && !text.contains(' ') {
            let len = text.chars().count() as i32;
            return self
                .commands
                .iter()
                .filter(|cmd| cmd.starts_with(text))
                .map(|cmd| Completion {
                    text: cmd.clone(),
                    start_position: -len,
                    display: None,
                })
                .collect();
        }
        let word: &str = if !text.is_empty() && !text.chars().last().unwrap().is_whitespace() {
            text.split_whitespace().last().unwrap_or("")
        } else {
            ""
        };
        if let Some(query) = word.strip_prefix('@') {
            let len = word.chars().count() as i32;
            return self
                .files
                .matches(query, 30)
                .into_iter()
                .map(|path| Completion {
                    text: format!("@{path}"),
                    start_position: -len,
                    display: Some(path),
                })
                .collect();
        }
        Vec::new()
    }
}

fn next_is_boundary(text: &str, end: usize) -> bool {
    match text[end..].chars().next() {
        None => true,
        Some(c) => c.is_whitespace() || ",.;:)!?".contains(c),
    }
}

/// Image files named in a message (dragged into the terminal, quoted, or typed). Returns the images that
/// were read, as (path, input_image part), and a note for each named image that could not be attached.
pub fn find_images(text: &str, cwd: &Path, max_bytes: usize) -> (Vec<(PathBuf, Value)>, Vec<String>) {
    find_images_with(
        text,
        cwd,
        max_bytes,
        cfg!(target_os = "linux"),
        &wslpath_convert as &dyn Fn(&str) -> Option<String>,
    )
}

pub fn find_images_with(
    text: &str,
    cwd: &Path,
    max_bytes: usize,
    linux: bool,
    convert: Converter,
) -> (Vec<(PathBuf, Value)>, Vec<String>) {
    find_images_inner(text, cwd, max_bytes, linux, convert, &home_dir())
}

fn find_images_inner(
    text: &str,
    cwd: &Path,
    max_bytes: usize,
    linux: bool,
    convert: Converter,
    home: &Path,
) -> (Vec<(PathBuf, Value)>, Vec<String>) {
    let mut images: Vec<(PathBuf, Value)> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let re = &*IMAGE_RE;
    let mut pos = 0usize;
    while pos <= text.len() {
        let caps = match re.captures_at(text, pos) {
            Some(caps) => caps,
            None => break,
        };
        let whole = caps.get(0).unwrap();
        let (raw, shell_escaped) = if let Some(m) = caps.get(1) {
            (m.as_str(), false)
        } else if let Some(m) = caps.get(2) {
            (m.as_str(), false)
        } else if let Some(m) = caps.get(3) {
            // upstream's lookahead: the char after an unquoted path must end the token
            if !next_is_boundary(text, m.end()) {
                pos = next_char_boundary(text, whole.start() + 1);
                continue;
            }
            (m.as_str(), true)
        } else {
            pos = whole.end();
            continue;
        };
        let found = image_file_seamed(raw, cwd, shell_escaped, linux, convert, home);
        pos = whole.end();
        let path = match found {
            Some(path) => path,
            None => continue,
        };
        if !seen.insert(path.clone()) {
            continue;
        }
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            Err(_) => continue,
        };
        let part = if data.len() <= max_bytes { image_part(&data) } else { None };
        match part {
            Some(part) => images.push((path, part)),
            None => problems.push(format!(
                "{} was not attached ({})",
                path.display(),
                if data.len() > max_bytes { "too large" } else { "not a valid image" }
            )),
        }
    }
    (images, problems)
}

fn next_char_boundary(text: &str, mut idx: usize) -> usize {
    if idx > text.len() {
        return text.len() + 1;
    }
    while idx < text.len() && !text.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// The image on the clipboard as PNG bytes, or None. macOS reads it with osascript (PNG, or TIFF
/// converted with sips); Linux with wl-paste on Wayland or xclip on X11.
pub fn clipboard_image() -> Option<Vec<u8>> {
    #[cfg(target_os = "macos")]
    {
        let tmp = tempfile::tempdir().ok()?;
        for (cls, name) in [("PNGf", "clip.png"), ("TIFF", "clip.tiff")] {
            let path = tmp.path().join(name);
            let script = format!(
                "set f to (open for access POSIX file \"{}\" with write permission)\ntry\nwrite (the clipboard as \u{00ab}class {cls}\u{00bb}) to f\nend try\nclose access f",
                path.display()
            );
            let _ = run_capture("osascript", &["-e", &script], Duration::from_secs(5));
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if size > 0 {
                let mut path = path;
                if cls == "TIFF" {
                    let png = tmp.path().join("clip.png");
                    let _ = run_capture(
                        "sips",
                        &["-s", "format", "png", path.to_str()?, "--out", png.to_str()?],
                        Duration::from_secs(10),
                    );
                    path = png;
                }
                let data = std::fs::read(&path).ok()?;
                return if data.is_empty() { None } else { Some(data) };
            }
        }
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        if wayland && crate::gitflow::which("wl-paste").is_some() {
            if let Some((_, types)) = run_capture("wl-paste", &["--list-types"], Duration::from_secs(5)) {
                if types.split_whitespace().any(|t| t == "image/png") {
                    if let Some((_, out)) = run_capture("wl-paste", &["--type", "image/png"], Duration::from_secs(5)) {
                        let bytes = out.into_bytes();
                        return if bytes.is_empty() { None } else { Some(bytes) };
                    }
                }
            }
            return None;
        }
        if crate::gitflow::which("xclip").is_some() {
            if let Some((_, targets)) = run_capture(
                "xclip",
                &["-selection", "clipboard", "-t", "TARGETS", "-o"],
                Duration::from_secs(5),
            ) {
                if targets.split_whitespace().any(|t| t == "TARGETS" || t == "image/png") && targets.split_whitespace().any(|t| t == "image/png") {
                    if let Some((_, out)) = run_capture(
                        "xclip",
                        &["-selection", "clipboard", "-t", "image/png", "-o"],
                        Duration::from_secs(5),
                    ) {
                        let bytes = out.into_bytes();
                        return if bytes.is_empty() { None } else { Some(bytes) };
                    }
                }
            }
        }
        return None;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// The image file that *text* names, when the whole text is one path (a file dragged into the terminal).
pub fn image_path(text: &str, cwd: &Path) -> Option<PathBuf> {
    image_path_with(
        text,
        cwd,
        cfg!(target_os = "linux"),
        &wslpath_convert as &dyn Fn(&str) -> Option<String>,
    )
}

pub fn image_path_with(text: &str, cwd: &Path, linux: bool, convert: Converter) -> Option<PathBuf> {
    image_path_inner(text, cwd, linux, convert, &home_dir())
}

fn image_path_inner(text: &str, cwd: &Path, linux: bool, convert: Converter, home: &Path) -> Option<PathBuf> {
    let raw = text.trim();
    let chars: Vec<char> = raw.chars().collect();
    let quoted = chars.len() > 1 && chars[0] == *chars.last().unwrap() && (chars[0] == '\'' || chars[0] == '"');
    let raw_owned: String = if quoted {
        chars[1..chars.len() - 1].iter().collect()
    } else {
        raw.to_string()
    };
    if raw_owned.contains('\n') {
        return None;
    }
    let lower = raw_owned.to_lowercase();
    if ![".png", ".jpg", ".jpeg", ".gif", ".webp"].iter().any(|ext| lower.ends_with(ext)) {
        return None;
    }
    image_file_seamed(&raw_owned, cwd, !quoted, linux, convert, home)
}

/// A running `!command` the caller can stop: the process runs in its own process group, so stopping it
/// stops what it started too.
#[derive(Clone)]
pub struct ShellHandle {
    child: Arc<Mutex<std::process::Child>>,
}

impl ShellHandle {
    pub fn pid(&self) -> u32 {
        self.child.lock().unwrap().id()
    }

    pub fn stop(&self) {
        let mut child = self.child.lock().unwrap();
        stop_child(&mut child);
    }
}

fn stop_child(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        unsafe {
            libc::killpg(pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        }
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
}

pub fn stop_shell(handle: &ShellHandle) {
    handle.stop();
}

/// Run the person's own `!command` in their shell environment. Returns (exit code, output,
/// middle-truncated). *started* is given the process handle, so that it can be stopped (the page's Esc);
/// *output*, when given, gets the output as it comes, for the screen to show it live.
pub fn run_shell(
    command: &str,
    cwd: &Path,
    max_chars: usize,
    started: Option<&dyn Fn(&ShellHandle)>,
    output: Option<&Arc<Mutex<Vec<Vec<u8>>>>>,
) -> std::io::Result<(i32, String)> {
    let mut cmd = Command::new("bash");
    cmd.args(["-lc", command]).current_dir(cwd).stdin(Stdio::null());
    let handle: ShellHandle;
    let mut pipe: Box<dyn Read>;
    #[cfg(unix)]
    {
        use std::os::unix::io::FromRawFd;
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        // One pipe for both streams (upstream stderr=STDOUT): dup the write end for stderr so the
        // merged ordering is the order the command wrote in.
        let mut fds = [0; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let dup_fd = unsafe { libc::dup(fds[1]) };
        if dup_fd < 0 {
            unsafe { libc::close(fds[0]) };
            unsafe { libc::close(fds[1]) };
            return Err(std::io::Error::last_os_error());
        }
        cmd.stdout(unsafe { Stdio::from_raw_fd(fds[1]) })
            .stderr(unsafe { Stdio::from_raw_fd(dup_fd) });
        let spawned = cmd.spawn()?;
        drop(cmd); // closes the parent's copies of the write ends, or the read below never sees EOF
        handle = ShellHandle {
            child: Arc::new(Mutex::new(spawned)),
        };
        pipe = Box::new(unsafe { std::fs::File::from_raw_fd(fds[0]) });
    }
    #[cfg(not(unix))]
    {
        cmd.stdout(Stdio::piped()).stderr(Stdio::inherit());
        let mut spawned = cmd.spawn()?;
        pipe = Box::new(spawned.stdout.take().expect("stdout piped"));
        handle = ShellHandle {
            child: Arc::new(Mutex::new(spawned)),
        };
    }
    if let Some(started) = started {
        started(&handle);
    }
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut buf = vec![0u8; 65536];
    let read_result = loop {
        match pipe.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                let chunk = buf[..n].to_vec();
                if let Some(shared) = output {
                    shared.lock().unwrap().push(chunk.clone());
                }
                chunks.push(chunk);
            }
            Err(e) => {
                handle.stop();
                break Err(e);
            }
        }
    };
    read_result?;
    let status = {
        let mut guard = handle.child.lock().unwrap();
        guard.wait()?
    };
    let code = {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            status.code().unwrap_or_else(|| status.signal().map(|s| -s).unwrap_or(-1))
        }
        #[cfg(not(unix))]
        {
            status.code().unwrap_or(-1)
        }
    };
    let all: Vec<u8> = chunks.concat();
    Ok((code, truncate_middle(&String::from_utf8_lossy(&all), max_chars, None)))
}

/// The end of what a running command has written, as text, for its live tail: a line a progress bar
/// redraws with carriage returns as it now stands.
pub fn shown_so_far(chunks: &[Vec<u8>], limit: usize) -> String {
    let tail: Vec<&Vec<u8>> = chunks.iter().skip(chunks.len().saturating_sub(200)).collect();
    let joined: Vec<u8> = tail.iter().flat_map(|c| c.iter().copied()).collect();
    let bytes: &[u8] = if joined.len() > limit {
        &joined[joined.len() - limit..]
    } else {
        &joined
    };
    let text = String::from_utf8_lossy(bytes).replace("\r\n", "\n");
    text.split('\n')
        .map(|line| {
            let trimmed = line.trim_end_matches('\r');
            trimmed.rsplit('\r').next().unwrap_or("").to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as ProcCommand;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
    // note: PNG above must be the 8-byte signature + 32 zero bytes (40 bytes total), as upstream.

    fn run_git(cwd: &Path, args: &[&str]) {
        let status = ProcCommand::new("git")
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn no_convert(_raw: &str) -> Option<String> {
        panic!("ordinary paths must not run a converter");
    }

    #[test]
    fn file_index_in_a_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        run_git(root, &["init", "-q"]);
        std::fs::write(root.join(".gitignore"), "out/\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.py"), "").unwrap();
        std::fs::write(root.join("src/domain.py"), "").unwrap();
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::write(root.join("out/main.bin"), "").unwrap();
        let mut idx = FileIndex::new(root);
        let list = idx.list();
        assert!(list.contains(&"src/main.py".to_string()), "list: {list:?}");
        assert!(!list.contains(&"out/main.bin".to_string()));
        assert_eq!(idx.matches("main", 30)[0], "src/main.py");
        assert_eq!(idx.matches("srcmn", 30)[0], "src/main.py");

        let mut completer = InputCompleter::new(
            vec!["/model".to_string(), "/new".to_string()],
            FileIndex::new(root),
        );
        let slash: Vec<String> = completer.completions("/mo").iter().map(|c| c.text.clone()).collect();
        assert_eq!(slash, vec!["/model"]);
        let at = completer.completions("look at @mai");
        assert_eq!(at[0].text, "@src/main.py");
        assert_eq!(at[0].display.as_deref(), Some("src/main.py"));
        assert!(completer.completions("plain words").is_empty());
    }

    #[test]
    fn file_index_outside_git_skips_hidden_and_dependency_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("node_modules/x")).unwrap();
        std::fs::write(root.join("node_modules/x/index.js"), "").unwrap();
        std::fs::create_dir_all(root.join(".cache")).unwrap();
        std::fs::write(root.join(".cache/c.txt"), "").unwrap();
        std::fs::write(root.join("notes.md"), "").unwrap();
        let mut idx = FileIndex::new(root);
        assert_eq!(idx.list(), vec!["notes.md"]);
    }

    #[test]
    fn images_named_in_a_message() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("Screen Shot.png"), PNG).unwrap();
        std::fs::create_dir_all(root.join("pics")).unwrap();
        std::fs::write(root.join("pics/a.jpg"), b"\xff\xd8\xff\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00").unwrap();
        std::fs::write(root.join("fake.png"), "<html>not an image</html>").unwrap();
        let text = format!(
            "compare {}/Screen\\ Shot.png with 'pics/a.jpg', and \"{}/Screen Shot.png\" again; also fake.png and missing.png.",
            root.display(),
            root.display()
        );
        let (images, problems) = find_images_with(&text, root, 4_000_000, false, &no_convert);
        let names: Vec<String> = images.iter().map(|(p, _)| p.file_name().unwrap().to_string_lossy().to_string()).collect();
        assert_eq!(names, vec!["Screen Shot.png", "a.jpg"], "problems: {problems:?}");
        assert!(images[0].1["image_url"].as_str().unwrap().starts_with("data:image/png;base64,"));
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("fake.png was not attached (not a valid image)"), "{problems:?}");
    }

    #[test]
    fn macos_screenshot_narrow_no_break_space() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("Screenshot 2026-11-03 at 11.27.37\u{202f}AM.png"), PNG).unwrap();
        std::fs::write(root.join("Screenshot 2026-11-03 at 11.27.50\u{202f}AM.png"), PNG).unwrap();
        let text = format!(
            "{}/Screenshot\\ 2026-11-03\\ at\\ 11.27.37\u{202f}AM.png {}/Screenshot\\ 2026-11-03\\ at\\ 11.27.50\\ AM.png \n\u{5bf9}\u{9f50}\u{4e00}\u{4e0b}",
            root.display(),
            root.display()
        );
        let (images, problems) = find_images_with(&text, root, 4_000_000, false, &no_convert);
        let tails: Vec<String> = images
            .iter()
            .map(|(p, _)| {
                let name = p.file_name().unwrap().to_string_lossy().to_string();
                name.chars().skip(name.chars().count() - 9).collect()
            })
            .collect();
        assert_eq!(tails, vec!["37\u{202f}AM.png", "50\u{202f}AM.png"], "problems: {problems:?}");
        assert!(problems.is_empty());
        let typed = format!("{}/Screenshot\\ 2026-11-03\\ at\\ 11.27.37\u{202f}AM.png", root.display());
        assert!(image_path_inner(&typed, root, false, &no_convert, root).is_some());
    }

    fn fake_converter(
        calls: Arc<Mutex<Vec<String>>>,
        path: PathBuf,
    ) -> impl Fn(&str) -> Option<String> {
        move |raw: &str| {
            calls.lock().unwrap().push(raw.to_string());
            Some(path.to_string_lossy().to_string())
        }
    }

    #[test]
    fn windows_image_paths_convert_without_losing_separators() {
        let raws = [
            r"C:\Users\me\Pictures\shot.png",
            "C:/Users/me/Pictures/shot.png",
            r"d:\Pictures\shot.PNG",
            r"Z:\Pictures\shot.png",
            r"\\wsl$\Ubuntu\home\me\shot.png",
            r"\\wsl.localhost\Ubuntu\home\me\shot.png",
            r"\\server\share\shot.png",
            "//server/share/shot.png",
            r"C:\Pictures\$draft\(old)\shot.png",
        ];
        for raw in raws {
            for quote in ["", "'", "\""] {
                let tmp = tempfile::tempdir().unwrap();
                let root = tmp.path();
                let path = root.join("mounted drive").join("shot.png");
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, PNG).unwrap();
                let calls = Arc::new(Mutex::new(Vec::new()));
                let convert = fake_converter(calls.clone(), path.clone());
                let spelling = format!("{quote}{raw}{quote}");
                let (images, problems) = find_images_with(&format!("what is in {spelling}?"), root, 4_000_000, true, &convert);
                assert_eq!(images.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(), vec![path.clone()], "raw={raw} quote={quote}");
                assert!(problems.is_empty(), "{problems:?}");
                assert!(images[0].1["image_url"].as_str().unwrap().starts_with("data:image/png;base64,"));
                assert_eq!(image_path_with(&format!("  {spelling} \n"), root, true, &convert), Some(path.clone()));
                assert_eq!(*calls.lock().unwrap(), vec![raw.to_string(), raw.to_string()], "raw={raw} quote={quote}");
            }
        }
    }

    #[test]
    fn windows_image_paths_with_spaces_convert_when_quoted() {
        let raws = [
            r"C:\Users\me\Pictures\Screen Shot.png",
            "D:/Pictures/\u{5c4f}\u{5e55} \u{622a}\u{56fe}.png",
            r"\\wsl$\Ubuntu\home\me\Screen Shot.png",
        ];
        for raw in raws {
            for quote in ["'", "\""] {
                let tmp = tempfile::tempdir().unwrap();
                let root = tmp.path();
                let path = root.join("mounted drive").join("shot.png");
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, PNG).unwrap();
                let calls = Arc::new(Mutex::new(Vec::new()));
                let convert = fake_converter(calls.clone(), path.clone());
                let spelling = format!("{quote}{raw}{quote}");
                let (images, problems) = find_images_with(&format!("look at {spelling} now"), root, 4_000_000, true, &convert);
                assert_eq!(images.len(), 1, "raw={raw} {problems:?}");
                assert!(problems.is_empty());
                assert_eq!(image_path_with(&spelling, root, true, &convert), Some(path.clone()));
                assert_eq!(image_path_with(raw, root, true, &convert), Some(path.clone()));
                assert_eq!(calls.lock().unwrap().len(), 3, "raw={raw}");
            }
        }
    }

    #[test]
    fn windows_and_posix_spellings_attach_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let path = root.join("mounted drive").join("shot.png");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, PNG).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let convert = fake_converter(calls, path.clone());
        let text = format!("C:\\Pictures\\shot.png and \"{}\"", path.display());
        let (images, problems) = find_images_with(&text, root, 4_000_000, true, &convert);
        assert_eq!(images.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(), vec![path]);
        assert!(problems.is_empty());
    }

    #[test]
    fn unavailable_windows_images_do_not_crash() {
        // failure modes collapse onto the converter seam: None (absent/timeout/nonzero via the real
        // wslpath_convert) or a translated string the guard/existing() rejects. A corrupted relative
        // path that exists under cwd must never be used.
        let modes = ["none", "empty", "relative", "missing", "directory"];
        for mode in modes {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            std::fs::write(root.join("C:Picturesshot.png"), PNG).unwrap();
            let calls = Arc::new(Mutex::new(Vec::<String>::new()));
            let calls2 = calls.clone();
            let root_buf = root.to_path_buf();
            let convert = move |raw: &str| -> Option<String> {
                calls2.lock().unwrap().push(raw.to_string());
                match mode {
                    "none" => None,
                    "empty" => Some(String::new()),
                    "relative" => Some("C:Picturesshot.png".to_string()),
                    "missing" => Some(root_buf.join("missing.png").to_string_lossy().to_string()),
                    _ => Some(root_buf.to_string_lossy().to_string()),
                }
            };
            let raw = r"C:\Pictures\shot.png";
            let found = find_images_with(&format!("look at {raw}?"), root, 4_000_000, true, &convert);
            assert_eq!(found, (Vec::new(), Vec::new()), "mode={mode}");
            assert_eq!(image_path_with(raw, root, true, &convert), None, "mode={mode}");
            assert_eq!(calls.lock().unwrap().len(), 2, "mode={mode}");
        }
    }

    #[test]
    fn non_windows_paths_do_not_run_converter() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls2 = calls.clone();
        let convert = move |raw: &str| -> Option<String> {
            calls2.lock().unwrap().push(raw.to_string());
            None
        };
        for raw in ["missing.png", "/missing/shot.png", "C:shot.png", r"relative\shot.png"] {
            let found = find_images_with(raw, root, 4_000_000, true, &convert);
            assert_eq!(found, (Vec::new(), Vec::new()), "raw={raw}");
            assert_eq!(image_path_with(raw, root, true, &convert), None, "raw={raw}");
        }
        assert!(calls.lock().unwrap().is_empty(), "converter ran for ordinary paths");
    }

    #[test]
    fn windows_paths_not_converted_outside_linux() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let found = find_images_with(r"C:\Pictures\shot.png", root, 4_000_000, false, &no_convert);
        assert_eq!(found, (Vec::new(), Vec::new()));
        assert_eq!(image_path_with(r"C:\Pictures\shot.png", root, false, &no_convert), None);
    }

    #[test]
    fn literal_image_paths_take_priority_over_shell_unescaping() {
        let raws = [r"literal\name.png", r"Screen\ Shot.png", r"C:\Pictures\shot.png"];
        for raw in raws {
            for quote in ["", "'", "\""] {
                let tmp = tempfile::tempdir().unwrap();
                let root = tmp.path();
                let literal = tmp.path().join(raw);
                std::fs::write(&literal, PNG).unwrap();
                let unescaped_name: String = {
                    let mut s = String::new();
                    let mut it = raw.chars();
                    while let Some(c) = it.next() {
                        if c == '\\' {
                            if let Some(n) = it.next() {
                                s.push(n);
                            }
                        } else {
                            s.push(c);
                        }
                    }
                    s
                };
                let _ = std::fs::write(tmp.path().join(&unescaped_name), PNG);
                let spelling = format!("{quote}{raw}{quote}");
                let (images, problems) =
                    find_images_with(&format!("look at {spelling}?"), root, 4_000_000, true, &no_convert);
                assert_eq!(images.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(), vec![literal.clone()], "raw={raw} q={quote}");
                assert!(problems.is_empty(), "{problems:?}");
                assert_eq!(image_path_with(&spelling, root, true, &no_convert), Some(literal));
            }
        }
    }

    #[test]
    fn posix_image_paths_resolve_in_both_entry_points() {
        let spellings = ["Screen\\ Shot.png", "'Screen Shot.png'", "\"Screen Shot.png\"", "./Screen\\ Shot.png"];
        for spelling in spellings {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let path = root.join("Screen Shot.png");
            std::fs::write(&path, PNG).unwrap();
            let (images, problems) =
                find_images_inner(&format!("look at {spelling}?"), root, 4_000_000, false, &no_convert, root);
            assert_eq!(images.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(), vec![path.clone()], "spelling={spelling}");
            assert!(problems.is_empty(), "{problems:?}");
            assert_eq!(image_path_inner(spelling, root, false, &no_convert, root), Some(path));
        }
        // ~/Screen\ Shot.png resolves against the injected home (env mutation would race other tests)
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let path = root.join("Screen Shot.png");
        std::fs::write(&path, PNG).unwrap();
        let spelling = "~/Screen\\ Shot.png";
        let (images, _) = find_images_inner(&format!("look at {spelling}?"), root, 4_000_000, false, &no_convert, root);
        assert_eq!(images.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(), vec![path.clone()]);
        assert_eq!(image_path_inner(spelling, root, false, &no_convert, root), Some(path));
    }

    #[test]
    fn attachment_validation_too_large_and_not_image() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let path = root.join("mounted drive").join("shot.png");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        std::fs::write(&path, b"not an image").unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let convert = fake_converter(calls, path.clone());
        let (images, problems) = find_images_with(r"C:\Pictures\shot.png", root, 100, true, &convert);
        assert!(images.is_empty());
        assert_eq!(problems, vec![format!("{} was not attached (not a valid image)", path.display())]);

        std::fs::write(&path, PNG).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let convert = fake_converter(calls, path.clone());
        let (images, problems) = find_images_with(r"C:\Pictures\shot.png", root, 1, true, &convert);
        assert!(images.is_empty());
        assert_eq!(problems, vec![format!("{} was not attached (too large)", path.display())]);
    }

    #[test]
    fn project_history_orders_this_folder_first_newest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("history");
        let dir_a = tmp.path().join("a");
        let dir_b = tmp.path().join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let ha = ProjectHistory::new(&file, &dir_a);
        let hb = ProjectHistory::new(&file, &dir_b);
        ha.store_string("first a").unwrap();
        hb.store_string("first b").unwrap();
        ha.store_string("second a\nwith lines").unwrap();

        let raw = std::fs::read_to_string(&file).unwrap();
        assert!(raw.contains(&format!("# ")), "comment lines present: {raw:?}");
        assert!(regex::Regex::new(r"# \d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}").unwrap().is_match(&raw), "{raw:?}");

        assert_eq!(
            ha.load_history_strings(),
            vec!["second a\nwith lines", "first a", "first b"],
            "this folder's newest first, then the rest"
        );
        assert_eq!(
            hb.load_history_strings(),
            vec!["first b", "second a\nwith lines", "first a"]
        );
        // missing file is empty, not an error
        let missing = ProjectHistory::new(&tmp.path().join("nope"), &dir_a);
        assert!(missing.load_history_strings().is_empty());
    }

    #[test]
    fn run_shell_captures_output_exit_code_and_live_chunks() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = Arc::new(Mutex::new(Vec::new()));
        let started_pid = Arc::new(Mutex::new(0u32));
        let sp = started_pid.clone();
        let started = move |handle: &ShellHandle| {
            *sp.lock().unwrap() = handle.pid();
        };
        let (code, out) = run_shell("printf 'hello\\n'; printf 'err\\n' >&2", tmp.path(), 40000, Some(&started), Some(&shared)).unwrap();
        assert_eq!(code, 0);
        assert!(out.contains("hello"), "out={out:?}");
        assert!(*started_pid.lock().unwrap() > 0);
        let live: Vec<u8> = shared.lock().unwrap().concat();
        assert!(String::from_utf8_lossy(&live).contains("hello"));

        let (code, _) = run_shell("exit 3", tmp.path(), 40000, None, None).unwrap();
        assert_eq!(code, 3);
    }

    #[test]
    fn run_shell_can_be_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let slot: Arc<Mutex<Option<ShellHandle>>> = Arc::new(Mutex::new(None));
        let slot2 = slot.clone();
        let cwd = tmp.path().to_path_buf();
        let thread = std::thread::spawn(move || {
            let started = move |handle: &ShellHandle| {
                *slot2.lock().unwrap() = Some(handle.clone());
            };
            run_shell("sleep 30", &cwd, 40000, Some(&started), None)
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while slot.lock().unwrap().is_none() {
            assert!(Instant::now() < deadline, "shell never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        let handle = slot.lock().unwrap().clone().unwrap();
        let began = Instant::now();
        handle.stop();
        let (code, _) = thread.join().unwrap().unwrap();
        assert!(began.elapsed() < Duration::from_secs(10), "stop took {:?}", began.elapsed());
        assert_eq!(code, -15, "SIGTERM to the group, as Python's returncode reports it");
    }

    #[test]
    fn shown_so_far_takes_tail_and_collapses_progress_lines() {
        let chunks = vec![b"abc\rdef\nxyz\r\n".to_vec(), b"tail\n".to_vec()];
        assert_eq!(shown_so_far(&chunks, 200_000), "def\nxyz\ntail\n");
        // only the last 200 chunks and the last `limit` bytes count
        let many: Vec<Vec<u8>> = (0..300).map(|i| format!("chunk{i}\n").into_bytes()).collect();
        let shown = shown_so_far(&many, 20);
        assert_eq!(shown, "7\nchunk298\nchunk299\n");
        assert_eq!(shown_so_far(&[], 200_000), "");
    }

    #[test]
    fn clipboard_image_does_not_panic() {
        let _ = clipboard_image();
    }
}
