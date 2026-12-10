//! Port of the pure state logic from upstream `tui.py`: `ScreenLog`,
//! `InputBuffer`, `ShellMark`, the `LogControl` mouse/content dispatch, the
//! picker body and `select` state, plus `editor_command` and
//! `copy_to_clipboard`.
//!
//! The prompt_toolkit `Window` rendering and the modal input loops
//! (`InputArea`'s application, `select`/`ask`/`wait` applications) are not
//! ported; a ratatui view will call [`ScreenLog::view`] instead. Likewise
//! `_parse` strips OSC and
//! ANSI sequences and yields one plain fragment, losing SGR colours for now
//! (plain text is preserved for search/selection).

use crate::ui::{cells, cwidth, fit, highlight, now_secs, pad, wrap};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// (line in the log, cell in the line)
pub type Pos = (usize, usize);
/// Styled fragments: (style, text).
pub type Fragments = Vec<(String, String)>;

pub const SHORTCUTS: &[(&str, &str)] = &[
    ("/", "commands"),
    ("@", "mention a file"),
    ("!", "shell command"),
    ("enter", "send"),
    ("alt+enter", "new line"),
    ("↑ ↓", "history"),
    ("ctrl+r", "search history"),
    ("ctrl+g", "edit in $EDITOR"),
    ("alt+p", "switch model"),
    ("esc", "stop the model"),
    ("esc esc", "rewind, or clear"),
    ("ctrl+o", "command output"),
    ("ctrl+v", "paste an image"),
    ("pgup pgdn", "scroll"),
    ("ctrl+f", "search"),
    ("alt+↑ ↓", "your messages"),
    ("ctrl+l", "redraw"),
    ("ctrl+d", "quit"),
];

pub const MENU_ROWS: usize = 8;
/// A pen going round, for something being waited for.
pub const SPIN: &str = "◜◠◝◞◡◟";
/// What `read()` returns for Esc Esc on an empty input.
pub const REWIND: &str = "\0rewind";
/// For Ctrl-R: search what was sent (`self.left` holds the input).
pub const HISTORY: &str = "\0history";
/// Alt-P: open the model picker.
pub const MODEL: &str = "\0model";
/// Cells: a context bar shorter than this is a percentage instead.
pub const BAR_MIN: usize = 8;

static OSC: Lazy<Regex> = Lazy::new(|| Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").unwrap());
static ANSI_STRIP: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\x1b\[[0-9;?<>=]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[()][A-Z0-9]|\x1b[@-Z\\-_]|\x1b.")
        .unwrap()
});
/// What pasted text and images stand for in the input until it is sent:
/// removed whole, never in part.
pub static PLACEHOLDER: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\[Pasted text #\d+ \+\d+ lines\]|\[Image #\d+\]").unwrap());
/// The thread's marks at the start of a log line: left out of what a drag copies.
static GUTTER: Lazy<Regex> = Lazy::new(|| Regex::new(r"^ (?:[├╰]─ |│ {0,2}| › )").unwrap());
/// What a double click selects.
static WORD: Lazy<Regex> = Lazy::new(|| Regex::new(r"[\w./~:@%+=-]+").unwrap());

const FAR: usize = 1_000_000;

/// Everything the session prints, for the full screen: the Console writes here
/// as to a terminal and the pane above the input shows the newest lines, or
/// earlier ones while scrolled back (wheel, PgUp/PgDn). Dragging over it
/// selects text, copied when the button is released.
///
/// Upstream uses a lock, `&self` methods, and plain callables; here methods
/// take `&mut self` and the callbacks are `Box<dyn FnMut>`.
pub struct ScreenLog {
    pub lines: Vec<String>,
    /// Lines scrolled back from the newest.
    pub offset: usize,
    pub page: usize,
    /// The log line at the pane's first row, as last drawn.
    pub top: usize,
    pub height: usize,
    /// Of the pane, as last drawn.
    pub width: usize,
    pub on_change: Box<dyn FnMut()>,
    pub on_width: Box<dyn FnMut(usize)>,
    pub on_copy: Box<dyn FnMut(String)>,
    /// (where the drag started, where it is)
    pub sel: Option<(Pos, Pos)>,
    parsed: HashMap<String, Fragments>,
    /// Ctrl-F: what is searched for, marked wherever it is shown.
    pub query: String,
    /// The match moved to last.
    pub found: Option<Pos>,
    /// The lines your messages start on (set by `LogConsole` upstream).
    pub marks: Box<dyn FnMut() -> Vec<usize>>,
    /// The last press, to tell a double click. Upstream: `(0.0, (-1, -1))`.
    pressed: (f64, (i64, i64)),
}

impl Default for ScreenLog {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenLog {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            offset: 0,
            page: 10,
            top: 0,
            height: 0,
            width: 0,
            on_change: Box::new(|| {}),
            on_width: Box::new(|_| {}),
            on_copy: Box::new(|_| {}),
            sel: None,
            parsed: HashMap::new(),
            query: String::new(),
            found: None,
            marks: Box::new(Vec::new),
            pressed: (0.0, (-1, -1)),
        }
    }

    /// A file for rich's Console. Returns the number of characters written.
    pub fn write(&mut self, text: &str) -> usize {
        let parts: Vec<&str> = text.split('\n').collect();
        if let Some(last) = self.lines.last_mut() {
            last.push_str(parts[0]);
        } else {
            self.lines.push(parts[0].to_string());
        }
        let added = parts.len() - 1;
        self.lines.extend(parts[1..].iter().map(|s| s.to_string()));
        if self.offset > 0 {
            // Reading earlier output: keep it where it is
            self.offset += added;
        }
        (self.on_change)();
        text.chars().count()
    }

    pub fn flush(&self) {}

    pub fn isatty(&self) -> bool {
        true
    }

    /// The line the next print starts on.
    pub fn mark(&self) -> usize {
        self.lines.len().saturating_sub(1)
    }

    /// The log from line *start* on, drawn again: all of it (*whole*: a new
    /// width, or ctrl+o), which starts at the newest lines, or its end, which
    /// keeps the view where it is while scrolled back.
    pub fn splice(&mut self, start: usize, text: &str, whole: bool) {
        let before = self.lines.len() as i64;
        let mut new_lines: Vec<String> = self.lines.iter().take(start).cloned().collect();
        new_lines.extend(text.split('\n').map(|s| s.to_string()));
        self.lines = new_lines;
        if whole {
            self.offset = 0;
            self.sel = None;
        } else if self.offset > 0 {
            self.offset = (self.offset as i64 + self.lines.len() as i64 - before).max(0) as usize;
        }
        (self.on_change)();
    }

    pub fn scroll(&mut self, lines: i32) {
        self.offset = (self.offset as i64 + lines as i64).max(0) as usize;
        (self.on_change)();
    }

    /// The lines there are to show: a last line still empty is where the next
    /// print goes, not a line.
    pub fn count(&self) -> usize {
        match self.lines.last() {
            Some(last) if last.is_empty() => self.lines.len() - 1,
            _ => self.lines.len(),
        }
    }

    /// The visible window: `height` rows ending `offset` lines before the
    /// newest, with search matches and any selection marked in the fragments.
    pub fn view(&mut self, height: usize) -> Vec<Fragments> {
        let count = self.count();
        let lines: Vec<String> = self.lines.iter().take(count).cloned().collect();
        self.page = height.saturating_sub(2).max(1);
        self.height = height;
        self.offset = self.offset.min(count.saturating_sub(height));
        let end = count - self.offset;
        self.top = end.saturating_sub(height);
        let shown: Vec<String> = lines[self.top..end].to_vec();
        let sel = self.ordered();
        let query = self.query.to_lowercase();
        let found = self.found;

        let mut out: Vec<Fragments> = Vec::new();
        for (i, line) in shown.iter().enumerate() {
            let n = self.top + i;
            let mut frags = self.parse(line);
            if !query.is_empty() {
                let text: String = frags.iter().map(|(_, t)| t.as_str()).collect::<String>().to_lowercase();
                let mut at = 0;
                while let Some(rel) = text[at..].find(&query) {
                    at += rel;
                    let start = cwidth(&text[..at]);
                    let current = found == Some((n, start));
                    let mark = if current { " class:search.current" } else { " class:search" };
                    frags = highlight(&frags, start, start + cwidth(&query), mark);
                    at += query.len();
                }
            }
            if let Some((a, b)) = sel {
                if a.0 <= n && n <= b.0 {
                    let start = if n == a.0 { a.1 } else { 0 };
                    let end = if n == b.0 { b.1 } else { FAR };
                    frags = highlight(&frags, start, end, " reverse");
                }
            }
            out.push(frags);
        }
        if self.offset > 0 {
            if let Some(last) = out.last_mut() {
                *last = vec![(
                    "class:dim".to_string(),
                    format!("  ↓ {} newer lines · scroll down, PgDn or End", self.offset),
                )];
            }
        }
        out
    }

    pub fn plain(&mut self, n: usize) -> String {
        match self.lines.get(n) {
            Some(line) => {
                let line = line.clone();
                self.parse(&line).into_iter().map(|(_, t)| t).collect()
            }
            None => String::new(),
        }
    }

    /// Scroll so that log line *line* is on the pane's row *row* (as far as
    /// the log goes).
    pub fn show_line(&mut self, line: usize, row: usize) {
        let height = if self.height == 0 { 20 } else { self.height } as i64;
        self.offset = (self.count() as i64 - (line as i64 - row as i64) - height).max(0) as usize;
        (self.on_change)();
    }

    pub fn bottom(&mut self) {
        self.offset = 0;
        (self.on_change)();
    }

    /// Mark *query* everywhere and scroll to a match: the one moved to last
    /// while it still matches (as more is typed), else the nearest above it
    /// (*step* -1, as `less` searches up a log read from its end) or below it
    /// (+1). From the newest output at first; at either end it goes round.
    /// Returns (which match, how many).
    pub fn search(&mut self, query: &str, step: i32) -> (usize, usize) {
        self.query = query.to_string();
        let q = query.to_lowercase();
        let count = self.count();
        let mut hits: Vec<Pos> = Vec::new();
        if !q.is_empty() {
            for n in 0..count {
                let text = self.plain(n).to_lowercase();
                let mut at = 0;
                while let Some(rel) = text[at..].find(&q) {
                    at += rel;
                    hits.push((n, cwidth(&text[..at])));
                    at += q.len();
                }
            }
        }
        if hits.is_empty() {
            self.found = None;
            (self.on_change)();
            return (0, 0);
        }
        let here = self.found.unwrap_or((count, 0));
        let pick = if step == 0 && hits.contains(&here) {
            hits.iter().position(|h| *h == here).unwrap()
        } else if step <= 0 {
            match hits.iter().rposition(|h| *h < here) {
                Some(i) => i,
                None => hits.len() - 1,
            }
        } else {
            hits.iter().position(|h| *h > here).unwrap_or(0)
        };
        self.found = Some(hits[pick]);
        let found_line = hits[pick].0;
        let half = if self.height == 0 { 20 } else { self.height } / 2;
        self.show_line(found_line, half.saturating_sub(1));
        (pick + 1, hits.len())
    }

    pub fn end_search(&mut self) {
        self.query = String::new();
        self.found = None;
        (self.on_change)();
    }

    /// Scroll to the start of your message before (*step* -1) or after (+1)
    /// the one at the top of the pane; past the last one, to the newest
    /// output. False when there is none that way.
    pub fn to_mark(&mut self, step: i32) -> bool {
        let mut marks = (self.marks)();
        marks.sort_unstable();
        let top = self.top;
        let ahead: Vec<usize> = if step < 0 {
            marks.into_iter().filter(|m| *m < top).collect()
        } else {
            marks.into_iter().filter(|m| *m > top).collect()
        };
        if ahead.is_empty() {
            if step > 0 && self.offset > 0 {
                self.bottom();
                return true;
            }
            return false;
        }
        let line = if step < 0 { *ahead.last().unwrap() } else { ahead[0] };
        self.show_line(line, 0);
        true
    }

    fn parse(&mut self, line: &str) -> Fragments {
        if let Some(frags) = self.parsed.get(line) {
            return frags.clone();
        }
        if self.parsed.len() > 5000 {
            self.parsed.clear();
        }
        // The text after the last \r (a carriage-return redraw); OSC stripped
        // (prompt_toolkit's ANSI reads no OSC: its words stay upstream).
        let after_cr = line.rsplit('\r').next().unwrap_or(line);
        let no_osc = OSC.replace_all(after_cr, "");
        let plain = ANSI_STRIP.replace_all(&no_osc, "").into_owned();
        let frags: Fragments = vec![(String::new(), plain)];
        self.parsed.insert(line.to_string(), frags.clone());
        frags
    }

    // ---- selection -------------------------------------------------------------------------------------------- #

    fn ordered(&self) -> Option<(Pos, Pos)> {
        let sel = self.sel?;
        if sel.0 == sel.1 {
            return None;
        }
        Some((sel.0.min(sel.1), sel.0.max(sel.1)))
    }

    pub fn press(&mut self, row: usize, col: usize) {
        let at: Pos = (self.top + row, col);
        let last = self.pressed;
        self.pressed = (now_secs(), (at.0 as i64, at.1 as i64));
        self.sel = Some((at, at));
        if self.pressed.0 - last.0 < 0.4
            && last.1 == (at.0 as i64, at.1 as i64)
            && at.0 < self.lines.len()
        {
            let text = self.plain(at.0); // a double click: the word under it
            for m in WORD.find_iter(&text) {
                let start = cwidth(&text[..m.start()]);
                let end = start + cwidth(m.as_str());
                if start <= col && col < end {
                    self.sel = Some(((at.0, start), (at.0, end)));
                    break;
                }
            }
        }
        (self.on_change)();
    }

    pub fn drag(&mut self, row: usize, col: usize) {
        let start = match self.sel {
            Some((a, _)) => a,
            None => return,
        };
        if row == 0 && self.top > 0 {
            // At an edge, the log scrolls under the drag
            self.offset += 1;
        } else if (row as i64) >= self.height as i64 - 1 && self.offset > 0 {
            self.offset -= 1;
        }
        let clamped = row.min(self.height.saturating_sub(1));
        self.sel = Some((start, (self.top + clamped, col)));
        (self.on_change)();
    }

    pub fn release(&mut self) {
        let text = self.selected();
        if !text.is_empty() {
            (self.on_copy)(text);
        } else {
            self.sel = None;
        }
        (self.on_change)();
    }

    pub fn selected(&mut self) -> String {
        let sel = match self.ordered() {
            Some(s) => s,
            None => return String::new(),
        };
        let slice: Vec<String> = self.lines.iter().skip(sel.0.0).take(sel.1.0 - sel.0.0 + 1).cloned().collect();
        let mut out: Vec<String> = Vec::new();
        for (i, line) in slice.iter().enumerate() {
            let n = sel.0.0 + i;
            let text: String = self.parse(line).into_iter().map(|(_, t)| t).collect();
            // The thread beside the text is not part of it
            let gutter_cells = match GUTTER.find(&text) {
                Some(m) if m.start() == 0 => cwidth(&text[..m.end()]),
                _ => 0,
            };
            let start = (if n == sel.0.0 { sel.0.1 } else { 0 }).max(gutter_cells);
            let end = if n == sel.1.0 { sel.1.1 } else { FAR };
            out.push(cells(&text, start, end).trim_end().to_string());
        }
        if out.len() > 1 {
            dedent(&out.join("\n"))
        } else {
            out.join("\n")
        }
    }
}

/// `textwrap.dedent`: remove the common leading whitespace from every line
/// (lines with no non-whitespace are ignored when computing the margin).
fn dedent(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut margin: Option<String> = None;
    for line in &lines {
        if line.trim().is_empty() {
            continue;
        }
        let lead: String = line.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
        margin = Some(match margin {
            None => lead,
            Some(m) => {
                let common_len = m
                    .char_indices()
                    .zip(lead.char_indices())
                    .take_while(|((_, a), (_, b))| a == b)
                    .map(|((i, _), _)| i)
                    .last()
                    .map(|i| i + m[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(0))
                    .unwrap_or(0);
                m[..common_len].to_string()
            }
        });
    }
    let margin = margin.unwrap_or_default();
    if margin.is_empty() {
        return text.to_string();
    }
    lines
        .iter()
        .map(|l| l.strip_prefix(&margin).unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `$VISUAL` or `$EDITOR` (else nano or vi) on *path*, told to put the cursor
/// at the end of *text* where its command line takes a place to start at:
/// going on from where the input left off.
pub fn editor_command(path: &str, text: &str) -> Vec<String> {
    let raw = std::env::var("VISUAL")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|v| !v.is_empty()))
        .or_else(|| which("nano").map(|_| "nano".to_string()))
        .unwrap_or_else(|| "vi".to_string());
    let mut argv = shlex_split(&raw);
    if argv.is_empty() {
        argv = vec!["vi".to_string()];
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let line = lines.len();
    let col = lines.last().map(|l| l.chars().count()).unwrap_or(0) + 1;
    let found = which(&argv[0]);
    // By what it is: macOS's nano is pico under another name, and takes a line
    // but no column. `vim.basic` is vim.
    let real = match &found {
        Some(p) => std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()),
        None => PathBuf::from(&argv[0]),
    };
    let name = real
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| argv[0].clone())
        .split('.')
        .next()
        .unwrap_or("")
        .to_string();
    match name.as_str() {
        "vim" | "nvim" | "gvim" | "mvim" => argv.push("+normal! G$".to_string()),
        "vi" | "nvi" | "pico" => argv.push(format!("+{}", line)),
        "nano" | "rnano" => argv.push(format!("+{},{}", line, col)),
        "emacs" | "emacsclient" | "micro" => argv.push(format!("+{}:{}", line, col)),
        _ => {}
    }
    argv.push(path.to_string());
    argv
}

/// POSIX-like `shlex.split` (no comments, as upstream calls it).
fn shlex_split(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                if in_token {
                    out.push(cur.clone());
                    cur.clear();
                    in_token = false;
                }
            }
            '\\' => {
                in_token = true;
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            '\'' => {
                in_token = true;
                for n in chars.by_ref() {
                    if n == '\'' {
                        break;
                    }
                    cur.push(n);
                }
            }
            '"' => {
                in_token = true;
                while let Some(n) = chars.next() {
                    match n {
                        '"' => break,
                        '\\' => match chars.peek() {
                            Some(&p @ ('"' | '\\' | '$' | '`' | '\n')) => {
                                chars.next();
                                if p != '\n' {
                                    cur.push(p);
                                }
                            }
                            _ => cur.push('\\'),
                        },
                        _ => cur.push(n),
                    }
                }
            }
            _ => {
                in_token = true;
                cur.push(c);
            }
        }
    }
    if in_token {
        out.push(cur);
    }
    out
}

/// `shutil.which`: an executable named *cmd* on `PATH` (or *cmd* itself when
/// it contains a path separator).
pub fn which(cmd: &str) -> Option<PathBuf> {
    let is_exec = |p: &Path| -> bool {
        if !p.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(p).map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)
        }
        #[cfg(not(unix))]
        {
            true
        }
    };
    if cmd.contains('/') {
        let p = PathBuf::from(cmd);
        return if is_exec(&p) { Some(p) } else { None };
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(cmd);
        if is_exec(&cand) {
            return Some(cand);
        }
    }
    None
}

/// pbcopy, wl-copy or xclip when there is one; otherwise OSC 52, which asks
/// the terminal itself (also over ssh). Upstream takes the terminal output as
/// an argument; the OSC 52 fallback writes to stdout here.
pub fn copy_to_clipboard(text: &str) {
    let mut out = std::io::stdout().lock();
    copy_to_clipboard_to(text, &mut out);
}

pub fn copy_to_clipboard_to(text: &str, output: &mut dyn Write) {
    let over_ssh = std::env::var("SSH_CONNECTION").map(|v| !v.is_empty()).unwrap_or(false);
    if !over_ssh {
        let commands: [&[&str]; 3] = [&["pbcopy"], &["wl-copy"], &["xclip", "-selection", "clipboard"]];
        for cmd in commands {
            if which(cmd[0]).is_some() {
                match run_clipboard(cmd, text) {
                    Ok(()) => return,
                    Err(()) => break, // upstream breaks on the first failure
                }
            }
        }
    }
    let _ = output.write_all(format!("\x1b]52;c;{}\x07", BASE64.encode(text.as_bytes())).as_bytes());
    let _ = output.flush();
}

fn run_clipboard(cmd: &[&str], text: &str) -> Result<(), ()> {
    let mut child = Command::new(cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|_| ())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes()).map_err(|_| ())?;
    }
    let status = child.wait().map_err(|_| ())?;
    if status.success() {
        Ok(())
    } else {
        Err(())
    }
}

/// One printed block: how to draw it again at a given width, and its tag
/// (`"user"` for one of your messages, as upstream reads `obj.tag`).
pub struct LogBlock {
    pub render: Box<dyn FnMut(usize) -> String>,
    pub tag: String,
}

