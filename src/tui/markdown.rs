//! Line-based markdown for streamed output. A line is rendered once it is complete
//! (newline-gated); the code-fence state carries across lines.

use super::style::{BLUE, CYAN, GRAY, Line, MAGENTA, Span, Style, span};

#[derive(Default, Clone)]
pub struct Markdown {
    in_code: bool,
}

impl Markdown {
    /// Returns the styled line and the hanging indent for wrapped continuation rows.
    pub fn render(&mut self, raw: &str) -> (Line, usize) {
        let trimmed = raw.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            self.in_code = !self.in_code;
            let lang = trimmed.trim_start_matches(['`', '~']).trim();
            let label = if self.in_code && !lang.is_empty() {
                format!("┌ {lang}")
            } else if self.in_code {
                "┌".into()
            } else {
                "└".into()
            };
            return (vec![span(label, Style::fg(GRAY))], 0);
        }
        if self.in_code {
            return (
                vec![span("│ ", Style::fg(GRAY)), span(raw, Style::fg(CYAN))],
                2,
            );
        }
        let indent = raw.len() - trimmed.len();
        let pad = " ".repeat(indent);
        if let Some(rest) = heading(trimmed) {
            return (inline(rest, Style::fg(MAGENTA).bold()), 0);
        }
        if let Some(rest) = trimmed.strip_prefix("> ") {
            let mut l = vec![span(format!("{pad}▌ "), Style::fg(GRAY))];
            l.extend(inline(rest, Style::default().italic()));
            return (l, indent + 2);
        }
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            let mut l = vec![span(format!("{pad}• "), Style::fg(BLUE))];
            l.extend(inline(rest, Style::default()));
            return (l, indent + 2);
        }
        if let Some((num, rest)) = numbered(trimmed) {
            let marker = format!("{pad}{num}. ");
            let hang = super::style::width_of(&marker);
            let mut l = vec![span(marker, Style::fg(BLUE))];
            l.extend(inline(rest, Style::default()));
            return (l, hang);
        }
        if trimmed.chars().all(|c| c == '-' || c == '*' || c == '_') && trimmed.chars().count() >= 3
        {
            return (vec![span("────────", Style::fg(GRAY))], 0);
        }
        let mut l = vec![span(pad, Style::default())];
        l.extend(inline(trimmed, Style::default()));
        (l, indent)
    }
}

fn heading(s: &str) -> Option<&str> {
    let hashes = s.chars().take_while(|&c| c == '#').count();
    if (1..=6).contains(&hashes) {
        s.get(hashes..).and_then(|r| r.strip_prefix(' '))
    } else {
        None
    }
}

fn numbered(s: &str) -> Option<(&str, &str)> {
    let digits = s.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    let num = s.get(..digits)?;
    let rest = s.get(digits..)?.strip_prefix(". ")?;
    Some((num, rest))
}

/// Inline `code`, **bold** and *italic*. Unbalanced markers are shown literally.
fn inline(s: &str, base: Style) -> Line {
    let mut out: Vec<Span> = Vec::new();
    let mut buf = String::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    let flush = |out: &mut Vec<Span>, buf: &mut String, style: Style| {
        if !buf.is_empty() {
            out.push(span(std::mem::take(buf), style));
        }
    };
    while i < chars.len() {
        let c = chars[i];
        let close = |from: usize, pat: &[char]| -> Option<usize> {
            (from..chars.len()).find(|&j| chars.get(j..j + pat.len()) == Some(pat))
        };
        if c == '`'
            && let Some(end) = close(i + 1, &['`'])
        {
            flush(&mut out, &mut buf, base);
            let code: String = chars.get(i + 1..end).unwrap_or(&[]).iter().collect();
            out.push(span(code, Style::fg(CYAN)));
            i = end + 1;
            continue;
        }
        if c == '*'
            && chars.get(i + 1) == Some(&'*')
            && let Some(end) = close(i + 2, &['*', '*'])
        {
            flush(&mut out, &mut buf, base);
            let text: String = chars.get(i + 2..end).unwrap_or(&[]).iter().collect();
            out.push(span(text, base.bold()));
            i = end + 2;
            continue;
        }
        if c == '*'
            && chars.get(i + 1).is_some_and(|n| !n.is_whitespace())
            && let Some(end) = close(i + 1, &['*'])
        {
            flush(&mut out, &mut buf, base);
            let text: String = chars.get(i + 1..end).unwrap_or(&[]).iter().collect();
            out.push(span(text, base.italic()));
            i = end + 1;
            continue;
        }
        buf.push(c);
        i += 1;
    }
    flush(&mut out, &mut buf, base);
    if out.is_empty() {
        out.push(span("", base));
    }
    out
}
