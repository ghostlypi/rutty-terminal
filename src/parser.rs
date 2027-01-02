//! Takes a program's output apart: text, control characters and escape sequences.
//!
//! The states are those of Paul Williams' description of DEC's parsers
//! (https://vt100.net/emu/dec_ansi_parser), for UTF-8 instead of eight-bit codes.
use crate::cell::{Color, Style, attr};
use crate::term::{COLORS, Event, Listener, Shape, Term, underline};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum State {
    #[default]
    Text,
    Escape,
    Csi,
    Osc,
    /// Strings we have no use for, up to the escape that ends them.
    Skip,
    /// A string whose start may be a question.
    Dcs,
}

const PARAMS: usize = 32;
/// Longest OSC we take, which is a clipboard.
const LONGEST: usize = 16 << 20;
/// How long a program may keep the screen from being drawn, in time and bytes.
const SYNC_TIME: Duration = Duration::from_millis(150);
const SYNC_BYTES: usize = 2 << 20;

#[derive(Default)]
pub struct Parser {
    state: State,
    /// Characters like `?` and ` ` in a sequence.
    marks: [u8; 2],
    n_marks: usize,
    params: [u16; PARAMS],
    n_params: usize,
    /// Bit `i`: parameter `i` follows a colon.
    sub: u32,
    /// The sequence makes no sense: read past it.
    bad: bool,
    osc: Vec<u8>,
    /// A character cut off by the end of a read.
    partial: [u8; 4],
    n_partial: usize,
    /// While set, output waits in `waiting` so that a half-drawn screen is never seen.
    sync: Option<Instant>,
    waiting: Vec<u8>,
}

/// Length of the printable ASCII at the start of `b`.
#[inline]
pub(crate) fn printable(b: &[u8]) -> usize {
    let mut n = 0;
    for chunk in b.chunks_exact(16) {
        if !chunk.iter().fold(true, |all, b| all & (b.wrapping_sub(0x20) < 0x5f)) {
            break;
        }
        n += 16;
    }
    n + b[n..].iter().take_while(|b| b.wrapping_sub(0x20) < 0x5f).count()
}

pub(crate) enum Utf8 {
    Char(char, usize),
    /// Bytes that are no character.
    Bad(usize),
    /// Fine so far.
    Short,
}

/// The character at the start of `b`, which is not ASCII.
#[inline]
pub(crate) fn decode(b: &[u8]) -> Utf8 {
    let tail = |i: usize| b.get(i).filter(|c| **c & 0xc0 == 0x80).map(|c| (*c & 0x3f) as u32);
    let c = match b[0] {
        0xc2..=0xdf => tail(1).map(|x| ((b[0] as u32 & 0x1f) << 6 | x, 2)),
        0xe0..=0xef => tail(1).zip(tail(2)).map(|(x, y)| ((b[0] as u32 & 0xf) << 12 | x << 6 | y, 3)).filter(|c| c.0 >= 0x800),
        0xf0..=0xf4 => tail(1).zip(tail(2)).zip(tail(3)).map(|((x, y), z)| ((b[0] as u32 & 7) << 18 | x << 12 | y << 6 | z, 4)).filter(|c| c.0 >= 0x10000),
        _ => None,
    };
    if let Some((c, n)) = c.and_then(|(c, n)| Some((char::from_u32(c)?, n))) {
        return Utf8::Char(c, n);
    }
    // Something wrong, or cut off.
    let b = &b[..b.len().min(4)];
    let (good, e) = match std::str::from_utf8(b) {
        Ok(_) => (b.len(), None),
        Err(e) => (e.valid_up_to(), Some(e)),
    };
    match std::str::from_utf8(&b[..good]).ok().and_then(|s| s.chars().next()) {
        Some(c) => Utf8::Char(c, c.len_utf8()),
        None => e.and_then(|e| e.error_len()).map_or(Utf8::Short, Utf8::Bad),
    }
}

impl Parser {
    pub fn new() -> Parser {
        Parser::default()
    }

    /// Nothing is cut off in the middle.
    pub fn idle(&self) -> bool {
        self.state == State::Text && self.n_partial == 0 && self.sync.is_none() && self.waiting.is_empty()
    }

