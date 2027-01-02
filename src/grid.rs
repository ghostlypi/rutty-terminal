//! The lines on screen and the history above them.
use crate::cell::{Cell, LEADING, Tables, Used};
use crate::history::{History, Keep};
use crate::save::{In, Out, Vault};
use std::sync::Arc;
use std::ops::Range;

/// A line on screen.
#[derive(Clone, Copy, Default)]
pub(crate) struct Row {
    /// Where its cells start.
    at: u32,
    /// Cells from here on are blank, whatever memory says. This makes clearing a line free.
    pub len: u32,
    /// Continues on the next line.
    pub wrapped: bool,
    /// May contain wide characters, which take care to overwrite.
    pub wide: bool,
    /// Changed since the window last looked.
    pub dirty: bool,
    /// A command was entered here, and whether it failed as far as is known.
    pub start: Option<bool>,
}

pub(crate) struct Grid {
    pub lines: usize,
    pub cols: usize,
    cells: Vec<Cell>,
    /// In screen order, starting from `top` and going around. The cells never move, so the
    /// screen stays in the processor's fastest memory no matter how much goes through it.
    rows: Vec<Row>,
    top: usize,
    pub history: History,
    pub keep: Keep,
    /// Lines scrolled back.
    pub offset: usize,
}

/// A place that resizing keeps track of: a cell, by line from the oldest.
#[derive(Clone, Copy)]
struct Mark {
    line: usize,
    col: usize,
    to: Option<(usize, usize)>,
}

const NOTHING: Keep = Keep { lines: 0, commands: 0, bytes: 0 };

impl Grid {
    pub fn new(lines: usize, cols: usize, keep: Keep) -> Grid {
        let mut g = Grid { lines, cols, cells: vec![], rows: vec![], top: 0, history: History::new(keep), keep, offset: 0 };
        g.allocate(lines, cols);
        g
    }

    fn allocate(&mut self, lines: usize, cols: usize) {
        (self.lines, self.cols, self.top) = (lines, cols, 0);
        self.cells = vec![Cell(0); lines * cols];
        self.rows = (0..lines).map(|i| Row { at: (i * cols) as u32, ..Row::default() }).collect();
    }

    #[inline]
    fn index(&self, line: usize) -> usize {
        debug_assert!(line < self.lines);
        let i = self.top + line;
        if i >= self.lines { i - self.lines } else { i }
    }
    #[inline]
    pub fn row(&self, line: usize) -> &Row {
        &self.rows[self.index(line)]
    }
    #[inline]
    pub fn row_mut(&mut self, line: usize) -> &mut Row {
        let i = self.index(line);
        &mut self.rows[i]
    }

    /// The part of a line that is not blank.
    pub fn used(&self, line: usize) -> &[Cell] {
        let r = self.row(line);
        &self.cells[r.at as usize..][..r.len as usize]
    }

    /// A line's cells from the left to at least `to`, for writing to.
    #[inline]
    pub fn open(&mut self, line: usize, to: usize) -> (&mut Row, &mut [Cell]) {
        let i = self.index(line);
        let r = &mut self.rows[i];
        r.dirty = true;
        let cells = &mut self.cells[r.at as usize..][..self.cols];
        if (r.len as usize) < to {
            cells[r.len as usize..to].fill(Cell(0));
            r.len = to as u32;
        }
        (r, cells)
    }

    /// Where `n` characters are about to go: like `open`, but without clearing what will be
    /// overwritten anyway.
    #[inline]
    pub fn write(&mut self, line: usize, col: usize, n: usize) -> (&mut Row, &mut [Cell]) {
        let i = self.index(line);
        let r = &mut self.rows[i];
        r.dirty = true;
        let cells = &mut self.cells[r.at as usize..][..self.cols];
        let len = r.len as usize;
        if len < col {
            cells[len..col].fill(Cell(0));
        }
        if len < col + n {
            r.len = (col + n) as u32;
        }
        if col + n == self.cols {
            r.wrapped = false;
        }
        (r, &mut cells[col..col + n])
    }

    pub fn cell(&self, line: usize, col: usize) -> Cell {
        self.used(line).get(col).copied().unwrap_or_default()
    }

    pub fn clear(&mut self, line: usize, blank: Cell) {
        let cols = self.cols;
        let r = self.row_mut(line);
        (r.len, r.wrapped, r.wide, r.dirty, r.start) = (0, false, false, true, None);
        if blank.0 != 0 {
            self.open(line, cols).1.fill(blank);
        }
    }