/// Wraps printing on the full screen: every print is kept, with the log line
/// it starts on, so the log can be drawn again from any print on: all of it
/// at a new width, or from a block that changed (a run of commands growing,
/// then folding into its summary line).
///
/// Upstream wraps rich's `Console.print` and re-prints the same renderable
/// objects into a capture; here each block is a render closure
/// `width -> String`, and the `LogConsole` owns the [`ScreenLog`] (upstream
/// wires `log.on_width`/`log.marks` back to it; here [`LogConsole::view`]
/// drives the width, and [`LogConsole::to_mark`] uses the blocks' marks).
pub struct LogConsole {
    pub log: ScreenLog,
    blocks: Vec<LogBlock>,
    starts: Vec<usize>,
    width: usize,
}

impl LogConsole {
    pub fn new(width: usize) -> Self {
        let mut log = ScreenLog::new();
        log.width = width;
        Self { log, blocks: Vec::new(), starts: Vec::new(), width }
    }

    pub fn width(&self) -> usize {
        self.width
    }

    /// Print one block: render it at the current width into the log, keeping
    /// the closure to draw it again from here.
    pub fn print_render<F: FnMut(usize) -> String + 'static>(&mut self, tag: &str, mut render: F) {
        self.starts.push(self.log.mark());
        let text = render(self.width);
        self.blocks.push(LogBlock { render: Box::new(render), tag: tag.to_string() });
        self.log.write(&text);
    }

    /// Print an already-rendered string (drawn again verbatim on a redraw).
    pub fn print_text(&mut self, tag: &str, text: &str) {
        let owned = text.to_string();
        self.print_render(tag, move |_| owned.clone());
    }

    pub fn clear(&mut self) {
        self.blocks.clear();
        self.starts.clear();
        self.log.splice(0, "", true);
    }

    /// The print the next one will be, for `drop_from`.
    pub fn mark(&self) -> usize {
        self.blocks.len()
    }

    /// Take every print from *n* on off the screen: the part of a reply a cut
    /// connection left, before the retry writes the reply again.
    pub fn drop_from(&mut self, n: usize) {
        if n >= self.blocks.len() {
            return;
        }
        let line = self.starts[n];
        self.blocks.truncate(n);
        self.starts.truncate(n);
        self.log.splice(line, "", false);
    }

    /// The log lines your messages start on.
    pub fn marks(&self) -> Vec<usize> {
        self.blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| b.tag == "user")
            .map(|(i, _)| self.starts[i])
            .collect()
    }

    /// Scroll to the start of your message before (*step* -1) or after (+1)
    /// the one at the top of the pane; past the last one, to the newest
    /// output. False when there is none that way. (`ScreenLog::to_mark`, with
    /// the marks from the blocks.)
    pub fn to_mark(&mut self, step: i32) -> bool {
        let mut marks = self.marks();
        marks.sort_unstable();
        let top = self.log.top;
        let ahead: Vec<usize> = if step < 0 {
            marks.into_iter().filter(|m| *m < top).collect()
        } else {
            marks.into_iter().filter(|m| *m > top).collect()
        };
        if ahead.is_empty() {
            if step > 0 && self.log.offset > 0 {
                self.log.bottom();
                return true;
            }
            return false;
        }
        let line = if step < 0 { *ahead.last().unwrap() } else { ahead[0] };
        self.log.show_line(line, 0);
        true
    }

    /// Draw it all again at a new *width*. While scrolled back the print at
    /// the top of the pane stays there (a resize jumped to the newest
    /// output); ctrl+o (*force*) shows the newest.
    pub fn reflow(&mut self, width: usize, force: bool) {
        if width == self.width && !force {
            return;
        }
        self.width = width;
        let mut anchor: Option<(usize, usize)> = None;
        if self.log.offset > 0 && !force && !self.starts.is_empty() {
            let top = self.log.top;
            let n = self
                .starts
                .iter()
                .rposition(|s| *s <= top)
                .unwrap_or(0);
            anchor = Some((n, top - self.starts[n]));
        }
        self.redraw_from(0, false);
        if let Some((n, within)) = anchor {
            let end = if n + 1 < self.starts.len() { self.starts[n + 1] } else { self.log.count() };
            let target = (self.starts[n] + within).min(end.saturating_sub(1).max(self.starts[n]));
            self.log.show_line(target, 0);
        }
    }

    /// Re-render every block from *n* on at the current width and splice the
    /// result into the log at the line block *n* starts on.
    pub fn redraw_from(&mut self, n: usize, preserve_view: bool) {
        if n >= self.blocks.len() {
            return;
        }
        let mut texts: Vec<String> = Vec::new();
        for block in self.blocks.iter_mut().skip(n) {
            texts.push((block.render)(self.width));
        }
        let mut line = self.starts[n];
        for (i, text) in texts.iter().enumerate() {
            self.starts[n + i] = line;
            line += text.matches('\n').count();
        }
        let joined = texts.concat();
        let whole = n == 0 && !preserve_view;
        self.log.splice(self.starts[n], &joined, whole);
    }

    /// The pane content at *width* × *height*, reflowing first when the width
    /// changed (upstream `LogControl.create_content` → `log.on_width`).
    pub fn view(&mut self, width: usize, height: usize) -> Vec<Fragments> {
        if width != self.log.width {
            self.log.width = width;
            self.reflow(width, false);
        }
        self.log.view(height)
    }
}

// ---- InputBuffer: one editable unit per collapsed paste or image ----------------

fn char_count(s: &str) -> usize {
    s.chars().count()
}

fn byte_at(s: &str, char_pos: usize) -> usize {
    s.char_indices().nth(char_pos).map(|(b, _)| b).unwrap_or(s.len())
}

fn char_slice(s: &str, start: usize, end: usize) -> String {
    s[byte_at(s, start)..byte_at(s, end)].to_string()
}

/// Placeholder spans in *text*, as character ranges (upstream
/// `PLACEHOLDER.finditer`).
fn placeholder_spans(text: &str) -> Vec<(usize, usize)> {
    PLACEHOLDER
        .find_iter(text)
        .map(|m| (text[..m.start()].chars().count(), text[..m.end()].chars().count()))
        .collect()
}

/// How a clipboard paste lands (upstream prompt_toolkit `PasteMode`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PasteMode {
    Emacs,
    ViAfter,
    ViBefore,
}

/// Whether a selection (and the clipboard data cut from it) is characters or
/// whole lines (upstream prompt_toolkit `SelectionType`, chars/lines only).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SelectionKind {
    Chars,
    Lines,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ClipboardData {
    pub text: String,
    pub kind: SelectionKind,
}

/// Collapsed pastes and images are single editable units, including vi edits
/// and the kill ring (upstream `InputBuffer`). Cursor positions are character
/// indices, like upstream's Document. Undo/redo stacks are prompt_toolkit's
/// and are not ported here yet.
pub struct InputBuffer {
    pub text: String,
    pub cursor: usize,
    restoring: bool,
    /// The document before the last clipboard paste (upstream sets this).
    pub document_before_paste: Option<(String, usize)>,
}

impl Default for InputBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl InputBuffer {
    pub fn new() -> Self {
        Self { text: String::new(), cursor: 0, restoring: false, document_before_paste: None }
    }

    pub fn len_chars(&self) -> usize {
        char_count(&self.text)
    }

    pub fn text_before_cursor(&self) -> String {
        char_slice(&self.text, 0, self.cursor.min(self.len_chars()))
    }

    /// Widen (start, end) to whole placeholders it cuts into; a point inside
    /// one jumps to its end.
    pub fn span(&self, start: usize, end: usize) -> (usize, usize) {
        let (mut start, mut end) = (start, end);
        for (ts, te) in placeholder_spans(&self.text) {
            if start == end && ts < start && start < te {
                return (te, te);
            }
            if start < te && end > ts {
                start = start.min(ts);
                end = end.max(te);
            }
        }
        (start, end)
    }

    fn apply(&mut self, text: String, cursor: usize) {
        let n = char_count(&text);
        self.text = text;
        self.cursor = cursor.min(n);
    }

    /// Set a whole new document, repairing an edit that cuts into a
    /// placeholder the way upstream does: the changed middle is spliced in
    /// place of the widened span, so a placeholder is edited whole or not
    /// at all.
    pub fn set_document(&mut self, text: &str, cursor: usize) {
        if !self.restoring && text != self.text && PLACEHOLDER.is_match(&self.text) {
            let old: Vec<char> = self.text.chars().collect();
            let newc: Vec<char> = text.chars().collect();
            let mut start = 0;
            while start < old.len().min(newc.len()) && old[start] == newc[start] {
                start += 1;
            }
            let (mut end, mut tail) = (old.len(), newc.len());
            while end > start && tail > start && old[end - 1] == newc[tail - 1] {
                end -= 1;
                tail -= 1;
            }
            let (left, right) = self.span(start, end);
            if (left, right) != (start, end) {
                let replacement: String = newc[start..tail].iter().collect();
                let repl_len = tail - start;
                let text = format!(
                    "{}{}{}",
                    old[..left].iter().collect::<String>(),
                    replacement,
                    old[right..].iter().collect::<String>()
                );
                let cur = cursor as i64;
                let adjusted = if cur > tail as i64 {
                    cur + char_count(&text) as i64 - newc.len() as i64
                } else if cur >= start as i64 {
                    left as i64 + repl_len as i64
                } else {
                    cur.min(left as i64)
                };
                self.apply(text, adjusted.max(0) as usize);
                return;
            }
        }
        self.apply(text.to_string(), cursor);
    }

    /// A known-complete document (history, an editor, a returned message):
    /// not a partial token edit, so no span repair.
    pub fn restore_document(&mut self, text: &str, cursor: usize) {
        self.apply(text.to_string(), cursor);
    }

    /// Upstream's `text` setter: set_document keeping the cursor if it fits.
    pub fn set_text(&mut self, value: &str) {
        let cursor = self.cursor.min(char_count(value));
        self.set_document(value, cursor);
    }

    pub fn insert_text(&mut self, data: &str, move_cursor: bool) {
        let (pos, _) = self.span(self.cursor, self.cursor);
        let n = self.len_chars();
        let mut text = char_slice(&self.text, 0, pos);
        text.push_str(data);
        text.push_str(&char_slice(&self.text, pos, n));
        let cursor = if move_cursor { pos + char_count(data) } else { pos };
        self.restoring = true;
        self.apply(text, cursor);
        self.restoring = false;
    }

    /// Overwrite-mode insert: replaces as many characters as are inserted.
    pub fn insert_text_overwrite(&mut self, data: &str, move_cursor: bool) {
        let dlen = char_count(data);
        let n = self.len_chars();
        let end = (self.cursor + dlen).min(n);
        let mut text = char_slice(&self.text, 0, self.cursor);
        text.push_str(data);
        text.push_str(&char_slice(&self.text, end, n));
        let cursor = if move_cursor { self.cursor + dlen } else { self.cursor };
        self.apply(text, cursor);
    }

    pub fn paste_clipboard_data(&mut self, data: &ClipboardData, mode: PasteMode, count: usize) {
        let original = (self.text.clone(), self.cursor);
        let inserted = data.text.repeat(count);
        match data.kind {
            SelectionKind::Chars => {
                let n = self.len_chars();
                let mut pos = (self.cursor + usize::from(mode == PasteMode::ViAfter)).min(n);
                pos = self.span(pos, pos).0;
                let mut text = char_slice(&self.text, 0, pos);
                text.push_str(&inserted);
                text.push_str(&char_slice(&self.text, pos, n));
                let cursor =
                    pos as i64 + char_count(&inserted) as i64 - i64::from(mode != PasteMode::Emacs);
                self.restore_document(&text, cursor.max(0) as usize);
            }
            SelectionKind::Lines => {
                // Approximation of prompt_toolkit's Document.paste_clipboard_data
                // for line selections: the lines land before the cursor's line.
                let before: Vec<char> = char_slice(&self.text, 0, self.cursor).chars().collect();
                let line_start = before.iter().rposition(|&c| c == '\n').map(|p| p + 1).unwrap_or(0);
                let mut block = inserted;
                if !block.is_empty() && !block.ends_with('\n') {
                    block.push('\n');
                }
                let n = self.len_chars();
                let mut text = char_slice(&self.text, 0, line_start);
                text.push_str(&block);
                text.push_str(&char_slice(&self.text, line_start, n));
                let cursor = line_start + char_count(&block);
                self.restore_document(&text, cursor);
            }
        }
        self.document_before_paste = Some(original);
    }

    /// Cut *ranges* (sorted, non-overlapping) from a copy of the document,
    /// widening any range that cuts into a placeholder. Returns the remaining
    /// (text, cursor) and what was copied (upstream `cut_tokens`).
    pub fn cut_tokens(
        &self,
        ranges: &[(usize, usize)],
        kind: SelectionKind,
    ) -> ((String, usize), ClipboardData) {
        if ranges.is_empty() {
            return (
                (self.text.clone(), self.cursor),
                ClipboardData { text: String::new(), kind },
            );
        }
        let needs = ranges
            .iter()
            .filter(|&&(s, e)| s != e)
            .any(|&(s, e)| self.span(s, e) != (s, e));
        let n = self.len_chars();
        let (remaining, copied, cursor) = if !needs {
            // Upstream's Document.cut_selection.
            let mut rem = String::new();
            let mut copied = Vec::new();
            let mut last = 0;
            for &(s, e) in ranges {
                rem.push_str(&char_slice(&self.text, last, s.min(n)));
                if s != e {
                    copied.push(char_slice(&self.text, s, e));
                }
                last = e;
            }
            rem.push_str(&char_slice(&self.text, last, n));
            (rem, copied, ranges[0].0)
        } else {
            let mut remaining: Vec<String> = Vec::new();
            let mut copied: Vec<String> = Vec::new();
            let mut last = 0;
            for &(s, e) in ranges {
                let (s, e) = if s != e { self.span(s, e) } else { (s, e) };
                remaining.push(char_slice(&self.text, last, s));
                copied.push(char_slice(&self.text, s, e));
                last = e;
            }
            remaining.push(char_slice(&self.text, last, n));
            let cursor = self.span(ranges[0].0, ranges[0].1).0;
            (remaining.concat(), copied, cursor)
        };
        let mut text = copied.join("\n");
        if kind == SelectionKind::Lines && text.ends_with('\n') {
            text.pop();
        }
        ((remaining, cursor), ClipboardData { text, kind })
    }

    /// Copy *ranges*, applying the cut to the buffer first when *cut*
    /// (upstream `copy_selection`).
    pub fn copy_selection(
        &mut self,
        ranges: &[(usize, usize)],
        kind: SelectionKind,
        cut: bool,
    ) -> ClipboardData {
        let ((text, cursor), data) = self.cut_tokens(ranges, kind);
        if cut {
            self.restore_document(&text, cursor);
        }
        data
    }

    pub fn delete_before_cursor(&mut self, count: usize) -> String {
        if count == 0 {
            return String::new();
        }
        let (start, end) = self.span(self.cursor.saturating_sub(count), self.cursor);
        let deleted = char_slice(&self.text, start, end);
        let n = self.len_chars();
        let text = format!("{}{}", char_slice(&self.text, 0, start), char_slice(&self.text, end, n));
        self.restore_document(&text, start);
        deleted
    }

    pub fn delete(&mut self, count: usize) -> String {
        if count == 0 {
            return String::new();
        }
        let end0 = (self.cursor + count).min(self.len_chars());
        let (start, end) = self.span(self.cursor, end0);
        let deleted = char_slice(&self.text, start, end);
        let n = self.len_chars();
        let text = format!("{}{}", char_slice(&self.text, 0, start), char_slice(&self.text, end, n));
        self.restore_document(&text, start);
        deleted
    }
}

/// Prompt-toolkit `InputMode` (vi editing): insert, navigation (normal),
/// replace and replace-single.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ViMode {
    Insert,
    Navigation,
    Replace,
    ReplaceSingle,
}

/// One key press as the vi layer sees it (the TUI maps crossterm events;
/// keys the vi layer does not own come back as `ViOutcome::Fallthrough`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ViKey {
    Char(char),
    CtrlChar(char),
    Esc,
    Enter,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    Insert,
}

