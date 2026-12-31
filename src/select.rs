//! Selecting text and copying it.
use crate::cell::{Cell, WIDTH};
use crate::term::{Listener, Term};
use std::ops::Range;

/// Line 0 is the top of the screen when not scrolled back; history is above, at -1 and down.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub struct Point {
    pub line: i32,
    pub col: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Simple,
    Block,
    Word,
    Lines,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct End {
    at: Point,
    /// In the right half of the cell.
    right: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Selection {
    pub kind: Kind,
    /// Where the mouse went down, and where it is.
    ends: [End; 2],
}

/// The cells of a selection, both ends included.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Span {
    pub start: Point,
    pub end: Point,
    pub block: bool,
}

impl Span {
    #[inline]
    pub fn contains(&self, p: Point) -> bool {
        if self.block {
            (self.start.line..=self.end.line).contains(&p.line) && (self.start.col..=self.end.col).contains(&p.col)
        } else {
            self.start <= p && p <= self.end
        }
    }
}

impl Selection {
    pub fn new(kind: Kind, at: Point, right: bool) -> Selection {
        Selection { kind, ends: [End { at, right }; 2] }
    }

    pub fn update(&mut self, at: Point, right: bool) {
        self.ends[1] = End { at, right };
    }

    fn sorted(&mut self) -> &mut [End; 2] {
        if self.ends[0].at > self.ends[1].at {
            self.ends.reverse();
        }
        &mut self.ends
    }

    /// Less than half a character on either side is nothing.
    fn is_empty(mut self) -> bool {
        let block = self.kind == Kind::Block;
        if block && self.ends[0].at.col > self.ends[1].at.col {
            self.ends.reverse();
        } else if !block {
            self.sorted();
        }
        let [a, b] = self.ends;
        let same_line = block || a.at.line == b.at.line;
        let gap = a.at.col == b.at.col && a.right == b.right || a.at.col + 1 == b.at.col && a.right && !b.right;
        matches!(self.kind, Kind::Block | Kind::Simple) && same_line && gap
    }

    pub(crate) fn touches(&self, lines: &Range<i32>) -> bool {
        let [a, b] = self.ends.map(|e| e.at.line);
        a.max(b) >= lines.start && a.min(b) < lines.end
    }

    /// Follow all of the text by `by` lines down.
    pub(crate) fn moved(mut self, by: i32, last: i32) -> Option<Selection> {
        self.ends.iter_mut().for_each(|e| e.at.line = (e.at.line + by).min(last));
        Some(self)
    }

    /// Follow the text of `region` by `by` lines up. History moves along with its top line.
    pub(crate) fn scrolled(mut self, region: &Range<usize>, by: i32, cols: usize, lines: usize) -> Option<Selection> {
        let (top, bottom, last) = (region.start as i32, region.end as i32, lines as i32 - 1);
        let block = self.kind == Kind::Block;
        let inside = |line: i32| (top == 0 || line >= top) && line < bottom;
        let [a, b] = self.sorted();
        if inside(a.at.line) {
            a.at.line = (a.at.line - by).min(last);
            if a.at.line >= bottom && b.at.line < bottom {
                return None;
            }
            if a.at.line < top && top != 0 {
                a.at.line = top;
                if !block {
                    (a.at.col, a.right) = (0, false);
                }
            }
        }
        if inside(b.at.line) {
            b.at.line = (b.at.line - by).min(last);
            if b.at.line < a.at.line {
                return None;
            }
            if b.at.line >= bottom {
                b.at.line = bottom - 1;
                if !block {
                    (b.at.col, b.right) = (cols - 1, true);
                }
            }
        }
        Some(self)
    }
}

/// Characters that end a word.
const BREAKS: &str = ",│`|:\"' ()[]{}<>\t";
const PAIRS: [(char, char); 4] = [('(', ')'), ('[', ']'), ('{', '}'), ('<', '>')];

/// Walks over cells, keeping the line it is on.
struct Walk<'a, L> {
    term: &'a Term<L>,
    at: Point,
    row: Vec<Cell>,
}

impl<L: Listener> Walk<'_, L> {
    fn new(term: &Term<L>, at: Point) -> Walk<'_, L> {
        let mut row = vec![];
        term.read(at.line, &mut row);
        Walk { term, at, row }
    }
    fn cell(&self) -> Cell {
        self.row[self.at.col]
    }
    fn char(&self) -> char {
        self.term.char(self.cell())
    }
    fn go(&mut self, forward: bool) -> bool {
        let last = self.term.cols() - 1;
        let (line, col) = match (forward, self.at.col) {
            (true, c) if c < last => (0, c + 1),
            (true, _) => (1, 0),
            (false, 0) => (-1, last),
            (false, c) => (0, c - 1),
        };
        let to = Point { line: self.at.line + line, col };
        if to.line < -(self.term.history() as i32) || to.line >= self.term.lines() as i32 {
            return false;
        }
        self.at = to;
        if line != 0 {
            self.term.read(to.line, &mut self.row);
        }
        true
    }
}

impl<L: Listener> Term<L> {
    fn first_line(&self) -> i32 {
        -(self.history() as i32)
    }
    fn last_line(&self) -> i32 {
        self.lines() as i32 - 1
    }

