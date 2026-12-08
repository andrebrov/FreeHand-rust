//! Port of the pure state logic from upstream `tui.py`: `ScreenLog`, plus
//! `editor_command` and `copy_to_clipboard`.
//!
//! The prompt_toolkit `Window`/`LogControl` rendering is not ported; a ratatui
//! view will call [`ScreenLog::view`] instead. Likewise `_parse` strips OSC and
//! ANSI sequences and yields one plain fragment, losing SGR colours for now
//! (plain text is preserved for search/selection).

use crate::ui::{cells, cwidth, highlight, now_secs};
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
}