/// What applying a vi key did. History motions are reported back because
/// the buffer history lives in the TUI (prompt_toolkit's `auto_up` /
/// `auto_down` / `go_to_history`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ViOutcome {
    Consumed,
    Fallthrough,
    HistoryUp { count: usize, to_start: bool },
    HistoryDown { count: usize, to_start: bool },
    HistoryTo(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ViOp {
    Delete,
    Change,
    Yank,
    Indent,
    Unindent,
    Lower,
    Upper,
    SwapCase,
    Rot13,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ObjKind {
    Exclusive,
    Inclusive,
    Linewise,
}

/// A prompt_toolkit `TextObject`: `start`/`end` relative to the cursor
/// (`end` stays 0 for plain motions).
#[derive(Clone, Copy, Debug)]
struct TextObj {
    start: i64,
    end: i64,
    kind: ObjKind,
}

impl TextObj {
    fn new(start: i64) -> Self {
        Self { start, end: 0, kind: ObjKind::Exclusive }
    }
    fn incl(start: i64) -> Self {
        Self { start, end: 0, kind: ObjKind::Inclusive }
    }
    fn linewise(start: i64) -> Self {
        Self { start, end: 0, kind: ObjKind::Linewise }
    }
    fn range(start: i64, end: i64) -> Self {
        Self { start, end, kind: ObjKind::Exclusive }
    }
    fn sorted(&self) -> (i64, i64) {
        if self.start < self.end {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }
    /// `operator_range` absolute [start, end) character indices.
    fn operator_range(&self, doc: &ViDoc) -> (usize, usize) {
        let (mut start, mut end) = self.sorted();
        let cur = doc.cur as i64;
        if self.kind == ObjKind::Exclusive
            && doc.col_of((end + cur).clamp(0, doc.len() as i64) as usize) == 0
        {
            end -= 1;
        }
        if self.kind == ObjKind::Inclusive {
            end += 1;
        }
        if self.kind == ObjKind::Linewise {
            let s_abs = (start + cur).clamp(0, doc.len() as i64) as usize;
            let e_abs = (end + cur).clamp(0, doc.len() as i64) as usize;
            start = doc.line_start(doc.row_of(s_abs)) as i64 - cur;
            end = doc.line_end(doc.row_of(e_abs)) as i64 - cur;
        }
        let s = (start + cur).clamp(0, doc.len() as i64) as usize;
        let e = (end + cur).clamp(0, doc.len() as i64) as usize;
        (s.min(e), s.max(e))
    }
}

/// Character-indexed view of the buffer for vi motions (the Rust mirror of
/// prompt_toolkit's `Document` relative-position helpers).
struct ViDoc<'a> {
    t: &'a [char],
    cur: usize,
}

impl<'a> ViDoc<'a> {
    fn len(&self) -> usize {
        self.t.len()
    }
    fn row_of(&self, pos: usize) -> usize {
        self.t[..pos.min(self.len())].iter().filter(|&&c| c == '\n').count()
    }
    fn col_of(&self, pos: usize) -> usize {
        pos.min(self.len()) - self.line_start(self.row_of(pos))
    }
    fn line_start(&self, row: usize) -> usize {
        let mut r = 0;
        for (i, &c) in self.t.iter().enumerate() {
            if r == row {
                return i;
            }
            if c == '\n' {
                r += 1;
                if r == row {
                    return i + 1;
                }
            }
        }
        // Past the last line: the document end (or the last line's start
        // when row counts the non-existent line after a trailing newline).
        if row == self.line_count() - 1 {
            match self.t.iter().rposition(|&c| c == '\n') {
                Some(p) => p + 1,
                None => 0,
            }
        } else {
            self.len()
        }
    }
    fn line_end(&self, row: usize) -> usize {
        let start = self.line_start(row);
        match self.t[start..].iter().position(|&c| c == '\n') {
            Some(off) => start + off,
            None => self.len(),
        }
    }
    fn line_count(&self) -> usize {
        1 + self.t.iter().filter(|&&c| c == '\n').count()
    }
    fn translate(&self, row: usize, col: usize) -> usize {
        let row = row.min(self.line_count() - 1);
        (self.line_start(row) + col).min(self.line_end(row))
    }
    fn line_bounds(&self, row: usize) -> (usize, usize) {
        (self.line_start(row), self.line_end(row))
    }
    fn cur_line(&self) -> (usize, usize) {
        self.line_bounds(self.row_of(self.cur))
    }
    fn left_rel(&self, count: usize) -> i64 {
        -(self.col_of(self.cur).min(count) as i64)
    }
    fn right_rel(&self, count: usize) -> i64 {
        let (_, e) = self.cur_line();
        ((e - self.cur).min(count)) as i64
    }
    fn up_rel(&self, count: usize) -> i64 {
        let row = self.row_of(self.cur);
        self.translate(row.saturating_sub(count), self.col_of(self.cur)) as i64 - self.cur as i64
    }
    fn down_rel(&self, count: usize) -> i64 {
        let row = self.row_of(self.cur);
        self.translate(row + count, self.col_of(self.cur)) as i64 - self.cur as i64
    }
    fn start_of_line_rel(&self, after_ws: bool) -> i64 {
        let (s, e) = self.cur_line();
        if after_ws {
            let mut p = s;
            while p < e && self.t[p].is_whitespace() {
                p += 1;
            }
            p as i64 - self.cur as i64
        } else {
            s as i64 - self.cur as i64
        }
    }
    fn end_of_line_rel(&self) -> i64 {
        (self.cur_line().1 - self.cur) as i64
    }
    fn last_non_blank_rel(&self) -> i64 {
        let (s, e) = self.cur_line();
        let mut end = e;
        while end > s && self.t[end - 1].is_whitespace() {
            end -= 1;
        }
        (end as i64 - 1).max(s as i64) - self.cur as i64
    }
}

fn vi_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Word tokens in `s`: (start, end) char-relative spans (prompt_toolkit's
/// `_FIND_WORD_RE` / `_FIND_BIG_WORD_RE`).
fn vi_tokens(s: &[char], big: bool) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        let class = |x: char| -> u8 {
            if big {
                0
            } else if vi_word_char(x) {
                1
            } else {
                2
            }
        };
        let cl = class(c);
        let start = i;
        while i < s.len() && !s[i].is_whitespace() && class(s[i]) == cl {
            i += 1;
        }
        out.push((start, i));
    }
    out
}

fn vi_find_next_word_beginning(doc: &ViDoc, count: usize, big: bool) -> Option<i64> {
    let mut count = count as i64;
    for (i, m) in vi_tokens(&doc.t[doc.cur..], big).iter().enumerate() {
        if i == 0 && m.0 == 0 {
            count += 1;
        }
        if i as i64 + 1 == count {
            return Some(m.0 as i64);
        }
    }
    None
}

fn vi_find_next_word_ending(doc: &ViDoc, count: usize, big: bool) -> Option<i64> {
    if doc.cur >= doc.len() {
        return None;
    }
    for (i, m) in vi_tokens(&doc.t[doc.cur + 1..], big).iter().enumerate() {
        if i + 1 == count {
            return Some(m.1 as i64 + 1);
        }
    }
    None
}

fn vi_find_start_of_previous_word(doc: &ViDoc, count: usize, big: bool) -> Option<i64> {
    let rev: Vec<char> = doc.t[..doc.cur].iter().rev().copied().collect();
    for (i, m) in vi_tokens(&rev, big).iter().enumerate() {
        if i + 1 == count {
            return Some(-(m.1 as i64));
        }
    }
    None
}

fn vi_find_previous_word_ending(doc: &ViDoc, count: usize, big: bool) -> Option<i64> {
    let mut count = count as i64;
    let mut text: Vec<char> = Vec::new();
    if doc.cur < doc.len() {
        text.push(doc.t[doc.cur]);
    }
    text.extend(doc.t[..doc.cur].iter().rev());
    for (i, m) in vi_tokens(&text, big).iter().enumerate() {
        if i == 0 && m.0 == 0 {
            count += 1;
        }
        if i as i64 + 1 == count {
            return Some(-(m.0 as i64) + 1);
        }
    }
    None
}

/// `find_boundaries_of_current_word` relative (start, end) within the line.
fn vi_word_boundaries(doc: &ViDoc, big: bool, trailing_ws: bool) -> (i64, i64) {
    let (ls, le) = doc.cur_line();
    let before: Vec<char> = doc.t[ls..doc.cur].iter().rev().copied().collect();
    let bt = vi_tokens(&before, big);
    let start_rel = if bt.first().map(|m| m.0) == Some(0) {
        -(bt[0].1 as i64)
    } else {
        0
    };
    let after = &doc.t[doc.cur..le];
    let at = vi_tokens(after, big);
    let mut end_rel = if at.first().map(|m| m.0) == Some(0) {
        at[0].1 as i64
    } else {
        0
    };
    if trailing_ws && end_rel > 0 {
        let mut e = end_rel as usize;
        while (e as usize) < after.len() && after[e].is_whitespace() {
            e += 1;
        }
        end_rel = e as i64;
    }
    let mut start_rel = start_rel;
    if !big
        && start_rel != 0
        && end_rel != 0
        && doc.cur > 0
        && doc.cur < doc.len()
        && vi_word_char(doc.t[doc.cur - 1]) != vi_word_char(doc.t[doc.cur])
    {
        start_rel = 0;
    }
    (start_rel, end_rel)
}

fn vi_blank_line(doc: &ViDoc, row: usize) -> bool {
    let (s, e) = doc.line_bounds(row);
    doc.t[s..e].iter().all(|c| c.is_whitespace())
}

fn vi_find_prev_matching(doc: &ViDoc, count: usize) -> Option<i64> {
    let row = doc.row_of(doc.cur);
    let mut result: Option<i64> = None;
    let mut count = count as i64;
    for (idx, r) in (0..row).rev().enumerate() {
        if vi_blank_line(doc, r) {
            result = Some(-(1 + idx as i64));
            count -= 1;
        }
        if count == 0 {
            break;
        }
    }
    result
}

fn vi_find_next_matching(doc: &ViDoc, count: usize) -> Option<i64> {
    let row = doc.row_of(doc.cur);
    let mut result: Option<i64> = None;
    let mut count = count as i64;
    for (idx, r) in (row + 1..doc.line_count()).enumerate() {
        if vi_blank_line(doc, r) {
            result = Some(1 + idx as i64);
            count -= 1;
        }
        if count == 0 {
            break;
        }
    }
    result
}

fn vi_start_of_paragraph(doc: &ViDoc, count: usize, before: bool) -> i64 {
    match vi_find_prev_matching(doc, count) {
        Some(line_index) => {
            let add = if before { 0 } else { 1 };
            // get_cursor_up_position(count=-line_index) + add, capped at 0.
            let up = doc.up_rel((-line_index) as usize);
            (up + add).min(0)
        }
        None => -(doc.cur as i64),
    }
}

fn vi_end_of_paragraph(doc: &ViDoc, count: usize, after: bool) -> i64 {
    match vi_find_next_matching(doc, count) {
        Some(line_index) => {
            let add = if after { 0 } else { 1 };
            (doc.down_rel(line_index as usize) - add).max(0)
        }
        None => (doc.len() - doc.cur) as i64,
    }
}

/// Enclosing bracket scan (prompt_toolkit `find_enclosing_bracket_right`
/// returns a relative index; `left` likewise).
fn vi_enclosing_right(doc: &ViDoc, left: char, right: char) -> Option<i64> {
    if doc.cur < doc.len() && doc.t[doc.cur] == right {
        return Some(0);
    }
    let mut stack = 1i64;
    for i in doc.cur + 1..doc.len() {
        if doc.t[i] == left {
            stack += 1;
        } else if doc.t[i] == right {
            stack -= 1;
        }
        if stack == 0 {
            return Some(i as i64 - doc.cur as i64);
        }
    }
    None
}

fn vi_enclosing_left(doc: &ViDoc, left: char, right: char) -> Option<i64> {
    if doc.cur < doc.len() && doc.t[doc.cur] == left {
        return Some(0);
    }
    let mut stack = 1i64;
    let mut i = doc.cur;
    while i > 0 {
        i -= 1;
        if doc.t[i] == right {
            stack += 1;
        } else if doc.t[i] == left {
            stack -= 1;
        }
        if stack == 0 {
            return Some(i as i64 - doc.cur as i64);
        }
    }
    None
}

fn vi_matching_bracket(doc: &ViDoc) -> i64 {
    if doc.cur >= doc.len() {
        return 0;
    }
    let c = doc.t[doc.cur];
    for (a, b) in [('(', ')'), ('[', ']'), ('{', '}'), ('<', '>')] {
        if c == a {
            return vi_enclosing_right(doc, a, b).unwrap_or(0);
        }
        if c == b {
            return vi_enclosing_left(doc, a, b).unwrap_or(0);
        }
    }
    0
}

fn vi_find_in_line_forward(doc: &ViDoc, ch: char, count: usize) -> Option<i64> {
    let (_, le) = doc.cur_line();
    let mut seen = 0;
    for i in doc.cur + 1..le.min(doc.len()) {
        if doc.t[i] == ch {
            seen += 1;
            if seen == count {
                return Some(i as i64 - doc.cur as i64);
            }
        }
    }
    None
}

fn vi_find_in_line_backward(doc: &ViDoc, ch: char, count: usize) -> Option<i64> {
    let (ls, _) = doc.cur_line();
    let mut seen = 0;
    let mut i = doc.cur;
    while i > ls {
        i -= 1;
        if doc.t[i] == ch {
            seen += 1;
            if seen == count {
                return Some(i as i64 - doc.cur as i64);
            }
        }
    }
    None
}

fn vi_transform_text(kind: ViOp, text: &str) -> String {
    match kind {
        ViOp::Lower => text.to_lowercase(),
        ViOp::Upper => text.to_uppercase(),
        ViOp::SwapCase => text
            .chars()
            .map(|c| {
                if c.is_lowercase() {
                    c.to_uppercase().collect::<String>()
                } else if c.is_uppercase() {
                    c.to_lowercase().collect::<String>()
                } else {
                    c.to_string()
                }
            })
            .collect(),
        ViOp::Rot13 => text
            .chars()
            .map(|c| match c {
                'a'..='m' | 'A'..='M' => ((c as u8) + 13) as char,
                'n'..='z' | 'N'..='Z' => ((c as u8) - 13) as char,
                _ => c,
            })
            .collect(),
        _ => text.to_string(),
    }
}

/// The vi editing state over an [`InputBuffer`] (prompt_toolkit's
/// `ViState` + `load_vi_bindings`, minus digraphs/macros/search, whose
/// prompt_toolkit surfaces this TUI does not have; deviations are noted in
/// `PARITY.md`). Cursor positions are character indices.
#[derive(Clone, Debug)]
pub struct ViState {
    pub mode: ViMode,
    pub clipboard: ClipboardData,
    pub named_registers: HashMap<char, ClipboardData>,
    last_find: Option<(char, bool)>,
    selection: Option<(usize, SelectionKind)>,
    operator: Option<ViOp>,
    operator_count: Option<usize>,
    count: Option<usize>,
    register: Option<char>,
    waiting_register: bool,
    waiting_prefix: Option<char>,
    waiting_find: Option<char>,
    pending_g: bool,
    pending_g_transform: Option<ViOp>,
    pending_z: bool,
    pending_macro: bool,
    preferred_col: Option<usize>,
    undo_stack: Vec<(String, usize)>,
    just_undid: bool,
}

impl Default for ViState {
    fn default() -> Self {
        Self::new()
    }
}

impl ViState {
    pub fn new() -> Self {
        Self {
            mode: ViMode::Insert,
            clipboard: ClipboardData { text: String::new(), kind: SelectionKind::Chars },
            named_registers: HashMap::new(),
            last_find: None,
            selection: None,
            operator: None,
            operator_count: None,
            count: None,
            register: None,
            waiting_register: false,
            waiting_prefix: None,
            waiting_find: None,
            pending_g: false,
            pending_g_transform: None,
            pending_z: false,
            pending_macro: false,
            preferred_col: None,
            undo_stack: Vec::new(),
            just_undid: false,
        }
    }

    /// Upstream `set_vim`: back to insert mode, pending operator dropped.
    pub fn reset_mode(&mut self) {
        self.mode = ViMode::Insert;
        self.clear_pending();
        self.selection = None;
    }

    fn clear_pending(&mut self) {
        self.operator = None;
        self.operator_count = None;
        self.count = None;
        self.register = None;
        self.waiting_register = false;
        self.waiting_prefix = None;
        self.waiting_find = None;
        self.pending_g = false;
        self.pending_g_transform = None;
        self.pending_z = false;
        self.pending_macro = false;
    }

    pub fn push_undo(&mut self, doc: (String, usize)) {
        if self.undo_stack.last() != Some(&doc) {
            self.undo_stack.push(doc);
            if self.undo_stack.len() > 1000 {
                self.undo_stack.remove(0);
            }
        }
    }

    pub fn clear_undo(&mut self) {
        self.undo_stack.clear();
    }

    pub fn just_undid(&self) -> bool {
        self.just_undid
    }

    fn total_count(&self) -> usize {
        match (self.operator_count, self.count) {
            (Some(a), Some(b)) => a.saturating_mul(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => 1,
        }
    }

    fn count_given(&self) -> bool {
        self.operator_count.is_some() || self.count.is_some()
    }

    fn append_digit(&mut self, d: usize) {
        let cur = self.count.unwrap_or(0);
        self.count = Some(cur.saturating_mul(10).saturating_add(d).min(1_000_000));
    }

    fn set_clipboard(&mut self, data: ClipboardData) {
        // prompt_toolkit only stores a register/clipboard when text was cut.
        match self.register.take() {
            Some(name) if data.text.is_empty() == false => {
                self.named_registers.insert(name, data);
            }
            Some(_) => {}
            None => {
                if !data.text.is_empty() {
                    self.clipboard = data;
                }
            }
        }
    }

    /// Apply one key. Returns `Fallthrough` for keys the TUI's emacs-style
    /// bindings own in this mode (FreeHand's own key bindings stay bound
    /// in every vi mode upstream, e.g. Ctrl-F, Ctrl-V, Ctrl-O).
    pub fn apply_key(&mut self, buf: &mut InputBuffer, key: ViKey) -> ViOutcome {
        self.just_undid = false;
        let outcome = self.apply_inner(buf, key);
        if outcome == ViOutcome::Consumed {
            // prompt_toolkit `_fix_vi_cursor_position`: in navigation the
            // cursor never sits after the last char of a line.
            if self.mode == ViMode::Navigation
                && self.selection.is_none()
                && self.operator.is_none()
            {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let (ls, le) = doc.cur_line();
                if buf.cursor >= le && le > ls {
                    buf.cursor -= 1;
                }
            }
            let vertical = matches!(
                key,
                ViKey::Up | ViKey::Down | ViKey::Char('j' | 'k' | '+' | '-')
            );
            if !vertical {
                self.preferred_col = None;
            }
        }
        outcome
    }

    fn apply_inner(&mut self, buf: &mut InputBuffer, key: ViKey) -> ViOutcome {
        match self.mode {
            ViMode::Insert => match key {
                ViKey::Esc | ViKey::Insert => {
                    if key == ViKey::Esc {
                        let chars: Vec<char> = buf.text.chars().collect();
                        let doc = ViDoc { t: &chars, cur: buf.cursor };
                        if doc.col_of(buf.cursor) > 0 {
                            buf.cursor -= 1;
                        }
                    }
                    self.mode = ViMode::Navigation;
                    self.clear_pending();
                    ViOutcome::Consumed
                }
                ViKey::CtrlChar('t') => {
                    // prompt_toolkit insert-mode Ctrl-T indents the line.
                    let chars: Vec<char> = buf.text.chars().collect();
                    let doc = ViDoc { t: &chars, cur: buf.cursor };
                    let (ls, _) = doc.cur_line();
                    Self::restore_range(buf, ls, ls, "    ", ls + 4);
                    ViOutcome::Consumed
                }
                _ => ViOutcome::Fallthrough,
            },
            ViMode::Replace => match key {
                ViKey::Esc => {
                    let chars: Vec<char> = buf.text.chars().collect();
                    let doc = ViDoc { t: &chars, cur: buf.cursor };
                    if doc.col_of(buf.cursor) > 0 {
                        buf.cursor -= 1;
                    }
                    self.mode = ViMode::Navigation;
                    self.clear_pending();
                    ViOutcome::Consumed
                }
                ViKey::Insert => {
                    self.mode = ViMode::Navigation;
                    self.clear_pending();
                    ViOutcome::Consumed
                }
                ViKey::Char(c) => {
                    let mut b = [0u8; 4];
                    buf.insert_text_overwrite(c.encode_utf8(&mut b), true);
                    ViOutcome::Consumed
                }
                _ => ViOutcome::Fallthrough,
            },
            ViMode::ReplaceSingle => match key {
                ViKey::Esc | ViKey::Insert => {
                    self.mode = ViMode::Navigation;
                    self.clear_pending();
                    ViOutcome::Consumed
                }
                ViKey::Char(c) => {
                    let mut b = [0u8; 4];
                    buf.insert_text_overwrite(c.encode_utf8(&mut b), true);
                    buf.cursor = buf.cursor.saturating_sub(1);
                    self.mode = ViMode::Navigation;
                    ViOutcome::Consumed
                }
                _ => ViOutcome::Fallthrough,
            },
            ViMode::Navigation => self.apply_navigation(buf, key),
        }
    }

    /// Splice `[start, end)` of the buffer for `[replacement]`, cursor set.
    fn restore_range(buf: &mut InputBuffer, start: usize, end: usize, replacement: &str, cursor: usize) {
        let chars: Vec<char> = buf.text.chars().collect();
        let mut out: String = chars[..start.min(chars.len())].iter().collect();
        out.push_str(replacement);
        out.push_str(&chars[end.min(chars.len())..].iter().collect::<String>());
        buf.restore_document(&out, cursor);
    }

    fn cursor_to(&self, buf: &mut InputBuffer, pos: i64) {
        let n = buf.len_chars();
        buf.cursor = pos.clamp(0, n.max(0) as i64) as usize;
    }

    fn apply_navigation(&mut self, buf: &mut InputBuffer, key: ViKey) -> ViOutcome {
        // A register name follows `"` (prompt_toolkit `'"', Keys.Any, op`).
        if self.waiting_register {
            self.waiting_register = false;
            if let ViKey::Char(c) = key {
                if c.is_ascii_lowercase() || c.is_ascii_digit() {
                    self.register = Some(c);
                }
                self.preferred_col = None;
                return ViOutcome::Consumed;
            }
            self.register = None;
            // Not a char: cancellation, then process the key normally.
        }
        // `z` screen commands and macro recording are display / not
        // ported surfaces; the keys are consumed like prompt_toolkit's.
        if self.pending_z || self.pending_macro {
            self.pending_z = false;
            self.pending_macro = false;
            self.preferred_col = None;
            return ViOutcome::Consumed;
        }
        if key == ViKey::Esc {
            if self.selection.is_some()
                || self.operator.is_some()
                || self.pending_g
                || self.pending_g_transform.is_some()
                || self.waiting_find.is_some()
                || self.waiting_prefix.is_some()
            {
                self.selection = None;
                self.clear_pending();
                self.preferred_col = None;
                return ViOutcome::Consumed;
            }
            // Nothing pending: FreeHand's Esc (stop / Esc-Esc) owns it.
            self.count = None;
            self.register = None;
            return ViOutcome::Fallthrough;
        }
        // g-transform third key: `guu` linewise, else `gu<motion>`.
        if let Some(kind) = self.pending_g_transform.take() {
            let same = match (kind, key) {
                (ViOp::Lower, ViKey::Char('u'))
                | (ViOp::Upper, ViKey::Char('U'))
                | (ViOp::SwapCase, ViKey::Char('~')) => true,
                _ => false,
            };
            if same {
                self.transform_current_line(buf, kind);
                self.clear_pending();
                self.preferred_col = None;
                return ViOutcome::Consumed;
            }
            if self.selection.is_some() {
                // `gu` on a selection transforms it immediately.
                self.transform_selection(buf, kind);
                self.selection = None;
                self.clear_pending();
                self.preferred_col = None;
                return ViOutcome::Consumed;
            }
            self.operator = Some(kind);
            self.operator_count = self.count.take();
            // Fall through and process this key as motion/operator input.
            return self.apply_navigation_continue(buf, key);
        }
        if self.pending_g {
            return self.apply_pending_g(buf, key);
        }
        self.apply_navigation_continue(buf, key)
    }

    fn apply_navigation_continue(&mut self, buf: &mut InputBuffer, key: ViKey) -> ViOutcome {
        // Waiting for a find character (`f`/`F`/`t`/`T`).
        if let Some(find_kind) = self.waiting_find.take() {
            return match key {
                ViKey::Char(c) => {
                    let total = self.total_count();
                    let obj = self.find_object(buf, find_kind, c, total);
                    self.last_find = Some((c, find_kind == 'F' || find_kind == 'T'));
                    self.execute_motion_or_operator(buf, obj);
                    self.count = None;
                    ViOutcome::Consumed
                }
                _ => {
                    self.clear_pending();
                    ViOutcome::Consumed
                }
            };
        }
        // Waiting for an inner/outer text object (`iw`, `a"`, ...).
        if let Some(prefix) = self.waiting_prefix {
            match key {
                ViKey::Char(c) if c.is_ascii_digit() && c != '0' => {
                    self.append_digit((c as usize) - ('0' as usize));
                    return ViOutcome::Consumed;
                }
                ViKey::Char('0') if self.count.is_some() => {
                    self.append_digit(0);
                    return ViOutcome::Consumed;
                }
                ViKey::Char(c) => {
                    self.waiting_prefix = None;
                    let total = self.total_count();
                    match self.text_object(buf, prefix, c, total) {
                        Some(obj) => {
                            if self.selection.is_some() && self.operator.is_none() {
                                self.selection_motion_range(buf, obj);
                            } else {
                                self.execute_motion_or_operator(buf, obj);
                            }
                        }
                        None => self.clear_pending(),
                    }
                    self.count = None;
                    self.preferred_col = None;
                    return ViOutcome::Consumed;
                }
                _ => {
                    self.clear_pending();
                    return ViOutcome::Consumed;
                }
            }
        }
        // Counts: 1-9 always, 0 only once a count has started.
        if let ViKey::Char(c) = key {
            if ('1'..='9').contains(&c) {
                self.append_digit(((c as u8) - b'0') as usize);
                return ViOutcome::Consumed;
            }
            if c == '0' && self.count.is_some() {
                self.append_digit(0);
                return ViOutcome::Consumed;
            }
        }
        // Ctrl-N / Ctrl-P: auto_down / auto_up in navigation (not while an
        // operator waits or a selection is active).
        if let ViKey::CtrlChar(c) = key {
            if (c == 'n' || c == 'p')
                && self.operator.is_none()
                && self.selection.is_none()
            {
                let total = self.total_count();
                self.count = None;
                return if c == 'n' {
                    self.auto_down(buf, total, false)
                } else {
                    self.auto_up(buf, total, false)
                };
            }
            return ViOutcome::Fallthrough;
        }
        match key {
            ViKey::Char('0') => {
                // Hard start of line as a motion (no count started).
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let obj = TextObj::new(doc.start_of_line_rel(false));
                self.execute_motion_or_operator(buf, obj);
                ViOutcome::Consumed
            }
            ViKey::Char('"') if self.operator.is_none() => {
                self.waiting_register = true;
                ViOutcome::Consumed
            }
            ViKey::Up if self.operator.is_none() && self.selection.is_none() => {
                let total = self.total_count();
                self.count = None;
                self.auto_up(buf, total, false)
            }
            ViKey::Down if self.operator.is_none() && self.selection.is_none() => {
                let total = self.total_count();
                self.count = None;
                self.auto_down(buf, total, false)
            }
            ViKey::Enter | ViKey::Home | ViKey::End => ViOutcome::Fallthrough,
            ViKey::Insert => {
                self.mode = ViMode::Insert;
                self.clear_pending();
                ViOutcome::Consumed
            }
            ViKey::Delete if self.operator.is_none() && self.selection.is_none() => {
                // Unbound in navigation upstream.
                ViOutcome::Consumed
            }
            _ => {
                if self.selection.is_some() && self.operator.is_none() {
                    self.selection_key(buf, key)
                } else if self.operator.is_some() {
                    self.operator_key(buf, key)
                } else {
                    self.navigation_key(buf, key)
                }
            }
        }
    }

    fn auto_up(&mut self, buf: &mut InputBuffer, count: usize, to_start: bool) -> ViOutcome {
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        if doc.row_of(buf.cursor) > 0 {
            self.move_vertical(buf, count, true);
            ViOutcome::Consumed
        } else {
            ViOutcome::HistoryUp { count, to_start }
        }
    }

    fn auto_down(&mut self, buf: &mut InputBuffer, count: usize, to_start: bool) -> ViOutcome {
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        if doc.row_of(buf.cursor) < doc.line_count() - 1 {
            self.move_vertical(buf, count, false);
            ViOutcome::Consumed
        } else {
            ViOutcome::HistoryDown { count, to_start }
        }
    }

    fn move_vertical(&mut self, buf: &mut InputBuffer, count: usize, up: bool) {
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        let row = doc.row_of(buf.cursor);
        let col = self.preferred_col.unwrap_or_else(|| doc.col_of(buf.cursor));
        if self.preferred_col.is_none() {
            self.preferred_col = Some(doc.col_of(buf.cursor));
        }
        let target = if up {
            row.saturating_sub(count)
        } else {
            (row + count).min(doc.line_count() - 1)
        };
        buf.cursor = doc.translate(target, col);
    }

    /// A plain-text-object motion (`f`/`F`/`t`/`T`).
    fn find_object(&self, buf: &InputBuffer, kind: char, ch: char, count: usize) -> TextObj {
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        match kind {
            'f' => match vi_find_in_line_forward(&doc, ch, count) {
                Some(m) => TextObj::incl(m),
                None => TextObj::new(0),
            },
            't' => match vi_find_in_line_forward(&doc, ch, count) {
                Some(m) => TextObj::incl(m - 1),
                None => TextObj::new(0),
            },
            'F' => match vi_find_in_line_backward(&doc, ch, count) {
                Some(m) => TextObj::new(m),
                None => TextObj::new(0),
            },
            'T' => match vi_find_in_line_backward(&doc, ch, count) {
                Some(m) => TextObj::new(m + 1),
                None => TextObj::new(0),
            },
            _ => TextObj::new(0),
        }
    }

    fn repeat_find_object(&self, buf: &InputBuffer, reverse: bool, count: usize) -> TextObj {
        let Some((ch, backwards)) = self.last_find else {
            return TextObj::new(0);
        };
        let backwards = backwards ^ reverse;
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        if backwards {
            match vi_find_in_line_backward(&doc, ch, count) {
                Some(m) => TextObj::new(m),
                None => TextObj::new(0),
            }
        } else {
            match vi_find_in_line_forward(&doc, ch, count) {
                Some(m) => TextObj::incl(m),
                None => TextObj::new(0),
            }
        }
    }

    /// Inner/outer text objects (`iw`, `a"`, `di(`, ...).
    fn text_object(&self, buf: &InputBuffer, prefix: char, c: char, count: usize) -> Option<TextObj> {
        let inner = prefix == 'i';
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        match c {
            'w' => {
                let (s, e) = vi_word_boundaries(&doc, false, !inner);
                Some(TextObj::range(s, e))
            }
            'W' => {
                let (s, e) = vi_word_boundaries(&doc, true, !inner);
                Some(TextObj::range(s, e))
            }
            'p' if !inner => Some(TextObj::range(
                vi_start_of_paragraph(&doc, 1, false),
                vi_end_of_paragraph(&doc, count, false),
            )),
            '"' | '\'' | '`' => {
                let start = vi_find_backwards_char(&doc, c, count);
                let end = vi_find_forward_char(&doc, c, count);
                match (start, end) {
                    (Some(s), Some(e)) => {
                        let off = if inner { 0 } else { 1 };
                        Some(TextObj::range(s + 1 - off, e + off))
                    }
                    _ => Some(TextObj::range(0, 0)),
                }
            }
            '[' | '<' | '{' | '(' | ']' | '>' | '}' | ')' => {
                let (l, r) = match c {
                    '[' | ']' => ('[', ']'),
                    '<' | '>' => ('<', '>'),
                    '{' | '}' => ('{', '}'),
                    _ => ('(', ')'),
                };
                let start = vi_enclosing_left(&doc, l, r);
                let end = vi_enclosing_right(&doc, l, r);
                match (start, end) {
                    (Some(s), Some(e)) => {
                        let off = if inner { 0 } else { 1 };
                        Some(TextObj::range(s + 1 - off, e + off))
                    }
                    _ => Some(TextObj::range(0, 0)),
                }
            }
            'b' => self.text_object(buf, prefix, '(', count),
            'B' => self.text_object(buf, prefix, '{', count),
            _ => None,
        }
    }

    /// Single-char motions as text objects; `None` when `c` is no motion.
    fn motion_object(&self, buf: &InputBuffer, c: char, count: usize) -> Option<TextObj> {
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        Some(match c {
            'h' => TextObj::new(doc.left_rel(count)),
            'l' | ' ' => TextObj::new(doc.right_rel(count)),
            'j' => TextObj::linewise(doc.down_rel(count)),
            'k' => TextObj::linewise(doc.up_rel(count)),
            '$' => TextObj::new(doc.end_of_line_rel()),
            '^' => TextObj::new(doc.start_of_line_rel(true)),
            'w' => TextObj::new(
                vi_find_next_word_beginning(&doc, count, false)
                    .unwrap_or((doc.len() - doc.cur) as i64),
            ),
            'W' => TextObj::new(
                vi_find_next_word_beginning(&doc, count, true)
                    .unwrap_or((doc.len() - doc.cur) as i64),
            ),
            'e' => {
                let end = vi_find_next_word_ending(&doc, count, false).unwrap_or(0);
                TextObj::incl(end - 1)
            }
            'E' => {
                let end = vi_find_next_word_ending(&doc, count, true).unwrap_or(0);
                TextObj::incl(end - 1)
            }
            'b' => TextObj::new(vi_find_start_of_previous_word(&doc, count, false).unwrap_or(0)),
            'B' => TextObj::new(vi_find_start_of_previous_word(&doc, count, true).unwrap_or(0)),
            '%' => {
                if self.count_given() && self.operator.is_some() {
                    // With an operator prompt_toolkit's `%` with arg walks
                    // to that percentage line (move-only uses history).
                    let _ = count;
                    TextObj::new(0)
                } else {
                    TextObj::incl(vi_matching_bracket(&doc))
                }
            }
            '{' => TextObj::new(vi_start_of_paragraph(&doc, count, true)),
            '}' => TextObj::new(vi_end_of_paragraph(&doc, count, true)),
            '|' => {
                let target_col = count.saturating_sub(1);
                let cur_col = doc.col_of(doc.cur) as i64;
                TextObj::new(target_col as i64 - cur_col)
            }
            _ => return None,
        })
    }

    /// Run a text object against the pending operator, or move with it.
    fn execute_motion_or_operator(&mut self, buf: &mut InputBuffer, obj: TextObj) {
        if let Some(op) = self.operator {
            self.apply_operator(buf, op, obj);
            self.clear_pending();
        } else if self.selection.is_some() {
            self.selection_motion(buf, obj);
        } else {
            let target = buf.cursor as i64 + obj.start;
            self.cursor_to(buf, target);
        }
    }

    fn selection_motion(&mut self, buf: &mut InputBuffer, obj: TextObj) {
        let target = buf.cursor as i64 + obj.start;
        self.cursor_to(buf, target);
    }

    fn selection_motion_range(&mut self, buf: &mut InputBuffer, obj: TextObj) {
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        let (s, e) = obj.operator_range(&doc);
        let kind = if obj.kind == ObjKind::Linewise {
            SelectionKind::Lines
        } else {
            SelectionKind::Chars
        };
        self.selection = Some((s, kind));
        buf.cursor = (e.saturating_sub(1)).max(s).min(buf.len_chars());
    }

    fn selection_range(&self, buf: &InputBuffer) -> (usize, usize, SelectionKind) {
        let (anchor, kind) = self.selection.unwrap_or((buf.cursor, SelectionKind::Chars));
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        match kind {
            SelectionKind::Chars => {
                let s = anchor.min(buf.cursor);
                let e = (anchor.max(buf.cursor) + 1).min(doc.len());
                (s, e.max(s), kind)
            }
            SelectionKind::Lines => {
                let r1 = doc.row_of(anchor.min(buf.cursor));
                let r2 = doc.row_of(anchor.max(buf.cursor));
                (doc.line_start(r1), doc.line_end(r2), kind)
            }
        }
    }

    fn apply_operator(&mut self, buf: &mut InputBuffer, op: ViOp, obj: TextObj) {
        match op {
            ViOp::Indent | ViOp::Unindent => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let (s, e) = obj.operator_range(&doc);
                let from_row = doc.row_of(s);
                let to_row = doc.row_of(e);
                let count = self.total_count();
                if op == ViOp::Indent {
                    self.indent_lines(buf, from_row, to_row, count);
                } else {
                    self.unindent_lines(buf, from_row, to_row, count);
                }
            }
            ViOp::Lower | ViOp::Upper | ViOp::SwapCase | ViOp::Rot13 => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let (s, e) = obj.operator_range(&doc);
                if s < e {
                    let text: String = chars[s..e].iter().collect();
                    let transformed = vi_transform_text(op, &text);
                    let delta = if obj.end != 0 { obj.end } else { obj.start };
                    let new_cursor = (buf.cursor as i64 + delta).clamp(0, i64::MAX) as usize;
                    Self::restore_range(buf, s, e, &transformed, new_cursor);
                }
            }
            _ => {
                // Delete / Change / Yank over the operator range.
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let (s, e) = obj.operator_range(&doc);
                self.cut_range(buf, s, e, obj.kind == ObjKind::Linewise, op);
            }
        }
    }

    /// Cut (or yank) `[s, e)` — upstream's `TextObject.cut` through
    /// `InputBuffer.copy_selection`, which widens ranges cutting a token.
    /// `e` for linewise is the end of the last line (no newline).
    fn cut_range(&mut self, buf: &mut InputBuffer, s: usize, e: usize, linewise: bool, op: ViOp) {
        let yank_only = op == ViOp::Yank;
        if linewise {
            let chars: Vec<char> = buf.text.chars().collect();
            let text: String = chars[s..e.min(chars.len())].iter().collect();
            let data = ClipboardData { text, kind: SelectionKind::Lines };
            self.set_clipboard(data);
            if !yank_only {
                let n = chars.len();
                let mut cs = s;
                let mut ce = e.min(n);
                if ce < n && chars[ce] == '\n' {
                    ce += 1;
                } else if ce >= n && cs > 0 && chars[cs - 1] == '\n' {
                    cs -= 1;
                }
                let mut out: String = chars[..cs].iter().collect();
                out.push_str(&chars[ce..].iter().collect::<String>());
                buf.restore_document(&out, buf.cursor.min(out.chars().count()));
                buf.cursor = cs;
            }
        } else {
            let data = buf.copy_selection(&[(s, e)], SelectionKind::Chars, !yank_only);
            self.set_clipboard(data);
        }
        if op == ViOp::Change {
            self.mode = ViMode::Insert;
        }
        self.selection = None;
    }

    fn indent_lines(&mut self, buf: &mut InputBuffer, from_row: usize, to_row: usize, count: usize) {
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        let pad = "    ".repeat(count.max(1));
        let cur_row = doc.row_of(buf.cursor);
        let mut out = String::new();
        for row in 0..doc.line_count() {
            let (s, e) = doc.line_bounds(row);
            if (from_row..=to_row).contains(&row) {
                out.push_str(&pad);
            }
            out.push_str(&chars[s..e].iter().collect::<String>());
            if e < chars.len() {
                out.push('\n');
            }
        }
        let new_cursor = if (from_row..=to_row).contains(&cur_row) {
            buf.cursor + pad.chars().count()
        } else {
            buf.cursor
        };
        buf.restore_document(&out, new_cursor);
    }

    fn unindent_lines(&mut self, buf: &mut InputBuffer, from_row: usize, to_row: usize, count: usize) {
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        let pad: Vec<char> = "    ".repeat(count.max(1)).chars().collect();
        let cur_row = doc.row_of(buf.cursor);
        let mut removed_on_cursor = 0usize;
        let mut out = String::new();
        for row in 0..doc.line_count() {
            let (s, e) = doc.line_bounds(row);
            let line = &chars[s..e];
            if (from_row..=to_row).contains(&row) {
                let strip = if line.len() >= pad.len() && line[..pad.len()] == pad[..] {
                    pad.len()
                } else {
                    line.iter().take_while(|c| c.is_whitespace()).count()
                };
                if row == cur_row {
                    removed_on_cursor = strip;
                }
                out.push_str(&line[strip..].iter().collect::<String>());
            } else {
                out.push_str(&line.iter().collect::<String>());
            }
            if e < chars.len() {
                out.push('\n');
            }
        }
        let line_start = doc.line_start(cur_row);
        let new_cursor = if (from_row..=to_row).contains(&cur_row) {
            buf.cursor.saturating_sub(removed_on_cursor).max(line_start)
        } else {
            buf.cursor
        };
        buf.restore_document(&out, new_cursor);
    }

    fn transform_current_line(&mut self, buf: &mut InputBuffer, kind: ViOp) {
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        let (s, e) = doc.cur_line();
        let text: String = chars[s..e].iter().collect();
        let transformed = vi_transform_text(kind, &text);
        Self::restore_range(buf, s, e, &transformed, buf.cursor);
    }

    fn transform_selection(&mut self, buf: &mut InputBuffer, kind: ViOp) {
        let (s, e, _) = self.selection_range(buf);
        if s < e {
            let chars: Vec<char> = buf.text.chars().collect();
            let text: String = chars[s..e.min(chars.len())].iter().collect();
            let transformed = vi_transform_text(kind, &text);
            Self::restore_range(buf, s, e, &transformed, s);
        }
    }

    fn delete_current_lines(&mut self, buf: &mut InputBuffer, count: usize) {
        // prompt_toolkit `_delete_line` (dd).
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        let row = doc.row_of(buf.cursor);
        let lc = doc.line_count();
        let lines: Vec<String> = (0..lc)
            .map(|r| {
                let (s, e) = doc.line_bounds(r);
                chars[s..e].iter().collect()
            })
            .collect();
        let before_lines = &lines[..row];
        let deleted = &lines[row..(row + count).min(lc)];
        let after_lines = &lines[(row + count).min(lc)..];
        let mut before = before_lines.join("\n");
        let after = after_lines.join("\n");
        if !before.is_empty() && !after.is_empty() {
            before.push('\n');
        }
        let new_text = format!("{before}{after}");
        let new_cursor = new_text.chars().count() - after.trim_start_matches(' ').chars().count();
        let deleted_text = deleted.join("\n");
        buf.restore_document(&new_text, new_cursor);
        self.set_clipboard(ClipboardData { text: deleted_text, kind: SelectionKind::Lines });
    }

    fn yank_lines(&mut self, buf: &InputBuffer, count: usize) {
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        let row = doc.row_of(buf.cursor);
        let lc = doc.line_count();
        let text = (row..(row + count).min(lc))
            .map(|r| {
                let (s, e) = doc.line_bounds(r);
                chars[s..e].iter().collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let data = ClipboardData { text, kind: SelectionKind::Lines };
        self.set_clipboard(data);
    }

    fn change_current_line(&mut self, buf: &mut InputBuffer) {
        // prompt_toolkit `_change_current_line` (cc / S; arg unimplemented
        // upstream).
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        let (ls, le) = doc.cur_line();
        let line: String = chars[ls..le].iter().collect();
        self.set_clipboard(ClipboardData { text: line, kind: SelectionKind::Lines });
        buf.cursor = (buf.cursor as i64 + doc.start_of_line_rel(true)).max(0) as usize;
        let n = buf.cursor;
        buf.delete(le - n);
        self.mode = ViMode::Insert;
    }

    fn join_lines(&mut self, buf: &mut InputBuffer, count: usize, separator: &str) {
        for _ in 0..count {
            let chars: Vec<char> = buf.text.chars().collect();
            let doc = ViDoc { t: &chars, cur: buf.cursor };
            let row = doc.row_of(buf.cursor);
            if row >= doc.line_count() - 1 {
                break;
            }
            let (_, le) = doc.cur_line();
            // Join: drop the newline, then lstrip(' ') the next line.
            let mut after: String = chars[le + 1..].iter().collect();
            let stripped: String = after.chars().skip_while(|&c| c == ' ').collect();
            after = stripped;
            let mut out: String = chars[..le].iter().collect();
            out.push_str(separator);
            out.push_str(&after);
            let cursor = buf.cursor;
            buf.restore_document(&out, cursor);
        }
    }

    fn apply_pending_g(&mut self, buf: &mut InputBuffer, key: ViKey) -> ViOutcome {
        self.pending_g = false;
        let ViKey::Char(c) = key else {
            self.clear_pending();
            return ViOutcome::Consumed;
        };
        let total = self.total_count();
        let in_selection = self.selection.is_some() && self.operator.is_none();
        match c {
            'g' => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let obj = if self.count_given() || self.operator.is_some() {
                    let row = total.saturating_sub(1).min(doc.line_count() - 1);
                    TextObj::linewise(doc.translate(row, 0) as i64 - buf.cursor as i64)
                } else {
                    TextObj::linewise(-(buf.cursor as i64))
                };
                self.execute_motion_or_operator(buf, obj);
            }
            'e' => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let prev_end = vi_find_previous_word_ending(&doc, total, false).unwrap_or(0);
                self.execute_motion_or_operator(buf, TextObj::incl(prev_end - 1));
            }
            'E' => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let prev_end = vi_find_previous_word_ending(&doc, total, true).unwrap_or(0);
                self.execute_motion_or_operator(buf, TextObj::incl(prev_end - 1));
            }
            '_' => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                self.execute_motion_or_operator(buf, TextObj::incl(doc.last_non_blank_rel()));
            }
            'm' => {
                // prompt_toolkit needs the window width; no-op here.
                self.execute_motion_or_operator(buf, TextObj::new(0));
            }
            'J' if self.operator.is_none() => {
                if in_selection {
                    self.join_selected_lines(buf);
                } else {
                    self.join_lines(buf, total, "");
                }
            }
            'u' | 'U' | '~' | '?' if self.operator.is_none() => {
                let kind = match c {
                    'u' => ViOp::Lower,
                    'U' => ViOp::Upper,
                    '~' => ViOp::SwapCase,
                    _ => ViOp::Rot13,
                };
                self.pending_g_transform = Some(kind);
                return ViOutcome::Consumed;
            }
            _ => {
                self.clear_pending();
                self.preferred_col = None;
                return ViOutcome::Consumed;
            }
        }
        self.count = None;
        self.preferred_col = None;
        ViOutcome::Consumed
    }

    fn join_selected_lines(&mut self, buf: &mut InputBuffer) {
        let (s, e, _) = self.selection_range(buf);
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        let r1 = doc.row_of(s);
        let r2 = doc.row_of(e.saturating_sub(1).max(s));
        let lines: Vec<String> = (r1..=r2)
            .map(|r| {
                let (ls, le) = doc.line_bounds(r);
                chars[ls..le].iter().collect()
            })
            .collect();
        let joined = lines.join(" ");
        let (_, le) = doc.line_bounds(r2);
        Self::restore_range(buf, doc.line_start(r1), le, &joined, doc.line_start(r1));
        self.selection = None;
    }

    /// Keys with an operator pending (waiting for its text object).
    fn operator_key(&mut self, buf: &mut InputBuffer, key: ViKey) -> ViOutcome {
        let total = self.total_count();
        let op = self.operator.unwrap();
        let op_char = match op {
            ViOp::Delete => 'd',
            ViOp::Change => 'c',
            ViOp::Yank => 'y',
            ViOp::Indent => '>',
            ViOp::Unindent => '<',
            _ => '\0',
        };
        match key {
            ViKey::Char(c) if c == op_char && total >= 1 && !matches!(op, ViOp::Indent | ViOp::Unindent) => {
                // dd / cc / yy.
                match op {
                    ViOp::Delete => self.delete_current_lines(buf, total),
                    ViOp::Change => self.change_current_lines_count(buf, total),
                    ViOp::Yank => self.yank_lines(buf, total),
                    _ => {}
                }
                self.clear_pending();
                ViOutcome::Consumed
            }
            ViKey::Char(c) if c == op_char && matches!(op, ViOp::Indent | ViOp::Unindent) => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let row = doc.row_of(buf.cursor);
                if op == ViOp::Indent {
                    self.indent_lines(buf, row, (row + total - 1).min(doc.line_count() - 1), 1);
                } else {
                    self.unindent_lines(buf, row, (row + total - 1).min(doc.line_count() - 1), 1);
                }
                self.clear_pending();
                ViOutcome::Consumed
            }
            ViKey::Char('i') | ViKey::Char('a') => {
                if let ViKey::Char(p) = key {
                    self.waiting_prefix = Some(p);
                }
                ViOutcome::Consumed
            }
            ViKey::Char('g') => {
                self.pending_g = true;
                ViOutcome::Consumed
            }
            ViKey::Char(c @ ('f' | 'F' | 't' | 'T')) => {
                self.waiting_find = Some(c);
                ViOutcome::Consumed
            }
            ViKey::Char('j') => {
                self.apply_operator_motion(buf, 'j', total);
                ViOutcome::Consumed
            }
            ViKey::Char('k') => {
                self.apply_operator_motion(buf, 'k', total);
                ViOutcome::Consumed
            }
            ViKey::Char(';') => {
                let obj = self.repeat_find_object(buf, false, total);
                self.execute_motion_or_operator(buf, obj);
                self.count = None;
                ViOutcome::Consumed
            }
            ViKey::Char(',') => {
                let obj = self.repeat_find_object(buf, true, total);
                self.execute_motion_or_operator(buf, obj);
                self.count = None;
                ViOutcome::Consumed
            }
            ViKey::Char('H') => {
                self.execute_motion_or_operator(buf, TextObj::linewise(-(buf.cursor as i64)));
                self.count = None;
                ViOutcome::Consumed
            }
            ViKey::Char('L') => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let start = doc.translate(doc.line_count() - 1, 0);
                self.execute_motion_or_operator(buf, TextObj::linewise(start as i64 - buf.cursor as i64));
                self.count = None;
                ViOutcome::Consumed
            }
            ViKey::Char('M') => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let start = doc.translate(doc.line_count() / 2, 0);
                self.execute_motion_or_operator(buf, TextObj::linewise(start as i64 - buf.cursor as i64));
                self.count = None;
                ViOutcome::Consumed
            }
            ViKey::Char('G') => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let start = doc.translate(doc.line_count() - 1, 0);
                self.execute_motion_or_operator(buf, TextObj::linewise(start as i64 - buf.cursor as i64));
                self.count = None;
                ViOutcome::Consumed
            }
            ViKey::Char(c) => match self.motion_object(buf, c, total) {
                Some(obj) => {
                    self.execute_motion_or_operator(buf, obj);
                    self.count = None;
                    ViOutcome::Consumed
                }
                None => {
                    self.clear_pending();
                    ViOutcome::Consumed
                }
            },
            ViKey::Left => {
                let obj = self.motion_object(buf, 'h', total).unwrap_or(TextObj::new(0));
                self.execute_motion_or_operator(buf, obj);
                self.count = None;
                ViOutcome::Consumed
            }
            ViKey::Right => {
                let obj = self.motion_object(buf, 'l', total).unwrap_or(TextObj::new(0));
                self.execute_motion_or_operator(buf, obj);
                self.count = None;
                ViOutcome::Consumed
            }
            ViKey::Up => {
                self.apply_operator_motion(buf, 'k', total);
                ViOutcome::Consumed
            }
            ViKey::Down => {
                self.apply_operator_motion(buf, 'j', total);
                ViOutcome::Consumed
            }
            _ => {
                self.clear_pending();
                ViOutcome::Consumed
            }
        }
    }

    fn apply_operator_motion(&mut self, buf: &mut InputBuffer, c: char, total: usize) {
        if let Some(obj) = self.motion_object(buf, c, total) {
            self.execute_motion_or_operator(buf, obj);
        }
        self.count = None;
    }

    fn change_current_lines_count(&mut self, buf: &mut InputBuffer, _total: usize) {
        // prompt_toolkit's cc ignores its arg (TODO upstream).
        self.change_current_line(buf);
    }

    /// Keys in plain navigation (no operator, no selection).
    fn navigation_key(&mut self, buf: &mut InputBuffer, key: ViKey) -> ViOutcome {
        let total = self.total_count();
        match key {
            ViKey::Char('i') => {
                self.mode = ViMode::Insert;
                self.clear_pending();
            }
            ViKey::Char('a') => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                buf.cursor = (buf.cursor as i64 + doc.right_rel(1)).max(0) as usize;
                self.mode = ViMode::Insert;
                self.clear_pending();
            }
            ViKey::Char('A') => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                buf.cursor = (buf.cursor as i64 + doc.end_of_line_rel()).max(0) as usize;
                self.mode = ViMode::Insert;
                self.clear_pending();
            }
            ViKey::Char('I') => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                buf.cursor = (buf.cursor as i64 + doc.start_of_line_rel(true)).max(0) as usize;
                self.mode = ViMode::Insert;
                self.clear_pending();
            }
            ViKey::Char('o') => {
                self.open_line(buf, false);
                self.mode = ViMode::Insert;
                self.clear_pending();
            }
            ViKey::Char('O') => {
                self.open_line(buf, true);
                self.mode = ViMode::Insert;
                self.clear_pending();
            }
            ViKey::Char('x') => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let avail = doc.cur_line().1 - buf.cursor;
                let n = total.min(avail);
                if n > 0 {
                    let text = buf.delete(n);
                    self.clipboard = ClipboardData { text, kind: SelectionKind::Chars };
                }
                self.count = None;
                self.register = None;
            }
            ViKey::Char('X') => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let n = total.min(doc.col_of(buf.cursor));
                if n > 0 {
                    let text = buf.delete_before_cursor(n);
                    self.clipboard = ClipboardData { text, kind: SelectionKind::Chars };
                }
                self.count = None;
                self.register = None;
            }
            ViKey::Char('s') => {
                let text = buf.delete(total);
                self.clipboard = ClipboardData { text, kind: SelectionKind::Chars };
                self.mode = ViMode::Insert;
                self.clear_pending();
            }
            ViKey::Char('S') => {
                self.change_current_line(buf);
                self.clear_pending();
            }
            ViKey::Char('D') => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let n = doc.end_of_line_rel().max(0) as usize;
                let text = buf.delete(n);
                self.clipboard = ClipboardData { text, kind: SelectionKind::Chars };
                self.count = None;
                self.register = None;
            }
            ViKey::Char('C') => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let n = doc.end_of_line_rel().max(0) as usize;
                let text = buf.delete(n);
                self.clipboard = ClipboardData { text, kind: SelectionKind::Chars };
                self.mode = ViMode::Insert;
                self.clear_pending();
            }
            ViKey::Char('d') => {
                self.operator = Some(ViOp::Delete);
                self.operator_count = self.count.take();
            }
            ViKey::Char('c') => {
                self.operator = Some(ViOp::Change);
                self.operator_count = self.count.take();
            }
            ViKey::Char('y') => {
                self.operator = Some(ViOp::Yank);
                self.operator_count = self.count.take();
            }
            ViKey::Char('>') => {
                self.operator = Some(ViOp::Indent);
                self.operator_count = self.count.take();
            }
            ViKey::Char('<') => {
                self.operator = Some(ViOp::Unindent);
                self.operator_count = self.count.take();
            }
            ViKey::Char('Y') => {
                self.yank_lines(buf, total);
                self.count = None;
                self.register = None;
            }
            ViKey::Char('p') => {
                let data = self.paste_data();
                buf.paste_clipboard_data(&data, PasteMode::ViAfter, total);
                self.count = None;
                self.register = None;
            }
            ViKey::Char('P') => {
                let data = self.paste_data();
                buf.paste_clipboard_data(&data, PasteMode::ViBefore, total);
                self.count = None;
                self.register = None;
            }
            ViKey::Char('r') => {
                self.mode = ViMode::ReplaceSingle;
                self.clear_pending();
            }
            ViKey::Char('R') => {
                self.mode = ViMode::Replace;
                self.clear_pending();
            }
            ViKey::Char('u') => {
                for _ in 0..total {
                    match self.undo_stack.pop() {
                        Some((text, cursor)) => {
                            buf.restore_document(&text, cursor);
                            self.just_undid = true;
                        }
                        None => break,
                    }
                }
                self.count = None;
                self.register = None;
            }
            ViKey::Char('J') => {
                self.join_lines(buf, total, " ");
                self.count = None;
                self.register = None;
            }
            ViKey::Char('~') => {
                let chars: Vec<char> = buf.text.chars().collect();
                if buf.cursor < chars.len() && chars[buf.cursor] != '\n' {
                    let swapped = vi_transform_text(ViOp::SwapCase, &chars[buf.cursor].to_string());
                    buf.insert_text_overwrite(&swapped, true);
                }
                self.count = None;
                self.register = None;
            }
            ViKey::Char('+') => {
                self.move_vertical(buf, total, false);
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                self.cursor_to(buf, buf.cursor as i64 + doc.start_of_line_rel(true));
                self.count = None;
                self.register = None;
            }
            ViKey::Char('-') => {
                self.move_vertical(buf, total, true);
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                self.cursor_to(buf, buf.cursor as i64 + doc.start_of_line_rel(true));
                self.count = None;
                self.register = None;
            }
            ViKey::Char('v') => {
                self.selection = Some((buf.cursor, SelectionKind::Chars));
                self.count = None;
                self.register = None;
            }
            ViKey::Char('V') => {
                self.selection = Some((buf.cursor, SelectionKind::Lines));
                self.count = None;
                self.register = None;
            }
            ViKey::Char('g') => {
                self.pending_g = true;
            }
            ViKey::Char('z') => {
                self.pending_z = true;
                self.count = None;
                self.register = None;
                return ViOutcome::Consumed;
            }
            ViKey::Char('q') | ViKey::Char('@') => {
                // Macros are not ported; the register name key is eaten.
                self.pending_macro = true;
                self.count = None;
                self.register = None;
                return ViOutcome::Consumed;
            }
            ViKey::Char('G') => {
                if self.count.is_some() {
                    let n = total;
                    self.count = None;
                    self.register = None;
                    return ViOutcome::HistoryTo(n.saturating_sub(1));
                }
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let start = doc.translate(doc.line_count() - 1, 0);
                self.cursor_to(buf, start as i64);
                self.count = None;
                self.register = None;
            }
            ViKey::Char('H') => {
                self.cursor_to(buf, 0);
                self.count = None;
                self.register = None;
            }
            ViKey::Char('M') => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                self.cursor_to(buf, doc.translate(doc.line_count() / 2, 0) as i64);
                self.count = None;
                self.register = None;
            }
            ViKey::Char('L') => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                self.cursor_to(buf, doc.translate(doc.line_count() - 1, 0) as i64);
                self.count = None;
                self.register = None;
            }
            ViKey::Char('j') => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                if doc.row_of(buf.cursor) < doc.line_count() - 1 {
                    self.move_vertical(buf, total, false);
                    self.count = None;
                    self.register = None;
                } else {
                    self.count = None;
                    self.register = None;
                    return ViOutcome::HistoryDown { count: total, to_start: true };
                }
            }
            ViKey::Char('k') => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                if doc.row_of(buf.cursor) > 0 {
                    self.move_vertical(buf, total, true);
                    self.count = None;
                    self.register = None;
                } else {
                    self.count = None;
                    self.register = None;
                    return ViOutcome::HistoryUp { count: total, to_start: true };
                }
            }
            ViKey::Char(c @ ('f' | 'F' | 't' | 'T')) => {
                self.waiting_find = Some(c);
                return ViOutcome::Consumed;
            }
            ViKey::Char(';') => {
                let obj = self.repeat_find_object(buf, false, total);
                self.cursor_to(buf, buf.cursor as i64 + obj.start);
                self.count = None;
                self.register = None;
            }
            ViKey::Char(',') => {
                let obj = self.repeat_find_object(buf, true, total);
                self.cursor_to(buf, buf.cursor as i64 + obj.start);
                self.count = None;
                self.register = None;
            }
            ViKey::Char('n') | ViKey::Char('N') | ViKey::Char('#') | ViKey::Char('*')
            | ViKey::Char('/') | ViKey::Char('?') => {
                // Buffer search (prompt_toolkit search mode) is not ported;
                // `/` also starts FreeHand's command menu in insert mode.
                self.count = None;
                self.register = None;
            }
            ViKey::Backspace => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                self.cursor_to(buf, buf.cursor as i64 + doc.left_rel(total));
                self.count = None;
                self.register = None;
            }
            ViKey::Left => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                self.cursor_to(buf, buf.cursor as i64 + doc.left_rel(total));
                self.count = None;
                self.register = None;
            }
            ViKey::Right => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                self.cursor_to(buf, buf.cursor as i64 + doc.right_rel(total));
                self.count = None;
                self.register = None;
            }
            ViKey::Char(c) => {
                match self.motion_object(buf, c, total) {
                    Some(obj) => {
                        self.cursor_to(buf, buf.cursor as i64 + obj.start);
                    }
                    None => {}
                }
                self.count = None;
                self.register = None;
            }
            _ => {
                self.count = None;
                self.register = None;
            }
        }
        self.preferred_col = None;
        ViOutcome::Consumed
    }

    fn paste_data(&self) -> ClipboardData {
        match self.register {
            Some(name) => self
                .named_registers
                .get(&name)
                .cloned()
                .unwrap_or_else(|| self.clipboard.clone()),
            None => self.clipboard.clone(),
        }
    }

    fn open_line(&mut self, buf: &mut InputBuffer, above: bool) {
        let chars: Vec<char> = buf.text.chars().collect();
        let doc = ViDoc { t: &chars, cur: buf.cursor };
        let (ls, le) = doc.cur_line();
        let mut margin = String::new();
        for &c in &chars[ls..le] {
            if c.is_whitespace() {
                margin.push(c);
            } else {
                break;
            }
        }
        if above {
            let insert = format!("{margin}\n");
            Self::restore_range(buf, ls, ls, &insert, ls + margin.chars().count());
        } else {
            let insert = format!("\n{margin}");
            let cursor = le + 1 + margin.chars().count();
            Self::restore_range(buf, le, le, &insert, cursor);
        }
    }

    /// Keys with a visual selection active (prompt_toolkit selection mode).
    fn selection_key(&mut self, buf: &mut InputBuffer, key: ViKey) -> ViOutcome {
        let total = self.total_count();
        match key {
            ViKey::Char('v') => {
                match self.selection {
                    Some((_, SelectionKind::Chars)) => self.selection = None,
                    Some((anchor, _)) => self.selection = Some((anchor, SelectionKind::Chars)),
                    None => {}
                }
                self.count = None;
                self.register = None;
            }
            ViKey::Char('V') => {
                match self.selection {
                    Some((_, SelectionKind::Lines)) => self.selection = None,
                    Some((anchor, _)) => self.selection = Some((anchor, SelectionKind::Lines)),
                    None => {}
                }
                self.count = None;
                self.register = None;
            }
            ViKey::Char('i') | ViKey::Char('a') => {
                if let ViKey::Char(p) = key {
                    self.waiting_prefix = Some(p);
                }
                return ViOutcome::Consumed;
            }
            ViKey::Char('g') => {
                self.pending_g = true;
                return ViOutcome::Consumed;
            }
            ViKey::Char(c @ ('f' | 'F' | 't' | 'T')) => {
                self.waiting_find = Some(c);
                return ViOutcome::Consumed;
            }
            ViKey::Char('d') | ViKey::Char('c') | ViKey::Char('y') => {
                let (s, e, kind) = self.selection_range(buf);
                let op = match key {
                    ViKey::Char('d') => ViOp::Delete,
                    ViKey::Char('c') => ViOp::Change,
                    _ => ViOp::Yank,
                };
                self.cut_range(buf, s, e, kind == SelectionKind::Lines, op);
                self.selection = None;
                self.clear_pending();
                return ViOutcome::Consumed;
            }
            ViKey::Char('x') => {
                let (s, e, kind) = self.selection_range(buf);
                self.cut_range(buf, s, e, kind == SelectionKind::Lines, ViOp::Delete);
                self.selection = None;
                self.clear_pending();
                return ViOutcome::Consumed;
            }
            ViKey::Char('>') | ViKey::Char('<') => {
                let (s, e, _) = self.selection_range(buf);
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                let from_row = doc.row_of(s);
                let to_row = doc.row_of(e.saturating_sub(1).max(s));
                if key == ViKey::Char('>') {
                    self.indent_lines(buf, from_row, to_row, total);
                } else {
                    self.unindent_lines(buf, from_row, to_row, total);
                }
                self.selection = None;
                self.count = None;
                self.register = None;
            }
            ViKey::Char('~') => {
                self.transform_selection(buf, ViOp::SwapCase);
                self.selection = None;
                self.count = None;
                self.register = None;
            }
            ViKey::Char('j') => {
                self.move_vertical(buf, total, false);
                self.count = None;
                self.register = None;
                return ViOutcome::Consumed;
            }
            ViKey::Char('k') => {
                self.move_vertical(buf, total, true);
                self.count = None;
                self.register = None;
                return ViOutcome::Consumed;
            }
            ViKey::Char('J') => {
                self.join_selected_lines(buf);
                self.count = None;
                self.register = None;
                return ViOutcome::Consumed;
            }
            ViKey::Char('p') | ViKey::Char('P') => {
                // prompt_toolkit pastes over the selection.
                let (s, e, kind) = self.selection_range(buf);
                let data = self.paste_data();
                let before = key == ViKey::Char('P');
                self.cut_range(buf, s, e, kind == SelectionKind::Lines, ViOp::Delete);
                // cut_range stored the cut in the clipboard; paste the
                // originally fetched data.
                self.selection = None;
                buf.paste_clipboard_data(
                    &data,
                    if before { PasteMode::ViBefore } else { PasteMode::ViAfter },
                    total,
                );
                self.clipboard = data;
                self.count = None;
                self.register = None;
                return ViOutcome::Consumed;
            }
            ViKey::Char(c) => {
                match self.motion_object(buf, c, total) {
                    Some(obj) => self.selection_motion(buf, obj),
                    None => {}
                }
                self.count = None;
                self.register = None;
            }
            ViKey::Left => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                self.cursor_to(buf, buf.cursor as i64 + doc.left_rel(total));
                self.count = None;
                self.register = None;
            }
            ViKey::Right => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                self.cursor_to(buf, buf.cursor as i64 + doc.right_rel(total));
                self.count = None;
                self.register = None;
            }
            ViKey::Up => {
                self.move_vertical(buf, total, true);
                self.count = None;
                self.register = None;
                return ViOutcome::Consumed;
            }
            ViKey::Down => {
                self.move_vertical(buf, total, false);
                self.count = None;
                self.register = None;
                return ViOutcome::Consumed;
            }
            ViKey::Backspace => {
                let chars: Vec<char> = buf.text.chars().collect();
                let doc = ViDoc { t: &chars, cur: buf.cursor };
                self.cursor_to(buf, buf.cursor as i64 + doc.left_rel(total));
                self.count = None;
                self.register = None;
            }
            _ => {
                self.count = None;
                self.register = None;
            }
        }
        ViOutcome::Consumed
    }
}