    /// When a program must have finished its synchronized update, if one is going on.
    pub fn deadline(&self) -> Option<Instant> {
        self.sync
    }

    /// Bytes held back by it.
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// The deadline has passed: show what there is.
    pub fn stop_waiting<L: Listener>(&mut self, term: &mut Term<L>) {
        self.release(term, self.waiting.len());
    }

    fn release<L: Listener>(&mut self, term: &mut Term<L>, n: usize) {
        let mut waiting = std::mem::take(&mut self.waiting);
        self.parse(term, &waiting[..n], false);
        self.sync = None;
        // What came after the end may start the next one.
        let rest = waiting.split_off(n);
        waiting.clear();
        waiting.shrink_to(64 << 10);
        self.waiting = waiting;
        self.advance(term, &rest);
    }

    pub fn advance<L: Listener>(&mut self, term: &mut Term<L>, mut b: &[u8]) {
        while !b.is_empty() {
            if self.sync.is_none() {
                b = &b[self.parse(term, b, true)..];
                continue;
            }
            const LEN: usize = 8;
            let from = self.waiting.len().saturating_sub(LEN - 1);
            self.waiting.extend_from_slice(b);
            // Only these exact bytes count, as in every terminal.
            let new = &self.waiting[from..];
            let last = |what: &[u8; LEN]| memchr::memmem::rfind(new, what);
            let (end, more) = (last(b"\x1b[?2026l"), last(b"\x1b[?2026h"));
            if let Some(end) = end {
                return self.release(term, from + end + LEN);
            }
            if more.is_some() {
                self.sync = Some(Instant::now() + SYNC_TIME);
            }
            if self.waiting.len() >= SYNC_BYTES {
                self.stop_waiting(term);
            }
            return;
        }
    }

    /// Returns how much was read, which is less than all of it if a synchronized update starts.
    fn parse<L: Listener>(&mut self, term: &mut Term<L>, b: &[u8], may_wait: bool) -> usize {
        let mut i = 0;
        if self.n_partial > 0 {
            i = self.complete(term, b);
        }
        while i < b.len() {
            match self.state {
                State::Text => i += self.text(term, &b[i..]),
                State::Csi => {
                    let (n, last) = self.csi(term, &b[i..]);
                    i += n;
                    if last == b'm' && self.n_marks == 0 {
                        self.sgr(term);
                    } else if last != 0 {
                        self.dispatch(term, last);
                        if self.sync.is_some() {
                            if may_wait {
                                return i;
                            }
                            self.sync = None;
                        }
                    }
                }
                State::Osc => i += self.osc(term, &b[i..]),
                State::Escape => {
                    self.escape(term, b[i]);
                    i += 1;
                }
                State::Skip | State::Dcs => match memchr::memchr3(0x1b, 0x18, 0x1a, &b[i..]) {
                    Some(n) => {
                        self.question(&b[i..i + n]);
                        if b[i + n] == 0x1b && matches!(self.state, State::Dcs) {
                            self.answer(term);
                        }
                        self.start(b[i + n]);
                        i += n + 1;
                    }
                    None => {
                        self.question(&b[i..]);
                        i = b.len();
                    }
                },
            }
        }
        i
    }

    /// Keeps the start of a device control string.
    #[cold]
    fn question(&mut self, b: &[u8]) {
        if matches!(self.state, State::Dcs) {
            self.osc.extend(&b[..b.len().min(8 - self.osc.len().min(8))]);
        }
    }

    /// DECRQSS: a program asks for a setting.
    #[cold]
    fn answer<L: Listener>(&mut self, term: &mut Term<L>) {
        if let Some(what) = self.osc.strip_prefix(b"$q") {
            let (set, end) = (term.setting(what), String::from_utf8_lossy(what));
            term.reply(set.map_or("\x1bP0$r\x1b\\".into(), |s| format!("\x1bP1$r{s}{end}\x1b\\")));
        }
    }

    /// After ESC, CAN or SUB, wherever they came.
    fn start(&mut self, c: u8) {
        self.state = if c == 0x1b { State::Escape } else { State::Text };
        (self.n_marks, self.bad) = (0, false);
    }

