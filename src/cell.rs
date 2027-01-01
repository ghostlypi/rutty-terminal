//! A character on screen in eight bytes.
//!
//! ```text
//!  0..21  text: the character xor a space, or a number in `Tables::clusters`
//! 21      CLUSTER: which of the two
//! 22..24  width: narrow, WIDE, its SPACER, or LEADING (a wide one did not fit here)
//! 24..64  style:  24..53 colors, 53..62 attributes, 62..64 how to read them:
//!         0  24..33 foreground, 33..42 background, from the palette
//!         1  24..48 a 24-bit foreground on the default background
//!         2  24..53 a number in `Tables::styles`, for everything rarer
//! ```
//!
//! A blank cell is all zeros, so fresh memory is an empty screen.
use crate::save::{In, Out};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(transparent)]
pub struct Cell(pub(crate) u64);

const TEXT: u64 = (1 << 21) - 1;
pub(crate) const CLUSTER: u64 = 1 << 21;
pub(crate) const WIDE: u64 = 1 << 22;
pub(crate) const SPACER: u64 = 2 << 22;
pub(crate) const LEADING: u64 = 3 << 22;
pub(crate) const WIDTH: u64 = 3 << 22;
pub(crate) const STYLE: u64 = !0 << 24;
const FG: u32 = 24;
const BG: u32 = 33;
const ATTRS: u32 = 53;
const KIND: u32 = 62;
const RGB: u64 = 1 << KIND;
pub(crate) const TABLE: u64 = 2 << KIND;

impl Cell {
    pub(crate) fn new(c: char, rest: u64) -> Cell {
        Cell(c as u64 ^ 0x20 | rest)
    }
    #[inline]
    pub fn is_wide(self) -> bool {
        self.0 & WIDTH == WIDE
    }
    #[inline]
    pub fn is_spacer(self) -> bool {
        self.0 & WIDTH == SPACER
    }
    #[inline]
    pub fn is_leading(self) -> bool {
        self.0 & WIDTH == LEADING
    }
    /// Everything but the text and its width: equal bits look the same.
    #[inline]
    pub fn style_bits(self) -> u64 {
        self.0 & STYLE
    }
    /// The same place with a space in it.
    pub(crate) fn emptied(self) -> Cell {
        Cell(self.0 & STYLE)
    }
}

