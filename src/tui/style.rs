//! Styled text and width-correct word wrapping (graphemes + unicode-width).
//! Every row produced here fits in `width` columns, so one row = one terminal line.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Style {
    /// SGR foreground code (31 red, 32 green, 33 yellow, 34 blue, 35 magenta, 36 cyan, 90 gray).
    pub fg: Option<u8>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
}

pub const RED: u8 = 31;
pub const GREEN: u8 = 32;
pub const YELLOW: u8 = 33;
pub const BLUE: u8 = 34;
pub const MAGENTA: u8 = 35;
pub const CYAN: u8 = 36;
pub const GRAY: u8 = 90;

impl Style {
    pub fn fg(c: u8) -> Style {
        Style {
            fg: Some(c),
            ..Style::default()
        }
    }
    pub fn bold(mut self) -> Style {
        self.bold = true;
        self
    }
    pub fn italic(mut self) -> Style {
        self.italic = true;
        self
    }
}

#[derive(Clone, Debug)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

pub type Line = Vec<Span>;

pub fn span(text: impl Into<String>, style: Style) -> Span {
    Span {
        text: sanitize(&text.into()),
        style,
    }
}

pub fn line(text: impl Into<String>, style: Style) -> Line {
    vec![span(text, style)]
}

/// Removes control characters (including ESC) so tool output cannot drive the terminal.
pub fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn sgr(style: Style, color: bool) -> String {
    if !color || style == Style::default() {
        return String::new();
    }
    let mut codes: Vec<String> = Vec::new();
    if style.bold {
        codes.push("1".into());
    }
    if style.dim {
        codes.push("2".into());
    }
    if style.italic {
        codes.push("3".into());
    }
    if let Some(c) = style.fg {
        codes.push(c.to_string());
    }
    format!("\x1b[{}m", codes.join(";"))
}

fn encode(row: &[Span], color: bool) -> String {
    let mut out = String::new();
    for s in row {
        let open = sgr(s.style, color);
        out.push_str(&open);
        out.push_str(&s.text);
        if !open.is_empty() {
            out.push_str("\x1b[0m");
        }
    }
    out
}

pub fn width_of(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Word-wraps a styled line into encoded rows no wider than `width`.
/// Continuation rows are indented by `hang` spaces.
pub fn wrap(line: &Line, width: usize, hang: usize, color: bool) -> Vec<String> {
    let width = width.max(4);
    let hang = hang.min(width / 2);
    let mut rows: Vec<Vec<Span>> = vec![Vec::new()];
    let mut col = 0usize;

    let push = |rows: &mut Vec<Vec<Span>>, text: &str, style: Style| {
        if let Some(row) = rows.last_mut() {
            match row.last_mut() {
                Some(last) if last.style == style => last.text.push_str(text),
                _ => row.push(Span {
                    text: text.to_string(),
                    style,
                }),
            }
        }
    };
    let new_row = |rows: &mut Vec<Vec<Span>>, col: &mut usize| {
        rows.push(Vec::new());
        if hang > 0
            && let Some(row) = rows.last_mut()
        {
            row.push(Span {
                text: " ".repeat(hang),
                style: Style::default(),
            });
        }
        *col = hang;
    };

    for s in line {
        for word in s.text.split_word_bounds() {
            let w = width_of(word);
            let is_space = word.chars().all(char::is_whitespace);
            if col + w <= width {
                push(&mut rows, word, s.style);
                col += w;
                continue;
            }
            if is_space {
                // Break at the space; drop it.
                new_row(&mut rows, &mut col);
                continue;
            }
            if w <= width - hang && col > hang {
                new_row(&mut rows, &mut col);
                push(&mut rows, word, s.style);
                col += w;
                continue;
            }
            // Word longer than a row: break by grapheme.
            for g in word.graphemes(true) {
                let gw = width_of(g);
                if col + gw > width {
                    new_row(&mut rows, &mut col);
                }
                push(&mut rows, g, s.style);
                col += gw;
            }
        }
    }
    rows.iter().map(|r| encode(r, color)).collect()
}

/// Plain rows (no styles) for a single string.
pub fn wrap_plain(text: &str, style: Style, width: usize, hang: usize, color: bool) -> Vec<String> {
    wrap(&line(text, style), width, hang, color)
}