    #[inline]
    fn text<L: Listener>(&mut self, term: &mut Term<L>, b: &[u8]) -> usize {
        let mut i = 0;
        while let Some(&c) = b.get(i) {
            match c {
                0x20..=0x7e => {
                    let n = printable(&b[i..]);
                    term.ascii(&b[i..i + n]);
                    i += n;
                }
                0x1b => {
                    // Nearly always a CSI, whose state we can go to right away.
                    self.start(c);
                    if b.get(i + 1) == Some(&b'[') {
                        self.escape(term, b'[');
                        return i + 2;
                    }
                    return i + 1;
                }
                0..=0x1f => {
                    control(term, c);
                    i += 1;
                }
                0x7f => i += 1,
                _ => match term.simple(&b[i..]) {
                    0 => i += self.single(term, &b[i..]),
                    n => i += n,
                },
            }
        }
        i
    }

    /// One character that is not ASCII, or what is none.
    fn single<L: Listener>(&mut self, term: &mut Term<L>, b: &[u8]) -> usize {
        match decode(b) {
            Utf8::Char(c, n) => {
                // C1 controls do nothing in UTF-8.
                if c >= '\u{a0}' {
                    term.print(c);
                }
                n
            }
            Utf8::Bad(n) => {
                if n > 1 || b[0] > 0x9f {
                    term.print('\u{fffd}');
                }
                n
            }
            Utf8::Short => {
                self.partial[..b.len()].copy_from_slice(b);
                self.n_partial = b.len();
                b.len()
            }
        }
    }

    /// Finish a character that began in the last read.
    #[cold]
    fn complete<L: Listener>(&mut self, term: &mut Term<L>, b: &[u8]) -> usize {
        let had = self.n_partial;
        for (i, c) in b.iter().enumerate() {
            self.partial[self.n_partial] = *c;
            self.n_partial += 1;
            match decode(&self.partial[..self.n_partial]) {
                Utf8::Short => {}
                Utf8::Char(c, n) => {
                    self.n_partial = 0;
                    if c >= '\u{a0}' {
                        term.print(c);
                    }
                    return n - had;
                }
                Utf8::Bad(n) => {
                    self.n_partial = 0;
                    term.print('\u{fffd}');
                    debug_assert!(n >= had && n <= had + i + 1);
                    return n - had;
                }
            }
        }
        b.len()
    }

