//! The logo in a terminal: the script f drawn as one thin stroke, the name beside it and the slogan under
//! the name.
//!
//! The mark is the centre line of the logo's ribbon (logo/script-f-sunset) plotted into braille cells, so it
//! stays a light, hand-drawn line at any font size. The spectrum runs along the stroke as it does in the
//! logo: from the left tip up over the loop, down the stem, round the lower loop and out to the right tip.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use crate::ui::{ramp, spectrum};

pub const MARK: [&str; 6] = [
    "   ⢰⠋⢳",
    "   ⢸ ⡼",
    "   ⣼⠞⠁",
    "⣠⠴⠚⣇⣠⠤⠖⠒⠂",
    " ⡴⢋⡇",
    " ⢧⡼",
];

// how far along the stroke each cell is: 0 the left tip, z the right one
pub const ALONG: [&str; 6] = [
    "   eca",
    "   g 7",
    "   i55",
    "123wwxyzz",
    " tvv",
    " ro",
];

pub const WIDTH: usize = 9;
pub const NAME: &str = "Freehand";
pub const SLOGAN: &str = "Give the model a freehand!";
const SCALE: &str = "0123456789abcdefghijklmnopqrstuvwxyz";

fn hex_color(hex: &str) -> Color {
    let h = hex.trim_start_matches('#');
    if h.len() == 6 {
        let r = u8::from_str_radix(&h[0..2], 16).unwrap_or(0);
        let g = u8::from_str_radix(&h[2..4], 16).unwrap_or(0);
        let b = u8::from_str_radix(&h[4..6], 16).unwrap_or(0);
        Color::Rgb(r, g, b)
    } else {
        Color::Reset
    }
}

fn plain(line: &Line) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

fn prefixed(line: &Line) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = vec![Span::raw("  ".to_string())];
    for span in &line.spans {
        spans.push(Span::styled(span.content.to_string(), span.style));
    }
    Line::from(spans)
}

/// The f, a row of the terminal per entry, each padded to WIDTH.
pub fn mark(p: &Value) -> Vec<Line<'static>> {
    let stops = spectrum(p);
    let denom = (SCALE.len() - 1) as f64;
    MARK.iter()
        .zip(ALONG.iter())
        .map(|(cells, along)| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            for (ch, at) in cells.chars().zip(along.chars()) {
                if ch == ' ' {
                    spans.push(Span::raw(" ".to_string()));
                } else {
                    let idx = SCALE.find(at).unwrap_or(0) as f64;
                    let color = hex_color(&ramp(&stops, idx / denom));
                    spans.push(Span::styled(ch.to_string(), Style::default().fg(color)));
                }
            }
            let len = cells.chars().count();
            if len < WIDTH {
                spans.push(Span::raw(" ".repeat(WIDTH - len)));
            }
            Line::from(spans)
        })
        .collect()
}

/// The slogan, slanted as the logo sets it and in grey: the mark beside it is the one place the spectrum is.
pub fn slogan(p: &Value) -> Line<'static> {
    let dim = p.get("dim").and_then(|v| v.as_str()).unwrap_or("#ffffff");
    Line::from(Span::styled(
        SLOGAN.to_string(),
        Style::default().fg(hex_color(dim)).add_modifier(Modifier::ITALIC),
    ))
}

