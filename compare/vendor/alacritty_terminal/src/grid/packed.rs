//! History that has scrolled away, packed: the text as UTF-8 and the style once per run of cells.
//!
//! Lines are packed [`BLOCK`] at a time. Reading one opens its block, which then stays open until
//! [`Cold::tidy`] is called.

use std::collections::VecDeque;
use std::sync::OnceLock;

use super::Row;
use crate::term::packed::{Packed, Packer};

/// Lines in a block.
pub(super) const BLOCK: usize = 64;

/// How rows of this cell type are packed.
#[derive(Debug)]
pub(crate) struct Codec<T> {
    pub pack: fn(&mut Packer, &Row<T>),
    pub unpack: fn(&Packed) -> Vec<Row<T>>,
}

impl<T> Clone for Codec<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Codec<T> {}

#[derive(Clone, Debug)]
struct Block<T> {
    packed: Packed,
    /// The unpacked lines, while someone reads them. Oldest first.
    open: OnceLock<Vec<Row<T>>>,
    /// The open lines were handed out for writing, so `packed` is out of date.
    written: bool,
}

/// Packed lines, all of them older than the ones in the ring buffer.
#[derive(Clone, Debug)]
pub(super) struct Cold<T> {
    codec: Codec<T>,
    packer: Packer,
    /// Oldest first. Each has [`BLOCK`] lines.
    blocks: VecDeque<Block<T>>,
    /// Lines of the oldest block that no longer count.
    skip: usize,
    /// Set once any block was opened.
    opened: OnceLock<()>,
}

impl<T> Cold<T> {
    pub fn new(codec: Codec<T>) -> Self {
        Cold {
            codec,
            packer: Packer::default(),
            blocks: VecDeque::new(),
            skip: 0,
            opened: OnceLock::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.blocks.len() * BLOCK - self.skip
    }

    /// Pack [`BLOCK`] lines, oldest first, that come right after the ones already here.
    pub fn push<'a>(&mut self, rows: impl Iterator<Item = &'a Row<T>>)
    where
        T: 'a,
    {
        let packed = Self::pack(&self.codec, &mut self.packer, rows);
        self.blocks.push_back(Block { packed, open: OnceLock::new(), written: false });
    }

    fn pack<'a>(
        codec: &Codec<T>,
        packer: &mut Packer,
        rows: impl Iterator<Item = &'a Row<T>>,
    ) -> Packed
    where
        T: 'a,
    {
        let mut count = 0;
        for row in rows {
            (codec.pack)(packer, row);
            count += 1;
        }
        assert_eq!(count, BLOCK);
        packer.finish()
    }

    /// Forget the oldest lines.
    pub fn drop_oldest(&mut self, count: usize) {
        self.skip += count;
        while self.skip >= BLOCK && self.blocks.pop_front().is_some() {
            self.skip -= BLOCK;
        }
        if self.blocks.is_empty() {
            self.skip = 0;
        }
    }

    /// Block and line in it, for a line counted from the newest.
    fn locate(&self, back: usize) -> (usize, usize) {
        debug_assert!(back < self.len());
        // Rather a wrong line than a crash, if a caller is ever mistaken.
        let back = back.min(self.blocks.len() * BLOCK - 1);
        (self.blocks.len() - 1 - back / BLOCK, BLOCK - 1 - back % BLOCK)
    }

    pub fn row(&self, back: usize) -> &Row<T> {
        let (block, row) = self.locate(back);
        let block = &self.blocks[block];
        &block.open.get_or_init(|| {
            let _ = self.opened.set(());
            (self.codec.unpack)(&block.packed)
        })[row]
    }

    pub fn row_mut(&mut self, back: usize) -> &mut Row<T> {
        self.row(back);
        let (block, row) = self.locate(back);
        let block = &mut self.blocks[block];
        block.written = true;
        &mut block.open.get_mut().expect("just opened")[row]
    }

    /// Close every open block, except those with lines from `from` up to `to`, counted from the
    /// newest.
    pub fn tidy(&mut self, from: usize, to: usize) {
        if self.opened.take().is_none() {
            return;
        }
        let count = self.blocks.len();
        for (i, block) in self.blocks.iter_mut().enumerate() {
            let newest = (count - 1 - i) * BLOCK;
            if block.open.get().is_none() {
                continue;
            } else if newest < to && newest + BLOCK > from {
                let _ = self.opened.set(());
            } else if let Some(rows) = block.open.take() {
                if std::mem::take(&mut block.written) {
                    block.packed = Self::pack(&self.codec, &mut self.packer, rows.iter());
                }
            }
        }
    }

    /// Remove the oldest block and return its lines, oldest first.
    pub fn take_oldest(&mut self) -> Option<Vec<Row<T>>> {
        let block = self.blocks.pop_front()?;
        let mut rows = self.open(block);
        rows.drain(..std::mem::take(&mut self.skip));
        Some(rows)
    }

    /// Remove the newest block and return its lines, oldest first.
    pub fn take_newest(&mut self) -> Option<Vec<Row<T>>> {
        let block = self.blocks.pop_back()?;
        let mut rows = self.open(block);
        if self.blocks.is_empty() {
            rows.drain(..std::mem::take(&mut self.skip));
        }
        Some(rows)
    }

    fn open(&self, block: Block<T>) -> Vec<Row<T>> {
        let Block { packed, open, .. } = block;
        open.into_inner().unwrap_or_else(|| (self.codec.unpack)(&packed))
    }

    pub fn empty_copy(&self) -> Self {
        Self::new(self.codec)
    }

    /// Bytes used by the packed lines.
    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.blocks.iter().map(|b| std::mem::size_of::<Block<T>>() + b.packed.bytes()).sum()
    }

    #[cfg(test)]
    pub fn open_blocks(&self) -> usize {
        self.blocks.iter().filter(|b| b.open.get().is_some()).count()
    }
}