    #[inline(never)]
    fn escape<L: Listener>(&mut self, term: &mut Term<L>, c: u8) {
        match c {
            0x18 | 0x1a => self.state = State::Text,
            0x1b => self.start(c),
            0..=0x1f => control(term, c),
            0x20..=0x2f => self.mark(c),
            b'[' if self.n_marks == 0 => {
                (self.params[0], self.n_params, self.sub) = (0, 0, 0);
                self.state = State::Csi;
            }
            b']' if self.n_marks == 0 => {
                self.osc.clear();
                self.state = State::Osc;
            }
            b'P' if self.n_marks == 0 => {
                self.osc.clear();
                self.state = State::Dcs;
            }
            b'X' | b'^' | b'_' if self.n_marks == 0 => self.state = State::Skip,
            0x30..=0x7e => {
                self.state = State::Text;
                match (c, &self.marks[..self.n_marks]) {
                    (b'0' | b'B', [m @ b'('..=b'+']) => term.set_charset((m - b'(') as usize, c == b'0'),
                    (b'8', b"#") => term.fill_with_e(),
                    (b'D', b"") => term.linefeed(),
                    (b'E', b"") => {
                        term.linefeed();
                        term.carriage_return();
                    }
                    (b'H', b"") => term.set_tab(true),
                    (b'M', b"") => term.reverse_index(),
                    (b'Z', b"") => term.reply(what_we_are(term.sixel).into()),
                    (b'c', b"") => term.reset(),
                    (b'7', b"") => term.save_cursor(),
                    (b'8', b"") => term.restore_cursor(),
                    (b'=', b"") => term.keypad(true),
                    (b'>', b"") => term.keypad(false),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn mark(&mut self, c: u8) {
        if self.n_marks < 2 {
            self.marks[self.n_marks] = c;
            self.n_marks += 1;
        } else {
            self.bad = true;
        }
    }

    /// Reads up to the final byte of a sequence and returns that, or 0 if it is not there yet or
    /// there is nothing to do.
    #[inline]
    fn csi<L: Listener>(&mut self, term: &mut Term<L>, b: &[u8]) -> (usize, u8) {
        for (i, &c) in b.iter().enumerate() {
            match c {
                b'0'..=b'9' if !self.bad => {
                    // Digits after an intermediate have no meaning.
                    if self.n_marks > 0 && self.marks[self.n_marks - 1] < 0x30 {
                        self.bad = true;
                    }
                    let p = &mut self.params[self.n_params];
                    *p = p.saturating_mul(10).saturating_add((c - b'0') as u16);
                }
                b';' | b':' if !self.bad => {
                    if self.n_params + 1 == PARAMS || self.n_marks > 0 && self.marks[self.n_marks - 1] < 0x30 {
                        self.bad = true;
                        continue;
                    }
                    self.n_params += 1;
                    self.params[self.n_params] = 0;
                    self.sub |= ((c == b':') as u32) << self.n_params;
                }
                0x40..=0x7e => {
                    self.state = State::Text;
                    self.n_params += 1;
                    return (i + 1, if self.bad { 0 } else { c });
                }
                b'<'..=b'?' => {
                    // Only right after the bracket.
                    if (self.n_params, self.params[0], self.n_marks) == (0, 0, 0) { self.mark(c) } else { self.bad = true }
                }
                0x20..=0x2f => self.mark(c),
                0x18 | 0x1a | 0x1b => {
                    self.start(c);
                    return (i + 1, 0);
                }
                0..=0x1f => control(term, c),
                _ => {}
            }
        }
        (b.len(), 0)
    }

    /// Parameter `i`, or `default` for none or zero.
    fn param(&self, i: usize, default: u16) -> u16 {
        // Only whole parameters count, not what follows colons.
        let mut whole = (0..self.n_params).filter(|i| self.sub >> i & 1 == 0);
        whole.nth(i).map(|i| self.params[i]).filter(|p| *p != 0).unwrap_or(default)
    }

    #[inline(never)]
    fn dispatch<L: Listener>(&mut self, term: &mut Term<L>, c: u8) {
        let n = self.param(0, 1) as usize;
        let how = self.param(0, 0);
        match (c, &self.marks[..self.n_marks]) {
            (b'@', b"") => term.shift_chars(true, n),
            (b'A', b"") => term.move_lines(-(n as i64), true),
            (b'B', b"") => term.move_lines(n as i64, true),
            (b'k', b"") => term.move_lines(-(n as i64), false),
            (b'e', b"") => term.move_lines(n as i64, false),
            (b'C' | b'a', b"") => term.move_cols(n as i64),
            (b'D' | b'j', b"") => term.move_cols(-(n as i64)),
            (b'E' | b'F', b"") => {
                term.move_lines(if c == b'E' { n as i64 } else { -(n as i64) }, true);
                term.carriage_return();
            }
            (b'G' | b'`', b"") => {
                let col = term.cursor().col as i64;
                term.move_cols(n as i64 - 1 - col);
            }
            (b'd', b"") => {
                let col = term.cursor().col;
                term.goto(n as i64 - 1, col);
            }
            (b'H' | b'f', b"") => term.goto(n as i64 - 1, self.param(1, 1) as usize - 1),
            (b'I', b"") => term.forward_tabs(n),
            (b'Z', b"") => term.backward_tabs(n),
            (b'J', b"") => term.erase_screen(how),
            (b'K', b"") => term.erase_line(how),
            (b'L', b"") => term.shift_lines(true, n),
            (b'M', b"") => term.shift_lines(false, n),
            (b'P', b"") => term.shift_chars(false, n),
            (b'X', b"") => term.erase_chars(n),
            (b'S', b"") => term.scroll_region(true, n),
            (b'T', b"") => term.scroll_region(false, n),
            // XTSMGRAPHICS: the number of colors, or the size, of Sixel images. Neither can be set.
            (b'S', b"?") if term.sixel => match (self.params[0], self.param(1, 0)) {
                (1, 1 | 2 | 4) => term.reply("\x1b[?1;0;1024S".into()),
                (2, 1 | 2 | 4) => term.send(Event::ImageSize),
                (what @ 1..=2, _) => term.reply(format!("\x1b[?{what};2S")),
                (what, _) => term.reply(format!("\x1b[?{what};1S")),
            },
            (b'b', b"") => term.repeat(n),
            (b'c', b"") if how == 0 => term.reply(what_we_are(term.sixel).into()),
            // Programs look for versions above some of xterm's, such as Vim's 277 for the mouse.
            (b'c', b">") if how == 0 => term.reply("\x1b[>0;2600;1c".into()),
            (b'g', b"") if how == 0 => term.set_tab(false),
            (b'g', b"") if how == 3 => term.clear_tabs(),
            (b'W', b"?") if how == 5 => term.reset_tabs(),
            (b'h' | b'l', marks @ (b"" | b"?")) => {
                let private = !marks.is_empty();
                for i in (0..self.n_params).filter(|i| self.sub >> i & 1 == 0) {
                    match self.params[i] {
                        2026 if private => self.sync = (c == b'h').then(|| Instant::now() + SYNC_TIME),
                        p if private => term.private_mode(p, c == b'h'),
                        p => term.mode(p, c == b'h'),
                    }
                }
            }
            (b'n', b"") if how == 5 => term.reply("\x1b[0n".into()),
            (b'n', b"") if how == 6 => term.report_position(""),
            (b'n', b"?") if how == 6 => term.report_position("?"),
            (b'p', b"!") => term.soft_reset(),
            (b'q', b">") if how == 0 => term.reply(concat!("\x1bP>|rutty(", env!("CARGO_PKG_VERSION"), ")\x1b\\").into()),
            (b'p', b"$") => term.report_mode(how),
            (b'p', b"?$") => term.report_private_mode(how),
            (b'q', b" ") => match how {
                0 => term.set_cursor(None, Some(false)),
                1..=6 => {
                    let shape = [Shape::Block, Shape::Underline, Shape::Beam][(how as usize - 1) / 2];
                    term.set_cursor(Some(shape), Some(how % 2 == 1));
                }
                _ => {}
            },
            (b'r', b"") => {
                let bottom = self.param(1, 0) as usize;
                term.set_region(n, (bottom > 0).then_some(bottom));
            }
            (b's', b"") => term.save_cursor(),
            (b'u', b"") => term.restore_cursor(),
            (b't', b"") => match how {
                14 => term.send(Event::PixelSize),
                18 => term.reply(format!("\x1b[8;{};{}t", term.lines(), term.cols())),
                22 => term.push_title(),
                23 => term.pop_title(),
                _ => {}
            },
            (b'u', b"?") => term.report_keys(),
            (b'u', b"=") => term.set_keys(how as u8, self.param(1, 1)),
            (b'u', b">") => term.push_keys(how as u8),
            (b'u', b"<") => term.pop_keys(n),
            _ => {}
        }
    }

    fn sgr<L: Listener>(&mut self, term: &mut Term<L>) {
        let s = term.style();
        let mut i = 0;
        while i < self.n_params {
            // This parameter and what follows it after colons.
            let end = i + 1 + (self.sub >> (i + 1).min(31)).trailing_ones() as usize;
            let end = end.min(self.n_params);
            let p = &self.params[i..end];
            i = end;
            match p[0] {
                38 | 48 | 58 => {
                    let color = if p.len() > 1 {
                        // 38:2:r:g:b, or with a color space 38:2::r:g:b.
                        let skip = if p[1] == 2 && p.len() > 5 { 1 } else { 0 };
                        color(p[1], &p[(2 + skip).min(p.len())..]).0
                    } else {
                        // 38;2;r;g;b: these belong to it too.
                        let rest = &self.params[i..self.n_params];
                        let (c, used) = rest.split_first().map_or((None, 0), |(k, r)| {
                            let (c, n) = color(*k, r);
                            (c, n + 1)
                        });
                        i += used;
                        c
                    };
                    if let Some(c) = color {
                        match p[0] {
                            38 => s.fg = c,
                            48 => s.bg = c,
                            _ => s.underline = Some(c),
                        }
                    }
                }
                4 => {
                    let kind = p.get(1).copied().and_then(underline).unwrap_or(attr::underline(1));
                    s.attrs = s.attrs & !attr::UNDERLINE | kind;
                }
                _ if p.len() > 1 => {}
                0 => *s = Style { link: s.link.take(), ..Style::default() },
                1 => s.attrs |= attr::BOLD,
                2 => s.attrs |= attr::DIM,
                3 => s.attrs |= attr::ITALIC,
                7 => s.attrs |= attr::INVERSE,
                8 => s.attrs |= attr::HIDDEN,
                9 => s.attrs |= attr::STRIKE,
                21 => s.attrs = s.attrs & !attr::UNDERLINE | attr::underline(2),
                22 => s.attrs &= !(attr::BOLD | attr::DIM),
                23 => s.attrs &= !attr::ITALIC,
                24 => s.attrs &= !attr::UNDERLINE,
                27 => s.attrs &= !attr::INVERSE,
                28 => s.attrs &= !attr::HIDDEN,
                29 => s.attrs &= !attr::STRIKE,
                n @ 30..=37 => s.fg = Color::Named(n as u8 - 30),
                39 => s.fg = Color::Default,
                n @ 40..=47 => s.bg = Color::Named(n as u8 - 40),
                49 => s.bg = Color::Default,
                59 => s.underline = None,
                n @ 90..=97 => s.fg = Color::Named(n as u8 - 82),
                n @ 100..=107 => s.bg = Color::Named(n as u8 - 92),
                _ => {}
            }
        }
        term.restyle();
    }

    fn osc<L: Listener>(&mut self, term: &mut Term<L>, b: &[u8]) -> usize {
        let end = b.iter().position(|c| matches!(c, 0x07 | 0x18 | 0x1a | 0x1b));
        let text = &b[..end.unwrap_or(b.len())];
        if self.osc.len() + text.len() <= LONGEST {
            self.osc.extend(text.iter().filter(|c| **c >= 0x20));
        } else {
            self.osc = b"too long".to_vec();
        }
        let Some(end) = end else { return b.len() };
        self.start(b[end]);
        let osc = std::mem::take(&mut self.osc);
        run_osc(term, &osc, if b[end] == 0x07 { "\x07" } else { "\x1b\\" });
        self.osc = osc;
        self.osc.clear();
        self.osc.shrink_to(4096);
        end + 1
    }
}

/// A VT102, or a VT220 with Sixel (4), colors (22) and a clipboard (52).
fn what_we_are(sixel: bool) -> &'static str {
    if sixel { "\x1b[?62;4;22;52c" } else { "\x1b[?6c" }
}

/// The color after a 38, 48 or 58, and how many parameters it took.
fn color(kind: u16, p: &[u16]) -> (Option<Color>, usize) {
    let byte = |i: usize| p.get(i).and_then(|n| u8::try_from(*n).ok());
    match kind {
        2 => (byte(0).zip(byte(1)).zip(byte(2)).map(|((r, g), b)| Color::Rgb(r, g, b)), p.len().min(3)),
        5 => (byte(0).map(Color::Indexed), p.len().min(1)),
        _ => (None, 0),
    }
}

#[inline]
fn control<L: Listener>(term: &mut Term<L>, c: u8) {
    match c {
        0x07 => term.send(Event::Bell),
        0x08 => term.backspace(),
        0x09 => term.tab(),
        0x0a..=0x0c => term.newline(),
        0x0d => term.carriage_return(),
        0x0e => term.use_charset(1),
        0x0f => term.use_charset(0),
        _ => {}
    }
}

fn run_osc<L: Listener>(term: &mut Term<L>, osc: &[u8], end: &'static str) {
    let (code, rest) = match memchr::memchr(b';', osc) {
        Some(i) => (&osc[..i], Some(&osc[i + 1..])),
        None => (osc, None),
    };
    let number = |b: &[u8]| std::str::from_utf8(b).ok().and_then(|s| s.parse::<u8>().ok()).map(usize::from);
    let text = |b: &[u8]| std::str::from_utf8(b).unwrap_or_default().to_owned();
    match (code, rest) {
        (b"0" | b"2", Some(title)) => term.set_title(Some(String::from_utf8_lossy(title).trim().to_owned())),
        (b"4", Some(rest)) => {
            let parts: Vec<_> = rest.split(|c| *c == b';').collect();
            for pair in parts.as_chunks::<2>().0 {
                let Some(index) = number(pair[0]) else { continue };
                if pair[1] == b"?" {
                    term.send(Event::Color { index, prefix: format!("4;{index}"), end });
                } else if let Some(c) = parse_color(pair[1]) {
                    term.set_color(index, Some(c));
                }
            }
        }
        (b"8", Some(rest)) => {
            // Parameters, of which only an id is defined and we need none, then the address.
            let Some(i) = memchr::memchr(b';', rest) else { return };
            let uri = text(&rest[i + 1..]);
            term.style().link = (!uri.is_empty()).then(|| uri.into());
            term.restyle();
        }
        (b"10" | b"11" | b"12", Some(rest)) => {
            // More than one goes to the next ones.
            let first = number(code).unwrap_or(10);
            for (code, c) in (first..=12).zip(rest.split(|c| *c == b';')) {
                let index = 256 + code - 10;
                if c == b"?" {
                    term.send(Event::Color { index, prefix: code.to_string(), end });
                } else if let Some(c) = parse_color(c) {
                    term.set_color(index, Some(c));
                }
            }
        }
        (b"133", Some([kind, rest @ ..])) => term.shell_mark(*kind, rest),
        (b"50", Some(rest)) => {
            let shape = match rest {
                b"CursorShape=0" => Shape::Block,
                b"CursorShape=1" => Shape::Beam,
                b"CursorShape=2" => Shape::Underline,
                _ => return,
            };
            term.set_cursor(Some(shape), None);
        }
        (b"52", Some(rest)) => {
            let Some(i) = memchr::memchr(b';', rest) else { return };
            let primary = match rest[..i].first() {
                None | Some(b'c') => false,
                Some(b'p' | b's') => true,
                _ => return,
            };
            if &rest[i + 1..] == b"?" {
                let which = rest[..i].first().map_or('c', |c| *c as char);
                return term.send(Event::Paste { primary, prefix: format!("52;{which};"), end });
            }
            let bytes = STANDARD.decode(&rest[i + 1..]).ok();
            if let Some(text) = bytes.and_then(|b| String::from_utf8(b).ok()) {
                term.send(Event::Copy { primary, text });
            }
        }
        (b"104", None | Some(b"")) => (0..256).for_each(|i| term.set_color(i, None)),
        (b"104", Some(rest)) => rest.split(|c| *c == b';').filter_map(number).for_each(|i| term.set_color(i, None)),
        (b"110" | b"111" | b"112", _) => {
            let index = 256 + (code[2] - b'0') as usize;
            debug_assert!(index < COLORS);
            term.set_color(index, None);
        }
        _ => {}
    }
}

/// `#rgb` or `rgb:r/g/b`, with one to four digits each.
fn parse_color(b: &[u8]) -> Option<u32> {
    let s = std::str::from_utf8(b).ok()?;
    let hex = |s: &str| if s.starts_with('+') { None } else { u32::from_str_radix(s, 16).ok() };
    if let Some(s) = s.strip_prefix('#') {
        let n = s.len() / 3;
        if !(1..=4).contains(&n) || s.len() != 3 * n || !s.is_ascii() {
            return None;
        }
        // The first digits count, and missing ones are zero.
        let part = |i: usize| Some((hex(&s[i * n..(i + 1) * n])? << 4 >> (4 * (n - 1))) & 0xff);
        return Some(part(0)? << 16 | part(1)? << 8 | part(2)?);
    }
    let mut parts = s.strip_prefix("rgb:")?.split('/').map(|p| {
        if !(1..=4).contains(&p.len()) {
            return None;
        }
        Some(255 * hex(p)? / ((1 << (4 * p.len())) - 1))
    });
    let c = parts.next()?? << 16 | parts.next()?? << 8 | parts.next()??;
    parts.next().is_none().then_some(c)
}