fn vi_find_forward_char(doc: &ViDoc, ch: char, count: usize) -> Option<i64> {
    // prompt_toolkit `find`: search after the cursor, current excluded.
    let mut seen = 0;
    for i in doc.cur + 1..doc.len() {
        if doc.t[i] == ch {
            seen += 1;
            if seen == count {
                return Some(i as i64 - doc.cur as i64);
            }
        }
    }
    None
}

fn vi_find_backwards_char(doc: &ViDoc, ch: char, count: usize) -> Option<i64> {
    let mut seen = 0;
    let mut i = doc.cur;
    while i > 0 {
        i -= 1;
        if doc.t[i] == ch {
            seen += 1;
            if seen == count {
                return Some(i as i64 - doc.cur as i64);
            }
        }
    }
    None
}

/// The span of the placeholder Backspace (*before* the cursor) or Delete
/// would cut, in *text* at *cursor* (upstream `InputArea._placeholder`).
pub fn placeholder_span(text: &str, cursor: usize, before: bool) -> Option<(usize, usize)> {
    placeholder_spans(text)
        .into_iter()
        .find(|&(s, e)| if before { s < cursor && cursor <= e } else { s <= cursor && cursor < e })
}

// ---- ShellMark ------------------------------------------------------------------- //

/// Shell mode's prompt mark (upstream `ShellMark`): the `!` (or `!!`) the
/// input starts with is drawn coloured, set off from the command by a space.
/// Returns the fragments and the source↔display maps (character indices);
/// identity maps when it does not apply (not the first line, no leading `!`).
pub fn shell_mark(fragments: &Fragments, lineno: usize) -> (Fragments, Vec<usize>, Vec<usize>) {
    let text: String = fragments.iter().map(|(_, t)| t.as_str()).collect();
    let total = char_count(&text);
    let identity: Vec<usize> = (0..=total).collect();
    if lineno != 0 || !text.starts_with('!') {
        return (fragments.clone(), identity.clone(), identity);
    }
    let n = if text.starts_with("!!") { 2 } else { 1 };
    let mut out: Fragments = vec![("class:prompt.shell".to_string(), format!("{} ", "!".repeat(n)))];
    let mut seen = 0;
    for (style, frag) in fragments {
        for ch in frag.chars() {
            if seen >= n {
                out.push((style.clone(), ch.to_string()));
            }
            seen += 1;
        }
    }
    let source_to_display: Vec<usize> = (0..=total).map(|i| if i < n { i } else { i + 1 }).collect();
    let display_to_source: Vec<usize> =
        (0..=(total + 1)).map(|i| if i <= n { i.min(n) } else { i - 1 }).collect();
    (out, source_to_display, display_to_source)
}