    /// The cells the selection covers now.
    pub fn selected(&self) -> Option<Span> {
        let mut s = self.selection?;
        let kind = s.kind;
        let [a, b] = *s.sorted();
        let (first, last, cols) = (self.first_line(), self.last_line(), self.cols());
        if b.at.line < first {
            return None;
        }
        if s.is_empty() {
            return None;
        }
        let clamp = |p: Point| match p {
            p if p.line < first => Point { line: first, col: 0 },
            p if p.line > last => Point { line: last, col: cols - 1 },
            p => Point { col: p.col.min(cols - 1), ..p },
        };
        let (mut start, mut end) = (clamp(a.at), clamp(b.at));
        let (mut a_right, mut b_right) = (a.right, b.right);
        match kind {
            Kind::Lines => {
                while start.line > first && self.wrapped(start.line - 1) {
                    start.line -= 1;
                }
                while end.line < last && self.wrapped(end.line) {
                    end.line += 1;
                }
                (start.col, end.col) = (0, cols - 1);
            }
            Kind::Word => {
                if let Some(p) = (start == end).then(|| self.matching_bracket(start)).flatten() {
                    (start, end) = (start.min(p), start.max(p));
                } else {
                    (start, end) = (self.word_edge(start, false), self.word_edge(end, true));
                }
            }
            Kind::Block => {
                if start.col > end.col {
                    std::mem::swap(&mut start.col, &mut end.col);
                    std::mem::swap(&mut a_right, &mut b_right);
                }
                if start != end {
                    end.col -= (!b_right && end.col > 0) as usize;
                    start.col += a_right as usize;
                }
            }
            Kind::Simple => {
                if start != end {
                    if !b_right {
                        end = if end.col == 0 { Point { line: end.line - 1, col: cols - 1 } } else { Point { col: end.col - 1, ..end } };
                    }
                    if a_right {
                        start = if start.col + 1 == cols { Point { line: start.line + 1, col: 0 } } else { Point { col: start.col + 1, ..start } };
                    }
                }
            }
        }
        (if kind == Kind::Block { start.col <= end.col } else { start <= end }).then_some(Span { start, end, block: kind == Kind::Block })
    }

    fn matching_bracket(&self, at: Point) -> Option<Point> {
        let mut w = Walk::new(self, at);
        let this = w.char();
        let (other, forward) = PAIRS.iter().find_map(|(a, b)| match this {
            c if c == *a => Some((*b, true)),
            c if c == *b => Some((*a, false)),
            _ => None,
        })?;
        let mut depth = 0;
        while w.go(forward) {
            match w.char() {
                c if c == other && depth == 0 => return Some(w.at),
                c if c == other => depth -= 1,
                c if c == this => depth += 1,
                _ => {}
            }
        }
        None
    }

    /// The last cell of the word at `from`, to the right or left.
    fn word_edge(&self, from: Point, right: bool) -> Point {
        let mut w = Walk::new(self, from);
        let breaks = |w: &Walk<L>| w.cell().0 & WIDTH <= 1 << 22 && BREAKS.contains(w.char());
        // Something between words is on its own.
        if breaks(&w) {
            return from;
        }
        let mut edge = from;
        loop {
            // A line that does not go on ends the word.
            let end = if right { w.at.col + 1 == self.cols() && !self.wrapped(w.at.line) } else { w.at.col == 0 && (w.at.line == self.first_line() || !self.wrapped(w.at.line - 1)) };
            if end || !w.go(right) || breaks(&w) {
                return edge;
            }
            // The gap before a wide character that wrapped is no part of a word that starts with it.
            if right || !w.cell().is_leading() {
                edge = w.at;
            }
        }
    }

    /// The selected text.
    pub fn selected_text(&self) -> Option<String> {
        let Span { start, end, block } = self.selected()?;
        let lines = self.selection?.kind == Kind::Lines;
        let (mut out, mut row) = (String::new(), vec![]);
        for line in start.line..=end.line {
            let from = if block || line == start.line { start.col } else { 0 };
            let to = if block || line == end.line { end.col } else { self.cols() - 1 };
            let wrapped = self.read(line, &mut row);
            let before = out.len();
            self.copy_line(&row, wrapped, from, to, &mut out);
            if block {
                out.truncate(before + out[before..].trim_end().len());
                if line < end.line {
                    out.push('\n');
                }
                continue;
            }
            if to + 1 == self.cols() && !wrapped {
                out.push('\n');
            }
            // A wide character that did not fit here is on the next line, but was selected.
            if line == end.line && to + 1 == self.cols() && line < self.last_line() && row[to].is_leading() {
                self.read(line + 1, &mut row);
                out.push(self.char(row[0]));
            }
        }
        if !block && !lines && out.ends_with('\n') {
            out.pop();
        }
        if lines && !out.ends_with('\n') {
            out.push('\n');
        }
        Some(out)
    }

    fn copy_line(&self, row: &[Cell], wrapped: bool, mut from: usize, to: usize, out: &mut String) {
        let len = if wrapped { row.len() } else { row.iter().rposition(|c| self.char(*c) != ' ' || !self.cluster(*c).is_empty()).map_or(0, |i| i + 1) };
        if row[from].is_spacer() && from > 0 {
            from -= 1;
        }
        let mut in_tab = false;
        for (col, &cell) in row.iter().enumerate().take(len.min(to + 1)).skip(from) {
            let c = self.char(cell);
            // A tab stands for the blanks up to the next stop.
            if in_tab && !self.tabs[col] && c == ' ' {
                continue;
            }
            in_tab = c == '\t';
            if !cell.is_spacer() && !cell.is_leading() {
                match self.cluster(cell) {
                    [] => out.push(c),
                    all => out.extend(all),
                }
            }
        }
    }
}