/// The welcome, a Line per row: the mark with the name, the slogan and *lines* (what this session is) beside
/// it. Without *drawn* (a terminal that cannot show braille) the same text stands alone.
pub fn banner(p: &Value, version: &str, lines: &[Line<'static>], drawn: bool) -> Vec<Line<'static>> {
    let head = Line::from(vec![
        Span::styled(NAME.to_string(), Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(format!("  v{version}"), Style::default().add_modifier(Modifier::DIM)),
    ]);
    let mut beside: Vec<Line<'static>> = vec![Line::raw(""), head, slogan(p), Line::raw("")];
    beside.extend(lines.iter().cloned());
    if !drawn {
        return beside[1..].iter().map(prefixed).collect();
    }
    let mut drawing = mark(p);
    while drawing.len() < beside.len() {
        drawing.push(Line::raw(" ".repeat(WIDTH)));
    }
    let empty = Line::raw("");
    let mut rows = Vec::new();
    for (i, row) in drawing.iter().enumerate() {
        let text = if i < beside.len() { &beside[i] } else { &empty };
        if plain(text).is_empty() {
            rows.push(prefixed(row));
        } else {
            let mut spans: Vec<Span<'static>> = vec![Span::raw("  ".to_string())];
            spans.extend(row.spans.iter().cloned());
            spans.push(Span::raw("   ".to_string()));
            spans.extend(text.spans.iter().cloned());
            rows.push(Line::from(spans));
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn palette() -> Value {
        json!({
            "dim": "#808080",
            "s1": "#100000", "s2": "#200000", "s3": "#300000", "s4": "#400000",
            "s5": "#500000", "s6": "#600000", "s7": "#700000", "s8": "#800000",
        })
    }

    fn text_of(lines: &[Line]) -> Vec<String> {
        lines.iter().map(plain).collect()
    }

    #[test]
    fn mark_rows_padded_to_width() {
        let rows = mark(&palette());
        assert_eq!(rows.len(), 6);
        for row in &rows {
            assert_eq!(plain(row).chars().count(), WIDTH, "{:?}", plain(row));
        }
        let texts = text_of(&rows);
        assert_eq!(texts[3], MARK[3]);
        assert!(texts[0].starts_with("   ⢰"));
    }

    #[test]
    fn mark_colours_run_along_the_stroke() {
        let rows = mark(&palette());
        // row 0: ⢰ is 'e' (14/35), ⠋ 'c' (12/35), ⢳ 'a' (10/35): the spectrum darkens from left to right
        let fg = |line: &Line, i: usize| match line.spans[i].style.fg {
            Some(Color::Rgb(r, _, _)) => r,
            other => panic!("expected rgb, got {other:?}"),
        };
        let row = &rows[0];
        assert!(fg(row, 3) > fg(row, 4) && fg(row, 4) > fg(row, 5), "{row:?}");
        // spaces carry no colour
        assert_eq!(row.spans[0].style.fg, None);
    }

    #[test]
    fn slogan_is_dim_and_italic() {
        let line = slogan(&palette());
        assert_eq!(plain(&line), SLOGAN);
        assert_eq!(line.spans[0].style.fg, Some(Color::Rgb(0x80, 0x80, 0x80)));
        assert!(line.spans[0].style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn banner_without_drawing_stands_alone() {
        let extra = vec![Line::raw("session info")];
        let rows = banner(&palette(), "0.1.3", &extra, false);
        // head, slogan, blank, *lines — each prefixed with two spaces
        assert_eq!(rows.len(), 4);
        let texts = text_of(&rows);
        assert_eq!(texts[0], "  Freehand  v0.1.3");
        assert_eq!(texts[1], format!("  {SLOGAN}"));
        assert_eq!(texts[2], "  ");
        assert_eq!(texts[3], "  session info");
        assert!(rows[0].spans[1].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn banner_with_drawing_places_text_beside_the_mark() {
        let extra: Vec<Line> = (0..5).map(|i| Line::raw(format!("line {i}"))).collect();
        let rows = banner(&palette(), "0.1.3", &extra, true);
        // beside is [blank, head, slogan, blank, *5 extra] = 9 rows; drawing padded to 9
        assert_eq!(rows.len(), 9);
        let texts = text_of(&rows);
        // first row: beside is blank, so just "  " + mark row 0 (padded to WIDTH)
        let expected0 = format!("  {}", MARK[0]);
        assert!(texts[0].starts_with(&expected0), "{} vs {}", texts[0], expected0);
        // second row carries the head beside the mark
        assert!(texts[1].contains("Freehand  v0.1.3"), "{}", texts[1]);
        assert!(texts[1].starts_with("   "), "{}", texts[1]);
        // last row carries "line 4" beside a padding row of the drawing
        assert!(texts[8].contains("line 4"), "{}", texts[8]);
    }
}