// ---- LogControl dispatch --------------------------------------------------------- //

/// What a mouse event was (upstream prompt_toolkit `MouseEventType`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MouseKind {
    ScrollUp,
    ScrollDown,
    Down,
    Move,
    Up,
    Other,
}

#[derive(Clone, Copy, Debug)]
pub struct MouseEvent {
    pub kind: MouseKind,
    pub button_left: bool,
    pub y: usize,
    pub x: usize,
}

/// Upstream `LogControl.mouse_handler`, minus the prompt_toolkit event types:
/// returns false where upstream returns NotImplemented.
pub fn log_mouse(log: &mut ScreenLog, event: &MouseEvent) -> bool {
    match event.kind {
        MouseKind::ScrollUp => log.scroll(3),
        MouseKind::ScrollDown => log.scroll(-3),
        MouseKind::Down if event.button_left => log.press(event.y, event.x),
        MouseKind::Move if event.button_left => log.drag(event.y, event.x),
        MouseKind::Up => log.release(),
        _ => return false,
    }
    true
}

/// Upstream `LogControl.create_content`: sync the width (reflowing through
/// `on_width` when it changed), then the visible lines.
pub fn log_content(log: &mut ScreenLog, width: usize, height: usize) -> Vec<Fragments> {
    if width != log.width {
        log.width = width;
        (log.on_width)(width);
    }
    log.view(height)
}

