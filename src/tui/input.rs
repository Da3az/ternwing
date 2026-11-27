//! Multi-line input editor. The cursor is a byte index that always sits on a grapheme
//! boundary; all movement goes through grapheme iteration (never raw byte math).

use unicode_segmentation::UnicodeSegmentation;

use super::style::width_of;

#[derive(Default)]
pub struct Editor {
    pub buf: String,
    cur: usize,
    history: Vec<String>,
    hist_pos: Option<usize>,
    draft: String,
}

impl Editor {
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn set(&mut self, text: &str) {
        self.buf = text.to_string();
        self.cur = self.buf.len();
        self.hist_pos = None;
    }

    pub fn clear(&mut self) {
        self.set("");
    }

    /// Returns the text and clears the editor (adds it to history).
    pub fn take(&mut self) -> String {
        let text = std::mem::take(&mut self.buf);
        self.cur = 0;
        self.hist_pos = None;
        if !text.trim().is_empty() && self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        text
    }

    pub fn insert(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let text: String = text
            .chars()
            .filter(|c| *c == '\n' || !c.is_control())
            .collect();
        self.buf.insert_str(self.cur, &text);
        self.cur += text.len();
    }

    fn prev_boundary(&self, from: usize) -> usize {
        self.buf
            .grapheme_indices(true)
            .map(|(i, _)| i)
            .take_while(|&i| i < from)
            .last()
            .unwrap_or(0)
    }

    fn next_boundary(&self, from: usize) -> usize {
        self.buf
            .grapheme_indices(true)
            .map(|(i, g)| i + g.len())
            .find(|&end| end > from)
            .unwrap_or(self.buf.len())
    }

    pub fn backspace(&mut self) {
        if self.cur > 0 {
            let start = self.prev_boundary(self.cur);
            self.buf.replace_range(start..self.cur, "");
            self.cur = start;
        }
    }

    pub fn delete(&mut self) {
        if self.cur < self.buf.len() {
            let end = self.next_boundary(self.cur);
            self.buf.replace_range(self.cur..end, "");
        }
    }

    pub fn left(&mut self) {
        self.cur = self.prev_boundary(self.cur);
    }

    pub fn right(&mut self) {
        self.cur = self.next_boundary(self.cur);
    }

    fn line_start(&self) -> usize {
        self.buf
            .get(..self.cur)
            .and_then(|b| b.rfind('\n'))
            .map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.buf
            .get(self.cur..)
            .and_then(|a| a.find('\n'))
            .map_or(self.buf.len(), |i| self.cur + i)
    }

    pub fn home(&mut self) {
        self.cur = self.line_start();
    }

    pub fn end(&mut self) {
        self.cur = self.line_end();
    }

    pub fn kill_to_start(&mut self) {
        let start = self.line_start();
        self.buf.replace_range(start..self.cur, "");
        self.cur = start;
    }

    pub fn kill_to_end(&mut self) {
        let end = self.line_end();
        self.buf.replace_range(self.cur..end, "");
    }

    pub fn delete_word(&mut self) {
        let before = self.buf.get(..self.cur).unwrap_or("");
        let trimmed = before.trim_end();
        let start = trimmed
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(i, c)| i + c.len_utf8());
        self.buf.replace_range(start..self.cur, "");
        self.cur = start;
    }

    /// Up: previous line, or older history entry when on the first line.
    pub fn up(&mut self) {
        let start = self.line_start();
        if start == 0 {
            self.history_step(true);
            return;
        }
        let col = self
            .buf
            .get(start..self.cur)
            .map_or(0, |s| s.graphemes(true).count());
        let prev_start = self
            .buf
            .get(..start - 1)
            .and_then(|b| b.rfind('\n'))
            .map_or(0, |i| i + 1);
        self.cur = self.offset_in_line(prev_start, col);
    }

    pub fn down(&mut self) {
        let end = self.line_end();
        if end >= self.buf.len() {
            self.history_step(false);
            return;
        }
        let col = self
            .buf
            .get(self.line_start()..self.cur)
            .map_or(0, |s| s.graphemes(true).count());
        self.cur = self.offset_in_line(end + 1, col);
    }

    fn offset_in_line(&self, line_start: usize, col: usize) -> usize {
        let line = self.buf.get(line_start..).unwrap_or("");
        let line = line.split('\n').next().unwrap_or("");
        let mut off = line_start;
        for g in line.graphemes(true).take(col) {
            off += g.len();
        }
        off
    }

    fn history_step(&mut self, older: bool) {
        if self.history.is_empty() {
            return;
        }
        let next = match (self.hist_pos, older) {
            (None, true) => {
                self.draft = self.buf.clone();
                Some(self.history.len() - 1)
            }
            (None, false) => return,
            (Some(0), true) => Some(0),
            (Some(i), true) => Some(i - 1),
            (Some(i), false) if i + 1 < self.history.len() => Some(i + 1),
            (Some(_), false) => None,
        };
        self.hist_pos = next;
        self.buf = match next {
            Some(i) => self.history.get(i).cloned().unwrap_or_default(),
            None => std::mem::take(&mut self.draft),
        };
        self.cur = self.buf.len();
    }

    /// Rows (plain text, prefix included) and the cursor (row, col).
    pub fn layout(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        let width = width.max(8);
        let mut rows: Vec<String> = Vec::new();
        let mut cursor = (0usize, 2usize);
        let mut offset = 0usize;
        for (li, line) in self.buf.split('\n').enumerate() {
            let mut row = String::from(if li == 0 { "› " } else { "  " });
            let mut col = 2usize;
            if offset == self.cur {
                cursor = (rows.len(), col);
            }
            for g in line.graphemes(true) {
                let w = width_of(g);
                if col + w > width {
                    rows.push(std::mem::replace(&mut row, String::from("  ")));
                    col = 2;
                }
                row.push_str(g);
                col += w;
                offset += g.len();
                if offset == self.cur {
                    cursor = (rows.len(), col);
                }
            }
            rows.push(row);
            offset += 1; // the '\n'
        }
        // Cursor at the very end of a full row wraps to the next row.
        if cursor.1 >= width {
            cursor = (cursor.0 + 1, 2);
            if rows.len() <= cursor.0 {
                rows.push("  ".into());
            }
        }
        (rows, cursor)
    }
}