    pub fn erase(&mut self, line: usize, cols: Range<usize>, blank: Cell) {
        if cols.is_empty() {
            return;
        }
        let r = self.row_mut(line);
        if cols.end == r.len.max(cols.end as u32) as usize && blank.0 == 0 {
            // Up to the end of what is there: just forget it.
            r.len = r.len.min(cols.start as u32);
            r.dirty = true;
        } else {
            self.open(line, cols.end).1[cols.clone()].fill(blank);
        }
        if cols.end == self.cols {
            self.row_mut(line).wrapped = false;
        }
    }

    pub fn scroll_up(&mut self, region: Range<usize>, n: usize, blank: Cell) {
        let n = n.min(region.len());
        if region.start == 0 && self.keep.lines > 0 {
            for line in 0..n {
                let r = self.rows[self.index(line)];
                if let Some(failed) = r.start {
                    self.history.start(failed);
                }
                self.history.push(&self.cells[r.at as usize..][..r.len as usize], r.wrapped);
                self.history.trim(self.keep);
            }
            if self.offset != 0 {
                self.offset = (self.offset + n).min(self.history.len());
            }
        }
        if region == (0..self.lines) {
            self.top = (self.top + n) % self.lines;
        } else {
            for line in region.start..region.end - n {
                let (a, b) = (self.index(line), self.index(line + n));
                self.rows.swap(a, b);
            }
        }
        for line in region.end - n..region.end {
            self.clear(line, blank);
        }
    }

    pub fn scroll_down(&mut self, region: Range<usize>, n: usize, blank: Cell) {
        let n = n.min(region.len());
        for line in (region.start + n..region.end).rev() {
            let (a, b) = (self.index(line), self.index(line - n));
            self.rows.swap(a, b);
        }
        for line in region.start..region.start + n {
            self.clear(line, blank);
        }
    }

    /// Line `line` in full, where 0 is the top of the screen and history is above it. Says if it
    /// continues on the next one.
    pub fn read(&self, line: i32, out: &mut Vec<Cell>) -> bool {
        let wrapped = if line >= 0 {
            out.clear();
            out.extend_from_slice(self.used(line as usize));
            self.row(line as usize).wrapped
        } else {
            self.history.get((self.history.len() as i32 + line) as usize, out)
        };
        out.resize(self.cols, Cell(0));
        wrapped
    }

    pub fn wrapped(&self, line: i32) -> bool {
        if line >= 0 { self.row(line as usize).wrapped } else { self.history.wrapped((self.history.len() as i32 + line) as usize) }
    }

    /// Lines from the top of the screen down to the last with something on it.
    pub fn filled(&self, tables: &Tables) -> usize {
        let empty = |l: &usize| !self.row(*l).wrapped && self.used(*l).iter().all(|c| tables.is_empty(*c));
        (0..self.lines).rev().find(|l| !empty(l)).map_or(0, |l| l + 1)
    }

    /// Lines that may still arrive before the top line on display is forgotten, at least.
    pub fn room(&self) -> usize {
        let lines = self.keep.lines.saturating_sub(self.offset);
        if !self.history.recent(self.history.len() - self.offset, self.keep.commands) {
            return lines;
        }
        lines.max(self.keep.bytes.saturating_sub(self.history.bytes()) / (self.cols * size_of::<Cell>() + 8))
    }

    /// A command starts. Those on the screen are among the last ones too, so an old one that was long
    /// may be one too many now.
    pub fn let_go(&mut self) {
        if self.keep.commands > 0 {
            let shown = self.rows.iter().filter(|r| r.start.is_some()).count();
            self.history.trim(Keep { commands: self.keep.commands.saturating_sub(shown), ..self.keep });
            self.history.give_back(1 << 20);
            self.offset = self.offset.min(self.history.len());
        }
    }

    /// Take no more than this, except for what somebody has scrolled to. Returns whether lines went.
    pub fn shrink(&mut self, bytes: usize) -> bool {
        self.history.shrink(Keep { lines: self.keep.lines.max(self.offset), bytes, ..self.keep })
    }

    /// The last command failed.
    pub fn failed(&mut self) {
        match (0..self.lines).rev().find(|l| self.row(*l).start.is_some()) {
            Some(line) => self.row_mut(line).start = Some(true),
            None => self.history.failed(),
        }
    }