// ---- Pickers --------------------------------------------------------------------- //

pub const PICKER_ROWS: usize = 10;
/// Rows: a list this short is shown whole, wrapped if need be.
pub const PICKER_SHORT: usize = 6;
/// Cells: beside labels longer than this, details drift too far.
pub const PICKER_LABEL: usize = 36;

/// What a picker draws (upstream `picker_body`): the question, what it is
/// about, the rows (the chosen one marked, in the accent, on a band) and the
/// keys. A short list is read whole: its labels wrap, and details that do not
/// fit beside them (or would sit far from a short label) go under them. A
/// long list keeps a row each and cuts what does not fit. Widths are in
/// terminal cells.
pub fn picker_body(
    title: &str,
    rows: &[(String, String)],
    shown: &[usize],
    at: usize,
    width: usize,
    subtitle: &str,
    hint: &str,
    height: Option<usize>,
) -> Fragments {
    fn frag(style: &str, text: String) -> (String, String) {
        (style.to_string(), text)
    }
    let mut out: Fragments = vec![frag(
        "class:title",
        format!(" {}\n", fit(title, width.saturating_sub(2).max(8))),
    )];
    for para in subtitle.lines() {
        for line in wrap(para.trim(), width.saturating_sub(2).max(8)) {
            out.push(frag("class:dim", format!(" {line}\n")));
        }
    }
    out.push(frag("", "\n".to_string()));
    if shown.is_empty() {
        out.push(frag("class:dim", "   nothing matches\n".to_string()));
    }
    let pos = shown.iter().position(|&i| i == at).unwrap_or(0) as i64;
    let n_shown = shown.len() as i64;
    let start = (pos - PICKER_ROWS as i64 / 2).min(n_shown - PICKER_ROWS as i64).max(0) as usize;
    let room = width.saturating_sub(4).max(12);
    let label_max = shown.iter().map(|&i| cwidth(&rows[i].0)).max().unwrap_or(0);
    let detail_max = shown.iter().map(|&i| cwidth(&rows[i].1)).max().unwrap_or(0);
    let short = rows.len() <= PICKER_SHORT;
    let stacked =
        detail_max > 0 && short && (label_max + 2 + detail_max > room || label_max > PICKER_LABEL);
    let label_w =
        label_max.min(if stacked || detail_max == 0 { room } else { room.saturating_sub(14).max(10) });
    let detail_w = if stacked { 0 } else { detail_max.min(room.saturating_sub(label_w).saturating_sub(2)) };
    let end = (start + PICKER_ROWS).min(shown.len());
    for &i in &shown[start..end] {
        let sel = i == at;
        let (label, detail) = &rows[i];
        let band = if sel { " class:band" } else { "" };
        let desc = format!(
            "{}{}",
            if sel { "class:suggest.desc.selected" } else { "class:suggest.desc" },
            band
        );
        let label_style = format!(
            "{}{}",
            if sel { "class:suggest.selected" } else { "class:suggest" },
            band
        );
        let wrapped: Vec<String> = if short { wrap(label, label_w) } else { vec![fit(label, label_w)] };
        let (first, more) = match wrapped.split_first() {
            Some((f, m)) => (f.clone(), m.to_vec()),
            None => (String::new(), Vec::new()),
        };
        let mut line: Fragments = vec![
            if sel {
                frag(&format!("class:suggest.mark{band}"), " ❯ ".to_string())
            } else {
                frag("", "   ".to_string())
            },
            frag(&label_style, pad(&first, label_w)),
        ];
        if detail_w > 0 {
            line.push(frag(&desc, format!("  {}", pad(&fit(detail, detail_w), detail_w))));
        }
        let used: usize = line.iter().map(|(_, t)| cwidth(t)).sum();
        out.extend(line);
        out.push(frag(
            band.trim(),
            if sel { " ".repeat(width.saturating_sub(used)) } else { String::new() },
        ));
        out.push(frag("", "\n".to_string()));
        for extra in &more {
            out.push(frag(&label_style, pad(&format!("   {extra}"), if sel { width } else { 0 })));
            out.push(frag("", "\n".to_string()));
        }
        if stacked && !detail.is_empty() {
            for extra in wrap(detail, room - 2) {
                out.push(frag(&desc, pad(&format!("     {extra}"), if sel { width } else { 0 })));
                out.push(frag("", "\n".to_string()));
            }
        }
    }
    if shown.len() > PICKER_ROWS {
        out.push(frag("class:dim", format!("   {} of {}\n", pos + 1, shown.len())));
    }
    out.push(frag(
        "class:dim",
        format!("\n {}", fit(hint, width.saturating_sub(2).max(8))),
    ));
    if let Some(height) = height {
        let lines = out.iter().map(|(_, t)| t.matches('\n').count()).sum::<usize>() + 1;
        if lines > height {
            // A compact page keeps the selected choice and cancel key visible
            // even in a split terminal.
            let mut compact: Fragments = vec![frag(
                "class:title",
                format!(" {}\n", fit(title, width.saturating_sub(2).max(1))),
            )];
            if !subtitle.is_empty() && height >= 6 {
                let joined = subtitle.split_whitespace().collect::<Vec<_>>().join(" ");
                compact.push(frag(
                    "class:dim",
                    format!(" {}\n", fit(&joined, width.saturating_sub(2).max(1))),
                ));
            }
            let count = (height as i64 - compact.len() as i64 - 2).max(1) as usize;
            let start = (pos - count as i64 / 2).min(n_shown - count as i64).max(0) as usize;
            let end = (start + count).min(shown.len());
            for &i in &shown[start..end] {
                let selected = i == at;
                compact.push(frag(
                    if selected { "class:suggest.mark" } else { "" },
                    if selected { " ❯ " } else { "   " }.to_string(),
                ));
                compact.push(frag(
                    if selected { "class:suggest.selected" } else { "class:suggest" },
                    fit(&rows[i].0, width.saturating_sub(4).max(1)),
                ));
                compact.push(frag("", "\n".to_string()));
            }
            if shown.is_empty() {
                compact.push(frag("class:dim", "   nothing matches\n".to_string()));
            }
            compact.push(frag(
                "class:dim",
                format!(" {} of {}\n", if shown.is_empty() { 0 } else { pos + 1 }, shown.len()),
            ));
            compact.push(frag("class:dim", format!(" {}", fit(hint, width.saturating_sub(2).max(1)))));
            return compact;
        }
    }
    out
}

/// What `select`'s Enter or an action key ended the question with.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum SelectOutcome {
    Pick(Option<usize>),
    /// The typed row was picked: the filter text, trimmed.
    Typed(String),
    Action(String, Option<usize>),
}

/// The state behind upstream `select`: the cursor, the typed filter, and the
/// offered typed row. The modal loop that draws it is not ported.
pub struct SelectState {
    pub title: String,
    pub rows: Vec<(String, String)>,
    pub at: usize,
    pub filter: String,
    pub filterable: bool,
    /// ("Use “{}”", detail): what was typed, offered as a row of its own.
    pub typed: Option<(String, String)>,
}

impl SelectState {
    pub fn new(
        title: &str,
        rows: Vec<(String, String)>,
        initial: usize,
        filterable: bool,
        typed: Option<(String, String)>,
    ) -> Self {
        let at = if rows.is_empty() { 0 } else { initial.min(rows.len() - 1) };
        Self { title: title.to_string(), rows, at, filter: String::new(), filterable, typed }
    }

    /// Whether what was typed is offered as a row of its own: something is
    /// typed and no label is exactly it.
    pub fn offered(&self) -> bool {
        let q = self.filter.trim();
        self.typed.is_some() && !q.is_empty() && !self.rows.iter().any(|(label, _)| label == q)
    }

    /// The rows as offered, the typed row appended (at index `rows.len()`).
    pub fn every(&self) -> Vec<(String, String)> {
        let mut all = self.rows.clone();
        if self.offered() {
            let (tpl, detail) = self.typed.clone().unwrap();
            all.push((tpl.replacen("{}", self.filter.trim(), 1), detail));
        }
        all
    }

    /// Indices into [`SelectState::every`] matching the filter.
    pub fn shown(&self) -> Vec<usize> {
        let q = self.filter.to_lowercase();
        let mut found: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, (label, detail))| {
                label.to_lowercase().contains(&q) || detail.to_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect();
        if self.offered() {
            found.push(self.rows.len());
        }
        found
    }

    pub fn step(&mut self, step: i64) {
        let idx = self.shown();
        if idx.is_empty() {
            return;
        }
        let pos = idx.iter().position(|&i| i == self.at).unwrap_or(0) as i64;
        let np = (pos + step).clamp(0, idx.len() as i64 - 1) as usize;
        self.at = idx[np];
    }

    pub fn enter(&self) -> SelectOutcome {
        let idx = self.shown();
        let at = if idx.contains(&self.at) { Some(self.at) } else { idx.first().copied() };
        if at == Some(self.rows.len()) && self.offered() {
            SelectOutcome::Typed(self.filter.trim().to_string())
        } else {
            SelectOutcome::Pick(at)
        }
    }

    pub fn action(&self, name: &str) -> SelectOutcome {
        let idx = self.shown();
        let at =
            if idx.contains(&self.at) && self.at != self.rows.len() { Some(self.at) } else { None };
        SelectOutcome::Action(name.to_string(), at)
    }

    pub fn backspace(&mut self) {
        self.filter.pop();
    }

    pub fn type_char(&mut self, ch: char) {
        // Upstream checks `str.isprintable()`, which is false for a space too.
        if !self.filterable || ch.is_control() || ch == ' ' {
            return;
        }
        self.filter.push(ch);
        let idx = self.shown();
        if !idx.is_empty() && !idx.contains(&self.at) {
            self.at = idx[0];
        }
    }

    pub fn hint(&self, keys: &str) -> String {
        let mut hint = "↑↓ move · enter select · esc cancel".to_string();
        if !keys.is_empty() {
            hint.push_str(&format!(" · {keys}"));
        }
        if self.filterable {
            if self.filter.is_empty() {
                hint.push_str(" · type to filter");
            } else {
                hint.push_str(&format!(" · filter: {}", self.filter));
            }
        }
        hint
    }
}

/// A yes/no question (upstream `confirm`).
pub fn confirm_state(question: &str, yes: &str, no: &str) -> SelectState {
    SelectState::new(
        question,
        vec![(yes.to_string(), String::new()), (no.to_string(), String::new())],
        0,
        false,
        None,
    )
}

/// A key fed to the `select` modal loop (upstream's key bindings: ↑/c-p,
/// ↓/c-n, PgUp/PgDn by PICKER_ROWS, enter, esc/c-c/c-d, backspace, typing).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SelectKey {
    Up,
    Down,
    PageUp,
    PageDown,
    Enter,
    Cancel,
    Backspace,
    Char(char),
}

/// What one [`SelectKey`] did to the modal loop.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum SelectKeyResult {
    Continue,
    /// Esc / Ctrl-C / Ctrl-D: upstream exits with None.
    Cancel,
    Done(SelectOutcome),
}

/// Applies one key to *state*, mirroring upstream `select`'s bindings.
pub fn select_key(state: &mut SelectState, key: SelectKey) -> SelectKeyResult {
    match key {
        SelectKey::Up => state.step(-1),
        SelectKey::Down => state.step(1),
        SelectKey::PageUp => state.step(-(PICKER_ROWS as i64)),
        SelectKey::PageDown => state.step(PICKER_ROWS as i64),
        SelectKey::Backspace => state.backspace(),
        SelectKey::Char(ch) => state.type_char(ch),
        SelectKey::Enter => return SelectKeyResult::Done(state.enter()),
        SelectKey::Cancel => return SelectKeyResult::Cancel,
    }
    SelectKeyResult::Continue
}

/// Runs the `select` modal loop on the real terminal (raw mode, redrawn in
/// place, erased when done like upstream's standalone modal). Returns the
/// outcome Enter produced, or None when cancelled / on any terminal error.
/// Upstream's per-key *actions* dict has no caller yet and is not offered.
pub fn run_select(
    title: &str,
    rows: Vec<(String, String)>,
    subtitle: &str,
    initial: usize,
    filterable: bool,
    typed: Option<(String, String)>,
) -> Option<SelectOutcome> {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
    let mut state = SelectState::new(title, rows, initial, filterable, typed);
    let mut out = std::io::stdout().lock();
    crossterm::terminal::enable_raw_mode().ok()?;
    let mut drawn = 0usize;
    let result = 'outer: loop {
        let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
        let every = state.every();
        let shown = state.shown();
        let body = picker_body(
            title,
            &every,
            &shown,
            state.at,
            width.max(8) as usize,
            subtitle,
            &state.hint(""),
            Some((height.max(4)) as usize),
        );
        let text: String = body.iter().map(|(_, t)| t.as_str()).collect();
        let lines: Vec<&str> = text.split('\n').collect();
        // Redraw in place: back to the body's first line, rewrite, clear below.
        // The first frame starts at the cursor, so only later frames move up.
        let mut frame = String::from("\r");
        if drawn > 1 {
            frame.push_str(&format!("\x1b[{}A", drawn - 1));
        }
        frame.push_str("\x1b[J");
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                frame.push_str("\r\n");
            }
            frame.push_str(line);
        }
        drawn = lines.len();
        if out.write_all(frame.as_bytes()).is_err() {
            break 'outer None;
        }
        let _ = out.flush();
        let ev = match crossterm::event::read() {
            Ok(ev) => ev,
            Err(_) => break 'outer None,
        };
        let Event::Key(key) = ev else { continue };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let pressed = match key.code {
            KeyCode::Up => Some(SelectKey::Up),
            KeyCode::Down => Some(SelectKey::Down),
            KeyCode::PageUp => Some(SelectKey::PageUp),
            KeyCode::PageDown => Some(SelectKey::PageDown),
            KeyCode::Enter => Some(SelectKey::Enter),
            KeyCode::Esc => Some(SelectKey::Cancel),
            KeyCode::Backspace => Some(SelectKey::Backspace),
            KeyCode::Char('p') if ctrl => Some(SelectKey::Up),
            KeyCode::Char('n') if ctrl => Some(SelectKey::Down),
            KeyCode::Char('c') | KeyCode::Char('d') if ctrl => Some(SelectKey::Cancel),
            KeyCode::Char(ch) if !ctrl => Some(SelectKey::Char(ch)),
            _ => None,
        };
        if let Some(pressed) = pressed {
            match select_key(&mut state, pressed) {
                SelectKeyResult::Continue => {}
                SelectKeyResult::Cancel => break 'outer None,
                SelectKeyResult::Done(outcome) => break 'outer Some(outcome),
            }
        }
    };
    // Erase the body (upstream `erase_when_done` for a standalone modal).
    let mut erase = String::from("\r");
    if drawn > 1 {
        erase.push_str(&format!("\x1b[{}A", drawn - 1));
    }
    erase.push_str("\x1b[J");
    let _ = out.write_all(erase.as_bytes());
    let _ = out.flush();
    let _ = crossterm::terminal::disable_raw_mode();
    result
}

// ---- ask / secret modal loop ------------------------------------------------------- //

/// The line buffer behind upstream `ask`/`secret`: one line, typed or pasted,
/// shown as text or (hidden) as a dot per character.
#[derive(Clone, Debug)]
pub struct AskState {
    pub text: String,
    /// Cursor position in chars.
    pub cursor: usize,
    pub hidden: bool,
}

impl AskState {
    pub fn new(default: &str, hidden: bool) -> Self {
        Self { text: default.to_string(), cursor: default.chars().count(), hidden }
    }

    fn byte_at(&self, char_idx: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    /// What the field shows: dots when hidden, the text itself otherwise.
    pub fn display(&self) -> String {
        if self.hidden {
            "•".repeat(self.text.chars().count())
        } else {
            self.text.clone()
        }
    }

    /// Display cells between the field's start and the cursor.
    pub fn cursor_col(&self) -> usize {
        if self.hidden {
            self.cursor
        } else {
            cwidth(&self.text[..self.byte_at(self.cursor)])
        }
    }

    /// The value Enter returns: hidden text with all whitespace dropped (as a
    /// key's are), visible text trimmed; empty is None, like upstream.
    pub fn value(&self) -> Option<String> {
        let v = if self.hidden {
            self.text.split_whitespace().collect::<String>()
        } else {
            self.text.trim().to_string()
        };
        if v.is_empty() {
            None
        } else {
            Some(v)
        }
    }

    fn insert(&mut self, piece: &str) {
        let at = self.byte_at(self.cursor);
        self.text.insert_str(at, piece);
        self.cursor += piece.chars().count();
    }

    pub fn insert_char(&mut self, ch: char) {
        if ch.is_control() {
            return;
        }
        let mut buf = [0u8; 4];
        self.insert(ch.encode_utf8(&mut buf));
    }

    /// A bracketed paste: a copied key often brings a line break along, so
    /// hidden text drops every whitespace run and visible text collapses
    /// each run to one space (upstream's `split()`/`join`).
    pub fn insert_paste(&mut self, data: &str) {
        let piece = if self.hidden {
            data.split_whitespace().collect::<String>()
        } else {
            data.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        self.insert(&piece);
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            let at = self.byte_at(self.cursor);
            self.text.drain(at..self.byte_at(self.cursor + 1));
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.text.chars().count() {
            let at = self.byte_at(self.cursor);
            self.text.drain(at..self.byte_at(self.cursor + 1));
        }
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.text.chars().count());
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.text.chars().count();
    }

    /// Ctrl-U: delete everything before the cursor.
    pub fn clear_before_cursor(&mut self) {
        let at = self.byte_at(self.cursor);
        self.text.drain(..at);
        self.cursor = 0;
    }

    /// Ctrl-K: delete from the cursor to the end.
    pub fn delete_to_end(&mut self) {
        let at = self.byte_at(self.cursor);
        self.text.truncate(at);
    }

    /// Ctrl-W: delete the word before the cursor (spaces, then non-spaces).
    pub fn delete_word_back(&mut self) {
        let before: String = self.text.chars().take(self.cursor).collect();
        let trimmed = before.trim_end();
        let word_start = trimmed
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map(|(b, c)| b + c.len_utf8())
            .unwrap_or(0);
        let prefix_chars = trimmed[..word_start].chars().count();
        let after: String = self.text.chars().skip(self.cursor).collect();
        self.text = format!("{}{}", &trimmed[..word_start], after);
        self.cursor = prefix_chars;
    }
}

/// A key fed to the `ask` modal loop.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AskKey {
    Enter,
    Cancel,
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
    ClearBeforeCursor,
    DeleteToEnd,
    DeleteWordBack,
    Char(char),
    Paste(String),
}

