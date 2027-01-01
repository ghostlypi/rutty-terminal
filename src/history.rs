//! Lines that scrolled off the screen, written one after another into large blocks.
//!
//! Each line is stored in the narrowest of three widths that holds all of its cells: one byte
//! for plain text in one style, four for palette colors, eight for anything. This is a fixed
//! rule for a whole line and not compression; the point is that writing less memory is faster,
//! and memory is what a flood of output waits for.
//!
//! Compression comes later and elsewhere: a block that is well off the screen is packed by another
//! thread, so a long command costs little memory and its output is not slowed down.
use crate::cell::{CLUSTER, Cell, STYLE, TABLE, Used};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

/// Words in a block.
const BLOCK: usize = 32 << 10;
/// The newest blocks stay as they are.
const LOOSE: usize = 4;
const SPARE: usize = 2;
/// Blocks that may wait for the other thread. Past that, whoever writes them packs them.
const WAITING: usize = 32;

/// Bits a four-byte cell keeps: a character below 256, palette colors, six attributes.
const NARROW: u64 = 0xff | 0x3_ffff << 24 | 0x3f << 53;

const BYTES: u64 = 0;
const HALVES: u64 = 1;
const WORDS: u64 = 2;

type Words = Box<[u64]>;
type Slot = Arc<OnceLock<Box<[u8]>>>;

enum Data {
    Loose(Words),
    /// Being packed.
    Waiting(Arc<Words>, Slot),
    Packed(Box<[u8]>),
}

struct Block {
    data: Data,
    /// May have cells whose look is in `Tables`.
    rare: bool,
    /// The longest line, and whether any goes on in the next.
    widest: usize,
    wraps: bool,
}

#[derive(Default)]
pub struct History {
    /// Nothing is packed.
    plain: bool,
    /// 0..16 cells, 16..18 width, 18 wrapped, 19.. first word, counting from the very first.
    rows: VecDeque<u64>,
    blocks: VecDeque<Block>,
    /// Number of `blocks[0]`.
    first: u64,
    end: u64,
    /// Blocks that were emptied, for reuse: memory that was in use just now is faster.
    spare: Vec<Words>,
    /// Number of the first block that is loose, and of the first that is not packed yet.
    loose: u64,
    waiting: u64,
    /// Bytes of those that are.
    packed: usize,
    /// For the block that comes next: see there.
    wraps: bool,
    /// Lines that commands start on, counting from the very first line, and how many are gone.
    starts: VecDeque<u64>,
    gone: u64,
    /// The packed block that was read last.
    open: RefCell<Option<(u64, Words)>>,
}

fn bytes(words: &[u64]) -> &[u8] {
    // SAFETY: the same memory; any bytes will do.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), size_of_val(words)) }
}

fn pack(words: &[u64]) -> Box<[u8]> {
    lz4_flex::block::compress(bytes(words)).into_boxed_slice()
}

fn unpack(packed: &[u8], words: &mut [u64]) {
    // SAFETY: as above, and any bytes make a number.
    let out = unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast(), size_of_val(words)) };
    let n = lz4_flex::block::decompress_into(packed, out);
    debug_assert_eq!(n.ok(), Some(BLOCK * 8));
}

type Jobs = Option<Mutex<Sender<(Arc<Words>, Slot)>>>;
/// The thread that packs, for all terminals. One is enough for a program's output, and several that
/// take turns make whoever writes it 10 % slower.
static PACKER: LazyLock<Jobs> = LazyLock::new(|| packers(1));
/// More of them, for when it falls behind: resizing moves everything at once.
static HELPERS: LazyLock<Jobs> = LazyLock::new(|| packers(std::thread::available_parallelism().map_or(1, |n| n.get() / 2).clamp(1, 3)));