/// Attributes, as bits. The underline is a number, since there is one at a time.
pub mod attr {
    pub const INVERSE: u16 = 1;
    pub const BOLD: u16 = 2;
    pub const ITALIC: u16 = 4;
    pub const DIM: u16 = 8;
    pub const HIDDEN: u16 = 16;
    pub const STRIKE: u16 = 32;
    pub const UNDERLINE: u16 = 7 << 6;
    pub const fn underline(n: u16) -> u16 {
        n << 6
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum Color {
    #[default]
    Default,
    /// The sixteen that dim differently from the same colors asked for by index.
    Named(u8),
    Indexed(u8),
    Rgb(u8, u8, u8),
}

impl Color {
    fn code(self) -> Option<u64> {
        match self {
            Color::Default => Some(0),
            Color::Named(n) => Some(1 + n as u64),
            Color::Indexed(n) => Some(17 + n as u64),
            Color::Rgb(..) => None,
        }
    }
    fn decode(n: u64) -> Color {
        match n & 0x1ff {
            0 => Color::Default,
            n @ 1..=16 => Color::Named(n as u8 - 1),
            n => Color::Indexed((n - 17) as u8),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub attrs: u16,
    pub underline: Option<Color>,
    pub link: Option<Arc<str>>,
}

impl Style {
    /// As the numbers of an SGR sequence.
    pub(crate) fn sequence(&self) -> String {
        let mut n: Vec<String> = vec![];
        for (bit, code) in [(attr::BOLD, 1), (attr::DIM, 2), (attr::ITALIC, 3)] {
            n.extend((self.attrs & bit != 0).then(|| code.to_string()));
        }
        match (self.attrs & attr::UNDERLINE) >> attr::UNDERLINE.trailing_zeros() {
            0 => {}
            1 => n.push("4".into()),
            kind => n.push(format!("4:{kind}")),
        }
        for (bit, code) in [(attr::INVERSE, 7), (attr::HIDDEN, 8), (attr::STRIKE, 9)] {
            n.extend((self.attrs & bit != 0).then(|| code.to_string()));
        }
        for (c, base) in [(self.fg, 30), (self.bg, 40), (self.underline.unwrap_or_default(), 50)] {
            match c {
                Color::Default => {}
                Color::Named(i) if base < 50 => n.push((base + i as u32 + if i > 7 { 52 } else { 0 }).to_string()),
                Color::Named(i) | Color::Indexed(i) => n.push(format!("{}:5:{i}", base + 8)),
                Color::Rgb(r, g, b) => n.push(format!("{}:2:{r}:{g}:{b}", base + 8)),
            }
        }
        if n.is_empty() { "0".into() } else { n.join(";") }
    }
}

/// Multiply and rotate: the keys are small and nobody can gain from collisions but themselves.
#[derive(Default)]
pub struct Quick(u64);

impl Hasher for Quick {
    fn finish(&self) -> u64 {
        self.0 ^ self.0 >> 32
    }
    fn write(&mut self, b: &[u8]) {
        for c in b.chunks(8) {
            let mut w = [0; 8];
            w[..c.len()].copy_from_slice(c);
            self.write_u64(u64::from_le_bytes(w));
        }
    }
    fn write_u8(&mut self, n: u8) {
        self.write_u64(n as u64)
    }
    fn write_u16(&mut self, n: u16) {
        self.write_u64(n as u64)
    }
    fn write_u32(&mut self, n: u32) {
        self.write_u64(n as u64)
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64)
    }
}

/// Values with numbers. Unused ones are found by looking at every cell, which `full` asks for
/// each time the table has doubled, so it costs little per value.
struct Table<T> {
    values: Vec<Option<T>>,
    numbers: HashMap<T, u32, BuildHasherDefault<Quick>>,
    free: Vec<u32>,
    sweep_at: usize,
}

const FIRST_SWEEP: usize = 4096;

impl<T> Default for Table<T> {
    fn default() -> Self {
        Table { values: vec![], numbers: HashMap::default(), free: vec![], sweep_at: FIRST_SWEEP }
    }
}

impl<T: Clone + Eq + Hash> Table<T> {
    fn number(&mut self, v: &T) -> u32 {
        if let Some(n) = self.numbers.get(v) {
            return *n;
        }
        let n = self.free.pop().unwrap_or(self.values.len() as u32);
        if n as usize == self.values.len() {
            self.values.push(None);
        }
        self.values[n as usize] = Some(v.clone());
        self.numbers.insert(v.clone(), n);
        n
    }
    fn get(&self, n: u64) -> Option<&T> {
        self.values.get(n as usize)?.as_ref()
    }
    fn sweep(&mut self, used: &[bool]) {
        for (n, v) in self.values.iter_mut().enumerate() {
            if !used[n] && let Some(v) = v.take() {
                self.numbers.remove(&v);
                self.free.push(n as u32);
            }
        }
        self.sweep_at = (2 * self.numbers.len()).max(FIRST_SWEEP);
    }
}

/// What does not fit in a cell.
#[derive(Default)]
pub(crate) struct Tables {
    styles: Table<Style>,
    clusters: Table<Box<[char]>>,
}

/// Which numbers are in use, while sweeping.
pub(crate) struct Used {
    styles: Vec<bool>,
    clusters: Vec<bool>,
}

impl Used {
    pub fn see(&mut self, c: Cell) {
        if c.0 >> KIND == 2 {
            self.styles[(c.0 >> FG) as usize & 0x1fff_ffff] = true;
        }
        if c.0 & CLUSTER != 0 {
            self.clusters[(c.0 & TEXT) as usize] = true;
        }
    }
}

impl Color {
    fn save(self, o: &mut Out) {
        o.num(match self {
            Color::Rgb(r, g, b) => 1 << 24 | (r as u64) << 16 | (g as u64) << 8 | b as u64,
            _ => self.code().unwrap_or(0),
        });
    }
    fn load(i: &mut In) -> Option<Color> {
        let n = i.num()?;
        Some(if n >> 24 & 1 != 0 { Color::Rgb((n >> 16) as u8, (n >> 8) as u8, n as u8) } else { Color::decode(n) })
    }
}

impl Style {
    pub(crate) fn save(&self, o: &mut Out) {
        self.fg.save(o);
        self.bg.save(o);
        o.num(self.attrs);
        o.maybe(self.underline, |o, c| c.save(o));
        o.maybe(self.link.as_ref(), |o, l| o.bytes(l.as_bytes()));
    }
    pub(crate) fn load(i: &mut In) -> Option<Style> {
        Some(Style { fg: Color::load(i)?, bg: Color::load(i)?, attrs: i.num()? as u16, underline: i.maybe(Color::load)?, link: i.maybe(|i| i.text())?.map(Arc::from) })
    }
}

impl<T: Clone + Eq + Hash> Table<T> {
    fn save(&self, o: &mut Out, one: impl Fn(&mut Out, &T)) {
        o.num(self.values.len());
        self.values.iter().for_each(|v| o.maybe(v.as_ref(), |o, v| one(o, v)));
    }
    fn load(i: &mut In, one: impl Fn(&mut In) -> Option<T>) -> Option<Table<T>> {
        let mut t = Table::default();
        for n in 0..i.num()? {
            let v = i.maybe(&one)?;
            match &v {
                Some(v) => drop(t.numbers.insert(v.clone(), n as u32)),
                None => t.free.push(n as u32),
            }
            t.values.push(v);
        }
        t.sweep_at = (2 * t.numbers.len()).max(FIRST_SWEEP);
        Some(t)
    }
}

impl Tables {
    pub fn save(&self, o: &mut Out) {
        self.styles.save(o, |o, s| s.save(o));
        self.clusters.save(o, |o, c| o.bytes(c.iter().collect::<String>().as_bytes()));
    }
    pub fn load(i: &mut In) -> Option<Tables> {
        Some(Tables { styles: Table::load(i, Style::load)?, clusters: Table::load(i, |i| Some(i.text()?.chars().collect()))? })
    }

    /// Style bits of a cell for `s`.
    pub fn encode(&mut self, s: &Style) -> u64 {
        if s.underline.is_none() && s.link.is_none() {
            let attrs = (s.attrs as u64) << ATTRS;
            match (s.fg, s.fg.code(), s.bg.code()) {
                (_, Some(f), Some(b)) => return f << FG | b << BG | attrs,
                (Color::Rgb(r, g, b), _, Some(0)) => {
                    return RGB | attrs | (r as u64) << 40 | (g as u64) << 32 | (b as u64) << 24;
                }
                _ => {}
            }
        }
        TABLE | (self.styles.number(s) as u64) << FG
    }

    /// Foreground, background and attributes.
    #[inline]
    pub fn look(&self, c: Cell) -> (Color, Color, u16) {
        let attrs = (c.0 >> ATTRS) as u16 & 0x1ff;
        match c.0 >> KIND {
            0 => (Color::decode(c.0 >> FG), Color::decode(c.0 >> BG), attrs),
            1 => (Color::Rgb((c.0 >> 40) as u8, (c.0 >> 32) as u8, (c.0 >> 24) as u8), Color::Default, attrs),
            _ => self.rare(c).map_or_else(Default::default, |s| (s.fg, s.bg, s.attrs)),
        }
    }

    /// The style, if it is one that has a table entry: only those have links or colored underlines.
    #[inline]
    pub fn rare(&self, c: Cell) -> Option<&Style> {
        if c.0 >> KIND != 2 {
            return None;
        }
        self.styles.get(c.0 >> FG & 0x1fff_ffff)
    }

    #[inline]
    /// The character, if that is ASCII.
    pub fn ascii(&self, c: Cell) -> u8 {
        u8::try_from(self.char(c)).unwrap_or(0xff)
    }

    pub fn char(&self, c: Cell) -> char {
        if c.0 & CLUSTER != 0 {
            return self.cluster(c).first().copied().unwrap_or(' ');
        }
        char::from_u32((c.0 & TEXT) as u32 ^ 0x20).unwrap_or(' ')
    }

    /// The character and what combines with it; empty for a plain character.
    pub fn cluster(&self, c: Cell) -> &[char] {
        if c.0 & CLUSTER == 0 {
            return &[];
        }
        self.clusters.get(c.0 & TEXT).map_or(&[], |t| t)
    }

    /// `c` with one more combining character.
    pub fn combine(&mut self, c: Cell, mark: char) -> Cell {
        let mut text = self.cluster(c).to_vec();
        if text.is_empty() {
            text.push(self.char(c));
        }
        // Enough for any script; the rest is somebody piling up accents for fun.
        if text.len() >= 16 || self.clusters.numbers.len() >= TEXT as usize {
            return c;
        }
        text.push(mark);
        let n = self.clusters.number(&text.into_boxed_slice());
        Cell(c.0 & !TEXT | CLUSTER | n as u64)
    }

    pub fn full(&self) -> bool {
        self.styles.numbers.len() >= self.styles.sweep_at || self.clusters.numbers.len() >= self.clusters.sweep_at
    }
    pub fn used(&self) -> Used {
        Used { styles: vec![false; self.styles.values.len()], clusters: vec![false; self.clusters.values.len()] }
    }
    pub fn links(&self) -> impl Iterator<Item = &str> {
        self.styles.values.iter().flatten().filter_map(|s| s.link.as_deref())
    }
    pub fn sweep(&mut self, used: Used) {
        self.styles.sweep(&used.styles);
        self.clusters.sweep(&used.clusters);
    }

    /// Nothing worth keeping: a space without color or line.
    pub fn is_empty(&self, c: Cell) -> bool {
        if c.0 == 0 {
            return true;
        }
        let (fg, bg, attrs) = self.look(c);
        c.0 & (CLUSTER | SPACER) == 0
            && matches!(self.char(c), ' ' | '\t')
            && (fg, bg) == (Color::Default, Color::Default)
            && attrs & (attr::INVERSE | attr::UNDERLINE | attr::STRIKE) == 0
    }
}
