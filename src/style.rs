//! Port of upstream `style.py`: colours for the terminal, shared by the
//! scrollback and the input area.
//!
//! Two palettes: dark (the default) and light. `"theme": "light"` in the
//! config picks one; without a setting the terminal is asked for its
//! background colour (OSC 11), and `COLORFGBG` is the fallback.
//!
//! `rich_theme`/`syntax_theme`/`pt_style` upstream build rich/prompt_toolkit
//! objects; here they return the same name → style-spec mappings as
//! `serde_json::Map`s, for the future ratatui renderer to consume.

use once_cell::sync::Lazy;
use regex::Regex;
use std::sync::OnceLock;

fn with_spectrum(roles: serde_json::Value, stops: &str) -> serde_json::Value {
    let mut roles = roles;
    for (i, c) in stops.split_whitespace().enumerate() {
        roles.as_object_mut().unwrap().insert(format!("s{}", i + 1), serde_json::Value::String(c.to_string()));
    }
    roles
}

/// A palette with the logo's ribbon in it as s1..s8, from its left tip to its
/// right one (`meter.spectrum`).
pub static PALETTES: Lazy<Vec<(&'static str, serde_json::Value)>> = Lazy::new(|| {
    vec![
        (
            "dark",
            with_spectrum(
                serde_json::json!({
                    "accent": "#A48BFF", "text": "#F5F5F2", "dim": "#9C9CA1", "rule": "#55555C", "ok": "#5CC98B",
                    "err": "#FF6B6B", "warn": "#F2B84B", "code": "#8FB6FF", "shell": "#FF4D8D", "str": "#9AD9AE", "num": "#EDC27A",
                    "add_bg": "#14361F", "del_bg": "#451A20", "add": "#7EE2A8", "del": "#FFA8B4", "band": "#26262B",
                }),
                "#FFC42E #FF8A2A #FF4A4A #FF4D8D #D43DD0 #7A4DFF #3A78FF #22C3F3",
            ),
        ),
        // on paper the stops are a little deeper, so that a thin stroke in the
        // lightest of them does not vanish
        (
            "light",
            with_spectrum(
                serde_json::json!({
                    "accent": "#6B3FF2", "text": "#0B0B0C", "dim": "#66666B", "rule": "#B4B4AE", "ok": "#1A7F37",
                    "err": "#CF222E", "warn": "#8F5F00", "code": "#2A5FD1", "shell": "#D92A5E", "str": "#22723F", "num": "#8A5300",
                    "add_bg": "#DCF3E0", "del_bg": "#FBE2E0", "add": "#1A7F37", "del": "#CF222E", "band": "#E9E9E4",
                }),
                "#D49400 #E86A0C #EC3B3B #EC3A7C #C232BE #6B3FF2 #2F6BF0 #0FA3D6",
            ),
        ),
    ]
});

pub fn palette(name: &str) -> Option<&'static serde_json::Value> {
    PALETTES.iter().find(|(n, _)| *n == name).map(|(_, p)| p)
}

pub const THEMES: &[&str] = &["auto", "dark", "light"];

fn pal(p: &serde_json::Value, key: &str) -> String {
    p.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string()
}

fn spec_map(pairs: Vec<(&str, String)>) -> serde_json::Map<String, serde_json::Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), serde_json::Value::String(v))).collect()
}

/// Decode an OSC 11 RGB reply, whether read at startup or through the
/// interactive input parser: `"dark"`, `"light"`, or `None` when malformed.
pub fn background_theme(reply: &str) -> Option<&'static str> {
    static RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"^(?:\x1b\]11;)?rgb:([0-9a-fA-F]{1,4})/([0-9a-fA-F]{1,4})/([0-9a-fA-F]{1,4})(?:\x07|\x1b\\)?$")
            .unwrap()
    });
    let caps = RE.captures(reply)?;
    let mut rgb = [0.0f64; 3];
    for (i, x) in caps.iter().skip(1).map(|m| m.unwrap().as_str()).enumerate() {
        let v = u32::from_str_radix(x, 16).ok()? as f64;
        rgb[i] = v / (16u32.pow(x.len() as u32) - 1) as f64;
    }
    let (r, g, b) = (rgb[0], rgb[1], rgb[2]);
    Some(if 0.2126 * r + 0.7152 * g + 0.0722 * b > 0.5 { "light" } else { "dark" })
}

static ASKED: OnceLock<Option<&'static str>> = OnceLock::new();