#[cfg(test)]
mod tests {
    use crate::event::VoidListener;
    use crate::grid::{Dimensions, Scroll};
    use crate::index::{Column, Line, Point, Side};
    use crate::selection::{Selection, SelectionType};
    use crate::term::test::TermSize;
    use crate::term::{Config, Term};
    use crate::vte::ansi::Processor;

    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 20) as usize % n
        }

        fn output(&mut self) -> String {
            let mut s = String::new();
            for _ in 0..1 + self.below(120) {
                let (a, b, c) = (self.below(256), self.below(256), self.below(40));
                match self.below(40) {
                    0..=9 => s.push_str("\r\n"),
                    10..=17 => (0..c * 4).for_each(|i| s.push((b' ' + ((a + i) % 95) as u8) as char)),
                    18 => s.push_str("漢字かな🦀"),
                    19 => s.push_str("e\u{301}a\u{308}\u{323}"),
                    20 => s.push_str(&format!("\x1b[{}m", [0, 1, 2, 3, 4, 7, 9, 21, 27, 31, 44, 97][a % 12])),
                    21 => s.push_str(&format!("\x1b[38;5;{a}m\x1b[48;5;{b}m")),
                    22 => (0..c).for_each(|i| s.push_str(&format!("\x1b[38;2;{a};{b};{i}m▀"))),
                    23 => s.push_str(&format!("\x1b[4:3m\x1b[58;2;{a};{b};9mcurly\x1b[59m\x1b[24m")),
                    24 => s.push_str(&format!("\x1b]8;id={a};http://x/{b}\x1b\\link\x1b]8;;\x1b\\ no link")),
                    25 => s.push_str(&format!("\x1b[{};{}H", a % 40, b % 120)),
                    26 => s.push_str(&format!("\x1b[{}J", a % 4)),
                    27 => s.push_str(&format!("\x1b[{}K", a % 3)),
                    28 => s.push_str(&format!("\x1b[{};{}r", a % 20, 5 + b % 40)),
                    29 => s.push_str("\x1b[r"),
                    30 => s.push_str(&format!("\x1b[{}S", c)),
                    31 => s.push_str(&format!("\x1b[{}T", c)),
                    32 => s.push_str(&format!("\x1b[{}L\x1b[{}M", a % 9, b % 9)),
                    33 => s.push_str(&format!("\x1b[{}P\x1b[{}@", a % 9, b % 9)),
                    34 => s.push_str(if a < 40 { "\x1b[?1049h" } else { "\x1b[?1049l" }),
                    35 if a < 6 => s.push_str("\x1bc"),
                    36 => s.push_str("\ta\tb\x08\x08"),
                    _ => (0..a).for_each(|i| s.push_str(&format!("{i} line {b}\r\n"))),
                }
            }
            s
        }
    }

    fn same(a: &Term<VoidListener>, b: &Term<VoidListener>, what: &str) {
        let (g, h) = (a.grid(), b.grid());
        assert_eq!(g.total_lines(), h.total_lines(), "lines {what}");
        assert_eq!(g.display_offset(), h.display_offset(), "offset {what}");
        assert_eq!(g.cursor.point, h.cursor.point, "cursor {what}");
        assert_eq!(g.cursor.input_needs_wrap, h.cursor.input_needs_wrap, "wrap {what}");
        for line in g.topmost_line().0..=g.bottommost_line().0 {
            let (x, y) = (&g[Line(line)][..], &h[Line(line)][..]);
            assert_eq!(x.len(), y.len(), "width of line {line} {what}");
            for (column, (x, y)) in x.iter().zip(y).enumerate() {
                assert_eq!(x, y, "line {line} column {column} {what}");
            }
        }
    }

    /// Everything looks the same with packed history as without.
    #[test]
    fn packed_history_changes_nothing() {
        let seeds: u64 = std::env::var("SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(40);
        let first: u64 = std::env::var("FIRST").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
        let mut packed_lines = 0;
        for seed in first..first + seeds {
            let mut r = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let history = [50, 200, 1000, 3000][r.below(4)];
            let size = TermSize::new(2 + r.below(120), 1 + r.below(60));
            let config = Config { scrolling_history: history, ..Config::default() };
            let mut a = Term::new(config.clone(), &size, VoidListener);
            let mut b = Term::new(Config { compact_history: true, ..config }, &size, VoidListener);
            let (mut pa, mut pb): (Processor, Processor) = Default::default();
            for step in 0..60 {
                let op = r.below(12);
                let before = (a.grid().display_offset(), a.history_size(), a.columns(), a.screen_lines(), b.grid().raw.packed_len());
                let what = format!("seed {seed} step {step} op {op} before {before:?}");
                match op {
                    0..=6 => {
                        let s = r.output();
                        pa.advance(&mut a, s.as_bytes());
                        pb.advance(&mut b, s.as_bytes());
                    },
                    7 => {
                        let (columns, lines) = (2 + r.below(140), 1 + r.below(70));
                        for t in [&mut a, &mut b] {
                            t.resize(TermSize::new(columns, lines));
                        }
                    },
                    8 => {
                        let columns = a.columns();
                        let (columns, lines) = (columns, 1 + r.below(200));
                        for t in [&mut a, &mut b] {
                            t.resize(TermSize::new(columns, lines));
                        }
                    },
                    9 => {
                        let (up, down) = (r.below(900) as i32, r.below(300) as i32);
                        a.scroll_display(Scroll::Delta(up - down));
                        b.scroll_display(Scroll::Delta(up - down));
                    },
                    10 => {
                        // Writing to a line of history must last.
                        let line = Line(-(r.below(a.grid().history_size() + 1) as i32));
                        for t in [&mut a, &mut b] {
                            t.grid_mut()[line][Column(1)].c = 'W';
                        }
                        b.grid_mut().tidy();
                    },
                    _ => {
                        let at = Point::new(a.grid().topmost_line(), Column(0));
                        let end = Point::new(a.grid().bottommost_line(), a.grid().last_column());
                        for t in [&mut a, &mut b] {
                            let mut s = Selection::new(SelectionType::Simple, at, Side::Left);
                            s.update(end, Side::Right);
                            t.selection = Some(s);
                        }
                        assert_eq!(a.selection_to_string(), b.selection_to_string(), "{what}");
                    },
                }
                packed_lines += b.grid().raw.packed_len();
                same(&a, &b, &what);
                if r.below(3) == 0 {
                    b.grid_mut().tidy();
                    same(&a, &b, &what);
                }
            }
        }
        assert!(packed_lines > 100_000, "only {packed_lines} lines were packed");
    }

    /// Scrolling part of the screen adds no history, so reading back must not move past its end.
    #[test]
    fn partial_scroll_keeps_to_history() {
        let mut t = Term::new(Config::default(), &TermSize::new(20, 10), VoidListener);
        let mut p: Processor = Default::default();
        p.advance(&mut t, "line\r\n".repeat(20).as_bytes());
        t.scroll_display(Scroll::Top);
        p.advance(&mut t, b"\x1b[3;8r\x1b[5S\x1b[5S");
        assert_eq!(t.grid().display_offset(), t.grid().history_size());
    }

    /// A wide character that did not fit is copied with the line that has its place, not the
    /// character above.
    #[test]
    fn copies_wrapped_wide_character() {
        let mut t = Term::new(Config::default(), &TermSize::new(5, 4), VoidListener);
        let mut p: Processor = Default::default();
        p.advance(&mut t, "above\r\nabcd漢".as_bytes());
        let mut s = Selection::new(SelectionType::Simple, Point::new(Line(1), Column(0)), Side::Left);
        s.update(Point::new(Line(1), Column(4)), Side::Right);
        t.selection = Some(s);
        assert_eq!(t.selection_to_string().unwrap().trim_end(), "abcd漢");
    }

    #[test]
    fn packed_history_is_small_and_closes() {
        let size = TermSize::new(100, 30);
        let config = Config { compact_history: true, ..Config::default() };
        let mut t = Term::new(config, &size, VoidListener);
        let mut p: Processor = Default::default();
        for i in 0..20_000 {
            p.advance(&mut t, format!("\x1b[32m{i}\x1b[0m the quick brown fox jumps over the lazy dog, again\r\n").as_bytes());
        }
        let cold = |t: &Term<VoidListener>| (t.grid().raw.cold().bytes(), t.grid().raw.cold().open_blocks());
        assert_eq!(t.grid().history_size(), 10_000);
        assert!(cold(&t).0 < 1_000_000, "{:?}", cold(&t));
        assert_eq!(cold(&t).1, 0);
        for line in 1..=10_000 {
            let _ = t.grid()[Line(-line)][Column(0)].c;
        }
        assert!(cold(&t).1 > 100);
        t.scroll_display(Scroll::Delta(5000));
        assert!((1..=2).contains(&cold(&t).1));
        t.scroll_display(Scroll::Bottom);
        assert_eq!(cold(&t).1, 0);
    }
}
