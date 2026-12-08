//! Terminal appearance reports share the keyboard's input stream, including while a picker is open.
//!
//! Ports the pure core of upstream `terminal_theme.py`: `ColorParser` (which keeps reports out of key bindings
//! without treating pasted escape sequences as terminal reports) and `TerminalTheme`'s mode-2031 negotiation
//! state machine. The prompt_toolkit wiring itself (`Vt100Parser` subclassing, swapping `input.vt100_parser`)
//! has no counterpart here: crossterm delivers key events already parsed, so the caller feeds raw input chunks
//! through `ColorParser` and writes back the raw strings the `ThemeNegotiator` hands out.

use crate::style;

pub const REPORT_STARTS: [&str; 3] = ["\x1b[?997;", "\x1b[?2031;", "\x1b]11;"];
pub const PASTE_START: &str = "\x1b[200~";
pub const PASTE_END: &str = "\x1b[201~";

/// One matched terminal report: the three capture groups of upstream's `_REPORT`
/// (colour-scheme `997`, mode `2031`, OSC 11 background), exactly one of them set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub scheme: Option<String>,
    pub mode: Option<String>,
    pub background: Option<String>,
}

/// What `ColorParser::feed`/`flush` hand back: ordinary key input to pass on, or a terminal report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseEvent {
    Keys(String),
    Report(Report),
}

/// Match a complete report at the start of *s*, returning it and the consumed byte length.
/// Mirrors `\x1b\[\?997;([0-9;]*)n | \x1b\[\?2031;([0-9;]*)\$y | \x1b\]11;([^\x07\x1b]*)(?:\x07|\x1b\\)`.
fn match_report(s: &str) -> Option<(Report, usize)> {
    for (prefix, terminator, slot) in [
        ("\x1b[?997;", "n", 0usize),
        ("\x1b[?2031;", "$y", 1usize),
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let digits: usize = rest.bytes().take_while(|b| b.is_ascii_digit() || *b == b';').count();
            if let Some(after) = rest[digits..].strip_prefix(terminator) {
                let _ = after;
                let value = rest[..digits].to_string();
                let report = match slot {
                    0 => Report { scheme: Some(value), mode: None, background: None },
                    _ => Report { scheme: None, mode: Some(value), background: None },
                };
                return Some((report, prefix.len() + digits + terminator.len()));
            }
            return None;
        }
    }
    if let Some(rest) = s.strip_prefix("\x1b]11;") {
        let body_end = rest.find(['\x07', '\x1b'])?;
        let (body, consumed) = if rest[body_end..].starts_with("\x07") {
            (&rest[..body_end], "\x1b]11;".len() + body_end + 1)
        } else if rest[body_end..].starts_with("\x1b\\") {
            (&rest[..body_end], "\x1b]11;".len() + body_end + 2)
        } else {
            return None;
        };
        return Some((
            Report { scheme: None, mode: None, background: Some(body.to_string()) },
            consumed,
        ));
    }
    None
}

/// Whether *s* fully matches the partial-report shapes upstream holds back for:
/// `\x1b\[\?997;[0-9;]* | \x1b\[\?2031;[0-9;]*\$? | \x1b\]11;[^\x07\x1b]*\x1b?`.
fn is_partial_report(s: &str) -> bool {
    for (prefix, allow_dollar) in [("\x1b[?997;", false), ("\x1b[?2031;", true)] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let digits: usize = rest.bytes().take_while(|b| b.is_ascii_digit() || *b == b';').count();
            let tail = &rest[digits..];
            return tail.is_empty() || (allow_dollar && tail == "$");
        }
    }
    if let Some(rest) = s.strip_prefix("\x1b]11;") {
        let body = rest.strip_suffix('\x1b').unwrap_or(rest);
        return !body.contains(['\x07', '\x1b']);
    }
    false
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// Keep reports out of key bindings without treating pasted escape sequences as terminal reports.
///
/// Feed raw input as it arrives; complete reports are lifted out as `ParseEvent::Report` and everything else
/// is handed back as `ParseEvent::Keys`. An incomplete report at the end of a chunk is held in `pending`
/// until more input (or `flush`) decides it. Inside a bracketed paste every byte is keys, report-looking
/// sequences included, until the paste-end marker.
#[derive(Debug, Default)]
pub struct ColorParser {
    pending: String,
    in_paste: bool,
}