/// What one [`AskKey`] did to the modal loop.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AskKeyResult {
    Continue,
    /// Enter (with its value, None when empty) or Esc/Ctrl-C/Ctrl-D (None).
    Finished(Option<String>),
}

/// Applies one key to *state*, mirroring upstream `ask`'s bindings (the
/// prompt_toolkit line editor's emacs keys included).
pub fn ask_key(state: &mut AskState, key: AskKey) -> AskKeyResult {
    match key {
        AskKey::Enter => return AskKeyResult::Finished(state.value()),
        AskKey::Cancel => return AskKeyResult::Finished(None),
        AskKey::Backspace => state.backspace(),
        AskKey::Delete => state.delete(),
        AskKey::Left => state.left(),
        AskKey::Right => state.right(),
        AskKey::Home => state.home(),
        AskKey::End => state.end(),
        AskKey::ClearBeforeCursor => state.clear_before_cursor(),
        AskKey::DeleteToEnd => state.delete_to_end(),
        AskKey::DeleteWordBack => state.delete_word_back(),
        AskKey::Char(ch) => state.insert_char(ch),
        AskKey::Paste(data) => state.insert_paste(&data),
    }
    AskKeyResult::Continue
}

/// Runs the `ask` modal loop on the real terminal (raw mode, redrawn in
/// place, erased when done). *hidden* shows a dot per character (`secret`).
pub fn run_ask(title: &str, subtitle: &str, default: &str, hidden: bool) -> Option<String> {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
    let mut state = AskState::new(default, hidden);
    let mut out = std::io::stdout().lock();
    crossterm::terminal::enable_raw_mode().ok()?;
    let _ = crossterm::execute!(out, crossterm::event::EnableBracketedPaste);
    let mut drawn = 0usize;
    let mut cursor_row = 0usize;
    let result = 'outer: loop {
        let (width, _height) = crossterm::terminal::size().unwrap_or((80, 24));
        let width = width.max(8) as usize;
        let mut lines: Vec<String> = vec![format!(" {title}")];
        for para in subtitle.lines() {
            for line in wrap(para.trim(), width.saturating_sub(2).max(8)) {
                lines.push(format!(" {line}"));
            }
        }
        let field_row = lines.len();
        lines.push(format!(" › {}", state.display()));
        let count = if hidden && !state.text.is_empty() {
            format!("{} characters · ", state.text.chars().count())
        } else {
            String::new()
        };
        lines.push(format!(
            " {count}enter {} · esc cancel",
            if hidden { "save" } else { "done" }
        ));
        let col = cwidth(" › ") + state.cursor_col() + 1;
        // Redraw in place; the cursor rests on the field line between frames.
        let mut frame = String::from("\r");
        if drawn > 0 {
            let down = drawn - 1 - cursor_row;
            if down > 0 {
                frame.push_str(&format!("\x1b[{down}B"));
            }
            if drawn > 1 {
                frame.push_str(&format!("\x1b[{}A", drawn - 1));
            }
        }
        frame.push_str("\x1b[J");
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                frame.push_str("\r\n");
            }
            frame.push_str(line);
        }
        let up_after = lines.len() - 1 - field_row;
        if up_after > 0 {
            frame.push_str(&format!("\x1b[{up_after}A"));
        }
        frame.push_str(&format!("\r\x1b[{col}G"));
        drawn = lines.len();
        cursor_row = field_row;
        if out.write_all(frame.as_bytes()).is_err() {
            break 'outer None;
        }
        let _ = out.flush();
        let ev = match crossterm::event::read() {
            Ok(ev) => ev,
            Err(_) => break 'outer None,
        };
        let pressed = match ev {
            Event::Key(key) => {
                if key.kind == KeyEventKind::Release {
                    continue 'outer;
                }
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Enter => Some(AskKey::Enter),
                    KeyCode::Esc => Some(AskKey::Cancel),
                    KeyCode::Backspace => Some(AskKey::Backspace),
                    KeyCode::Delete => Some(AskKey::Delete),
                    KeyCode::Left => Some(AskKey::Left),
                    KeyCode::Right => Some(AskKey::Right),
                    KeyCode::Home => Some(AskKey::Home),
                    KeyCode::End => Some(AskKey::End),
                    KeyCode::Char('c') | KeyCode::Char('d') if ctrl => Some(AskKey::Cancel),
                    KeyCode::Char('a') if ctrl => Some(AskKey::Home),
                    KeyCode::Char('e') if ctrl => Some(AskKey::End),
                    KeyCode::Char('u') if ctrl => Some(AskKey::ClearBeforeCursor),
                    KeyCode::Char('k') if ctrl => Some(AskKey::DeleteToEnd),
                    KeyCode::Char('w') if ctrl => Some(AskKey::DeleteWordBack),
                    KeyCode::Char(ch) if !ctrl => Some(AskKey::Char(ch)),
                    _ => None,
                }
            }
            Event::Paste(data) => Some(AskKey::Paste(data)),
            _ => None,
        };
        if let Some(pressed) = pressed {
            if let AskKeyResult::Finished(value) = ask_key(&mut state, pressed) {
                break 'outer value;
            }
        }
    };
    // Erase the body (upstream `erase_when_done` for a standalone modal).
    let mut erase = String::from("\r");
    if drawn > 0 {
        let down = drawn - 1 - cursor_row;
        if down > 0 {
            erase.push_str(&format!("\x1b[{down}B"));
        }
        if drawn > 1 {
            erase.push_str(&format!("\x1b[{}A", drawn - 1));
        }
    }
    erase.push_str("\x1b[J");
    let _ = out.write_all(erase.as_bytes());
    let _ = out.flush();
    let _ = crossterm::execute!(out, crossterm::event::DisableBracketedPaste);
    let _ = crossterm::terminal::disable_raw_mode();
    result
}

/// `secret`: an `ask` whose text is never shown (an API key). The value is
/// held in the one buffer here and gone when the question closes.
pub fn run_secret(title: &str, subtitle: &str) -> Option<String> {
    run_ask(title, subtitle, "", true)
}

// ---- wait modal loop ---------------------------------------------------------------- //

/// Tail lines shown under the wait line while work runs (upstream `TAIL_LINES`).
pub const TAIL_LINES: usize = 5;

pub fn expand_tabs(s: &str, width: usize) -> String {
    let mut out = String::new();
    let mut col = 0usize;
    for ch in s.chars() {
        if ch == '\t' {
            let pad = width - (col % width);
            out.push_str(&" ".repeat(pad));
            col += pad;
        } else {
            out.push(ch);
            col += 1;
        }
    }
    out
}

/// The plain-text body of upstream `wait`: the spinning line, then the last
/// tail lines under it (a `… +N lines` header when truncated, unless *whole*).
pub fn wait_body(
    label: &str,
    elapsed: f64,
    whole: bool,
    tail_text: &str,
    width: usize,
    rows: usize,
    has_tail: bool,
) -> String {
    let spin: Vec<char> = SPIN.chars().collect();
    let glyph = spin[((elapsed * 8.0) as usize) % spin.len().max(1)];
    let mut keys = " · esc to stop waiting".to_string();
    if has_tail {
        keys.push_str(" · ctrl+o all of it");
    }
    let mut lines: Vec<String> = vec![format!(
        " {glyph} {label}  {}{keys}",
        crate::ui::duration(elapsed)
    )];
    let trimmed = tail_text.trim_end_matches('\n');
    let tail_lines: Vec<&str> = if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.lines().collect()
    };
    let keep = if whole {
        rows.saturating_sub(6).max(3)
    } else {
        TAIL_LINES
    };
    let mut shown: Vec<String> = Vec::new();
    if tail_lines.len() > keep {
        shown.push(format!("… +{} lines", tail_lines.len() - keep + 1));
        shown.extend(tail_lines[tail_lines.len() - (keep - 1)..].iter().map(|s| s.to_string()));
    } else {
        shown.extend(tail_lines.iter().map(|s| s.to_string()));
    }
    for line in shown {
        let clean = expand_tabs(&OSC.replace_all(&line, ""), 4);
        lines.push(format!("   │ {}", fit(&clean, width.saturating_sub(6).max(10))));
    }
    lines.join("\n")
}

/// Runs *work* on a thread while a spinning line says what is being waited
/// for, so the screen stays alive. Returns (true, work's result) when it
/// finishes; Esc/Ctrl-C/Ctrl-D stop waiting and return (false, None) with the
/// work left to end by itself, unheard. Ctrl-O toggles showing all of *tail*
/// instead of its last lines. Deviation: upstream raises work's exception;
/// here it comes back as the Err String. On a non-tty there is no line to
/// draw and work simply runs to its result.
pub fn run_wait<T, F>(
    label: &str,
    tail: Option<&(dyn Fn() -> String + Sync)>,
    work: F,
) -> (bool, Option<Result<T, String>>)
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
    let (tx, rx) = std::sync::mpsc::channel::<Result<T, String>>();
    let start = std::time::Instant::now();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    let mut out = std::io::stdout().lock();
    if crossterm::terminal::enable_raw_mode().is_err() {
        return (true, Some(rx.recv().unwrap_or_else(|_| Err("wait work finished without a result".to_string()))));
    }
    let mut drawn = 0usize;
    let mut whole = false;
    let result = 'outer: loop {
        match rx.try_recv() {
            Ok(done) => break 'outer (true, Some(done)),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                break 'outer (true, Some(Err("wait work finished without a result".to_string())));
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
        let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
        let tail_text = tail.map(|t| t()).unwrap_or_default();
        let text = wait_body(
            label,
            start.elapsed().as_secs_f64(),
            whole,
            &tail_text,
            width.max(8) as usize,
            height.max(4) as usize,
            tail.is_some(),
        );
        let lines: Vec<&str> = text.split('\n').collect();
        let mut frame = String::from("\r");
        if drawn > 1 {
            frame.push_str(&format!("\x1b[{}A", drawn - 1));
        }
        frame.push_str("\x1b[J");
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                frame.push_str("\r\n");
            }
            frame.push_str(line);
        }
        drawn = lines.len();
        if out.write_all(frame.as_bytes()).is_err() {
            break 'outer (false, None);
        }
        let _ = out.flush();
        match crossterm::event::poll(std::time::Duration::from_millis(120)) {
            Ok(true) => match crossterm::event::read() {
                Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    match key.code {
                        KeyCode::Esc => break 'outer (false, None),
                        KeyCode::Char('c') | KeyCode::Char('d') if ctrl => break 'outer (false, None),
                        KeyCode::Char('o') if ctrl => whole = !whole,
                        _ => {}
                    }
                }
                Ok(_) => {}
                Err(_) => break 'outer (false, None),
            },
            Ok(false) => {}
            Err(_) => break 'outer (false, None),
        }
    };
    // Erase the body (upstream `erase_when_done` for a standalone modal).
    let mut erase = String::from("\r");
    if drawn > 1 {
        erase.push_str(&format!("\x1b[{}A", drawn - 1));
    }
    erase.push_str("\x1b[J");
    let _ = out.write_all(erase.as_bytes());
    let _ = out.flush();
    let _ = crossterm::terminal::disable_raw_mode();
    result
}

// ---- InputArea state helpers ------------------------------------------------------- //

/// The completion menu for what is typed before the cursor (upstream
/// `InputArea._suggest`): slash commands by prefix, then by substring;
/// otherwise an `@` file word through *files* (`matches(word, 30)` upstream).
/// Rows are (text to insert, label, description).
pub fn suggest_menu(
    before: &str,
    commands: &[(String, String)],
    files: Option<&dyn Fn(&str, usize) -> Vec<String>>,
) -> Vec<(String, String, String)> {
    if before.starts_with('/') && !before.contains(' ') && !before.contains('\n') {
        let tail: String = before.chars().skip(1).collect();
        let starts: Vec<&(String, String)> =
            commands.iter().filter(|(c, _)| c.starts_with(before)).collect();
        let inside: Vec<&(String, String)> = commands
            .iter()
            .filter(|(c, _)| {
                !tail.is_empty()
                    && c.chars().skip(1).collect::<String>().contains(&tail)
                    && !starts.iter().any(|(s, _)| s == c)
            })
            .collect();
        return starts
            .into_iter()
            .chain(inside)
            .map(|(c, d)| (c.clone(), c.clone(), d.clone()))
            .collect();
    }
    let word = if !before.is_empty() && !before.ends_with(|c: char| c.is_whitespace()) {
        before.split_whitespace().last().unwrap_or("")
    } else {
        ""
    };
    if let Some(rest) = word.strip_prefix('@') {
        if let Some(files) = files {
            // A folder goes in without the space after it, and the menu stays
            // open on what is inside it.
            return files(rest, 30)
                .iter()
                .map(|p| {
                    let folder = p.ends_with('/');
                    (
                        format!("@{}{}", p, if folder { "" } else { " " }),
                        p.clone(),
                        if folder { "folder".to_string() } else { String::new() },
                    )
                })
                .collect();
        }
    }
    Vec::new()
}

/// Take the menu row at *at* into *buffer* (upstream `InputArea._accept_menu`):
/// returns the inserted text and whether the menu closes (a folder keeps it
/// open).
pub fn accept_menu(
    buffer: &mut InputBuffer,
    menu: &[(String, String, String)],
    at: usize,
) -> Option<(String, bool)> {
    let insert = menu.get(at)?.0.clone();
    let before = buffer.text_before_cursor();
    let token = if insert.starts_with('/') {
        before
    } else {
        before.split_whitespace().last().unwrap_or("").to_string()
    };
    buffer.delete_before_cursor(char_count(&token));
    buffer.insert_text(&insert, true);
    Some((insert.clone(), !insert.ends_with('/')))
}

/// Put a returned message before what is being typed (upstream
/// `InputArea.give_back`): returns the joined text and the cursor (after the
/// returned message, in characters).
pub fn give_back_text(text: &str, typed: &str) -> (String, usize) {
    let joined =
        if typed.trim().is_empty() { text.to_string() } else { format!("{text}\n\n{typed}") };
    (joined, char_count(text))
}

/// Ctrl-F: "typing" the query, or "moving" between its matches.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FindMode {
    Typing,
    Moving,
}

/// The find state behind `InputArea`'s Ctrl-F (upstream `start_find`,
/// `_find_changed`, `step_find`, `end_find`).
#[derive(Clone, Debug, Default)]
pub struct FindState {
    pub mode: Option<FindMode>,
    pub query: String,
    /// (which match, how many)
    pub found: (usize, usize),
}

