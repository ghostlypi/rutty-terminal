//! The state of a terminal, and what each control sequence does to it.
use crate::cell::{CLUSTER, Cell, Color, LEADING, SPACER, Style, Tables, WIDE, WIDTH, attr};
use crate::grid::Grid;
use crate::errors::Number;
use crate::history::{History, Keep, Unsaved};
use crate::parser::{Utf8, decode, printable};
use crate::save::{In, Out, Vault};
use crate::select::Selection;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::ops::{BitOr, BitOrAssign, Range};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Modes(u32);

#[rustfmt::skip]
impl Modes {
    pub const SHOW_CURSOR: Modes = Modes(1);
    pub const APP_CURSOR: Modes = Modes(1 << 1);
    pub const APP_KEYPAD: Modes = Modes(1 << 2);
    pub const MOUSE_CLICK: Modes = Modes(1 << 3);
    pub const MOUSE_DRAG: Modes = Modes(1 << 4);
    pub const MOUSE_MOTION: Modes = Modes(1 << 5);
    pub const SGR_MOUSE: Modes = Modes(1 << 6);
    pub const UTF8_MOUSE: Modes = Modes(1 << 7);
    pub const BRACKETED_PASTE: Modes = Modes(1 << 8);
    pub const FOCUS_IN_OUT: Modes = Modes(1 << 9);
    pub const ALT_SCREEN: Modes = Modes(1 << 10);
    pub const ALTERNATE_SCROLL: Modes = Modes(1 << 11);
    pub const LINE_WRAP: Modes = Modes(1 << 12);
    pub const NEW_LINE: Modes = Modes(1 << 13);
    pub const ORIGIN: Modes = Modes(1 << 14);
    pub const INSERT: Modes = Modes(1 << 15);
    pub const URGENCY_HINTS: Modes = Modes(1 << 16);
    /// What belongs together shares a cell: emoji sequences, flags, syllables.
    pub const GRAPHEMES: Modes = Modes(1 << 17);
    // Kitty's keyboard protocol, in the order of its own bits.
    pub const DISAMBIGUATE_ESC_CODES: Modes = Modes(1 << KEYS);
    pub const REPORT_EVENT_TYPES: Modes = Modes(2 << KEYS);
    pub const REPORT_ALTERNATE_KEYS: Modes = Modes(4 << KEYS);
    pub const REPORT_ALL_KEYS_AS_ESC: Modes = Modes(8 << KEYS);
    pub const REPORT_ASSOCIATED_TEXT: Modes = Modes(16 << KEYS);
    pub const KITTY_KEYBOARD: Modes = Modes(31 << KEYS);
    pub const MOUSE: Modes = Modes(7 << 3);

    pub const fn empty() -> Modes {
        Modes(0)
    }
    #[inline]
    pub const fn contains(self, m: Modes) -> bool {
        self.0 & m.0 == m.0
    }
    #[inline]
    pub const fn intersects(self, m: Modes) -> bool {
        self.0 & m.0 != 0
    }
    fn set(&mut self, m: Modes, on: bool) {
        self.0 = if on { self.0 | m.0 } else { self.0 & !m.0 };
    }
}

const KEYS: u32 = 20;

impl BitOr for Modes {
    type Output = Modes;
    fn bitor(self, m: Modes) -> Modes {
        Modes(self.0 | m.0)
    }
}
impl BitOrAssign for Modes {
    fn bitor_assign(&mut self, m: Modes) {
        self.0 |= m.0;
    }
}
impl Default for Modes {
    fn default() -> Modes {
        Modes::SHOW_CURSOR | Modes::LINE_WRAP | Modes::ALTERNATE_SCROLL | Modes::URGENCY_HINTS
    }
}