    /// Whether the command failed that starts on this line, counted as for `read`.
    pub fn failed_at(&self, line: i32) -> bool {
        let start = if line >= 0 { self.row(line as usize).start } else { self.history.starts_at((self.history.len() as i32 + line) as usize) };
        start == Some(true)
    }

    pub fn save(&self, o: &mut Out, all: bool) {
        for n in [self.lines, self.cols, self.offset] {
            o.num(n);
        }
        for line in 0..self.lines {
            let r = self.row(line);
            o.num(r.wrapped as u64 | (r.wide as u64) << 1 | (r.start.is_some() as u64) << 2 | ((r.start == Some(true)) as u64) << 3);
            o.words(self.used(line).iter().map(|c| c.0));
        }
        self.history.save(o, all);
    }

    pub fn load(i: &mut In, keep: Keep, vault: Option<Arc<Vault>>) -> Option<Grid> {
        let (lines, cols, offset) = (i.size()?, i.size()?, i.size()?);
        if !(1..=10_000).contains(&lines) || !(2..=10_000).contains(&cols) {
            return None;
        }
        let mut g = Grid::new(lines, cols, NOTHING);
        for line in 0..lines {
            let flags = i.num()?;
            let text = i.words()?;
            let n = text.len().min(cols);
            let (r, cells) = g.open(line, n);
            cells.iter_mut().zip(text).for_each(|(c, t)| *c = Cell(t));
            (r.wrapped, r.wide, r.dirty) = (flags & 1 != 0, flags & 2 != 0, true);
            r.start = (flags & 4 != 0).then_some(flags & 8 != 0);
        }
        (g.keep, g.history) = (keep, History::load(i, keep, vault)?);
        g.offset = offset.min(g.history.len());
        Some(g)
    }

    pub fn mark(&self, used: &mut Used) {
        self.history.mark(used);
        for line in 0..self.lines {
            self.used(line).iter().for_each(|c| used.see(*c));
        }
    }

    /// Change the size, without rewrapping. `cursor` and `saved` are lines to keep with their
    /// text; the bottom of the screen stays with the cursor.
    pub fn resize_plain(&mut self, tables: &Tables, lines: usize, cols: usize, cursor: &mut usize, saved: &mut usize) {
        // Empty lines go first, then those at the top, and only then text below the cursor.
        let text = if self.keep.lines > 0 { self.filled(tables) } else { 0 };
        let over = text.max(*cursor + 1).saturating_sub(lines).min(*cursor);
        if over > 0 {
            self.scroll_up(0..self.lines, over, Cell(0));
            *cursor -= over;
            *saved = saved.saturating_sub(over);
        }
        *saved = (*saved).min(lines - 1);
        let mut old: Vec<(Vec<Cell>, bool, Option<bool>)> = (0..self.lines.min(lines)).map(|l| (self.used(l).to_vec(), self.row(l).wrapped, self.row(l).start)).collect();
        let back = lines.saturating_sub(self.lines);
        self.offset = self.offset.saturating_sub(back);
        for _ in 0..back {
            let mut row = vec![];
            let start = self.history.len().checked_sub(1).and_then(|i| self.history.starts_at(i));
            let Some(wrapped) = self.history.pop_newest(&mut row) else { break };
            old.insert(0, (row, wrapped, start));
            *cursor += 1;
            *saved += 1;
        }
        self.offset = self.offset.min(self.history.len());
        self.show(lines, cols, old);
    }

    fn show(&mut self, lines: usize, cols: usize, text: Vec<(Vec<Cell>, bool, Option<bool>)>) {
        self.allocate(lines, cols);
        for (line, (row, wrapped, start)) in text.into_iter().take(lines).enumerate() {
            let n = row.len().min(cols);
            let (r, cells) = self.open(line, n);
            cells[..n].copy_from_slice(&row[..n]);
            r.wide = true; // or not; only costs a look
            r.start = start;
            r.wrapped = wrapped && row.len() <= cols;
            if n > 0 && cells[n - 1].is_wide() {
                cells[n - 1] = cells[n - 1].emptied();
            }
        }
    }