impl ColorParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reset the pending buffer (and paste state), as upstream's `reset` clears `pending` before delegating.
    pub fn reset(&mut self) {
        self.pending.clear();
        self.in_paste = false;
    }

    pub fn in_bracketed_paste(&self) -> bool {
        self.in_paste
    }

    pub fn feed(&mut self, data: &str) -> Vec<ParseEvent> {
        self.pending.push_str(data);
        let mut events = Vec::new();
        while !self.pending.is_empty() {
            if self.in_paste {
                match self.pending.find(PASTE_END) {
                    Some(idx) => {
                        let end = idx + PASTE_END.len();
                        events.push(ParseEvent::Keys(self.pending[..end].to_string()));
                        self.pending.drain(..end);
                        self.in_paste = false;
                    }
                    None => {
                        // Hold back a trailing partial paste-end marker; emit the rest as keys.
                        let hold = partial_suffix_len(&self.pending, PASTE_END);
                        let emit_end = self.pending.len() - hold;
                        if emit_end > 0 {
                            events.push(ParseEvent::Keys(self.pending[..emit_end].to_string()));
                            self.pending.drain(..emit_end);
                        }
                        break;
                    }
                }
                continue;
            }
            if let Some((report, consumed)) = match_report(&self.pending) {
                self.pending.drain(..consumed);
                events.push(ParseEvent::Report(report));
            } else if self.pending.starts_with(PASTE_START) {
                self.pending.drain(..PASTE_START.len());
                events.push(ParseEvent::Keys(PASTE_START.to_string()));
                self.in_paste = true;
            } else if REPORT_STARTS.iter().chain([PASTE_START].iter()).any(|start| start.starts_with(self.pending.as_str())) {
                break;
            } else if char_len(&self.pending) <= 256 && is_partial_report(&self.pending) {
                break;
            } else {
                let end = match self.pending[1..].find('\x1b') {
                    Some(idx) => idx + 1,
                    None => self.pending.len(),
                };
                events.push(ParseEvent::Keys(self.pending[..end].to_string()));
                self.pending.drain(..end);
            }
        }
        events
    }

    /// Release a held-back non-report (a lone Esc must still work), keeping an incomplete report pending:
    /// it may span reads longer than the Escape-key timeout.
    pub fn flush(&mut self) -> Vec<ParseEvent> {
        let partial_report = REPORT_STARTS.iter().any(|start| self.pending.starts_with(start))
            || (char_len(&self.pending) >= 3
                && REPORT_STARTS.iter().any(|start| start.starts_with(self.pending.as_str())));
        let mut events = Vec::new();
        if !self.pending.is_empty() && !partial_report {
            events.push(ParseEvent::Keys(std::mem::take(&mut self.pending)));
        }
        events
    }
}

/// Length of the longest suffix of *s* that is a proper prefix of *marker* (held back while pasting).
fn partial_suffix_len(s: &str, marker: &str) -> usize {
    let max = (marker.len() - 1).min(s.len());
    for len in (1..=max).rev() {
        if s.is_char_boundary(s.len() - len) && marker.starts_with(&s[s.len() - len..]) {
            return len;
        }
    }
    0
}

/// Negotiate mode 2031; unsupported terminals still answer explicit OSC 11 refreshes if they can.
///
/// The IO-free half of upstream's `TerminalTheme`: each method returns the raw strings to write to the
/// terminal, and `report` returns the theme name to switch to (`changed(name)` upstream) when one is decided.
#[derive(Debug, Default)]
pub struct ThemeNegotiator {
    pub auto: bool,
    pub mode: Option<String>,
    pub owns_mode: bool,
    /// Whether a real input parser was attached upstream (false for plain-text output): writes are suppressed.
    pub attached: bool,
}

impl ThemeNegotiator {
    pub fn new(attached: bool) -> Self {
        Self { attached, ..Default::default() }
    }

    fn gated(&self, writes: Vec<String>) -> Vec<String> {
        if self.attached { writes } else { Vec::new() }
    }