/// What a program asks of the window.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// There is something new to draw.
    Wakeup,
    /// None to go back to the window's own.
    Title(Option<String>),
    /// Text for the clipboard, or for the selection that the middle button pastes.
    Copy { primary: bool, text: String },
    /// It wants to read that: answer with `prefix`, the text in base64 and `end`, or not at all.
    Paste { primary: bool, prefix: String, end: &'static str },
    /// An answer for the program.
    Reply(String),
    /// It wants to know a color: answer with `prefix`, the color and `end`.
    Color { index: usize, prefix: String, end: &'static str },
    /// It wants to know the size in pixels.
    PixelSize,
    /// The same as the largest Sixel image that makes sense.
    ImageSize,
    CursorStyle,
    Bell,
    ChildExit(std::process::ExitStatus),
    /// The program ended and all it wrote has been read.
    Exit,
}

pub trait Listener {
    fn event(&self, _: Event) {}
}
impl Listener for () {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Size {
    pub cols: usize,
    pub lines: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Lines to keep that scrolled away.
    pub history: usize,
    /// And all of the output of this many commands, however long, up to `memory` bytes.
    pub commands: usize,
    pub memory: usize,
    /// Whether `Modes::GRAPHEMES` is on until a program says otherwise.
    pub graphemes: bool,
    /// Whoever reads for us shows Sixel images, so say that they work.
    pub sixel: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config { history: 10_000, commands: 5, memory: 256 << 20, graphemes: true, sixel: false }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Shape {
    #[default]
    Block,
    Underline,
    Beam,
}

#[derive(Clone, Copy, Debug)]
pub enum Scroll {
    /// So many lines back.
    To(usize),
    /// Lines towards the past.
    Lines(i32),
    PageUp,
    PageDown,
    Top,
    Bottom,
}

#[derive(Clone, Default, Debug)]
pub struct Cursor {
    pub line: usize,
    pub col: usize,
    /// The last column was written: the next character goes on the next line.
    pub wrap: bool,
    style: Style,
    /// Which of G0 to G3 are line drawing characters.
    drawing: [bool; 4],
}

/// The normal or the alternate screen.
struct Side {
    grid: Grid,
    cursor: Cursor,
    saved: Cursor,
    keys: Vec<u8>,
}

impl Side {
    fn new(size: Size, keep: Keep) -> Side {
        Side { grid: Grid::new(size.lines, size.cols, keep), cursor: Cursor::default(), saved: Cursor::default(), keys: vec![] }
    }
}

pub const COLORS: usize = 269;
const CURSOR_COLOR: usize = 258;
const STACK: usize = 4096;
const NOTHING: Keep = Keep { lines: 0, commands: 0, bytes: 0 };

pub struct Term<L> {
    listener: L,
    side: Side,
    other: Side,
    pub(crate) tables: Tables,
    /// Style bits for what is written next, and what erasing leaves behind.
    pen: u64,
    blank: Cell,
    modes: Modes,
    region: Range<usize>,
    pub(crate) tabs: Vec<bool>,
    charset: usize,
    colors: Box<[Option<u32>; COLORS]>,
    shape: Option<Shape>,
    blinking: bool,
    title: Option<String>,
    titles: Vec<Option<String>>,
    pub selection: Option<Selection>,
    /// All of the screen changed.
    changed: bool,
    graphemes: bool,
    pub(crate) sixel: bool,
    /// The last character printed, for repeating.
    last: Option<char>,
    /// The line that the shell's prompt starts on, until it scrolls away.
    prompt: Option<usize>,
    /// The shell says where commands start.
    marks: bool,
    /// It said so of one that it has not said the end of.
    runs: bool,
}

#[inline]
fn columns(size: usize) -> usize {
    size.max(2)
}

impl<L: Listener> Term<L> {
    pub fn new(config: Config, size: Size, listener: L) -> Term<L> {
        let size = Size { cols: columns(size.cols), lines: size.lines.max(1) };
        Term {
            listener,
            side: Side::new(size, Keep { lines: config.history, commands: config.commands, bytes: config.memory }),
            other: Side::new(size, NOTHING),
            prompt: None,
            marks: false,
            runs: false,
            tables: Tables::default(),
            pen: 0,
            blank: Cell(0),
            modes: first_modes(config.graphemes),
            graphemes: config.graphemes,
            sixel: config.sixel,
            region: 0..size.lines,
            tabs: (0..size.cols).map(|c| c % 8 == 0).collect(),
            charset: 0,
            colors: Box::new([None; COLORS]),
            shape: None,
            blinking: false,
            title: None,
            titles: vec![],
            selection: None,
            changed: true,
            last: None,
        }
    }

    /// Write it all down; see `History::save`.
    pub fn save(&self, o: &mut Out, all: bool) {
        self.tables.save(o);
        o.flag(self.modes.contains(Modes::ALT_SCREEN));
        for side in [&self.side, &self.other] {
            side.grid.save(o, all);
            for c in [&side.cursor, &side.saved] {
                o.num(c.line);
                o.num(c.col);
                o.flag(c.wrap);
                c.style.save(o);
                c.drawing.iter().for_each(|d| o.flag(*d));
            }
            o.bytes(&side.keys);
        }
        o.num(self.pen);
        o.num(self.blank.0);
        o.num(self.modes.0);
        o.num(self.region.start);
        o.num(self.region.end);
        o.bytes(&self.tabs.iter().map(|t| *t as u8).collect::<Vec<_>>());
        o.num(self.charset);
        self.colors.iter().for_each(|c| o.maybe(*c, |o, c| o.num(c)));
        o.maybe(self.shape, |o, s| o.num(s as u64));
        o.flag(self.blinking);
        let title = |o: &mut Out, t: &Option<String>| o.maybe(t.as_ref(), |o, t| o.bytes(t.as_bytes()));
        title(o, &self.title);
        o.num(self.titles.len());
        self.titles.iter().for_each(|t| title(o, t));
        o.maybe(self.last, |o, c| o.num(c as u32));
        o.maybe(self.prompt, |o, l| o.num(l));
        o.flag(self.marks);
        o.flag(self.runs);
    }

    /// A terminal as it was written down.
    pub fn load(i: &mut In, config: Config, listener: L, vault: Option<Arc<Vault>>) -> Option<Term<L>> {
        let mut t = Term::new(config, Size { cols: 2, lines: 1 }, listener);
        t.tables = Tables::load(i)?;
        // The normal screen has the history.
        let (alternate, keep) = (i.flag()?, t.side.grid.keep);
        let mut sides = vec![];
        for normal in [!alternate, alternate] {
            let grid = Grid::load(i, if normal { keep } else { NOTHING }, vault.clone().filter(|_| normal))?;
            let (lines, cols) = (grid.lines, grid.cols);
            let mut cursor = || {
                let (line, col, wrap, style) = (i.size()?, i.size()?, i.flag()?, Style::load(i)?);
                let mut drawing = [false; 4];
                for d in &mut drawing {
                    *d = i.flag()?;
                }
                Some(Cursor { line: line.min(lines - 1), col: col.min(cols - 1), wrap, style, drawing })
            };
            sides.push(Side { cursor: cursor()?, saved: cursor()?, grid, keys: i.bytes()?.to_vec() });
        }
        (t.other, t.side) = (sides.pop()?, sides.pop()?);
        let (lines, cols) = (t.side.grid.lines, t.side.grid.cols);
        if (t.other.grid.lines, t.other.grid.cols) != (lines, cols) {
            return None;
        }
        (t.pen, t.blank, t.modes) = (i.num()?, Cell(i.num()?), Modes(i.num()? as u32));
        t.region = i.size()?..i.size()?;
        t.tabs = i.bytes()?.iter().map(|b| *b != 0).collect();
        if t.region.start >= t.region.end || t.region.end > lines || t.tabs.len() != cols {
            return None;
        }
        t.charset = i.size()?.min(3);
        for c in t.colors.iter_mut() {
            *c = i.maybe(|i| Some(i.num()? as u32))?;
        }
        t.shape = i.maybe(|i| Some([Shape::Block, Shape::Underline, Shape::Beam][i.size()?.min(2)]))?;
        t.blinking = i.flag()?;
        t.title = i.maybe(|i| i.text())?;
        for _ in 0..i.num()? {
            t.titles.push(i.maybe(|i| i.text())?);
        }
        t.last = i.maybe(|i| char::from_u32(i.num()? as u32))?;
        t.prompt = i.maybe(|i| i.size())?.filter(|l| *l < lines);
        (t.marks, t.runs) = (i.flag()?, i.flag()?);
        Some(t)
    }

    /// Put packed history into `vault` from now on.
    pub fn share(&mut self, vault: Arc<Vault>) {
        let normal = if self.modes.contains(Modes::ALT_SCREEN) { &mut self.other } else { &mut self.side };
        normal.grid.history.share(vault);
    }
    /// Make it small: nobody looks at it for a while.
    pub fn pack(&mut self) {
        self.side.grid.history.pack();
        self.other.grid.history.pack();
    }
    /// Memory that the output of long commands takes, and the most that it may.
    pub fn memory(&self) -> usize {
        self.scrolled().bytes()
    }
    /// The same without what will be much smaller soon.
    pub fn firm_memory(&self) -> usize {
        self.scrolled().firm()
    }
    /// `lax`: how much all terminals of this process may take before it is urgent to pack what waits.
    pub fn set_memory(&mut self, most: usize, lax: usize) {
        let normal = if self.modes.contains(Modes::ALT_SCREEN) { &mut self.other } else { &mut self.side };
        normal.grid.keep.bytes = most;
        normal.grid.history.set_most(most, lax);
    }
    /// Let go of the oldest lines until it takes no more than this. Returns whether any went.
    pub fn shrink(&mut self, bytes: usize) -> bool {
        let normal = if self.modes.contains(Modes::ALT_SCREEN) { &mut self.other } else { &mut self.side };
        normal.grid.shrink(bytes)
    }
    /// About once a second while there is output, and for as long as it says so: see `History::tidy`.
    pub fn tidy(&mut self) -> bool {
        let normal = if self.modes.contains(Modes::ALT_SCREEN) { &mut self.other } else { &mut self.side };
        normal.grid.history.tidy()
    }
    /// The part of it that has to do with the vault, which takes no time.
    pub fn take_stored(&mut self) {
        let normal = if self.modes.contains(Modes::ALT_SCREEN) { &mut self.other } else { &mut self.side };
        normal.grid.history.take_stored();
    }
    /// What should be stored in the vault before that.
    pub fn unsaved(&self) -> Vec<Unsaved> {
        self.scrolled().unsaved()
    }
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }
    /// A new program starts where an old one left off: below its text, and with nothing switched on.
    pub fn succeed(&mut self) {
        let parser = &mut crate::Parser::new();
        parser.advance(self, b"\x1b[?1049l\x1b[!p\x1b[0m\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1004l\x1b[?2004l\x1b[?25h\x1b[<99u\x1b(B\x0f");
        if self.side.cursor.col > 0 {
            parser.advance(self, b"\r\n");
        }
        (self.prompt, self.marks, self.runs, self.title) = (None, false, false, None);
    }

    // What the window reads.

    pub fn cols(&self) -> usize {
        self.side.grid.cols
    }
    pub fn lines(&self) -> usize {
        self.side.grid.lines
    }
    pub fn history(&self) -> usize {
        self.side.grid.history.len()
    }
    /// Lines that may still arrive before what is on display is forgotten, at least.
    pub fn room(&self) -> usize {
        self.side.grid.room()
    }
    /// Lines scrolled back.
    pub fn offset(&self) -> usize {
        self.side.grid.offset
    }
    pub fn cursor(&self) -> &Cursor {
        &self.side.cursor
    }
    pub fn modes(&self) -> Modes {
        self.modes
    }
    /// Shape of the cursor and whether it blinks.
    pub fn cursor_style(&self) -> (Shape, bool) {
        (self.shape.unwrap_or_default(), self.blinking)
    }
    /// Color `i` as 0xRRGGBB, if the program changed it: 0 to 255, then foreground, background
    /// and cursor.
    pub fn color(&self, i: usize) -> Option<u32> {
        self.colors[i]
    }

    /// Fill `out` with a line, one cell per column. Line 0 is the top of the screen when not
    /// scrolled back, and history counts down from -1. Says if the text goes on in the next line.
    pub fn read(&self, line: i32, out: &mut Vec<Cell>) -> bool {
        self.side.grid.read(line, out)
    }
    /// The lines above the screen: never those of the alternate one, which has none.
    pub(crate) fn scrolled(&self) -> &History {
        &if self.modes.contains(Modes::ALT_SCREEN) { &self.other } else { &self.side }.grid.history
    }
    pub(crate) fn tables(&self) -> &Tables {
        &self.tables
    }
    /// Numbers of the lines that commands start on.
    pub fn commands(&self) -> Vec<Number> {
        self.starts().map(|c| c.0).collect()
    }
    /// The same, and whether those commands failed.
    pub(crate) fn starts(&self) -> impl Iterator<Item = (Number, bool)> {
        let g = &self.side.grid;
        let shown = (0..g.lines).filter_map(|l| Some((self.top() + l as u64, g.row(l).start?)));
        self.scrolled().commands().chain(shown)
    }
    pub(crate) fn failed_at(&self, line: i32) -> bool {
        self.side.grid.failed_at(line)
    }
    /// Adds the ASCII of a line to `out`, and something else for every other character. Lines count as
    /// for `read`, and so does what it returns.
    pub(crate) fn text(&self, line: i32, out: &mut Vec<u8>) -> bool {
        let g = &self.side.grid;
        if line < 0 {
            return g.history.text((g.history.len() as i32 + line) as usize, &self.tables, out);
        }
        out.extend(g.used(line as usize).iter().map(|c| self.tables.ascii(*c)));
        g.row(line as usize).wrapped
    }
    /// Whether a line's text goes on in the next.
    pub fn wrapped(&self, line: i32) -> bool {
        self.side.grid.wrapped(line)
    }
    #[inline]
    pub fn char(&self, c: Cell) -> char {
        self.tables.char(c)
    }
    /// A character with its accents, if it has any.
    pub fn cluster(&self, c: Cell) -> &[char] {
        self.tables.cluster(c)
    }
    /// Foreground, background and attributes.
    #[inline]
    pub fn look(&self, c: Cell) -> (Color, Color, u16) {
        self.tables.look(c)
    }
    pub fn link(&self, c: Cell) -> Option<&str> {
        self.tables.rare(c)?.link.as_deref()
    }
    pub fn underline_color(&self, c: Cell) -> Option<Color> {
        self.tables.rare(c)?.underline
    }

    /// Tells `row` about rows on display that changed since the last call. True if all did.
    pub fn changes(&mut self, mut row: impl FnMut(usize)) -> bool {
        let grid = &mut self.side.grid;
        for line in 0..grid.lines {
            if std::mem::take(&mut grid.row_mut(line).dirty) && line + grid.offset < grid.lines {
                row(line + grid.offset);
            }
        }
        std::mem::take(&mut self.changed)
    }

    // What the window does.

    pub fn scroll(&mut self, by: Scroll) {
        let g = &mut self.side.grid;
        let (old, max) = (g.offset, g.history.len());
        g.offset = match by {
            Scroll::Lines(n) => (old as i64 + n as i64).clamp(0, max as i64) as usize,
            Scroll::PageUp => (old + g.lines).min(max),
            Scroll::PageDown => old.saturating_sub(g.lines),
            Scroll::To(n) => n.min(max),
            Scroll::Top => max,
            Scroll::Bottom => 0,
        };
        self.changed |= g.offset != old;
    }

    pub fn resize(&mut self, size: Size) {
        let (cols, lines) = (columns(size.cols), size.lines.max(1));
        let (old_cols, old_lines) = (self.cols(), self.lines());
        if (cols, lines) == (old_cols, old_lines) {
            return;
        }
        let alt = self.modes.contains(Modes::ALT_SCREEN);
        for (side, wrap) in [(&mut self.side, !alt), (&mut self.other, alt)] {
            let c = &mut side.cursor;
            let was = c.line as i32;
            if wrap && cols != old_cols {
                let mut at = (c.line, c.col);
                let mut saved = (side.saved.line, side.saved.col);
                side.grid.resize_wrap(&self.tables, lines, cols, &mut at, &mut saved);
                (c.line, c.col) = at;
                (side.saved.line, side.saved.col) = saved;
                if side.saved.wrap && side.saved.col + 1 < cols {
                    (side.saved.wrap, side.saved.col) = (false, side.saved.col + 1);
                }
                if c.wrap && c.col + 1 < cols {
                    (c.wrap, c.col) = (false, c.col + 1);
                }
            } else {
                side.grid.resize_plain(&self.tables, lines, cols, &mut c.line, &mut side.saved.line);
                c.wrap &= cols == old_cols;
            }
            c.col = c.col.min(cols - 1);
            side.saved.col = side.saved.col.min(cols - 1);
            side.saved.wrap &= cols == old_cols;
            if wrap == !alt && cols == old_cols {
                let by = c.line as i32 - was;
                let last = lines as i32 - 1;
                self.selection = self.selection.take().and_then(|s| s.moved(by, last));
            }
        }
        if cols != old_cols {
            self.selection = None;
            let old = self.tabs.len();
            self.tabs.resize(cols, false);
            (old..cols).for_each(|c| self.tabs[c] = c % 8 == 0);
        }
        self.region = 0..lines;
        self.prompt = None;
        self.changed = true;
    }

    /// The user entered a command at the shell. Needed for shells that do not say so themselves.
    pub fn entered(&mut self) {
        if !self.marks {
            self.start(self.side.cursor.line);
        }
    }

    fn start(&mut self, line: usize) {
        if !self.modes.contains(Modes::ALT_SCREEN) {
            self.side.grid.row_mut(line).start = Some(false);
            self.side.grid.let_go();
        }
    }

    // Everything below is called by the parser.

    /// OSC 133, with which a shell says what is what: A before the prompt, C before the output, D
    /// after it, with the exit status.
    pub(crate) fn shell_mark(&mut self, kind: u8, rest: &[u8]) {
        match kind {
            b'D' => {
                // With every prompt, also if nothing ran. 130 is Ctrl+C, and not news to anybody.
                let status = rest.strip_prefix(b";").map_or(&b""[..], |r| r.split(|b| *b == b';').next().unwrap_or_default());
                let fine = status.iter().all(|b| *b == b'0') || status == b"130";
                if std::mem::take(&mut self.runs) && !fine && !self.modes.contains(Modes::ALT_SCREEN) {
                    self.side.grid.failed();
                    self.changed = true;
                }
            }
            b'A' => (self.prompt, self.marks) = (Some(self.side.cursor.line), true),
            b'C' => {
                (self.marks, self.runs) = (true, true);
                let line = self.prompt.take().unwrap_or(self.side.cursor.line);
                self.start(line);
            }
            _ => {}
        }
    }

    pub(crate) fn send(&self, e: Event) {
        self.listener.event(e);
    }
    pub(crate) fn reply(&self, s: String) {
        self.send(Event::Reply(s));
    }

    fn drawing(&self) -> bool {
        self.side.cursor.drawing[self.charset]
    }

    /// Printable ASCII.
    #[inline]
    pub(crate) fn ascii(&mut self, mut text: &[u8]) {
        if let Some(b) = text.last() {
            self.last = Some(*b as char);
        }
        let plain = self.modes.0 & (Modes::LINE_WRAP.0 | Modes::INSERT.0) == Modes::LINE_WRAP.0 && !self.drawing();
        if !plain {
            return text.iter().for_each(|b| self.put(*b as char, 1));
        }
        let cols = self.side.grid.cols;
        while !text.is_empty() {
            if self.side.cursor.wrap {
                self.wrap();
            }
            let Cursor { line, col, .. } = self.side.cursor;
            let n = text.len().min(cols - col);
            let (now, rest) = text.split_at(n);
            text = rest;
            if self.side.grid.row(line).wide && self.crosses_wide(line, col..col + n) {
                now.iter().for_each(|b| self.put(*b as char, 1));
                continue;
            }
            let (_, cells) = self.side.grid.write(line, col, n);
            let pen = self.pen;
            for (cell, b) in cells.iter_mut().zip(now) {
                *cell = Cell(pen | (*b ^ 0x20) as u64);
            }
            let c = &mut self.side.cursor;
            if col + n < cols {
                c.col = col + n;
            } else {
                (c.col, c.wrap) = (cols - 1, true);
            }
        }
    }

    /// The characters at the start of `b`, ASCII or not, up to the first that needs care: one that is
    /// no text, or that may join others or have others join it. Returns their bytes, and does what
    /// `print` would do with one after the other.
    pub(crate) fn simple(&mut self, b: &[u8]) -> usize {
        let plain = self.modes.0 & (Modes::LINE_WRAP.0 | Modes::INSERT.0) == Modes::LINE_WRAP.0 && !self.drawing();
        if !plain || self.modes.contains(Modes::GRAPHEMES) && !self.after_simple() {
            return 0;
        }
        let (cols, pen) = (self.side.grid.cols, self.pen);
        let mut new = [Cell(0); 256];
        let mut done = 0;
        loop {
            let Cursor { col, wrap, .. } = self.side.cursor;
            let room = new.len().min(if wrap { cols } else { cols - col });
            let (mut i, mut n, mut wide) = (done, 0, false);
            while n < room && i < b.len() {
                if b[i] < 0x80 {
                    let k = printable(&b[i..b.len().min(i + room - n)]);
                    if k == 0 {
                        break;
                    }
                    for (cell, b) in new[n..n + k].iter_mut().zip(&b[i..i + k]) {
                        *cell = Cell(pen | (*b ^ 0x20) as u64);
                    }
                    (i, n) = (i + k, n + k);
                    continue;
                }
                let Utf8::Char(c, k) = decode(&b[i..]) else { break };
                match Kind::of(c) {
                    Kind::Narrow => new[n] = Cell::new(c, pen),
                    Kind::Wide if n + 2 <= room => {
                        new[n] = Cell::new(c, pen | WIDE);
                        new[n + 1] = Cell::new(' ', pen | SPACER);
                        (n, wide) = (n + 1, true);
                    }
                    _ => break,
                }
                (i, n) = (i + k, n + 1);
            }
            if n == 0 {
                return done;
            }
            let new = &new[..n];
            self.last = new.iter().rfind(|c| !c.is_spacer()).map(|c| self.tables.char(*c));
            done = i;
            if wrap {
                self.wrap();
            }
            let Cursor { line, col, .. } = self.side.cursor;
            if self.side.grid.row(line).wide && self.crosses_wide(line, col..col + n) {
                for c in new.iter().filter(|c| !c.is_spacer()) {
                    self.put(self.tables.char(*c), 1 + c.is_wide() as usize);
                }
                continue;
            }
            let (row, cells) = self.side.grid.write(line, col, n);
            cells.copy_from_slice(new);
            row.wide |= wide;
            let c = &mut self.side.cursor;
            (c.col, c.wrap) = if col + n < cols { (col + n, false) } else { (cols - 1, true) };
        }
    }

    /// Nothing that is simple itself joins what is before the cursor.
    fn after_simple(&self) -> bool {
        let Cursor { line, col, wrap, .. } = self.side.cursor;
        let used = self.side.grid.used(line);
        let Some(mut col) = (if wrap { Some(col) } else { col.checked_sub(1) }) else { return true };
        if used.get(col).is_some_and(|c| c.is_spacer()) {
            col = col.saturating_sub(1);
        }
        used.get(col).is_none_or(|c| c.0 & CLUSTER == 0 && Kind::of(self.tables.char(*c)) != Kind::Careful)
    }

    fn crosses_wide(&self, line: usize, cols: Range<usize>) -> bool {
        let used = self.side.grid.used(line);
        used[cols.start.min(used.len())..cols.end.min(used.len())].iter().any(|c| c.0 & WIDTH != 0)
    }

    pub(crate) fn print(&mut self, c: char) {
        self.last = Some(c);
        if self.modes.contains(Modes::GRAPHEMES) && c >= '\u{300}' && self.join(c) {
            return;
        }
        match c.width() {
            None => {}
            Some(0) => self.combine(c),
            Some(w) => self.put(c, w),
        }
    }

    pub(crate) fn repeat(&mut self, n: usize) {
        if let Some(c) = self.last {
            (0..n).for_each(|_| self.print(c));
        }
    }

    #[cold]
    fn combine(&mut self, mark: char) {
        let c = &self.side.cursor;
        let (line, mut col) = (c.line, if c.wrap { c.col } else { c.col.saturating_sub(1) });
        if self.side.grid.cell(line, col).is_spacer() {
            col = col.saturating_sub(1);
        }
        let cell = &mut self.side.grid.open(line, col + 1).1[col];
        *cell = self.tables.combine(*cell, mark);
        self.sweep();
    }

    /// Adds `c` to the character before the cursor if they are one. False if it starts a new one.
    fn join(&mut self, c: char) -> bool {
        let Cursor { line, col, wrap, .. } = self.side.cursor;
        let Some(mut col) = (if wrap { Some(col) } else { col.checked_sub(1) }) else { return false };
        if self.side.grid.cell(line, col).is_spacer() {
            col = col.saturating_sub(1);
        }
        let old = self.side.grid.cell(line, col);
        let first = [self.tables.char(old)];
        let text = match self.tables.cluster(old) {
            [] => &first[..],
            t => t,
        };
        let last = text[text.len() - 1];
        let mut wide = old.is_wide();
        let pair = |c| UnicodeWidthStr::width(String::from_iter([last, c]).as_str());
        match c {
            // Asks for the colored picture, or for the plain letter, of characters that have both.
            '\u{fe0f}' if pair(c) == 2 => wide = true,
            '\u{fe0e}' if text.len() == 1 && pair(c) == 1 && pair('\u{fe0f}') == 2 => wide = false,
            '\u{fe0e}' | '\u{fe0f}' => return true,
            _ if c.width() == Some(0) => return false,
            _ if !may_join(last, c, text.len()) => return false,
            // A skin tone only belongs to what has skin; the Unicode rules join it to anything.
            '\u{1f3fb}'..='\u{1f3ff}' if last != '\u{fe0f}' && pair(c) != 2 => return false,
            _ => {
                let all: String = text.iter().copied().chain([c]).collect();
                if all.graphemes(true).nth(1).is_some() {
                    return false;
                }
                wide |= text.iter().filter_map(|c| c.width()).sum::<usize>() + c.width().unwrap_or(0) > 1;
            }
        }
        if wide && !old.is_wide() && col + 1 >= self.side.grid.cols && !self.modes.contains(Modes::LINE_WRAP) {
            return true;
        }
        let new = Cell(self.tables.combine(old, c).0 & !WIDTH);
        if wide == old.is_wide() {
            self.side.grid.open(line, col + 1).1[col] = Cell(new.0 | if wide { WIDE } else { 0 });
        } else {
            (self.side.cursor.col, self.side.cursor.wrap) = (col, false);
            if wide {
                self.widen(new);
            } else {
                self.set(new);
                self.side.cursor.col += 1;
            }
        }
        self.sweep();
        true
    }

    /// Gives the narrow character at the cursor two cells, on the next line if there is only one.
    fn widen(&mut self, new: Cell) {
        let style = new.style_bits();
        let cols = self.side.grid.cols;
        let Cursor { line, col, .. } = self.side.cursor;
        if col + 1 >= cols {
            self.set(Cell::new(' ', style | LEADING));
            self.wrap();
        } else if self.modes.contains(Modes::INSERT) && col + 2 < cols {
            self.shift(line, col + 1, cols - 1).copy_within(col + 1..cols - 1, col + 2);
        }
        self.put_wide(new, style);
    }

    fn put_wide(&mut self, new: Cell, style: u64) {
        self.set(Cell(new.0 | WIDE));
        self.side.cursor.col += 1;
        self.set(Cell::new(' ', style | SPACER));
        let c = &mut self.side.cursor;
        self.side.grid.row_mut(c.line).wide = true;
        if c.col + 1 < self.side.grid.cols { c.col += 1 } else { c.wrap = true }
    }

    fn put(&mut self, c: char, width: usize) {
        if self.side.cursor.wrap {
            self.wrap();
        }
        let cols = self.side.grid.cols;
        let (line, col) = (self.side.cursor.line, self.side.cursor.col);
        if self.modes.contains(Modes::INSERT) && col + width < cols {
            self.shift(line, col, cols - width).copy_within(col..cols - width, col + width);
        }
        if width == 1 {
            let c = if self.drawing() { line_drawing(c) } else { c };
            self.set(Cell::new(c, self.pen));
        } else {
            if col + 1 >= cols {
                if !self.modes.contains(Modes::LINE_WRAP) {
                    self.side.cursor.wrap = true;
                    return;
                }
                self.set(Cell::new(' ', self.pen | LEADING));
                self.wrap();
            }
            return self.put_wide(Cell::new(c, self.pen), self.pen);
        }
        let c = &mut self.side.cursor;
        if c.col + 1 < cols { c.col += 1 } else { c.wrap = true }
    }

    /// Write a cell at the cursor. Half a wide character does not survive the other half.
    #[inline]
    fn set(&mut self, new: Cell) {
        let Cursor { line, col, .. } = self.side.cursor;
        let g = &mut self.side.grid;
        if g.row(line).wide {
            let old = g.cell(line, col);
            if old.is_wide() || old.is_spacer() {
                let (last, (_, cells)) = (g.cols - 1, g.open(line, g.cols.min(col + 2)));
                if old.is_wide() && col < last {
                    if cells[col + 1].is_spacer() {
                        cells[col + 1].0 &= !WIDTH;
                    }
                } else if col > 0 {
                    cells[col - 1] = cells[col - 1].emptied();
                }
                if col <= 1 && line > 0 && g.cell(line - 1, last).is_leading() {
                    g.open(line - 1, last + 1).1[last].0 &= !WIDTH;
                }
            }
        }
        g.write(line, col, 1).1[0] = new;
    }

    fn wrap(&mut self) {
        if !self.modes.contains(Modes::LINE_WRAP) {
            return;
        }
        let line = self.side.cursor.line;
        self.side.grid.row_mut(line).wrapped = true;
        self.linefeed();
        (self.side.cursor.col, self.side.cursor.wrap) = (0, false);
    }

    #[inline]
    pub(crate) fn linefeed(&mut self) {
        let c = &mut self.side.cursor;
        if c.line + 1 == self.region.end {
            self.scroll_up(self.region.start, 1);
        } else if c.line + 1 < self.side.grid.lines {
            c.line += 1;
        }
    }

    /// LF, which some programs want to go to the start of the line as well.
    #[inline]
    pub(crate) fn newline(&mut self) {
        self.linefeed();
        if self.modes.contains(Modes::NEW_LINE) {
            self.carriage_return();
        }
    }

    pub(crate) fn reverse_index(&mut self) {
        if self.side.cursor.line == self.region.start {
            self.scroll_down(self.region.start, 1);
        } else {
            self.side.cursor.line = self.side.cursor.line.saturating_sub(1);
        }
    }

    #[inline]
    pub(crate) fn carriage_return(&mut self) {
        (self.side.cursor.col, self.side.cursor.wrap) = (0, false);
    }

    pub(crate) fn backspace(&mut self) {
        let c = &mut self.side.cursor;
        if c.col > 0 {
            (c.col, c.wrap) = (c.col - 1, false);
        }
    }

    pub(crate) fn tab(&mut self) {
        if self.side.cursor.wrap {
            return self.wrap();
        }
        let Cursor { line, col, .. } = self.side.cursor;
        // Remembered in the text, so that copying gives back a tab.
        let cell = self.side.grid.cell(line, col);
        if self.tables.char(cell) == ' ' && self.tables.cluster(cell).is_empty() {
            let cell = &mut self.side.grid.open(line, col + 1).1[col];
            *cell = Cell::new('\t', cell.0 & !((1 << 22) - 1));
        }
        self.forward_tabs(1);
    }

    pub(crate) fn forward_tabs(&mut self, n: usize) {
        let last = self.cols() - 1;
        for _ in 0..n.min(last) {
            let col = self.side.cursor.col;
            self.side.cursor.col = (col + 1..last).find(|c| self.tabs[*c]).unwrap_or(last);
        }
    }

    pub(crate) fn backward_tabs(&mut self, n: usize) {
        self.side.cursor.wrap = false;
        for _ in 0..n.min(self.cols()) {
            let col = self.side.cursor.col;
            self.side.cursor.col = (0..col).rev().find(|c| self.tabs[*c]).unwrap_or(col);
        }
    }

    pub(crate) fn set_tab(&mut self, on: bool) {
        self.tabs[self.side.cursor.col] = on;
    }
    pub(crate) fn reset_tabs(&mut self) {
        self.tabs.iter_mut().enumerate().for_each(|(c, t)| *t = c % 8 == 0);
    }
    pub(crate) fn clear_tabs(&mut self) {
        self.tabs.fill(false);
    }

    pub(crate) fn goto(&mut self, line: i64, col: usize) {
        let (first, last) = if self.modes.contains(Modes::ORIGIN) {
            (self.region.start, self.region.end - 1)
        } else {
            (0, self.lines() - 1)
        };
        let c = &mut self.side.cursor;
        c.line = (line + first as i64).clamp(0, last as i64) as usize;
        c.col = col.min(self.side.grid.cols - 1);
        c.wrap = false;
    }

    /// Up or down in the same column. `stop` at the edge of the scroll region, from inside it.
    pub(crate) fn move_lines(&mut self, by: i64, stop: bool) {
        let (last, region) = (self.lines() - 1, self.region.clone());
        let c = &mut self.side.cursor;
        let top = if stop && c.line >= region.start { region.start } else { 0 };
        let bottom = if stop && c.line < region.end { region.end - 1 } else { last };
        c.line = (c.line as i64 + by).clamp(top as i64, bottom as i64) as usize;
        c.wrap = false;
    }

    pub(crate) fn move_cols(&mut self, by: i64) {
        let last = self.cols() as i64 - 1;
        let c = &mut self.side.cursor;
        (c.col, c.wrap) = ((c.col as i64 + by).clamp(0, last) as usize, false);
    }

    pub(crate) fn save_cursor(&mut self) {
        self.side.saved = self.side.cursor.clone();
    }
    pub(crate) fn restore_cursor(&mut self) {
        self.side.cursor = self.side.saved.clone();
        self.restyle();
    }

    pub(crate) fn scroll_up(&mut self, from: usize, n: usize) {
        let region = from..self.region.end;
        let n = n.min(self.region.len());
        if let Some(s) = self.selection.take() {
            self.selection = s.scrolled(&region, n as i32, self.cols(), self.lines());
        }
        self.prompt = self.prompt.map(|l| if region.contains(&l) { l.saturating_sub(n).max(region.start) } else { l });
        self.side.grid.scroll_up(region, n, self.blank);
        self.changed = true;
    }

    pub(crate) fn scroll_down(&mut self, from: usize, n: usize) {
        let region = from..self.region.end;
        let n = n.min(region.len());
        if let Some(s) = self.selection.take() {
            self.selection = s.scrolled(&region, -(n as i32), self.cols(), self.lines());
        }
        self.side.grid.scroll_down(region, n, self.blank);
        self.changed = true;
    }

    /// SU and SD.
    pub(crate) fn scroll_region(&mut self, up: bool, n: usize) {
        let top = self.region.start;
        if up { self.scroll_up(top, n) } else { self.scroll_down(top, n) }
    }

    /// IL and DL.
    pub(crate) fn shift_lines(&mut self, insert: bool, n: usize) {
        let line = self.side.cursor.line;
        if self.region.contains(&line) {
            let n = n.min(self.lines() - line);
            if insert { self.scroll_down(line, n) } else { self.scroll_up(line, n) }
            // What went on below no longer does.
            let end = self.region.end;
            for l in [line.checked_sub(1), Some(if insert { end - 1 } else { end.saturating_sub(n).max(line + 1) - 1 })].into_iter().flatten() {
                self.unwrap(l);
            }
            self.carriage_return();
        }
    }

    /// This line does not go on in the next one.
    fn unwrap(&mut self, line: usize) {
        let last = self.cols() - 1;
        let g = &mut self.side.grid;
        g.row_mut(line).wrapped = false;
        if g.cell(line, last).is_leading() {
            g.open(line, last + 1).1[last].0 &= !WIDTH;
        }
    }

    pub(crate) fn set_region(&mut self, top: usize, bottom: Option<usize>) {
        let lines = self.lines();
        let bottom = bottom.unwrap_or(lines).min(lines);
        if top < bottom {
            self.region = top - 1..bottom;
            self.goto(0, 0);
        }
    }

    /// Blank a line's cells without leaving half of a wide character on either side.
    fn erase(&mut self, line: usize, cols: Range<usize>, blank: Cell) {
        self.split(line, cols.start);
        self.split(line, cols.end);
        self.side.grid.erase(line, cols, blank);
    }

    /// Make sure no wide character stands across the left edge of `col`.
    fn split(&mut self, line: usize, col: usize) {
        let g = &mut self.side.grid;
        if g.row(line).wide && col > 0 && col < g.cols && g.cell(line, col).is_spacer() {
            let cells = g.open(line, col + 1).1;
            cells[col].0 &= !WIDTH;
            cells[col - 1] = cells[col - 1].emptied();
        }
    }

    /// All cells of a line whose text is about to move, cut at `a` and `b`.
    fn shift(&mut self, line: usize, a: usize, b: usize) -> &mut [Cell] {
        self.split(line, a);
        self.split(line, b);
        let cols = self.cols();
        let (row, cells) = self.side.grid.open(line, cols);
        // These mean something only at the end of the line.
        row.wrapped = false;
        if cells[cols - 1].is_leading() {
            cells[cols - 1].0 &= !WIDTH;
        }
        cells
    }

    /// ECH.
    pub(crate) fn erase_chars(&mut self, n: usize) {
        self.side.cursor.wrap = false;
        let Cursor { line, col, .. } = self.side.cursor;
        self.erase(line, col..(col + n).min(self.cols()), self.blank);
    }

    /// ICH and DCH.
    pub(crate) fn shift_chars(&mut self, insert: bool, n: usize) {
        self.side.cursor.wrap = false;
        let Cursor { line, col, .. } = self.side.cursor;
        let cols = self.cols();
        let n = n.min(cols - col);
        let blank = self.blank;
        let cells = self.shift(line, col, if insert { cols - n } else { col + n });
        if insert {
            cells.copy_within(col..cols - n, col + n);
            cells[col..col + n].fill(blank);
        } else {
            cells.copy_within(col + n.., col);
            cells[cols - n..].fill(blank);
        }
    }

    fn unselect(&mut self, lines: Range<i32>) {
        self.selection = self.selection.take().filter(|s| !s.touches(&lines));
    }

    /// EL.
    pub(crate) fn erase_line(&mut self, how: u16) {
        let Cursor { line, col, wrap, .. } = self.side.cursor;
        let cols = match how {
            0 if wrap => return,
            0 => col..self.cols(),
            1 => 0..col + 1,
            2 => 0..self.cols(),
            _ => return,
        };
        self.erase(line, cols, self.blank);
        self.unselect(line as i32..line as i32 + 1);
    }

    /// ED.
    pub(crate) fn erase_screen(&mut self, how: u16) {
        let Cursor { line, col, .. } = self.side.cursor;
        let (lines, cols, blank) = (self.lines(), self.cols(), self.blank);
        match how {
            0 => {
                self.erase(line, col..cols, blank);
                (line + 1..lines).for_each(|l| self.side.grid.clear(l, blank));
                self.unselect(line as i32..lines as i32);
            }
            1 => {
                (0..line).for_each(|l| self.side.grid.clear(l, blank));
                self.erase(line, 0..col + 1, blank);
                self.unselect(0..line as i32 + 1);
            }
            2 => {
                if !self.modes.contains(Modes::ALT_SCREEN) {
                    // Keep what was there in the history.
                    let n = self.side.grid.filled(&self.tables);
                    self.side.grid.scroll_up(0..lines, n, blank);
                }
                (0..lines).for_each(|l| self.side.grid.clear(l, blank));
                self.selection = None;
            }
            3 if self.history() > 0 => {
                self.side.grid.history.clear();
                self.side.grid.offset = 0;
                self.unselect(i32::MIN..0);
            }
            _ => return,
        }
        self.changed = true;
    }

    pub(crate) fn fill_with_e(&mut self) {
        self.region = 0..self.lines();
        self.modes.set(Modes::ORIGIN, false);
        self.goto(0, 0);
        for line in 0..self.lines() {
            self.side.grid.clear(line, Cell::new('E', 0));
        }
    }

    // Style.

    pub(crate) fn style(&mut self) -> &mut Style {
        &mut self.side.cursor.style
    }

    /// Call after changing the style.
    #[inline]
    pub(crate) fn restyle(&mut self) {
        let s = &self.side.cursor.style;
        self.pen = self.tables.encode(s);
        self.blank = match s.bg {
            Color::Default => Cell(0),
            bg => Cell(self.tables.encode(&Style { bg, ..Style::default() })),
        };
        self.sweep();
    }

    /// Forget styles that nothing uses any more, once there are many.
    #[inline]
    fn sweep(&mut self) {
        if self.tables.full() {
            self.sweep_now();
        }
    }

    #[cold]
    fn sweep_now(&mut self) {
        let mut used = self.tables.used();
        used.see(Cell(self.pen));
        used.see(self.blank);
        self.side.grid.mark(&mut used);
        self.other.grid.mark(&mut used);
        self.tables.sweep(used);
    }

    /// The links in the text, history and other screen included. Looks at all of it, so not for
    /// every frame.
    pub fn links(&mut self) -> impl Iterator<Item = &str> {
        self.sweep_now();
        self.tables.links()
    }

    pub(crate) fn set_charset(&mut self, slot: usize, drawing: bool) {
        self.side.cursor.drawing[slot] = drawing;
    }
    pub(crate) fn use_charset(&mut self, slot: usize) {
        self.charset = slot;
    }

    // Modes.

    fn swap_screen(&mut self) {
        let entering = !self.modes.contains(Modes::ALT_SCREEN);
        std::mem::swap(&mut self.side, &mut self.other);
        self.modes.set(Modes::ALT_SCREEN, entering);
        self.set_keys(self.side.keys.last().copied().unwrap_or(0), 1);
        self.restyle();
        self.selection = None;
        self.changed = true;
    }

    /// DECSET and DECRST.
    pub(crate) fn private_mode(&mut self, mode: u16, on: bool) {
        match mode {
            3 => {
                self.set_region(1, None);
                (0..self.lines()).for_each(|l| self.side.grid.clear(l, self.blank));
            }
            6 => {
                self.modes.set(Modes::ORIGIN, on);
                if on {
                    self.goto(0, 0);
                }
            }
            12 => {
                self.blinking = on;
                self.send(Event::CursorStyle);
            }
            1000 | 1002 | 1003 if on => self.modes.set(Modes::MOUSE, false),
            1005 if on => self.modes.set(Modes::SGR_MOUSE, false),
            1006 if on => self.modes.set(Modes::UTF8_MOUSE, false),
            47 | 1047 => {
                if on != self.modes.contains(Modes::ALT_SCREEN) {
                    if mode == 1047 && !on {
                        (0..self.lines()).for_each(|l| self.side.grid.clear(l, Cell(0)));
                    }
                    // Unlike 1049, the cursor stays where it is.
                    self.other.cursor = self.side.cursor.clone();
                    self.swap_screen();
                }
                return;
            }
            1048 => return if on { self.save_cursor() } else { self.restore_cursor() },
            1049 => {
                if on != self.modes.contains(Modes::ALT_SCREEN) {
                    if on {
                        self.save_cursor();
                        self.other.cursor = Cursor { wrap: false, ..self.side.cursor.clone() };
                    }
                    self.swap_screen();
                }
                if on {
                    (0..self.lines()).for_each(|l| self.side.grid.clear(l, self.blank));
                }
                return;
            }
            _ => {}
        }
        if let Some(m) = flag(mode) {
            self.modes.set(m, on);
        }
    }

    /// DECRQM.
    pub(crate) fn report_private_mode(&self, mode: u16) {
        let set = match mode {
            12 => Some(self.blinking),
            2026 => Some(false),
            47 | 1047 => Some(self.modes.contains(Modes::ALT_SCREEN)),
            _ => flag(mode).map(|m| self.modes.contains(m)),
        };
        self.reply(format!("\x1b[?{mode};{}$y", set.map_or(0, |s| if s { 1 } else { 2 })));
    }

    pub(crate) fn mode(&mut self, mode: u16, on: bool) {
        match mode {
            4 => self.modes.set(Modes::INSERT, on),
            20 => self.modes.set(Modes::NEW_LINE, on),
            _ => {}
        }
    }

    pub(crate) fn report_mode(&self, mode: u16) {
        let set = match mode {
            4 => Some(Modes::INSERT),
            20 => Some(Modes::NEW_LINE),
            _ => None,
        };
        self.reply(format!("\x1b[{mode};{}$y", set.map_or(0, |m| if self.modes.contains(m) { 1 } else { 2 })));
    }

    pub(crate) fn keypad(&mut self, app: bool) {
        self.modes.set(Modes::APP_KEYPAD, app);
    }

    // Kitty's keyboard protocol.

    /// `how`: 1 to replace, 2 to add, 3 to take away.
    pub(crate) fn set_keys(&mut self, keys: u8, how: u16) {
        let (new, old) = ((keys as u32 & 31) << KEYS, self.modes.0 & Modes::KITTY_KEYBOARD.0);
        let all = match how {
            2 => old | new,
            3 => old & !new,
            _ => new,
        };
        self.modes.0 = self.modes.0 & !Modes::KITTY_KEYBOARD.0 | all;
    }
    pub(crate) fn push_keys(&mut self, keys: u8) {
        if self.side.keys.len() >= STACK {
            self.side.keys.remove(0);
        }
        self.side.keys.push(keys & 31);
        self.set_keys(keys, 1);
    }
    pub(crate) fn pop_keys(&mut self, n: usize) {
        self.side.keys.truncate(self.side.keys.len().saturating_sub(n));
        self.set_keys(self.side.keys.last().copied().unwrap_or(0), 1);
    }
    pub(crate) fn report_keys(&self) {
        self.reply(format!("\x1b[?{}u", self.side.keys.last().unwrap_or(&0)));
    }

    // The rest.

    pub(crate) fn report_position(&self, mark: &str) {
        let from = if self.modes.contains(Modes::ORIGIN) { self.region.start } else { 0 };
        let line = self.side.cursor.line.saturating_sub(from);
        self.reply(format!("\x1b[{mark}{};{}R", line + 1, self.side.cursor.col + 1));
    }

    /// A setting as the sequence that makes it, without its last characters `what`.
    pub(crate) fn setting(&self, what: &[u8]) -> Option<String> {
        Some(match what {
            b"m" => self.side.cursor.style.sequence(),
            b"r" => format!("{};{}", self.region.start + 1, self.region.end),
            b" q" => {
                let (shape, blinks) = self.cursor_style();
                let n = match shape {
                    Shape::Block => 1,
                    Shape::Underline => 3,
                    Shape::Beam => 5,
                };
                (n + !blinks as u8).to_string()
            }
            _ => return None,
        })
    }

    /// DECSTR: what a program may have left behind, but not what is on the screen.
    pub(crate) fn soft_reset(&mut self) {
        for (m, on) in [(Modes::SHOW_CURSOR, true), (Modes::LINE_WRAP, true), (Modes::ORIGIN, false), (Modes::INSERT, false), (Modes::APP_CURSOR, false), (Modes::APP_KEYPAD, false)] {
            self.modes.set(m, on);
        }
        self.region = 0..self.lines();
        self.charset = 0;
        let c = &mut self.side.cursor;
        (c.style, c.drawing) = (Style::default(), [false; 4]);
        self.side.saved = Cursor::default();
        self.restyle();
    }

    pub(crate) fn set_color(&mut self, i: usize, color: Option<u32>) {
        self.changed |= i != CURSOR_COLOR && self.colors[i] != color;
        self.colors[i] = color;
    }

    pub(crate) fn set_cursor(&mut self, shape: Option<Shape>, blinking: Option<bool>) {
        self.shape = shape;
        if let Some(b) = blinking {
            self.blinking = b;
            self.send(Event::CursorStyle);
        }
    }

    pub(crate) fn set_title(&mut self, title: Option<String>) {
        self.title.clone_from(&title);
        self.send(Event::Title(title));
    }
    pub(crate) fn push_title(&mut self) {
        if self.titles.len() >= STACK {
            self.titles.remove(0);
        }
        self.titles.push(self.title.clone());
    }
    pub(crate) fn pop_title(&mut self) {
        if let Some(t) = self.titles.pop() {
            self.set_title(t);
        }
    }

    /// RIS.
    pub(crate) fn reset(&mut self) {
        if self.modes.contains(Modes::ALT_SCREEN) {
            std::mem::swap(&mut self.side, &mut self.other);
        }
        let size = Size { cols: self.cols(), lines: self.lines() };
        let keep = self.side.grid.keep;
        self.side = Side::new(size, keep);
        self.other = Side::new(size, NOTHING);
        self.prompt = None;
        self.modes = first_modes(self.graphemes);
        self.region = 0..size.lines;
        self.tabs = (0..size.cols).map(|c| c % 8 == 0).collect();
        (self.charset, self.shape, self.blinking) = (0, None, false);
        (self.title, self.selection) = (None, None);
        self.titles.clear();
        self.restyle();
        self.changed = true;
        self.send(Event::CursorStyle);
    }
}

fn first_modes(graphemes: bool) -> Modes {
    let mut m = Modes::default();
    m.set(Modes::GRAPHEMES, graphemes);
    m
}

/// How much care a character needs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Careful = 1,
    /// Takes one cell, and neither joins nor is joined by others of its kind or the next.
    Narrow,
    /// The same with two cells.
    Wide,
}

/// The `Kind` of every character that was asked for so far, or zero. Unused parts take no memory.
static KINDS: [AtomicU8; 0x20000] = [const { AtomicU8::new(0) }; 0x20000];

impl Kind {
    #[inline]
    fn of(c: char) -> Kind {
        match KINDS.get(c as usize).map(|k| k.load(Relaxed)) {
            Some(2) => Kind::Narrow,
            Some(3) => Kind::Wide,
            Some(0) => Kind::find(c),
            _ => Kind::Careful,
        }
    }
    #[cold]
    fn find(c: char) -> Kind {
        let alone = String::from_iter(['a', c, c, 'a']).graphemes(true).count() == 4;
        let kind = match c.width() {
            Some(1) if alone => Kind::Narrow,
            Some(2) if alone => Kind::Wide,
            _ => Kind::Careful,
        };
        KINDS[c as usize].store(kind as u8, Relaxed);
        kind
    }
}

/// Quickly says no for the letters of most languages; the Unicode rules decide about the rest.
fn may_join(last: char, c: char, len: usize) -> bool {
    let (last, c) = (last as u32, c as u32);
    !(last == 0x20
        || len == 1 && last < 0x900 && c < 0x900
        || len == 1 && matches!(c, 0x3041..=0x3096 | 0x30a1..=0x30fa | 0x3400..=0x4dbf | 0x4e00..=0x9fff)
        || matches!(c, 0xac00..=0xd7a3) && !matches!(last, 0x1100..=0x11ff | 0xa960..=0xa97f))
}

/// Private modes that are nothing but a flag to look at later.
fn flag(mode: u16) -> Option<Modes> {
    Some(match mode {
        1 => Modes::APP_CURSOR,
        6 => Modes::ORIGIN,
        7 => Modes::LINE_WRAP,
        25 => Modes::SHOW_CURSOR,
        1000 => Modes::MOUSE_CLICK,
        1002 => Modes::MOUSE_DRAG,
        1003 => Modes::MOUSE_MOTION,
        1004 => Modes::FOCUS_IN_OUT,
        1005 => Modes::UTF8_MOUSE,
        1006 => Modes::SGR_MOUSE,
        1007 => Modes::ALTERNATE_SCROLL,
        1042 => Modes::URGENCY_HINTS,
        1049 => Modes::ALT_SCREEN,
        2004 => Modes::BRACKETED_PASTE,
        2027 => Modes::GRAPHEMES,
        _ => return None,
    })
}

/// DEC's special graphics, from `_` to `~`.
fn line_drawing(c: char) -> char {
    const FROM: usize = '_' as usize;
    const TO: [char; 32] = [
        ' ', '◆', '▒', '␉', '␌', '␍', '␊', '°', '±', '␤', '␋', '┘', '┐', '┌', '└', '┼', '⎺', '⎻', '─', '⎼', '⎽', '├', '┤', '┴', '┬',
        '│', '≤', '≥', 'π', '≠', '£', '·',
    ];
    (c as usize).checked_sub(FROM).and_then(|i| TO.get(i)).copied().unwrap_or(c)
}

/// The underline attributes in the order of SGR 4:x.
pub(crate) fn underline(n: u16) -> Option<u16> {
    (n <= 5).then_some(attr::underline(n))
}