/// None if they did not start.
fn packers(n: usize) -> Jobs {
    let (to, from) = channel::<(Arc<Words>, Slot)>();
    let from = Arc::new(Mutex::new(from));
    let started = (0..n).filter(|_| {
        let from = from.clone();
        let next = move || from.lock().unwrap_or_else(|e| e.into_inner()).recv();
        let work = move || {
            while let Ok((words, slot)) = next() {
                // Unless it is forgotten already, or was done by who needed it.
                if Arc::strong_count(&slot) > 1 && slot.get().is_none() {
                    let packed = pack(&words);
                    drop(words); // first, so that whoever sees the result can have them back
                    let _ = slot.set(packed);
                }
            }
        };
        std::thread::Builder::new().name("history".into()).stack_size(256 << 10).spawn(work).is_ok()
    });
    (started.count() > 0).then(|| Mutex::new(to))
}

fn at(row: u64) -> u64 {
    row >> 19
}
fn cells(row: u64) -> usize {
    row as usize & 0xffff
}
fn words(row: u64) -> usize {
    match (cells(row), row >> 16 & 3) {
        (0, _) => 0,
        (n, BYTES) => 1 + n.div_ceil(8),
        (n, HALVES) => n.div_ceil(2),
        (n, _) => n,
    }
}

/// How much to keep.
#[derive(Clone, Copy, Debug)]
pub struct Keep {
    pub lines: usize,
    /// Commands whose output stays complete, however long it is.
    pub commands: usize,
    /// Most memory for that.
    pub bytes: usize,
}