    pub fn set_auto(&mut self, on: bool) -> Vec<String> {
        if self.auto == on {
            return Vec::new();
        }
        self.auto = on;
        if on {
            if self.mode.is_none() {
                self.gated(vec!["\x1b[?2031$p".to_string()])
            } else {
                self.subscribe()
            }
        } else if self.owns_mode {
            self.owns_mode = false;
            self.gated(vec!["\x1b[?2031l".to_string()])
        } else {
            Vec::new()
        }
    }

    pub fn subscribe(&mut self) -> Vec<String> {
        if !self.auto || !matches!(self.mode.as_deref(), Some("1" | "2" | "3")) {
            return Vec::new();
        }
        let mut writes = Vec::new();
        if self.mode.as_deref() == Some("2") && !self.owns_mode {
            writes.push("\x1b[?2031h".to_string());
            self.owns_mode = true;
        }
        writes.push("\x1b[?996n".to_string());
        self.gated(writes)
    }

    pub fn refresh(&self) -> Vec<String> {
        self.gated(vec!["\x1b]11;?\x1b\\".to_string()])
    }

    /// Handle one report. Returns the theme name to change to, if one is decided while auto is on.
    /// (Any writes the handling implies are in the second element, mirroring upstream's `subscribe()` call.)
    pub fn report(&mut self, report: &Report) -> (Option<String>, Vec<String>) {
        if let Some(mode) = &report.mode {
            if self.mode.is_none() {
                // Remember the original mode, not our own enablement.
                self.mode = Some(mode.clone());
                let writes = self.subscribe();
                return (None, writes);
            }
            return (None, Vec::new());
        }
        let mut name: Option<&str> = match report.scheme.as_deref() {
            Some("1") => Some("dark"),
            Some("2") => Some("light"),
            _ => None,
        };
        if let Some(background) = &report.background {
            name = style::background_theme(background);
        }
        if self.auto {
            (name.map(|n| n.to_string()), Vec::new())
        } else {
            (None, Vec::new())
        }
    }

