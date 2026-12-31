//! The packed form of terminal lines, see [`crate::grid`].

use std::sync::Arc;

use crate::grid::Row;
use crate::grid::packed::Codec;
use crate::term::cell::{Cell, CellExtra, Flags};
use crate::vte::ansi::Color;

pub(crate) const CELLS: Codec<Cell> = Codec { pack, unpack };

/// Everything about a cell except its character.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Style {
    fg: Color,
    bg: Color,
    flags: Flags,
    /// Position in `extras`, plus one. 0 is none.
    extra: u32,
}

/// Some lines. Each is stored as: the number of cells before its blank end, the style of that
/// end, runs of (cells, style) and then the characters.
#[derive(Clone, Debug, Default)]
pub(crate) struct Packed {
    columns: usize,
    /// Where each line ends in `data`.
    ends: Box<[u32]>,
    data: Box<[u8]>,
    styles: Box<[Style]>,
    extras: Box<[Arc<CellExtra>]>,
}

impl Packed {
    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        size_of_val(&*self.ends) + self.data.len() + size_of_val(&*self.styles) + size_of_val(&*self.extras)
    }
}

/// Collects lines into a [`Packed`]. Its buffers are used again for the next one.
#[derive(Clone, Debug, Default)]
pub(crate) struct Packer {
    columns: usize,
    ends: Vec<u32>,
    data: Vec<u8>,
    styles: Vec<Style>,
    extras: Vec<Arc<CellExtra>>,
    /// Where a style with this hash was last seen.
    seen: Vec<u32>,
}

const SEEN: usize = 256;

impl Packer {
    pub fn finish(&mut self) -> Packed {
        let packed = Packed {
            columns: self.columns,
            ends: self.ends.as_slice().into(),
            data: self.data.as_slice().into(),
            styles: self.styles.as_slice().into(),
            extras: self.extras.as_slice().into(),
        };
        self.clear();
        packed
    }

    pub fn clear(&mut self) {
        self.ends.clear();
        self.data.clear();
        self.styles.clear();
        self.extras.clear();
    }

    #[inline(always)]
    fn number(&mut self, mut n: usize) {
        while n >= 0x80 {
            self.data.push(n as u8 | 0x80);
            n >>= 7;
        }
        self.data.push(n as u8);
    }

    /// The position of the cell's style in the table.
    fn style(&mut self, cell: &Cell) -> usize {
        let extra = match &cell.extra {
            None => 0,
            Some(extra) => {
                if !self.extras.last().is_some_and(|e| Arc::ptr_eq(e, extra)) {
                    self.extras.push(extra.clone());
                }
                self.extras.len() as u32
            },
        };
        let style = Style { fg: cell.fg, bg: cell.bg, flags: cell.flags, extra };
        let bits = |c: Color| match c {
            Color::Named(n) => n as u32,
            Color::Indexed(i) => 0x100_0000 | i as u32,
            Color::Spec(c) => 0x200_0000 | (c.r as u32) << 16 | (c.g as u32) << 8 | c.b as u32,
        };
        let hash = bits(style.fg)
            .wrapping_mul(0x9e37_79b1)
            .wrapping_add(bits(style.bg))
            .wrapping_mul(0x85eb_ca77)
            .wrapping_add(style.flags.bits() as u32 ^ extra << 16)
            .wrapping_mul(0xc2b2_ae3d);
        let slot = hash as usize >> 24;
        // Positions from an earlier block are harmless, as the style is compared.
        if self.seen.is_empty() {
            self.seen.resize(SEEN, 0);
        }
        let at = self.seen[slot] as usize;
        if self.styles.get(at) == Some(&style) {
            return at;
        }
        self.styles.push(style);
        self.seen[slot] = self.styles.len() as u32 - 1;
        self.styles.len() - 1
    }
}

#[inline(always)]
fn same_style(a: &Cell, b: &Cell) -> bool {
    let address = |c: &Cell| c.extra.as_ref().map_or(std::ptr::null(), Arc::as_ptr);
    a.fg == b.fg && a.bg == b.bg && a.flags == b.flags && address(a) == address(b)
}

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
struct StyleBytes(u64, u64, u64);

#[cfg(target_arch = "x86_64")]
impl PartialEq for StyleBytes {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        (self.0 ^ other.0) | (self.1 ^ other.1) | (self.2 ^ other.2) == 0
    }
}