impl History {
    pub fn new(keep: Keep) -> History {
        // A number of lines is small enough as it is.
        History { plain: keep.commands == 0, ..History::default() }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Bytes set aside for lines.
    pub fn bytes(&self) -> usize {
        self.packed + (self.first + self.blocks.len() as u64 - self.waiting) as usize * BLOCK * 8 + self.rows.len() * 8
    }

    /// A command starts on the line that is pushed next.
    pub fn start(&mut self) {
        let line = self.gone + self.rows.len() as u64;
        if self.starts.back() != Some(&line) {
            self.starts.push_back(line);
        }
    }

    pub fn starts_at(&self, i: usize) -> bool {
        self.starts.binary_search(&(self.gone + i as u64)).is_ok()
    }

    /// Whether line `i` is part of the last `n` commands, or of what was there before any.
    pub fn recent(&self, i: usize, n: usize) -> bool {
        n > 0 && self.starts.len().checked_sub(n).is_none_or(|k| self.starts[k] <= self.gone + i as u64)
    }

    /// Hand over all but the newest `keep` blocks, and take back those that are done. With 0,
    /// wait for all of them.
    #[cold]
    fn pack_old(&mut self, keep: usize) {
        while self.loose + (keep as u64) < self.first + self.blocks.len() as u64 {
            let b = &mut self.blocks[(self.loose - self.first) as usize];
            if let Data::Loose(words) = &mut b.data {
                let (words, slot) = (Arc::new(std::mem::take(words)), Slot::default());
                let behind = self.loose - self.waiting >= WAITING as u64 / 2;
                if let Some(to) = if behind { &*HELPERS } else { &*PACKER } {
                    let _ = to.lock().unwrap_or_else(|e| e.into_inner()).send((words.clone(), slot.clone()));
                }
                b.data = Data::Waiting(words, slot);
            }
            self.loose += 1;
        }
        while self.waiting < self.loose {
            let b = &mut self.blocks[(self.waiting - self.first) as usize];
            if let Data::Waiting(words, slot) = &mut b.data {
                if slot.get().is_none() {
                    if keep > 0 && self.loose - self.waiting <= WAITING as u64 && PACKER.is_some() {
                        break;
                    }
                    let _ = slot.set(pack(words));
                }
                // The other thread lets go of the words just before or after, so they may not be ours alone.
                let packed = match Arc::get_mut(slot) {
                    Some(s) => s.take().unwrap_or_default(),
                    None => slot.get().cloned().unwrap_or_default(),
                };
                let words = std::mem::take(words);
                self.packed += packed.len();
                b.data = Data::Packed(packed);
                self.spare.extend(Arc::try_unwrap(words).ok().filter(|_| self.spare.len() < SPARE));
            }
            self.waiting += 1;
        }
    }

    /// Move the oldest lines of `old` here as they are, a block at a time, for as long as they fit
    /// into `cols` and do not wrap, and at most `most` of them. Returns how many.
    pub fn adopt(&mut self, old: &mut History, cols: usize, most: usize) -> usize {
        let mut lines = 0;
        while let (Some(b), Some(&row)) = (old.blocks.front(), old.rows.front()) {
            // Only whole blocks, and none that is still written to.
            if b.wraps || b.widest > cols || old.loose == old.first || at(row) != old.first * BLOCK as u64 {
                break;
            }
            let end = (old.first + 1) * BLOCK as u64;
            let n = old.rows.partition_point(|r| at(*r) < end);
            if lines + n > most {
                break;
            }
            self.pack_old(0);
            self.end = self.end.next_multiple_of(BLOCK as u64);
            let number = self.end / BLOCK as u64;
            if self.blocks.is_empty() {
                (self.first, self.loose, self.waiting) = (number, number, number);
            }
            let before = self.gone + self.rows.len() as u64;
            while let Some(line) = old.starts.pop_front_if(|l| *l < old.gone + n as u64) {
                self.starts.push_back(line - old.gone + before);
            }
            self.rows.extend(old.rows.drain(..n).map(|r| r & 0x7ffff | (at(r) % BLOCK as u64 + self.end) << 19));
            old.gone += n as u64;
            lines += n;
            let Some(b) = old.blocks.pop_front() else { break };
            if let Data::Packed(p) = &b.data {
                old.packed -= p.len();
                self.packed += p.len();
            }
            self.blocks.push_back(b);
            self.end += BLOCK as u64;
            self.loose += 1;
            old.first += 1;
            old.waiting = old.waiting.max(old.first);
        }
        lines
    }

    /// Make the last block one that can be written to.
    fn loosen_last(&mut self) {
        let last = self.first + self.blocks.len() as u64;
        if last <= self.loose && let Some(b) = self.blocks.back_mut() {
            let mut words = vec![0; BLOCK].into_boxed_slice();
            match &b.data {
                Data::Loose(_) => {}
                Data::Waiting(w, _) => words.copy_from_slice(w),
                Data::Packed(p) => {
                    unpack(p, &mut words);
                    self.packed -= p.len();
                }
            }
            b.data = Data::Loose(words);
            self.open.take();
        }
        self.loose = self.loose.min(last.saturating_sub(1).max(self.first));
        self.waiting = self.waiting.min(self.loose);
    }

    /// Room for a line of `n` cells, described by `entry`. `all` has the bits of all of them.
    #[inline]
    fn place(&mut self, entry: u64, n: usize, all: u64) -> Option<&mut [u64]> {
        let size = words(entry);
        if self.end as usize % BLOCK + size > BLOCK {
            self.end = self.end.next_multiple_of(BLOCK as u64);
        }
        self.rows.push_back(entry | self.end << 19);
        if size == 0 {
            // Nothing but blanks, which may still go on in the next line.
            let block = (self.end / BLOCK as u64 - self.first) as usize;
            match self.blocks.get_mut(block) {
                Some(b) => b.wraps |= entry >> 18 & 1 != 0,
                None => self.wraps |= entry >> 18 & 1 != 0,
            }
            return None;
        }
        let block = (self.end / BLOCK as u64 - self.first) as usize;
        if block == self.blocks.len() {
            let words = self.spare.pop().unwrap_or_else(|| vec![0; BLOCK].into_boxed_slice());
            self.blocks.push_back(Block { data: Data::Loose(words), rare: false, widest: 0, wraps: std::mem::take(&mut self.wraps) });
            if self.blocks.len() > LOOSE && !self.plain {
                self.pack_old(LOOSE);
            }
        }
        let b = &mut self.blocks[block];
        b.rare |= all & (TABLE | CLUSTER) != 0;
        b.wraps |= entry >> 18 & 1 != 0;
        b.widest = b.widest.max(n);
        let Data::Loose(words) = &mut b.data else { unreachable!("the last block is loose") };
        let out = &mut words[self.end as usize % BLOCK..][..size];
        self.end += size as u64;
        Some(out)
    }

    /// Move the oldest line of `old` here as it is, if it fits into `cols` and does not go on.
    pub fn carry(&mut self, old: &mut History, cols: usize) -> bool {
        let Some(&row) = old.rows.front().filter(|r| **r >> 18 & 1 == 0 && cells(**r) <= cols) else { return false };
        if old.starts_at(0) {
            self.start();
        }
        let rare = words(row) > 0 && old.blocks[(at(row) / BLOCK as u64 - old.first) as usize].rare;
        old.with(row, |data| {
            if let Some(out) = self.place(row & 0x7ffff, cells(row), if rare { TABLE } else { 0 }) {
                out.copy_from_slice(data);
            }
        });
        old.pop_oldest();
        true
    }

    pub fn push(&mut self, mut row: &[Cell], wrapped: bool) {
        while let [rest @ .., Cell(0)] = row {
            row = rest;
        }
        let n = row.len();
        debug_assert!(n <= BLOCK);
        let style = row.first().map_or(0, |c| c.0 & STYLE);
        // Cells differ early if at all, so look at a few before looking at all.
        let differ = |r: &[Cell]| r.iter().fold(0, |d, c| d | (c.0 ^ style)) & !0xff != 0;
        let (kind, all) = if !differ(&row[..n.min(16)]) && !differ(row) {
            (BYTES, style)
        } else {
            let all = row.iter().fold(0, |all, c| all | c.0);
            (if all & !NARROW == 0 { HALVES } else { WORDS }, all)
        };
        let entry = n as u64 | kind << 16 | (wrapped as u64) << 18;
        let Some(out) = self.place(entry, n, all) else { return };
        let last = out.len() - 1;
        match kind {
            BYTES => {
                out[0] = style;
                let (chunks, rest) = row.as_chunks::<8>();
                for (w, c) in out[1..].iter_mut().zip(chunks) {
                    *w = u64::from_le_bytes(c.map(|c| c.0 as u8));
                }
                if !rest.is_empty() {
                    out[last] = rest.iter().rev().fold(0, |w, c| w << 8 | c.0 & 0xff);
                }
            }
            HALVES => {
                let half = |c: Cell| c.0 & 0xff | (c.0 >> 24 & 0x3_ffff) << 8 | (c.0 >> 53 & 0x3f) << 26;
                let (pairs, rest) = row.as_chunks::<2>();
                for (w, c) in out.iter_mut().zip(pairs) {
                    *w = half(c[0]) | half(c[1]) << 32;
                }
                if let [c] = rest {
                    out[last] = half(*c);
                }
            }
            _ => out.iter_mut().zip(row).for_each(|(w, c)| *w = c.0),
        }
    }

    fn with<T>(&self, row: u64, f: impl FnOnce(&[u64]) -> T) -> T {
        let size = words(row);
        if size == 0 {
            return f(&[]);
        }
        let (number, from) = (at(row) / BLOCK as u64, at(row) as usize % BLOCK);
        match &self.blocks[(number - self.first) as usize].data {
            Data::Loose(w) => f(&w[from..][..size]),
            Data::Waiting(w, _) => f(&w[from..][..size]),
            Data::Packed(p) => {
                let mut open = self.open.borrow_mut();
                let (n, words) = open.get_or_insert_with(|| (u64::MAX, vec![0; BLOCK].into_boxed_slice()));
                if *n != number {
                    unpack(p, words);
                    *n = number;
                }
                f(&words[from..][..size])
            }
        }
    }

    fn read(&self, row: u64, out: &mut Vec<Cell>) -> bool {
        self.with(row, |data| Self::decode(row, data, out))
    }

    fn decode(row: u64, data: &[u64], out: &mut Vec<Cell>) -> bool {
        out.clear();
        match row >> 16 & 3 {
            _ if data.is_empty() => {}
            BYTES => out.extend((0..cells(row)).map(|i| Cell(data[0] | data[1 + i / 8] >> (i % 8 * 8) & 0xff))),
            HALVES => out.extend((0..cells(row)).map(|i| {
                let h = data[i / 2] >> (i % 2 * 32) & 0xffff_ffff;
                Cell(h & 0xff | (h >> 8 & 0x3_ffff) << 24 | (h >> 26) << 53)
            })),
            _ => out.extend(data.iter().map(|w| Cell(*w))),
        }
        row >> 18 & 1 != 0
    }

    /// Line `i`, counting from the oldest, without the blanks at its end. Says if it wrapped.
    pub fn get(&self, i: usize, out: &mut Vec<Cell>) -> bool {
        self.read(self.rows[i], out)
    }

    pub fn wrapped(&self, i: usize) -> bool {
        self.rows[i] >> 18 & 1 != 0
    }

    pub fn pop_oldest(&mut self) {
        if self.rows.pop_front().is_some() {
            self.gone += 1;
        }
        while self.starts.front().is_some_and(|l| *l < self.gone) {
            self.starts.pop_front();
        }
        let keep = self.rows.front().map_or(self.end, |r| at(*r)) / BLOCK as u64;
        while self.first < keep && !self.blocks.is_empty() {
            match self.blocks.pop_front().map(|b| b.data) {
                Some(Data::Loose(w)) if self.spare.len() < SPARE => self.spare.push(w),
                Some(Data::Packed(p)) => self.packed -= p.len(),
                _ => {}
            }
            self.first += 1;
            self.loose = self.loose.max(self.first);
            self.waiting = self.waiting.max(self.first);
        }
    }

    /// Forget the oldest lines past `keep.lines`, but not of the last commands, unless all of it
    /// gets too big.
    #[inline]
    pub fn trim(&mut self, keep: Keep) {
        while self.rows.len() > keep.lines && (!self.recent(0, keep.commands) || self.bytes() > keep.bytes) {
            self.pop_oldest();
        }
    }

    pub fn pop_newest(&mut self, out: &mut Vec<Cell>) -> Option<bool> {
        let row = self.rows.pop_back()?;
        let wrapped = self.read(row, out);
        if self.starts.back() == Some(&(self.gone + self.rows.len() as u64)) {
            self.starts.pop_back();
        }
        self.end = at(row);
        while self.blocks.len() > (self.end / BLOCK as u64 - self.first) as usize + 1 {
            if let Some(Block { data: Data::Packed(p), .. }) = self.blocks.pop_back() {
                self.packed -= p.len();
            }
        }
        if self.first + self.blocks.len() as u64 <= self.loose {
            self.loosen_last();
        }
        Some(wrapped)
    }

    pub fn clear(&mut self) {
        *self = History { plain: self.plain, ..History::default() };
    }

    pub(crate) fn mark(&self, used: &mut Used) {
        for &row in &self.rows {
            if words(row) == 0 || !self.blocks[(at(row) / BLOCK as u64 - self.first) as usize].rare {
                continue;
            }
            self.with(row, |data| match row >> 16 & 3 {
                BYTES => data.iter().take(1).for_each(|w| used.see(Cell(*w))),
                HALVES => {}
                _ => data.iter().for_each(|w| used.see(Cell(*w))),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell::{Color, Style, Tables};

    #[test]
    fn every_width_comes_back_the_same() {
        let mut t = Tables::default();
        let mut pens = vec![0];
        for (fg, bg, attrs) in [
            (Color::Named(3), Color::Default, 0x3f),
            (Color::Indexed(255), Color::Indexed(254), 0x15),
            (Color::Rgb(1, 2, 3), Color::Default, 0x1ff),
            (Color::Rgb(1, 2, 3), Color::Rgb(255, 254, 253), 1),
        ] {
            pens.push(t.encode(&Style { fg, bg, attrs, ..Default::default() }));
        }
        let mut h = History::default();
        let (mut all, mut out) = (VecDeque::new(), vec![]);
        for i in 0..60_000usize {
            let row: Vec<Cell> = (0..i * 7 % 131)
                .map(|c| {
                    let text = if i % 11 == 0 && c == 40 { '漢' } else { (33 + (i + c) as u8 % 90) as char };
                    let pen = if i % 3 == 0 { 0 } else { c / (1 + i % 50) };
                    Cell::new(text, pens[(i + pen) % pens.len()])
                })
                .collect();
            h.push(&row, i % 5 == 0);
            all.push_back((row, i % 5 == 0));
            if all.len() > 5000 {
                (h.pop_oldest(), all.pop_front());
            }
            if i % 1000 == 7 {
                for _ in 0..i % 77 {
                    assert_eq!(h.pop_newest(&mut out), all.back().map(|r| r.1));
                    assert_eq!(Some(&out), all.pop_back().as_ref().map(|r| &r.0));
                }
            }
        }
        assert_eq!(h.len(), all.len());
        for (i, (row, wrapped)) in all.iter().enumerate() {
            assert_eq!((h.get(i, &mut out), &out), (*wrapped, row), "{i}");
        }
        assert!(h.bytes() < 4 << 20, "{}", h.bytes());
        h.trim(Keep { lines: 0, commands: 0, bytes: 0 });
        assert!(h.bytes() < 1 << 20);
    }

    #[test]
    fn long_output_is_packed_and_reads_the_same() {
        let line = |i: usize| -> Vec<Cell> {
            format!("{i} compiling something or other, warning {}", i % 97).chars().enumerate().map(|(c, t)| Cell::new(t, ((c / 9 + i) as u64 % 7) << 24)).collect()
        };
        let (mut h, mut out) = (History::default(), vec![]);
        for i in 0..200_000 {
            h.push(&line(i), i % 3 == 0);
        }
        // The other thread may still be at it.
        while h.waiting < h.loose {
            std::thread::yield_now();
            h.pack_old(LOOSE);
        }
        let loose = h.blocks.len() * BLOCK * 8;
        assert!(h.bytes() - h.len() * 8 < loose / 3, "{} of {loose}", h.bytes());
        for i in (0..200_000).step_by(37).chain((0..200_000).rev().step_by(4001)) {
            assert_eq!((h.get(i, &mut out), &out), (i % 3 == 0, &line(i)), "{i}");
        }
        // Back into what is packed, and on from there.
        for i in (50_000..200_000).rev() {
            assert_eq!((h.pop_newest(&mut out), &out), (Some(i % 3 == 0), &line(i)));
        }
        (50_000..90_000).for_each(|i| h.push(&line(i), false));
        for i in (0..90_000).step_by(11) {
            h.get(i, &mut out);
            assert_eq!(out, line(i), "{i}");
        }
        (0..90_000).for_each(|_| h.pop_oldest());
        assert_eq!((h.len(), h.packed), (0, 0));
    }

    #[test]
    fn a_number_of_lines_is_not_packed() {
        let text = [Cell::new('x', 0); 90];
        for (commands, packs) in [(0, false), (1, true)] {
            let mut h = History::new(Keep { lines: 50_000, commands, bytes: 1 << 30 });
            for cleared in [false, true] {
                (0..50_000).for_each(|_| h.push(&text, false));
                assert_eq!(h.loose > h.first, packs, "{commands} {cleared}");
                h.clear();
            }
        }
    }

    #[test]
    fn the_last_commands_stay_complete() {
        let text = [Cell::new('x', 0); 20];
        let keep = Keep { lines: 100, commands: 2, bytes: 1 << 20 };
        let mut h = History::default();
        let run = |h: &mut History, n: usize| {
            h.start();
            (0..n).for_each(|_| (h.push(&text, false), h.trim(keep)).1);
        };
        run(&mut h, 5000);
        assert_eq!(h.len(), 5000);
        run(&mut h, 10);
        assert_eq!(h.len(), 5010);
        run(&mut h, 10); // the long one is now the third from last
        assert_eq!(h.len(), 100);
        run(&mut h, 2_000_000); // too much even so
        assert!(h.len() > 20_000 && h.bytes() <= keep.bytes, "{} {}", h.len(), h.bytes());
    }
}