/// The palette for *setting*: dark or light as named, else ("auto", or none)
/// by the terminal's background.
pub fn detect(setting: Option<&str>) -> String {
    if let Some(s) = setting {
        if palette(s).is_some() {
            return s.to_string();
        }
    }
    let asked = ASKED.get_or_init(|| ask_background(0.2));
    if let Some(theme) = asked {
        return theme.to_string();
    }
    let fgbg = std::env::var("COLORFGBG").unwrap_or_default();
    let background: Result<i64, _> = fgbg.rsplit(';').next().unwrap_or("").trim().parse();
    match background {
        Ok(bg) if bg == 7 || bg == 15 => "light".to_string(),
        _ => "dark".to_string(),
    }
}

/// Ask the terminal for its background colour (OSC 11): "dark", "light", or
/// `None` when it does not answer (not a tty, no reply within *timeout*
/// seconds). Unix only; elsewhere always `None`.
pub fn ask_background(timeout: f64) -> Option<&'static str> {
    #[cfg(unix)]
    {
        ask_background_unix(timeout)
    }
    #[cfg(not(unix))]
    {
        let _ = timeout;
        None
    }
}

#[cfg(unix)]
fn ask_background_unix(timeout: f64) -> Option<&'static str> {
    use std::io::Write;
    let mut reply: Vec<u8> = Vec::new();
    unsafe {
        if libc::isatty(0) == 0 || libc::isatty(1) == 0 {
            return None;
        }
        let mut old: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut old) != 0 {
            return None;
        }
        let mut raw = old;
        raw.c_lflag &= !(libc::ECHO | libc::ICANON);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(timeout.max(0.0));
        let mut failed = false;
        if libc::tcsetattr(0, libc::TCSADRAIN, &raw) != 0 {
            return None;
        }
        let result = (|| {
            let mut out = std::io::stdout().lock();
            out.write_all(b"\x1b]11;?\x1b\\").map_err(|_| ())?;
            out.flush().map_err(|_| ())?;
            while std::time::Instant::now() < deadline
                && !reply.ends_with(b"\x07")
                && !reply.ends_with(b"\x1b\\")
            {
                let remaining = (deadline - std::time::Instant::now()).as_millis().min(i32::MAX as u128) as i32;
                let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
                let ready = libc::poll(&mut pfd, 1, remaining);
                if ready <= 0 {
                    break;
                }
                let mut buf = [0u8; 64];
                let n = libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len());
                if n <= 0 {
                    return Err(());
                }
                reply.extend_from_slice(&buf[..n as usize]);
            }
            Ok::<(), ()>(())
        })();
        failed = result.is_err();
        libc::tcsetattr(0, libc::TCSADRAIN, &old);
        if failed {
            return None;
        }
    }
    static RGB_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"rgb:[0-9a-fA-F]+/[0-9a-fA-F]+/[0-9a-fA-F]+").unwrap());
    let text = String::from_utf8_lossy(&reply);
    RGB_RE.find(&text).and_then(|m| background_theme(m.as_str()))
}

/// rich theme specs: name → style string, as upstream `rich_theme` builds.
pub fn rich_theme(p: &serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    spec_map(vec![
        ("accent", pal(p, "accent")),
        ("dim", pal(p, "dim")),
        ("rule", pal(p, "rule")),
        ("ok", pal(p, "ok")),
        ("err", pal(p, "err")),
        ("warn", pal(p, "warn")),
        ("shell", pal(p, "shell")),
        ("accent.bold", format!("bold {}", pal(p, "accent"))),
        ("shell.bold", format!("bold {}", pal(p, "shell"))),
        ("band", format!("on {}", pal(p, "band"))),
        ("title", "bold".into()),
        ("code", pal(p, "code")),
        ("diff.add", format!("on {}", pal(p, "add_bg"))),
        ("diff.del", format!("on {}", pal(p, "del_bg"))),
        ("diff.add.sign", format!("{} on {}", pal(p, "add"), pal(p, "add_bg"))),
        ("diff.del.sign", format!("{} on {}", pal(p, "del"), pal(p, "del_bg"))),
        ("diff.hunk", pal(p, "accent")),
        ("diff.file", "bold".into()),
        ("markdown.code", pal(p, "code")),
        ("markdown.code_block", "none".into()),
        ("markdown.h1", "bold italic underline".into()),
        ("markdown.h2", "bold".into()),
        ("markdown.h3", "bold".into()),
        ("markdown.h4", "bold".into()),
        ("markdown.h5", "bold".into()),
        ("markdown.h6", "bold".into()),
        ("markdown.link", format!("underline {}", pal(p, "accent"))),
        ("markdown.link_url", pal(p, "dim")),
        ("markdown.block_quote", format!("italic {}", pal(p, "dim"))),
        ("markdown.item.bullet", "none".into()),
        ("markdown.item.number", "none".into()),
        ("markdown.hr", pal(p, "rule")),
        ("markdown.table.border", pal(p, "rule")),
        ("markdown.table.header", "bold".into()),
    ])
}