    pub fn close(&mut self) -> Vec<String> {
        self.set_auto(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(events: &[ParseEvent]) -> String {
        events
            .iter()
            .map(|e| match e {
                ParseEvent::Keys(s) => s.as_str(),
                ParseEvent::Report(_) => "<report>",
            })
            .collect()
    }

    fn reports(events: &[ParseEvent]) -> Vec<Report> {
        events
            .iter()
            .filter_map(|e| match e {
                ParseEvent::Report(r) => Some(r.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn report_extracted_mid_stream() {
        let mut p = ColorParser::new();
        let events = p.feed("a\x1b[?997;1nb");
        assert_eq!(keys(&events), "a<report>b");
        let got = reports(&events);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].scheme.as_deref(), Some("1"));
        assert_eq!(got[0].mode, None);
        assert_eq!(got[0].background, None);
    }

    #[test]
    fn mode_and_osc11_reports() {
        let mut p = ColorParser::new();
        let events = p.feed("\x1b[?2031;2$y\x1b]11;rgb:0/0/0\x07rest");
        let got = reports(&events);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].mode.as_deref(), Some("2"));
        assert_eq!(got[1].background.as_deref(), Some("rgb:0/0/0"));
        assert_eq!(keys(&events), "<report><report>rest");
        // ST-terminated OSC 11
        let mut p = ColorParser::new();
        let events = p.feed("\x1b]11;rgb:ff/ff/ff\x1b\\");
        assert_eq!(reports(&events)[0].background.as_deref(), Some("rgb:ff/ff/ff"));
        assert!(p.pending.is_empty());
    }

    #[test]
    fn partial_report_held_across_feeds() {
        let mut p = ColorParser::new();
        assert!(p.feed("\x1b[?99").is_empty());
        let events = p.feed("7;2n");
        assert_eq!(reports(&events).len(), 1);
        assert_eq!(reports(&events)[0].scheme.as_deref(), Some("2"));
        // partial OSC 11 body held too
        let mut p = ColorParser::new();
        assert!(p.feed("\x1b]11;rgb:0/0").is_empty());
        let events = p.feed("/0\x07");
        assert_eq!(reports(&events)[0].background.as_deref(), Some("rgb:0/0/0"));
    }

    #[test]
    fn paste_protects_report_like_sequences() {
        let mut p = ColorParser::new();
        let events = p.feed("\x1b[200~\x1b[?997;1n\x1b[201~x");
        assert!(reports(&events).is_empty());
        assert_eq!(keys(&events), "\x1b[200~\x1b[?997;1n\x1b[201~x");
        // report after the paste ends is a report again
        let events = p.feed("\x1b[?997;2n");
        assert_eq!(reports(&events).len(), 1);
    }

    #[test]
    fn flush_releases_lone_esc_but_keeps_partial_report() {
        let mut p = ColorParser::new();
        p.feed("\x1b");
        assert_eq!(keys(&p.flush()), "\x1b");
        let mut p = ColorParser::new();
        p.feed("\x1b[?997;1");
        assert!(p.flush().is_empty());
        // still held: completing it yields the report
        let events = p.feed("n");
        assert_eq!(reports(&events).len(), 1);
    }

    #[test]
    fn plain_keys_pass_through_unchanged() {
        let mut p = ColorParser::new();
        let events = p.feed("hello\x1b[A world");
        assert_eq!(keys(&events), "hello\x1b[A world");
    }

    fn scheme_report(s: &str) -> Report {
        Report { scheme: Some(s.to_string()), mode: None, background: None }
    }

    #[test]
    fn negotiator_set_auto_queries_mode_once() {
        let mut t = ThemeNegotiator::new(true);
        assert_eq!(t.set_auto(true), ["\x1b[?2031$p"]);
        assert!(t.set_auto(true).is_empty());
    }

    #[test]
    fn negotiator_mode_report_remembered_and_subscribes() {
        let mut t = ThemeNegotiator::new(true);
        t.set_auto(true);
        let (name, writes) = t.report(&Report { scheme: None, mode: Some("2".into()), background: None });
        assert_eq!(name, None);
        // mode 2: we enable it (owns_mode) and query the scheme
        assert_eq!(writes, ["\x1b[?2031h", "\x1b[?996n"]);
        assert!(t.owns_mode);
        // a second mode report does not re-remember or re-subscribe
        let (_, writes) = t.report(&Report { scheme: None, mode: Some("1".into()), background: None });
        assert!(writes.is_empty());
        assert_eq!(t.mode.as_deref(), Some("2"));
    }

    #[test]
    fn negotiator_scheme_changes_only_in_auto() {
        let mut t = ThemeNegotiator::new(true);
        let (name, _) = t.report(&scheme_report("1"));
        assert_eq!(name, None);
        t.set_auto(true);
        let (name, _) = t.report(&scheme_report("1"));
        assert_eq!(name.as_deref(), Some("dark"));
        let (name, _) = t.report(&scheme_report("2"));
        assert_eq!(name.as_deref(), Some("light"));
        let (name, _) = t.report(&scheme_report("9"));
        assert_eq!(name, None);
    }

    #[test]
    fn negotiator_background_report_decodes_rgb() {
        let mut t = ThemeNegotiator::new(true);
        t.set_auto(true);
        let report = Report { scheme: None, mode: None, background: Some("rgb:ffff/ffff/ffff".into()) };
        let (name, _) = t.report(&report);
        assert_eq!(name.as_deref(), Some("light"));
    }

    #[test]
    fn negotiator_close_disables_owned_mode() {
        let mut t = ThemeNegotiator::new(true);
        t.set_auto(true);
        t.report(&Report { scheme: None, mode: Some("2".into()), background: None });
        assert_eq!(t.close(), ["\x1b[?2031l"]);
        assert!(!t.owns_mode);
        assert!(!t.auto);
        // mode 1/3 never owns: close writes nothing
        let mut t = ThemeNegotiator::new(true);
        t.set_auto(true);
        t.report(&Report { scheme: None, mode: Some("1".into()), background: None });
        assert!(t.close().is_empty());
    }

    #[test]
    fn negotiator_unattached_suppresses_writes() {
        let mut t = ThemeNegotiator::new(false);
        assert!(t.set_auto(true).is_empty());
        assert!(t.refresh().is_empty());
        let mut attached = ThemeNegotiator::new(true);
        assert_eq!(attached.refresh(), ["\x1b]11;?\x1b\\"]);
    }
}