    /// Change the size and wrap long lines anew. The cursor stays on its character, and so does
    /// the top of the screen, except to fill a screen that was full or to keep the end visible.
    pub fn resize_wrap(&mut self, tables: &Tables, lines: usize, cols: usize, cursor: &mut (usize, usize), saved: &mut (usize, usize)) {
        let above = self.history.len();
        let content = self.filled(tables).max(cursor.0 + 1);
        let full = content == self.lines;
        // The cursor, the top of the screen and the top of what is on display.
        let mut marks = [
            Mark { line: above + cursor.0, col: cursor.1, to: None },
            Mark { line: above, col: 0, to: None },
            Mark { line: above - self.offset, col: 0, to: None },
            Mark { line: above + saved.0, col: saved.1, to: None },
        ];
        for line in 0..content {
            let r = *self.row(line);
            let row = &self.cells[r.at as usize..][..r.len as usize];
            if let Some(failed) = r.start {
                self.history.start(failed);
            }
            self.history.push(row, r.wrapped && line + 1 < content);
        }

        let mut old = {
            let new = self.history.anew(self.keep);
            std::mem::replace(&mut self.history, new)
        };
        let (mut row, mut text, mut line) = (vec![], vec![], 0);
        // No need to look at long stretches that fit, other than where the marks are.
        let marked = marks.iter().map(|m| m.line).min().unwrap_or(0);
        while old.len() > 0 {
            line += self.history.adopt(&mut old, cols, marked.saturating_sub(line));
            if line < marked && self.history.carry(&mut old, cols) {
                line += 1;
                continue;
            }
            // One line of text, which may be several on screen.
            text.clear();
            let first = line;
            let mut spots = [None; 4];
            loop {
                if let Some(failed) = old.starts_at(0) {
                    self.history.start(failed);
                }
                let wrapped = old.get(0, &mut row);
                old.pop_oldest();
                for (m, spot) in marks.iter().zip(&mut spots) {
                    if m.line == line {
                        *spot = Some(text.len() + m.col);
                    }
                }
                line += 1;
                if wrapped && old.len() > 0 {
                    row.resize(self.cols, Cell(0));
                }
                let more = wrapped && old.len() > 0;
                if more && row.last().is_some_and(|c| c.0 & LEADING == LEADING) {
                    row.pop();
                }
                text.extend_from_slice(&row);
                if !more {
                    break;
                }
            }
            if line == first + 1 && text.len() <= cols && spots[0].is_none_or(|s| s < cols) {
                for (m, spot) in marks.iter_mut().zip(spots) {
                    m.to = spot.map(|s| (self.history.len(), s)).or(m.to);
                }
                self.history.push(&text, false);
                continue;
            }
            // Room for a cursor that stands past the end of the text.
            let end = text.len().max(spots[0].map_or(0, |s| s + 1));
            text.resize(end, Cell(0));
            let mut from = 0;
            loop {
                let mut to = (from + cols).min(end);
                let split = to < end && to > from + 1 && text[to - 1].is_wide();
                to -= split as usize;
                for (m, spot) in marks.iter_mut().zip(spots) {
                    if let Some(s) = spot.filter(|s| (from..to).contains(s)) {
                        m.to = Some((self.history.len(), s - from));
                    }
                }
                row.clear();
                row.extend_from_slice(&text[from..to]);
                if split {
                    row.push(Cell(LEADING));
                }
                self.history.push(&row, to < end);
                from = to;
                if from >= end {
                    break;
                }
            }
        }

        let total = self.history.len();
        let at = |m: Mark| m.to.unwrap_or((total.saturating_sub(1), 0));
        let (point, start, view) = (at(marks[0]), at(marks[1]).0, at(marks[2]).0);
        let mut top = start;
        if total - start > lines || full {
            top = total.saturating_sub(lines);
        }
        top = top.min(point.0).max((point.0 + 1).saturating_sub(lines));
        let mut shown = vec![];
        while self.history.len() > top {
            let mut row = vec![];
            let start = self.history.starts_at(self.history.len() - 1);
            let wrapped = self.history.pop_newest(&mut row).unwrap_or(false);
            shown.push((row, wrapped, start));
        }
        shown.reverse();
        self.show(lines, cols, shown);
        *cursor = (point.0 - top, point.1);
        *saved = marks[3].to.map_or((saved.0.min(lines - 1), saved.1), |(l, c)| (l.saturating_sub(top).min(lines - 1), c));
        self.history.trim(self.keep);
        self.offset = if self.offset == 0 { 0 } else { top.saturating_sub(view).min(self.history.len()) };
    }
}