/// Code-block token styles in the palette's own few colours, so they read the
/// same on a dark and on a light terminal (a ready-made theme such as monokai
/// is drawn for one background and is unreadable on the other). Token name →
/// style spec string, as upstream `syntax_theme` maps pygments tokens.
pub fn syntax_theme(p: &serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    spec_map(vec![
        ("Token", String::new()),
        ("Comment", format!("{} italic", pal(p, "dim"))),
        ("Keyword", pal(p, "accent")),
        ("Keyword.Constant", pal(p, "num")),
        ("Operator.Word", pal(p, "accent")),
        ("Name.Function", pal(p, "code")),
        ("Name.Class", pal(p, "code")),
        ("Name.Decorator", pal(p, "code")),
        ("Name.Tag", pal(p, "accent")),
        ("Name.Attribute", pal(p, "code")),
        ("Name.Builtin.Pseudo", "italic".into()),
        ("String", pal(p, "str")),
        ("Number", pal(p, "num")),
        ("Error", pal(p, "err")),
        ("Generic.Inserted", pal(p, "add")),
        ("Generic.Deleted", pal(p, "del")),
        ("Generic.Heading", "bold".into()),
        ("Generic.Subheading", pal(p, "accent")),
        ("Generic.Emph", "italic".into()),
        ("Generic.Strong", "bold".into()),
        ("Generic.Prompt", pal(p, "shell")),
    ])
}

/// prompt_toolkit style specs: class → style string, as upstream `pt_style` builds.
pub fn pt_style(p: &serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    spec_map(vec![
        ("rule", pal(p, "rule")),
        ("rule.shell", pal(p, "shell")),
        ("prompt", pal(p, "dim")),
        ("prompt.shell", format!("{} bold", pal(p, "shell"))),
        ("placeholder", pal(p, "dim")),
        ("dim", pal(p, "dim")),
        ("accent", pal(p, "accent")),
        ("accent.bold", format!("{} bold", pal(p, "accent"))),
        ("ok", pal(p, "ok")),
        ("err", pal(p, "err")),
        ("warn", pal(p, "warn")),
        ("bold", "bold".into()),
        ("shell", pal(p, "shell")),
        // not "menu": prompt_toolkit's own style gives that class a grey background
        ("suggest", String::new()),
        ("suggest.selected", format!("{} bold", pal(p, "accent"))),
        ("suggest.desc", pal(p, "dim")),
        ("suggest.desc.selected", pal(p, "accent")),
        ("suggest.mark", pal(p, "accent")),
        ("title", "bold".into()),
        ("flash", pal(p, "warn")),
        ("band", format!("bg:{}", pal(p, "band"))),
        ("key", pal(p, "accent")),
        // Ctrl-F's matches: every one underlined on a band, the one moved to in the accent
        ("search", format!("bg:{} {} underline", pal(p, "band"), pal(p, "warn"))),
        ("search.current", format!("bg:{} {} bold", pal(p, "accent"), pal(p, "band"))),
    ])
}

// ---- CJK-aware word tokenisation ----------------------------------------------------
//
// rich wraps at spaces, so a run of Chinese or Japanese text, which has none, is one "word": a sentence that does
// not fit the rest of a line moves to the next one whole and leaves the line half empty. Here every CJK character is
// a word of its own, with closing punctuation kept on its character and opening punctuation on the next one, so a
// line never starts with "，" or ends with "（". (Upstream monkeypatches `rich._wrap.words` with this.)

const CJK_RANGES: &[(u32, u32)] = &[
    (0x2e80, 0x2fff),
    (0x3040, 0x30ff),
    (0x3100, 0x31ff),
    (0x3400, 0x4dbf),
    (0x4e00, 0x9fff),
    (0xac00, 0xd7af),
    (0xf900, 0xfaff),
];
const OPEN: &str = "（「『【《〈〔［｛“‘";
const CLOSE: &str = "，。、；：！？）」』】》〉〕］｝”’…—·％";

fn is_cjk(c: char) -> bool {
    let n = c as u32;
    CJK_RANGES.iter().any(|(lo, hi)| *lo <= n && n <= *hi)
}

