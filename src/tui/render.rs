//! Inline renderer. Finished rows are written once into the terminal's own scrollback;
//! only the live region at the bottom is redrawn, and only the rows that changed.
//! Every frame is wrapped in synchronized-output escapes so it appears at once.

use std::io::{self, Write};

use crossterm::cursor::{MoveToColumn, MoveUp};
use crossterm::queue;
use crossterm::terminal::{BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate};

pub struct Renderer<W: Write> {
    out: W,
    prev: Vec<String>,
    /// Row (inside the live region) where the cursor was left.
    cursor_row: usize,
}

impl<W: Write> Renderer<W> {
    pub fn new(out: W) -> Renderer<W> {
        Renderer {
            out,
            prev: Vec::new(),
            cursor_row: 0,
        }
    }

    /// Forget what is on screen (after a resize) so the next frame redraws everything.
    pub fn invalidate(&mut self) {
        self.prev.clear();
    }

    fn goto_live_top(&mut self) -> io::Result<()> {
        queue!(self.out, MoveToColumn(0))?;
        if self.cursor_row > 0 {
            queue!(self.out, MoveUp(self.cursor_row as u16))?;
        }
        Ok(())
    }

    /// Commits `commit` rows to scrollback, then draws `live` with the cursor at `cursor`
    /// (row, column) inside the live region.
    pub fn frame(
        &mut self,
        commit: &[String],
        live: &[String],
        cursor: (usize, usize),
    ) -> io::Result<()> {
        queue!(self.out, BeginSynchronizedUpdate)?;
        self.goto_live_top()?;
        if !commit.is_empty() {
            queue!(self.out, Clear(ClearType::FromCursorDown))?;
            for row in commit {
                self.out.write_all(row.as_bytes())?;
                self.out.write_all(b"\r\n")?;
            }
            self.prev.clear();
        }
        for (i, row) in live.iter().enumerate() {
            if i > 0 {
                self.out.write_all(b"\r\n")?;
            }
            if self.prev.get(i) != Some(row) {
                queue!(self.out, Clear(ClearType::CurrentLine))?;
                self.out.write_all(row.as_bytes())?;
            }
        }
        queue!(self.out, Clear(ClearType::FromCursorDown))?;

        let last = live.len().saturating_sub(1);
        let target = cursor.0.min(last);
        if last > target {
            queue!(self.out, MoveUp((last - target) as u16))?;
        }
        queue!(self.out, MoveToColumn(cursor.1 as u16))?;
        self.cursor_row = target;
        self.prev = live.to_vec();
        queue!(self.out, EndSynchronizedUpdate)?;
        self.out.flush()
    }

    /// Removes the live region (used on exit) and leaves the cursor on a clean line.
    pub fn finish(&mut self) -> io::Result<()> {
        self.goto_live_top()?;
        queue!(self.out, Clear(ClearType::FromCursorDown))?;
        self.prev.clear();
        self.cursor_row = 0;
        self.out.flush()
    }
}
