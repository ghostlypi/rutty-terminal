//! Lines that scrolled off the screen, written one after another into large blocks.
//!
//! Each line is stored in the narrowest of three widths that holds all of its cells: one byte
//! for plain text in one style, four for palette colors, eight for anything. This is a fixed
//! rule for a whole line and not compression; the point is that writing less memory is faster,
//! and memory is what a flood of output waits for.
use crate::cell::{Cell, STYLE, Used};
use std::collections::VecDeque;

/// Words in a block.
const BLOCK: usize = 32 << 10;

/// Bits a four-byte cell keeps: a character below 256, palette colors, six attributes.
const NARROW: u64 = 0xff | 0x3_ffff << 24 | 0x3f << 53;

const BYTES: u64 = 0;
const HALVES: u64 = 1;
const WORDS: u64 = 2;

#[derive(Default)]
pub struct History {
    /// 0..16 cells, 16..18 width, 18 wrapped, 19.. first word, counting from the very first.
    rows: VecDeque<u64>,
    blocks: VecDeque<Box<[u64]>>,
    /// Number of `blocks[0]`.
    first: u64,
    end: u64,
    /// The last block that was emptied, for reuse.
    spare: Option<Box<[u64]>>,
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

impl History {
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Bytes set aside for lines.
    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.blocks.len() * BLOCK * 8 + self.rows.capacity() * 8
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
        let kind = if !differ(&row[..n.min(16)]) && !differ(row) {
            BYTES
        } else if row.iter().fold(0, |all, c| all | c.0) & !NARROW == 0 {
            HALVES
        } else {
            WORDS
        };
        let mut entry = n as u64 | kind << 16 | (wrapped as u64) << 18;
        let size = words(entry);
        if self.end as usize % BLOCK + size > BLOCK {
            self.end = self.end.next_multiple_of(BLOCK as u64);
        }
        entry |= self.end << 19;
        self.rows.push_back(entry);
        if size == 0 {
            return;
        }
        let block = (self.end / BLOCK as u64 - self.first) as usize;
        if block == self.blocks.len() {
            self.blocks.push_back(self.spare.take().unwrap_or_else(|| vec![0; BLOCK].into_boxed_slice()));
        }
        let out = &mut self.blocks[block][self.end as usize % BLOCK..][..size];
        self.end += size as u64;
        match kind {
            BYTES => {
                out[0] = style;
                let (chunks, rest) = row.as_chunks::<8>();
                for (w, c) in out[1..].iter_mut().zip(chunks) {
                    *w = u64::from_le_bytes(c.map(|c| c.0 as u8));
                }
                if !rest.is_empty() {
                    out[size - 1] = rest.iter().rev().fold(0, |w, c| w << 8 | c.0 & 0xff);
                }
            }
            HALVES => {
                let half = |c: Cell| c.0 & 0xff | (c.0 >> 24 & 0x3_ffff) << 8 | (c.0 >> 53 & 0x3f) << 26;
                let (pairs, rest) = row.as_chunks::<2>();
                for (w, c) in out.iter_mut().zip(pairs) {
                    *w = half(c[0]) | half(c[1]) << 32;
                }
                if let [c] = rest {
                    out[size - 1] = half(*c);
                }
            }
            _ => out.iter_mut().zip(row).for_each(|(w, c)| *w = c.0),
        }
    }

    fn data(&self, row: u64) -> &[u64] {
        let size = words(row);
        if size == 0 {
            return &[];
        }
        &self.blocks[(at(row) / BLOCK as u64 - self.first) as usize][at(row) as usize % BLOCK..][..size]
    }

    fn read(&self, row: u64, out: &mut Vec<Cell>) -> bool {
        let data = self.data(row);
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
        self.rows.pop_front();
        let keep = self.rows.front().map_or(self.end, |r| at(*r)) / BLOCK as u64;
        while self.first < keep && !self.blocks.is_empty() {
            self.spare = self.blocks.pop_front();
            self.first += 1;
        }
    }

    pub fn trim(&mut self, limit: usize) {
        while self.rows.len() > limit {
            self.pop_oldest();
        }
    }

    pub fn pop_newest(&mut self, out: &mut Vec<Cell>) -> Option<bool> {
        let row = self.rows.pop_back()?;
        let wrapped = self.read(row, out);
        self.end = at(row);
        self.blocks.truncate((self.end / BLOCK as u64 - self.first) as usize + 1);
        Some(wrapped)
    }

    pub fn clear(&mut self) {
        *self = History::default();
    }

    pub(crate) fn mark(&self, used: &mut Used) {
        for &row in &self.rows {
            let data = self.data(row);
            match row >> 16 & 3 {
                BYTES => data.iter().take(1).for_each(|w| used.see(Cell(*w))),
                HALVES => {}
                _ => data.iter().for_each(|w| used.see(Cell(*w))),
            }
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
        h.trim(0);
        assert!(h.bytes() < 1 << 20);
    }
}