/// Split *text* into words as upstream's `_words` does: each `(start, end,
/// word)` in *character* indices (as Python `str` indexing counts), the word
/// including its surrounding whitespace.
pub fn cjk_words(text: &str) -> Vec<(usize, usize, String)> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < chars.len() {
        let start = pos;
        while pos < chars.len() && chars[pos].is_whitespace() {
            pos += 1;
        }
        let body_start = pos;
        if pos < chars.len() && (OPEN.contains(chars[pos]) || CLOSE.contains(chars[pos]) || is_cjk(chars[pos])) {
            while pos < chars.len() && OPEN.contains(chars[pos]) {
                pos += 1;
            }
            if pos < chars.len() && is_cjk(chars[pos]) {
                pos += 1;
                while pos < chars.len() && CLOSE.contains(chars[pos]) {
                    pos += 1;
                }
            } else {
                while pos < chars.len() && (OPEN.contains(chars[pos]) || CLOSE.contains(chars[pos])) {
                    pos += 1;
                }
            }
        } else {
            while pos < chars.len()
                && !chars[pos].is_whitespace()
                && !is_cjk(chars[pos])
                && !OPEN.contains(chars[pos])
                && !CLOSE.contains(chars[pos])
            {
                pos += 1;
            }
            while pos < chars.len() && CLOSE.contains(chars[pos]) {
                pos += 1;
            }
        }
        if pos == body_start {
            break; // only whitespace left: upstream's regex finds no further word
        }
        while pos < chars.len() && chars[pos].is_whitespace() {
            pos += 1;
        }
        out.push((start, pos, chars[start..pos].iter().collect()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palettes_carry_spectrum() {
        let dark = palette("dark").unwrap();
        let stops: Vec<&str> = (1..=8).map(|i| dark.get(&format!("s{i}")).unwrap().as_str().unwrap()).collect();
        assert_eq!(
            stops,
            vec!["#FFC42E", "#FF8A2A", "#FF4A4A", "#FF4D8D", "#D43DD0", "#7A4DFF", "#3A78FF", "#22C3F3"]
        );
        assert_eq!(palette("light").unwrap().get("s1").unwrap().as_str().unwrap(), "#D49400");
        assert_eq!(palette("nope"), None);
        assert_eq!(THEMES, ["auto", "dark", "light"]);
    }

    #[test]
    fn background_theme_decodes_rgb() {
        assert_eq!(background_theme("rgb:ffff/ffff/ffff"), Some("light"));
        assert_eq!(background_theme("rgb:0/0/0"), Some("dark"));
        assert_eq!(background_theme("\x1b]11;rgb:ff/00/00\x07"), Some("dark"));
        assert_eq!(background_theme("rgb:00/ff/00\x1b\\"), Some("light")); // luminance .7152 > .5
        assert_eq!(background_theme("rgb:zz/0/0"), None);
        assert_eq!(background_theme("rgb:fffff/0/0"), None);
        assert_eq!(background_theme(""), None);
    }

    #[test]
    fn detect_named_palette_wins() {
        assert_eq!(detect(Some("light")), "light");
        assert_eq!(detect(Some("dark")), "dark");
    }

    #[test]
    fn theme_specs_map_roles() {
        let p = palette("dark").unwrap();
        let rich = rich_theme(p);
        assert_eq!(rich.get("accent").unwrap().as_str().unwrap(), "#A48BFF");
        assert_eq!(rich.get("diff.add").unwrap().as_str().unwrap(), "on #14361F");
        assert_eq!(rich.get("diff.add.sign").unwrap().as_str().unwrap(), "#7EE2A8 on #14361F");
        assert_eq!(rich.get("markdown.h1").unwrap().as_str().unwrap(), "bold italic underline");
        let syntax = syntax_theme(p);
        assert_eq!(syntax.get("Comment").unwrap().as_str().unwrap(), "#9C9CA1 italic");
        assert_eq!(syntax.get("Generic.Prompt").unwrap().as_str().unwrap(), "#FF4D8D");
        let pt = pt_style(p);
        assert_eq!(pt.get("search").unwrap().as_str().unwrap(), "bg:#26262B #F2B84B underline");
        assert_eq!(pt.get("search.current").unwrap().as_str().unwrap(), "bg:#A48BFF #26262B bold");
        assert_eq!(pt.get("suggest").unwrap().as_str().unwrap(), "");
        assert!(!pt.contains_key("menu"));
    }

    #[test]
    fn cjk_words_split_each_character() {
        assert_eq!(
            cjk_words("hello 世界 test"),
            vec![
                (0, 6, "hello ".to_string()),
                (6, 7, "世".to_string()),
                (7, 9, "界 ".to_string()),
                (9, 13, "test".to_string()),
            ]
        );
        // closing punctuation stays on its character; opening joins the next
        assert_eq!(
            cjk_words("你好，世界"),
            vec![
                (0, 1, "你".to_string()),
                (1, 3, "好，".to_string()),
                (3, 4, "世".to_string()),
                (4, 5, "界".to_string()),
            ]
        );
        assert_eq!(cjk_words("（你）"), vec![(0, 3, "（你）".to_string())]);
        assert_eq!(cjk_words("  "), Vec::<(usize, usize, String)>::new());
        assert_eq!(cjk_words(""), Vec::<(usize, usize, String)>::new());
    }
}