/// How many cells at the start share their style.
fn run_length(cells: &[Cell]) -> usize {
    let first = &cells[0];
    let mut bytes = style_bytes(first);
    let mut run = 1;
    for cell in &cells[1..] {
        let other = style_bytes(cell);
        if other != bytes {
            // Unused bytes of a color may differ too.
            if !same_style(cell, first) {
                break;
            }
            bytes = other;
        }
        run += 1;
    }
    run
}

/// The memory of a cell except for its character. Equal bytes mean an equal style; with
/// different ones, the style may be equal still.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn style_bytes(cell: &Cell) -> StyleBytes {
    const {
        assert!(size_of::<Cell>() == 24 && align_of::<Cell>() == 8);
        assert!(std::mem::offset_of!(Cell, c) % 4 == 0);
    }
    const CHAR: usize = std::mem::offset_of!(Cell, c);
    const fn mask(word: usize) -> u64 {
        if CHAR / 8 == word { !(0xffff_ffff << (CHAR % 8 * 8)) } else { !0 }
    }
    let (a, b, c): (u64, u64, u64);
    // SAFETY: reads the 24 bytes of a cell. In assembly, as some may be padding, which has no
    // value that Rust could read.
    unsafe {
        std::arch::asm!(
            "mov {a}, [{p}]",
            "mov {b}, [{p} + 8]",
            "mov {c}, [{p} + 16]",
            p = in(reg) cell,
            a = out(reg) a,
            b = out(reg) b,
            c = out(reg) c,
            options(pure, readonly, nostack, preserves_flags)
        );
    }
    StyleBytes(a & mask(0), b & mask(1), c & mask(2))
}

#[cfg(not(target_arch = "x86_64"))]
#[inline(always)]
fn style_bytes(cell: &Cell) -> *const Cell {
    cell
}

fn pack(to: &mut Packer, row: &Row<Cell>) {
    let cells = &row[..];
    debug_assert!(to.ends.is_empty() || to.columns == cells.len());
    to.columns = cells.len();

    // The end of the line, as far as it is what a reset leaves behind.
    let last = &cells[cells.len() - 1];
    let blank = Cell { bg: last.bg, ..Cell::default() };
    // Cells past `occ` equal the last one.
    let end = if *last == blank { row.occ.min(cells.len()) } else { cells.len() };
    let used = cells[..end].iter().rposition(|c| *c != blank).map_or(0, |i| i + 1);
    to.number(used);
    let style = to.style(&blank);
    to.number(style);

    let mut rest = &cells[..used];
    while !rest.is_empty() {
        let run = run_length(rest);
        let style = to.style(&rest[0]);
        to.number(run);
        to.number(style);
        rest = &rest[run..];
    }

    // The text at once, not for each run, whose lengths a processor cannot predict.
    if cells[..used].iter().fold(0, |all, c| all | c.c as u32) < 0x80 {
        to.data.extend(cells[..used].iter().map(|c| c.c as u8));
    } else {
        for cell in &cells[..used] {
            to.data.extend_from_slice(cell.c.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }
    to.ends.push(to.data.len() as u32);
}

fn number(data: &mut &[u8]) -> usize {
    let (mut n, mut shift) = (0, 0);
    loop {
        let byte = data[0];
        *data = &data[1..];
        n |= (byte as usize & 0x7f) << shift;
        shift += 7;
        if byte < 0x80 {
            return n;
        }
    }
}

fn unpack(from: &Packed) -> Vec<Row<Cell>> {
    let cell = |style: usize, c: char| {
        let Style { fg, bg, flags, extra } = from.styles[style];
        let extra = extra.checked_sub(1).map(|i| from.extras[i as usize].clone());
        Cell { c, fg, bg, flags, extra }
    };
    let mut start = 0;
    let mut runs = Vec::new();
    from.ends
        .iter()
        .map(|&end| {
            let mut data = &from.data[start..end as usize];
            start = end as usize;
            let used = number(&mut data);
            let blank = cell(number(&mut data), ' ');
            runs.clear();
            let mut covered = 0;
            while covered < used {
                let run = number(&mut data);
                runs.push((run, number(&mut data)));
                covered += run;
            }
            let mut text = std::str::from_utf8(data).expect("packed from characters").chars();
            let mut cells = Vec::with_capacity(from.columns);
            for &(run, style) in &runs {
                let template = cell(style, ' ');
                cells.extend(text.by_ref().take(run).map(|c| Cell { c, ..template.clone() }));
            }
            cells.resize(from.columns, blank);
            Row::from_vec(cells, used)
        })
        .collect()
}