impl FindState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a search; without a full screen there is nothing to search, and
    /// upstream flashes an explanation instead.
    pub fn start(&mut self, has_log: bool) -> Option<&'static str> {
        if !has_log {
            return Some("Search works on the full screen; scroll the terminal back instead");
        }
        self.mode = Some(FindMode::Typing);
        self.query.clear();
        self.found = (0, 0);
        None
    }

    pub fn changed(&mut self, log: &mut ScreenLog) {
        if self.mode.is_some() {
            self.mode = Some(FindMode::Typing);
            self.found = log.search(&self.query, 0);
        }
    }

    pub fn step(&mut self, log: &mut ScreenLog, step: i32) {
        if !self.query.is_empty() {
            self.found = log.search(&self.query, step);
        }
    }

    /// Esc: the marks go; the log stays where the search left it.
    pub fn end(&mut self, log: Option<&mut ScreenLog>) {
        self.mode = None;
        if let Some(log) = log {
            log.end_search();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joined(frags: &Fragments) -> String {
        frags.iter().map(|(_, t)| t.as_str()).collect()
    }

    #[test]
    fn write_splits_and_counts() {
        let mut log = ScreenLog::new();
        assert_eq!(log.write("hello\nworld"), 11);
        assert_eq!(log.lines, vec!["hello".to_string(), "world".to_string()]);
        log.write("!\n");
        assert_eq!(log.lines, vec!["hello".to_string(), "world!".to_string(), "".to_string()]);
        assert_eq!(log.count(), 2);
        assert_eq!(log.mark(), 2);
        assert!(log.isatty());
        log.flush();
    }

    #[test]
    fn view_windows_and_scrollback_hint() {
        let mut log = ScreenLog::new();
        for i in 0..10 {
            log.write(&format!("line{i}\n"));
        }
        let view = log.view(4);
        assert_eq!(view.len(), 4);
        assert_eq!(joined(&view[3]), "line9");
        assert_eq!(log.top, 6);
        log.scroll(2);
        let view = log.view(4);
        assert_eq!(view.len(), 4);
        assert_eq!(joined(&view[2]), "line6");
        assert_eq!(
            joined(&view[3]),
            "  ↓ 2 newer lines · scroll down, PgDn or End"
        );
        log.bottom();
        assert_eq!(log.offset, 0);
    }

    #[test]
    fn parse_strips_osc_ansi_and_carriage_return() {
        let mut log = ScreenLog::new();
        let frags = log.parse("\x1b]52;c;AAAA\x07\x1b[1mbold\x1b[0m");
        assert_eq!(joined(&frags), "bold");
        let frags = log.parse("stale\r\x1b[31mred");
        assert_eq!(joined(&frags), "red");
        // cached: same line, equal fragments
        assert_eq!(log.parse("\x1b[31mred"), vec![(String::new(), "red".to_string())]);
    }

    #[test]
    fn search_finds_wraps_and_marks_current() {
        let mut log = ScreenLog::new();
        log.write("foo bar foo\nsecond foo\n");
        assert_eq!(log.search("foo", 0), (3, 3));
        let view = log.view(10);
        let marked: Vec<&(String, String)> =
            view.iter().flatten().filter(|(st, _)| st.contains("search.current")).collect();
        // the current (last) match is 3 cells of "foo"
        assert_eq!(marked.len(), 3);
        // stepping down wraps to the first
        assert_eq!(log.search("foo", 1), (1, 3));
        // stepping up from the first wraps to the last
        assert_eq!(log.search("foo", -1), (3, 3));
        assert_eq!(log.search("absent", 0), (0, 0));
        assert_eq!(log.found, None);
    }

    #[test]
    fn double_click_selects_word_and_strips_gutter() {
        let mut log = ScreenLog::new();
        log.write(" │    hello world\n");
        log.view(5);
        log.press(0, 8);
        log.press(0, 8); // within 0.4s, same spot: double click
        let sel = log.sel.expect("selection");
        assert_eq!(log.selected(), "hello");
        assert_eq!(sel.0 .1, cwidth(" │    "));
        assert!(sel.1 .1 > sel.0 .1);
    }

    #[test]
    fn drag_copies_selection_on_release() {
        let copied: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = copied.clone();
        let mut log = ScreenLog::new();
        log.on_copy = Box::new(move |t: String| sink.lock().unwrap().push(t));
        log.write("alpha beta\n");
        log.view(5);
        log.press(0, 0);
        log.drag(0, 5);
        log.release();
        assert_eq!(*copied.lock().unwrap(), vec!["alpha".to_string()]);
    }

    #[test]
    fn splice_preserves_offset_unless_whole() {
        let mut log = ScreenLog::new();
        log.write("a\nb\nc\n");
        log.scroll(1);
        log.splice(1, "x\ny\n", false);
        assert_eq!(log.lines[..3], ["a".to_string(), "x".to_string(), "y".to_string()]);
        assert!(log.offset > 0);
        log.splice(0, "z\n", true);
        assert_eq!(log.offset, 0);
        assert_eq!(log.sel, None);
    }

    #[test]
    fn to_mark_scrolls_between_messages() {
        let mut log = ScreenLog::new();
        log.write("one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n");
        log.marks = Box::new(|| vec![2, 5]);
        log.view(3); // top is line 5
        assert!(log.to_mark(-1)); // before 5: line 2
        log.view(3);
        assert_eq!(log.top, 2);
        assert!(log.to_mark(1)); // after 2: line 5
        log.view(3);
        assert!(!log.to_mark(1)); // already at the newest output: nowhere to go
        log.scroll(2);
        log.view(3);
        assert!(log.to_mark(1)); // past the last mark: bottom
        assert_eq!(log.offset, 0);
    }

    #[test]
    fn editor_command_cursor_args_by_editor() {
        std::env::remove_var("VISUAL");
        let text = "first\nbc"; // line 2, col 3
        for (editor, want) in [
            ("vim.basic", "+normal! G$"),
            ("nvi", "+2"), // not installed: named by argv[0]; macOS's vi realpaths to vim
            ("rnano", "+2,3"), // macOS's nano realpaths to pico (+line only), as upstream
            ("emacs", "+2:3"),
            ("code --wait", ""), // unknown editor: no cursor arg
        ] {
            std::env::set_var("EDITOR", editor);
            let argv = editor_command("/tmp/f.txt", text);
            assert_eq!(argv.last().unwrap(), "/tmp/f.txt", "{editor}");
            if want.is_empty() {
                assert_eq!(argv.len(), editor.split_whitespace().count() + 1, "{editor}: {argv:?}");
            } else {
                assert!(argv.iter().any(|a| a == want), "{editor}: {argv:?} missing {want}");
            }
        }
        // $VISUAL beats $EDITOR
        std::env::set_var("VISUAL", "nvim");
        let argv = editor_command("/tmp/f.txt", text);
        assert_eq!(argv[0], "nvim");
        assert!(argv.iter().any(|a| a == "+normal! G$"));
        std::env::remove_var("VISUAL");
        std::env::remove_var("EDITOR");
    }

    #[test]
    fn shlex_splits_quoted_editor() {
        assert_eq!(shlex_split("code --wait"), vec!["code".to_string(), "--wait".to_string()]);
        assert_eq!(
            shlex_split(r#"emacs -nw -e '(x)'"#),
            vec!["emacs".to_string(), "-nw".to_string(), "-e".to_string(), "(x)".to_string()]
        );
        assert_eq!(shlex_split(""), Vec::<String>::new());
    }

    #[test]
    fn log_console_tracks_starts_marks_and_drops() {
        let mut lc = LogConsole::new(40);
        lc.print_text("user", "your message\n");
        lc.print_text("", "reply line\n");
        assert_eq!(lc.mark(), 2);
        assert_eq!(lc.marks(), vec![0]);
        assert_eq!(lc.log.count(), 2);
        lc.drop_from(1);
        assert_eq!(lc.mark(), 1);
        assert_eq!(lc.log.plain(0), "your message");
        lc.clear();
        assert_eq!(lc.mark(), 0);
        assert_eq!(lc.log.count(), 0);
    }

    #[test]
    fn log_console_reflow_rerenders_at_new_width() {
        let mut lc = LogConsole::new(10);
        lc.print_render("user", |w| format!("w{} first\n", w));
        lc.print_render("", |w| format!("w{} second\n", w));
        assert_eq!(lc.log.plain(1), "w10 second");
        lc.view(20, 5);
        assert_eq!(lc.log.plain(0), "w20 first");
        assert_eq!(lc.log.plain(1), "w20 second");
        // same width again: no redraw, starts unchanged
        lc.view(20, 5);
        assert_eq!(lc.log.plain(0), "w20 first");
    }

    #[test]
    fn log_console_redraw_from_block_keeps_view_when_scrolled() {
        let mut lc = LogConsole::new(40);
        for i in 0..6 {
            lc.print_text("", &format!("line{i}\n"));
        }
        lc.view(40, 3);
        lc.log.scroll(2);
        lc.view(40, 3);
        let top_before = lc.log.top;
        lc.redraw_from(4, true); // preserve_view: offset kept
        assert!(lc.log.offset > 0);
        lc.view(40, 3);
        assert_eq!(lc.log.top, top_before);
    }

    #[test]
    fn log_console_to_mark_uses_block_marks() {
        let mut lc = LogConsole::new(40);
        lc.print_text("", "intro\n");
        lc.print_text("user", "first ask\n");
        for i in 0..4 {
            lc.print_text("", &format!("filler{i}\n"));
        }
        lc.print_text("user", "second ask\n");
        lc.print_text("", "tail\n");
        lc.view(40, 4); // top is line 4 (8 lines, height 4)
        assert_eq!(lc.log.top, 4);
        assert!(lc.to_mark(1)); // after 4: the second ask at line 6
        lc.view(40, 4);
        assert_eq!(lc.log.top, 6 - 4 + 4 - 4 + 2); // show_line(6,0): offset 8-6-4<0 -> 0... top = count-height
        assert_eq!(lc.log.offset, 0);
        assert!(lc.to_mark(-1)); // before line 4: the first ask at line 1
        lc.view(40, 4);
        assert_eq!(lc.log.top, 1);
    }

    #[test]
    fn copy_falls_back_to_osc52_over_ssh() {
        std::env::set_var("SSH_CONNECTION", "x");
        let mut out: Vec<u8> = Vec::new();
        copy_to_clipboard_to("hi", &mut out);
        std::env::remove_var("SSH_CONNECTION");
        assert_eq!(String::from_utf8(out).unwrap(), "\x1b]52;c;aGk=\x07");
    }

    #[test]
    fn input_buffer_placeholder_is_one_unit() {
        let mut b = InputBuffer::new();
        b.restore_document("see [Pasted text #1 +2 lines] done", 29);
        assert_eq!(b.delete_before_cursor(1), "[Pasted text #1 +2 lines]");
        assert_eq!(b.text, "see  done");
        assert_eq!(b.cursor, 4);
    }

    #[test]
    fn input_buffer_insert_inside_placeholder_lands_after_it() {
        let mut b = InputBuffer::new();
        b.restore_document("a [Image #2] b", 5);
        b.insert_text("X", true);
        assert_eq!(b.text, "a [Image #2]X b");
        assert_eq!(b.cursor, 13);
    }

    #[test]
    fn input_buffer_set_document_repairs_token_edit() {
        let mut b = InputBuffer::new();
        b.restore_document("x [Pasted text #1 +2 lines] y", 0);
        // Typing over the middle of the token replaces the token whole.
        b.set_document("x [Pasted text #1 +999 lines] y", 20);
        assert_eq!(b.text, "x 999 y");
        assert_eq!(b.cursor, 5);
        // With no placeholder in the old text, a set is direct.
        b.set_text("plain text");
        assert_eq!(b.text, "plain text");
        assert_eq!(b.cursor, 5);
    }

    #[test]
    fn input_buffer_delete_and_cut_expand_to_placeholder() {
        let mut b = InputBuffer::new();
        b.restore_document("a [Image #1] b [Image #2] c", 0);
        let ((text, cursor), data) = b.cut_tokens(&[(5, 13)], SelectionKind::Chars);
        assert_eq!(data.text, "[Image #1] ");
        assert_eq!(text, "a b [Image #2] c");
        assert_eq!(cursor, 2);
        b.restore_document("a [Image #1] b", 4);
        assert_eq!(b.delete(1), "[Image #1]");
        assert_eq!(b.text, "a  b");
        assert_eq!(b.cursor, 2);
    }

    #[test]
    fn input_buffer_paste_cursor_modes() {
        let mut b = InputBuffer::new();
        let data = ClipboardData { text: "XY".to_string(), kind: SelectionKind::Chars };
        b.restore_document("ab", 1);
        b.paste_clipboard_data(&data, PasteMode::Emacs, 1);
        assert_eq!(b.text, "aXYb");
        assert_eq!(b.cursor, 3);
        // Vi-after: lands after the char at the cursor, cursor on the last pasted char.
        b.restore_document("ab", 0);
        b.paste_clipboard_data(&data, PasteMode::ViAfter, 1);
        assert_eq!(b.text, "aXYb");
        assert_eq!(b.cursor, 2);
        assert_eq!(b.document_before_paste, Some(("ab".to_string(), 0)));
    }

    #[test]
    fn shell_mark_rewrites_leading_bang() {
        let frags: Fragments = vec![("".to_string(), "!ls".to_string())];
        let (out, s2d, d2s) = shell_mark(&frags, 0);
        assert_eq!(out[0], ("class:prompt.shell".to_string(), "! ".to_string()));
        assert_eq!(out[1], ("".to_string(), "l".to_string()));
        assert_eq!(out[2], ("".to_string(), "s".to_string()));
        assert_eq!(s2d, vec![0, 2, 3, 4]);
        assert_eq!(d2s, vec![0, 1, 1, 2, 3]);
        // "!!" takes two.
        let (out2, s2d2, _) = shell_mark(&vec![("".to_string(), "!!x".to_string())], 0);
        assert_eq!(out2[0].1, "!! ");
        assert_eq!(s2d2, vec![0, 1, 3, 4]);
        // Not the first line, or no leading bang: untouched, identity maps.
        let frags3: Fragments = vec![("s".to_string(), "hi".to_string())];
        let (out3, s3, d3) = shell_mark(&frags3, 1);
        assert_eq!(out3, frags3);
        assert_eq!(s3, vec![0, 1, 2]);
        assert_eq!(d3, vec![0, 1, 2]);
    }

    #[test]
    fn log_mouse_and_content_dispatch() {
        let mut lc = LogConsole::new(40);
        lc.print_text("", "one\ntwo\nthree\nfour\nfive\nsix\n");
        assert!(log_mouse(
            &mut lc.log,
            &MouseEvent { kind: MouseKind::ScrollUp, button_left: false, y: 0, x: 0 }
        ));
        assert!(lc.log.offset > 0);
        assert!(!log_mouse(
            &mut lc.log,
            &MouseEvent { kind: MouseKind::Down, button_left: false, y: 0, x: 0 }
        ));
        assert!(!log_mouse(
            &mut lc.log,
            &MouseEvent { kind: MouseKind::Other, button_left: true, y: 0, x: 0 }
        ));
        let view = log_content(&mut lc.log, 40, 2);
        assert_eq!(lc.log.width, 40);
        assert!(view.len() <= 2);
    }

    #[test]
    fn picker_body_marks_selection_and_stacks_details() {
        let rows = vec![
            ("short".to_string(), "a very long detail that will not fit beside".to_string()),
            ("other".to_string(), String::new()),
        ];
        let out = picker_body("Pick", &rows, &[0, 1], 0, 30, "", "enter select", None);
        let text: String = out.iter().map(|(_, t)| t.as_str()).collect();
        assert!(text.contains(" ❯ short"), "{text}");
        // Short list with a detail too wide for the room: it goes under the label.
        assert!(text.contains("a very long detail"), "{text}");
        assert!(text.contains("other"), "{text}");
        assert!(text.contains("enter select"), "{text}");
        let empty = picker_body("Pick", &rows, &[], 0, 30, "", "hint", None);
        let etext: String = empty.iter().map(|(_, t)| t.as_str()).collect();
        assert!(etext.contains("nothing matches"), "{etext}");
    }

    #[test]
    fn select_state_filter_typed_and_actions() {
        let rows = vec![
            ("/model".to_string(), "switch".to_string()),
            ("/mode".to_string(), "also".to_string()),
            ("/help".to_string(), String::new()),
        ];
        let mut s = SelectState::new(
            "Command",
            rows,
            0,
            true,
            Some(("Use {}".to_string(), "custom".to_string())),
        );
        assert_eq!(s.enter(), SelectOutcome::Pick(Some(0)));
        s.type_char('m');
        s.type_char('o');
        s.type_char('d');
        // Typed text that is no label exactly is offered as a row of its own.
        assert!(s.offered());
        assert_eq!(s.shown(), vec![0, 1, 3]);
        assert_eq!(s.every()[3].0, "Use mod");
        s.at = 3;
        assert_eq!(s.enter(), SelectOutcome::Typed("mod".to_string()));
        assert_eq!(s.action("delete"), SelectOutcome::Action("delete".to_string(), None));
        s.at = 0;
        assert_eq!(s.action("delete"), SelectOutcome::Action("delete".to_string(), Some(0)));
        s.backspace();
        assert_eq!(s.filter, "mo");
        // A label typed exactly suppresses the typed row.
        let mut s2 = SelectState::new(
            "Command",
            vec![("/model".to_string(), String::new()), ("/mode".to_string(), String::new())],
            99,
            true,
            Some(("Use {}".to_string(), "custom".to_string())),
        );
        assert_eq!(s2.at, 1); // initial clamped
        for c in "/mode".chars() {
            s2.type_char(c);
        }
        assert!(!s2.offered());
        assert_eq!(s2.shown(), vec![0, 1]);
        s2.step(-99);
        assert_eq!(s2.at, 0); // clamped, not wrapped
        // confirm: two rows, not filterable, typing does nothing.
        let mut c = confirm_state("Proceed?", "Yes", "No");
        assert!(!c.filterable);
        c.type_char('x');
        assert_eq!(c.filter, "");
        assert_eq!(c.enter(), SelectOutcome::Pick(Some(0)));
    }

    #[test]
    fn select_key_moves_filters_and_finishes() {
        let rows: Vec<(String, String)> =
            (0..25).map(|i| (format!("row{i}"), String::new())).collect();
        let mut s = SelectState::new("Pick", rows, 0, true, None);
        assert_eq!(select_key(&mut s, SelectKey::Down), SelectKeyResult::Continue);
        assert_eq!(s.at, 1);
        assert_eq!(select_key(&mut s, SelectKey::PageDown), SelectKeyResult::Continue);
        assert_eq!(s.at, 11);
        assert_eq!(select_key(&mut s, SelectKey::PageUp), SelectKeyResult::Continue);
        assert_eq!(s.at, 1);
        assert_eq!(select_key(&mut s, SelectKey::Up), SelectKeyResult::Continue);
        assert_eq!(s.at, 0);
        // Typing filters; Enter picks the highlighted match.
        for ch in "row2".chars() {
            assert_eq!(select_key(&mut s, SelectKey::Char(ch)), SelectKeyResult::Continue);
        }
        assert_eq!(s.shown(), vec![2, 20, 21, 22, 23, 24]);
        assert_eq!(
            select_key(&mut s, SelectKey::Enter),
            SelectKeyResult::Done(SelectOutcome::Pick(Some(2)))
        );
        // Backspace widens the filter again; Cancel ends without a pick.
        assert_eq!(select_key(&mut s, SelectKey::Backspace), SelectKeyResult::Continue);
        assert_eq!(s.filter, "row");
        assert_eq!(select_key(&mut s, SelectKey::Cancel), SelectKeyResult::Cancel);
        // Enter with nothing shown finishes with no pick (upstream's None).
        let mut empty = SelectState::new("Pick", vec![("only".to_string(), String::new())], 0, true, None);
        for ch in "zzz".chars() {
            select_key(&mut empty, SelectKey::Char(ch));
        }
        assert!(empty.shown().is_empty());
        assert_eq!(
            select_key(&mut empty, SelectKey::Enter),
            SelectKeyResult::Done(SelectOutcome::Pick(None))
        );
    }

    #[test]
    fn ask_state_editing_paste_and_values() {
        // Visible: typed text is trimmed on Enter; empty is None.
        let mut a = AskState::new("", false);
        for ch in "  hello world ".chars() {
            assert_eq!(ask_key(&mut a, AskKey::Char(ch)), AskKeyResult::Continue);
        }
        assert_eq!(a.text, "  hello world ");
        assert_eq!(a.display(), "  hello world ");
        assert_eq!(ask_key(&mut a, AskKey::Enter), AskKeyResult::Finished(Some("hello world".to_string())));
        let mut empty = AskState::new("", false);
        assert_eq!(ask_key(&mut empty, AskKey::Enter), AskKeyResult::Finished(None));
        assert_eq!(ask_key(&mut empty, AskKey::Cancel), AskKeyResult::Finished(None));

        // Cursor movement, backspace/delete, emacs keys.
        let mut b = AskState::new("hello", false);
        assert_eq!(b.cursor, 5);
        ask_key(&mut b, AskKey::Left);
        ask_key(&mut b, AskKey::Left);
        ask_key(&mut b, AskKey::Backspace);
        assert_eq!((b.text.as_str(), b.cursor), ("helo", 2));
        ask_key(&mut b, AskKey::Delete);
        assert_eq!(b.text, "heo");
        ask_key(&mut b, AskKey::Char('x'));
        assert_eq!((b.text.as_str(), b.cursor), ("hexo", 3));
        ask_key(&mut b, AskKey::Home);
        assert_eq!(ask_key(&mut b, AskKey::DeleteToEnd), AskKeyResult::Continue);
        assert_eq!(b.text, "");

        let mut c = AskState::new("foo bar  ", false);
        ask_key(&mut c, AskKey::DeleteWordBack);
        assert_eq!((c.text.as_str(), c.cursor), ("foo ", 4));
        ask_key(&mut c, AskKey::ClearBeforeCursor);
        assert_eq!((c.text.as_str(), c.cursor), ("", 0));

        // Paste: visible collapses whitespace runs to one space.
        let mut d = AskState::new("a", false);
        ask_key(&mut d, AskKey::Paste("b\n  c\td ".to_string()));
        assert_eq!(d.text, "ab c d");

        // Hidden: dots per character, value drops all whitespace, paste too.
        let mut h = AskState::new("", true);
        for ch in "sk-1 2".chars() {
            ask_key(&mut h, AskKey::Char(ch));
        }
        assert_eq!(h.display(), "••••••");
        assert_eq!(h.cursor_col(), 6);
        assert_eq!(h.value(), Some("sk-12".to_string()));
        let mut h2 = AskState::new("", true);
        ask_key(&mut h2, AskKey::Paste("a b\nc ".to_string()));
        assert_eq!(h2.text, "abc");
        assert_eq!(h2.value(), Some("abc".to_string()));
    }

    #[test]
    fn wait_body_spins_and_truncates_tail() {
        // No tail: just the spinning line, no ctrl+o offer.
        let body = wait_body("working", 0.0, false, "", 80, 24, false);
        assert_eq!(body, " ◜ working  0s · esc to stop waiting");
        // Spin advances every 1/8s; duration formats m:ss.
        let body = wait_body("working", 65.0, false, "", 80, 24, true);
        assert!(body.starts_with(' '));
        assert!(body.contains("1m 05s · esc to stop waiting · ctrl+o all of it"), "{body}");

        // Tail truncation: last TAIL_LINES with a +N header (header counted in).
        let tail: String = (0..10).map(|i| format!("line{i}")).collect::<Vec<_>>().join("\n");
        let body = wait_body("w", 0.0, false, &tail, 80, 24, true);
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 1 + 1 + (TAIL_LINES - 1));
        assert_eq!(lines[1], "   │ … +6 lines");
        assert_eq!(lines[2], "   │ line6");
        assert_eq!(lines[5], "   │ line9");
        // Whole (ctrl+o): keep rows-6, nothing truncated here.
        let whole = wait_body("w", 0.0, true, &tail, 80, 24, true);
        assert_eq!(whole.lines().count(), 11);
        assert!(whole.contains("line0"));
        // Trailing newlines and empty tails make no phantom lines.
        assert_eq!(wait_body("w", 0.0, false, "a\n\n", 80, 24, true).lines().count(), 2);

        // OSC stripped, tabs expanded to stops of 4.
        let body = wait_body("w", 0.0, false, "\x1b]8;;http://x\x07link\tY", 80, 24, true);
        let last = body.lines().last().unwrap();
        assert_eq!(last, "   │ link    Y");
        // Long lines fit the width.
        let long = "x".repeat(200);
        let body = wait_body("w", 0.0, false, &long, 40, 24, true);
        assert!(cwidth(body.lines().last().unwrap()) <= 40);
    }

    #[test]
    fn suggest_menu_commands_and_files() {
        let commands = vec![
            ("/model".to_string(), "switch".to_string()),
            ("/mode".to_string(), "also".to_string()),
            ("/help".to_string(), "keys".to_string()),
        ];
        let menu = suggest_menu("/mo", &commands, None);
        assert_eq!(menu.iter().map(|m| m.0.as_str()).collect::<Vec<_>>(), vec!["/model", "/mode"]);
        let inside = suggest_menu("/el", &commands, None);
        assert_eq!(
            inside.iter().map(|m| m.0.as_str()).collect::<Vec<_>>(),
            vec!["/model", "/help"]
        );
        let files = |word: &str, _n: usize| vec![format!("src/{word}.rs"), "docs/".to_string()];
        let fmenu = suggest_menu("see @sr", &commands, Some(&files));
        assert_eq!(fmenu[0].0, "@src/sr.rs ");
        assert_eq!(fmenu[1].0, "@docs/");
        assert_eq!(fmenu[1].2, "folder");
        assert!(suggest_menu("plain words", &commands, None).is_empty());
    }

    #[test]
    fn accept_menu_replaces_the_word_and_keeps_folders_open() {
        let mut b = InputBuffer::new();
        b.restore_document("look at @sr", 11);
        let menu = vec![("@src/sr.rs ".to_string(), "src/sr.rs".to_string(), String::new())];
        let (inserted, closed) = accept_menu(&mut b, &menu, 0).unwrap();
        assert_eq!(inserted, "@src/sr.rs ");
        assert!(closed);
        assert_eq!(b.text, "look at @src/sr.rs ");
        assert_eq!(b.cursor, 19);
        let folder = vec![("@docs/".to_string(), "docs/".to_string(), "folder".to_string())];
        let (_, closed) = accept_menu(&mut b, &folder, 0).unwrap();
        assert!(!closed);
    }

    #[test]
    fn give_back_and_placeholder_span() {
        assert_eq!(give_back_text("again", "typed"), ("again\n\ntyped".to_string(), 5));
        assert_eq!(give_back_text("again", "  "), ("again".to_string(), 5));
        let text = "a [Image #1] b";
        assert_eq!(placeholder_span(text, 5, true), Some((2, 12)));
        assert_eq!(placeholder_span(text, 5, false), Some((2, 12)));
        assert_eq!(placeholder_span(text, 12, true), Some((2, 12)));
        assert_eq!(placeholder_span(text, 2, true), None);
        assert_eq!(placeholder_span(text, 12, false), None);
    }

    #[test]
    fn find_state_transitions() {
        let mut lc = LogConsole::new(40);
        lc.print_text("", "alpha\nbeta\nalpha beta\n");
        let mut f = FindState::new();
        assert_eq!(
            f.start(false),
            Some("Search works on the full screen; scroll the terminal back instead")
        );
        assert_eq!(f.mode, None);
        assert_eq!(f.start(true), None);
        assert_eq!(f.mode, Some(FindMode::Typing));
        f.query = "alpha".to_string();
        f.changed(&mut lc.log);
        assert_eq!(f.found.1, 2);
        f.step(&mut lc.log, 1);
        assert_eq!(f.found.1, 2);
        f.mode = Some(FindMode::Moving);
        f.changed(&mut lc.log); // typing again: back to Typing, staying on the match
        assert_eq!(f.mode, Some(FindMode::Typing));
        f.end(Some(&mut lc.log));
        assert_eq!(f.mode, None);
        assert_eq!(lc.log.query, "");
    }
}
