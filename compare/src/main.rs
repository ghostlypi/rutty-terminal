//! `compare FIRST COUNT` runs random programs through rutty-term and alacritty_terminal and stops
//! at the first difference. `compare speed FILE...` times both without a window.
use alacritty_terminal::event::{Event as TheirEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll as TheirScroll};
use alacritty_terminal::index::{Column, Line, Point as TheirPoint, Side};
use alacritty_terminal::selection::{Selection as TheirSelection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{ClipboardType, Config as TheirConfig, Term as TheirTerm, TermMode, test::TermSize};
use alacritty_terminal::vte::ansi::{Color as TheirColor, CursorShape, Processor};
use rutty_term::{Color, Config, Event, Kind, Listener, Modes, Parser, Point, Scroll, Selection, Shape, Size, Term, attr};
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Clone, Default)]
struct Log(Rc<RefCell<Vec<String>>>);

impl Listener for Log {
    fn event(&self, e: Event) {
        self.0.borrow_mut().push(match e {
            Event::Reply(s) => s,
            Event::Title(t) => format!("title {t:?}"),
            Event::Copy { primary, text } => format!("copy {primary} {text}"),
            Event::Color { index, prefix, end } => format!("color {index} \x1b]{prefix};rgb:0101/0202/0303{end}"),
            Event::PixelSize => "pixels".into(),
            Event::Bell => "bell".into(),
            _ => return,
        });
    }
}
impl EventListener for Log {
    fn send_event(&self, e: TheirEvent) {
        self.0.borrow_mut().push(match e {
            TheirEvent::PtyWrite(s) => s,
            TheirEvent::Title(t) => format!("title {:?}", Some(t)),
            TheirEvent::ResetTitle => format!("title {:?}", None::<String>),
            TheirEvent::ClipboardStore(t, text) => format!("copy {} {text}", t == ClipboardType::Selection),
            TheirEvent::ColorRequest(i, f) => format!("color {i} {}", f(alacritty_terminal::vte::ansi::Rgb { r: 1, g: 2, b: 3 })),
            TheirEvent::TextAreaSizeRequest(_) => "pixels".into(),
            TheirEvent::Bell => "bell".into(),
            _ => return,
        });
    }
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a>(&mut self, s: &[&'a str]) -> &'a str {
        s[self.below(s.len())]
    }

    /// `wide`: with wide and combining characters.
    fn output(&mut self, wide: bool) -> Vec<u8> {
        let mut s = b" ".to_vec();
        for _ in 0..1 + self.below(40) {
            let (a, b, c) = (self.below(40), self.below(60), self.below(256));
            let t = match self.below(62) {
                0..=6 => "the quick brown fox jumps over the lazy dog "[self.below(20)..20 + b % 24].to_string(),
                7..=11 => "\r\n".into(),
                12 | 13 => format!("\x1b[3{}m", a % 9 + (a % 9 == 8) as usize),
                14 => format!("\x1b[{};{}m", self.pick(&["0", "1", "2", "3", "4", "7", "9", "21", "22", "24", "27", "29", ""]), 40 + a % 10 * (a % 10 != 8) as usize),
                15 => format!("\x1b[38;5;{c}m"),
                16 => format!("\x1b[38;2;{c};{a};{b}m"),
                17 => format!("\x1b[48;2;{c};{a};{b};1m"),
                18 => format!("\x1b[4:{}m\x1b[58:2::{c}:{a}:{b}m", a % 7),
                19 => "\x1b[0m\x1b[m".into(),
                20..=22 => format!("\x1b[{a};{b}H"),
                23 => format!("\x1b[{}{}", a % 7, self.pick(&["A", "B", "C", "D", "E", "F", "G", "d", "I", "Z", "a", "`"])),
                24 | 25 => format!("\x1b[{}{}", self.pick(&["", "0", "1", "2"]), self.pick(&["J", "K", "K", "K"])),
                26 if a < 10 => "\x1b[3J".into(),
                27 => format!("\x1b[{};{}r", a % 20, b),
                28 => "\x1b[r".into(),
                29 | 30 => format!("\x1b[{}{}", a % 9, self.pick(&["S", "T", "L", "M"])),
                31 => format!("\x1b[{}X", a),
                32 | 33 => format!("\x1b[{}{}", a % 12, self.pick(&["P", "@"])),
                34 => self.pick(&["\x1b[4h", "\x1b[4l", "\x1b[4l"]).into(),
                35 => self.pick(&["\x1b[?1049h", "\x1b[?1049l", "\x1b[?1049l"]).into(),
                36 if a < 4 => "\x1bc".into(),
                37 => "\ta\tb\x08\x08".into(),
                38..=41 if wide => self.pick(&["漢字かな", "x漢", "🎉", "e\u{301}", "\u{301}", "漢\u{301}", "👩\u{200d}🚀"]).repeat(1 + a % 5),
                42 => "é ü ß → ─ │ ".into(),
                43 => self.pick(&["\x1b(0", "\x1b(B", "\x1b)0", "\x0e", "\x0f", "lqqk", "\x1b(B\x0f"]).into(),
                44 => self.pick(&["\x1b7", "\x1b8", "\x1b[s", "\x1b[u", "\x1bM", "\x1bM", "\x1bD", "\x1bE", "\x1b#8", "\x1bH", "\x1b[g", "\x1b[3g", "\x1b=", "\x1b>"]).into(),
                45 => format!("\x1b[?{}{}", self.pick(&["1", "6", "7", "25", "1000", "1002", "1003", "1004", "1005", "1006", "1007", "1042", "2004", "12", "3", "9;25"]), self.pick(&["h", "l"])),
                46 => "\x1b[?7h\x1b[?6l".into(),
                47 => format!("\x1b[?{}$p", self.pick(&["1", "6", "7", "12", "25", "1000", "1049", "2004", "2026", "77"])),
                48 => self.pick(&["\x1b[c", "\x1b[>c", "\x1b[5n", "\x1b[6n", "\x1b[18t", "\x1b[14t", "\x1b[22t", "\x1b[23t", "\x1b[?u", "\x1b[4$p", "\x1b[20h\x1b[20$p\x1b[20l", "\x07"]).into(),
                49 => format!("\x1b[{}u", self.pick(&[">1", ">5", "<", "<2", "=3", "=8;2", "=1;3"])),
                50 => format!("\x1b]{}{}", self.pick(&["0;a;title ", "2;x", "4;7;rgb:ff/80/00", "4;7;?;8;#102030", "10;?", "11;#123;?", "104", "104;7", "110", "112", "52;c;aGVsbG8=", "52;p;aGk=", "52;c;?", "8;id=1;http://a;b", "8;;", "99;junk", "50;CursorShape=1", "12;rgb:f/ff/ffff"]), self.pick(&["\x07", "\x1b\\"])),
                51 => format!("\x1b[{} q", a % 8),
                52 => format!("x\x1b[{}b", a % 30),
                53 => format!("\x1b[?2026h{}{b}\x1b[2;2H{}", self.pick(&["", "\x1b[31m"]), self.pick(&["\x1b[?2026l", "\x1b[?2026lmore", ""])),
                54 => self.pick(&["\x1bPq#0junk\x1b\\", "\x1b_Gjunk\x1b\\", "\x1b[12;\x18x", "\x1b[1\r2C", "\x1b[<5m", "\x1b[ 5m", "\x1b[1;2;3$y", "\x1b[>4;1m", "\x1b[38;2;999m", "\x1b[38;9;1m", "\x1b[1:2A"]).into(),
                55 => {
                    // Broken UTF-8.
                    let bad: &[&[u8]] = &[b"\xff", b"\xc3", b"\xe2\x82", b"\xf0\x9f\x8e", b"\x9b", b"\xc3(", b"\xe2\x82\x1b[m", b"\xed\xa0\x80", b"\xc0\xaf", b"\xf5\x80", b"\xc2\x9b"];
                    s.extend_from_slice(bad[self.below(bad.len())]);
                    s.extend_from_slice(b"ok");
                    continue;
                }
                56 => format!("\x1b[{}m", (0..36).map(|i| (i % 8 + 30).to_string()).collect::<Vec<_>>().join(";")),
                _ if a < 8 => (0..a * 4).map(|i| format!("{i} line {b}\r\n")).collect(),
                _ => "x".repeat(b * 3),
            };
            s.extend_from_slice(t.as_bytes());
        }
        s
    }
}

fn color(c: TheirColor) -> Color {
    match c {
        TheirColor::Named(n) if (n as usize) < 16 => Color::Named(n as u8),
        TheirColor::Named(_) => Color::Default,
        TheirColor::Indexed(i) => Color::Indexed(i),
        TheirColor::Spec(c) => Color::Rgb(c.r, c.g, c.b),
    }
}

fn attrs(f: Flags) -> u16 {
    let lines = [Flags::UNDERLINE, Flags::DOUBLE_UNDERLINE, Flags::UNDERCURL, Flags::DOTTED_UNDERLINE, Flags::DASHED_UNDERLINE];
    let line = lines.iter().position(|l| f.contains(*l)).map_or(0, |i| i as u16 + 1);
    [Flags::INVERSE, Flags::BOLD, Flags::ITALIC, Flags::DIM, Flags::HIDDEN, Flags::STRIKEOUT]
        .iter()
        .enumerate()
        .fold(attr::underline(line), |a, (i, b)| a | (f.contains(*b) as u16) << i)
}

type Pair = (Term<Log>, TheirTerm<Log>);

fn same((a, b): &Pair, what: &str) {
    let g = b.grid();
    assert_eq!((a.cols(), a.lines()), (g.columns(), g.screen_lines()), "size {what}");
    let c = a.cursor();
    assert_eq!((c.line as i32, c.col, c.wrap), (g.cursor.point.line.0, g.cursor.point.column.0, g.cursor.input_needs_wrap), "cursor {what}");
    assert_eq!((a.history(), a.offset()), (g.history_size(), g.display_offset()), "history {what}");
    let mut row = vec![];
    for line in -(a.history() as i32)..a.lines() as i32 {
        let wrapped = a.read(line, &mut row);
        let theirs = &g[Line(line)];
        for (col, cell) in row.iter().enumerate() {
            let t = &theirs[Column(col)];
            let mark = t.zerowidth().unwrap_or(&[]);
            let ours = (a.char(*cell), a.look(*cell), a.cluster(*cell).get(1..).unwrap_or(&[]).to_vec(), a.underline_color(*cell), a.link(*cell).map(str::to_owned));
            let want = (t.c, (color(t.fg), color(t.bg), attrs(t.flags)), mark.to_vec(), t.underline_color().map(color), t.hyperlink().map(|h| h.uri().to_owned()));
            assert_eq!(ours, want, "line {line} column {col} {what}");
            let width = (cell.is_wide(), cell.is_spacer(), cell.is_leading());
            let f = |x| t.flags.contains(x);
            assert_eq!(width, (f(Flags::WIDE_CHAR), f(Flags::WIDE_CHAR_SPACER), f(Flags::LEADING_WIDE_CHAR_SPACER)), "width {line} {col} {what}: {ours:?} {:?}, cursor {:?}", t.flags, a.cursor());
        }
        assert_eq!(wrapped, theirs[Column(a.cols() - 1)].flags.contains(Flags::WRAPLINE), "wrap {line} {what}");
    }
    let m = a.modes();
    for (x, y) in [
        (Modes::SHOW_CURSOR, TermMode::SHOW_CURSOR), (Modes::APP_CURSOR, TermMode::APP_CURSOR), (Modes::APP_KEYPAD, TermMode::APP_KEYPAD),
        (Modes::MOUSE_CLICK, TermMode::MOUSE_REPORT_CLICK), (Modes::MOUSE_DRAG, TermMode::MOUSE_DRAG), (Modes::MOUSE_MOTION, TermMode::MOUSE_MOTION),
        (Modes::SGR_MOUSE, TermMode::SGR_MOUSE), (Modes::UTF8_MOUSE, TermMode::UTF8_MOUSE), (Modes::BRACKETED_PASTE, TermMode::BRACKETED_PASTE),
        (Modes::FOCUS_IN_OUT, TermMode::FOCUS_IN_OUT), (Modes::ALT_SCREEN, TermMode::ALT_SCREEN), (Modes::ALTERNATE_SCROLL, TermMode::ALTERNATE_SCROLL),
        (Modes::LINE_WRAP, TermMode::LINE_WRAP), (Modes::ORIGIN, TermMode::ORIGIN), (Modes::INSERT, TermMode::INSERT),
        (Modes::DISAMBIGUATE_ESC_CODES, TermMode::DISAMBIGUATE_ESC_CODES), (Modes::REPORT_EVENT_TYPES, TermMode::REPORT_EVENT_TYPES),
        (Modes::REPORT_ALTERNATE_KEYS, TermMode::REPORT_ALTERNATE_KEYS), (Modes::REPORT_ALL_KEYS_AS_ESC, TermMode::REPORT_ALL_KEYS_AS_ESC),
        (Modes::REPORT_ASSOCIATED_TEXT, TermMode::REPORT_ASSOCIATED_TEXT),
    ] {
        assert_eq!(m.contains(x), b.mode().contains(y), "mode {y:?} {what}");
    }
    let shape = match b.cursor_style().shape {
        CursorShape::Underline => Shape::Underline,
        CursorShape::Beam => Shape::Beam,
        _ => Shape::Block,
    };
    assert_eq!(a.cursor_style(), (shape, b.cursor_style().blinking), "cursor style {what}");
    for i in 0..269 {
        assert_eq!(a.color(i), b.colors()[i].map(|c| (c.r as u32) << 16 | (c.g as u32) << 8 | c.b as u32), "color {i} {what}");
    }
}

/// All text, without how it is cut into lines.
fn text((a, b): &Pair) -> [String; 2] {
    let mut a = a.lines_of_text();
    let mut t = String::new();
    let g = b.grid();
    for line in g.topmost_line().0..=g.bottommost_line().0 {
        let row = &g[Line(line)];
        for c in &row[..] {
            if !c.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                t.push(c.c);
            }
        }
        if !row[Column(g.columns() - 1)].flags.contains(Flags::WRAPLINE) {
            t.truncate(t.trim_end_matches(' ').len());
            t.push('\n');
        }
    }
    a.truncate(a.trim_end().len());
    t.truncate(t.trim_end().len());
    [a, t]
}

trait Text {
    fn lines_of_text(&self) -> String;
}
impl Text for Term<Log> {
    fn lines_of_text(&self) -> String {
        let (mut t, mut row) = (String::new(), vec![]);
        for line in -(self.history() as i32)..self.lines() as i32 {
            let wrapped = self.read(line, &mut row);
            row.iter().filter(|c| !c.is_spacer() && !c.is_leading()).for_each(|c| t.push(self.char(*c)));
            if !wrapped {
                t.truncate(t.trim_end_matches(' ').len());
                t.push('\n');
            }
        }
        t
    }
}

fn random(seed: u64) {
    let mut r = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let history = [0, 50, 200, 1000][r.below(4)];
    let (mut cols, mut lines) = (2 + r.below(120), 1 + r.below(60));
    let wide = seed % 2 == 0;
    let (la, lb) = (Log::default(), Log::default());
    let config = TheirConfig { scrolling_history: history, kitty_keyboard: true, ..Default::default() };
    let mut t: Pair = (Term::new(Config { history, commands: 0, graphemes: false, ..Config::default() }, Size { cols, lines }, la.clone()), TheirTerm::new(config, &TermSize::new(cols, lines), lb.clone()));
    let mut pa = Parser::new();
    let mut pb: Processor = Processor::new();
    for step in 0..60 {
        let op = r.below(12);
        if t.0.selection.is_some_and(|s| s.kind == Kind::Word) {
            (t.0.selection, t.1.selection) = (None, None); // the text under it may change
        }
        let what = format!("seed {seed} step {step} op {op} size {cols}x{lines}");
        match op {
            0..=6 => {
                let s = r.output(wide);
                if std::env::var("SHOW").is_ok() {
                    eprintln!("{what} {:?}", String::from_utf8_lossy(&s));
                }
                // Cut in different places, since that must not matter.
                let (cut, step) = (1 + r.below(s.len()), 1 + r.below(s.len()));
                if std::env::var("FINE").is_ok() {
                    // Find the exact place of a difference.
                    for i in 0..s.len() {
                        pa.advance(&mut t.0, &s[i..i + 1]);
                        pb.advance(&mut t.1, &s[i..i + 1]);
                        same(&t, &format!("{what} after {:?}", String::from_utf8_lossy(&s[i.saturating_sub(60)..=i])));
                    }
                } else {
                    pa.advance(&mut t.0, &s[..cut]);
                    pa.advance(&mut t.0, &s[cut..]);
                    s.chunks(step).for_each(|c| pb.advance(&mut t.1, c));
                }
                if r.below(3) == 0 {
                    pa.stop_waiting(&mut t.0);
                    pb.stop_sync(&mut t.1);
                }
            }
            7 | 8 => {
                // The height; the width has rules of its own.
                lines = 1 + r.below(80);
                t.0.resize(Size { cols, lines });
                t.1.resize(TermSize::new(cols, lines));
            }
            9 => {
                let by = r.below(900) as i32 - 300;
                t.0.scroll(Scroll::Lines(by));
                t.1.scroll_display(TheirScroll::Delta(by));
            }
            _ => {
                let mut at = || (r.below(history.min(t.0.history()) + lines) as i32 - t.0.history() as i32, r.below(cols), r.below(2) == 1);
                let (a, b) = (at(), at());
                let side = |right| if right { Side::Right } else { Side::Left };
                let kinds = [(Kind::Simple, SelectionType::Simple), (Kind::Block, SelectionType::Block), (Kind::Word, SelectionType::Semantic), (Kind::Lines, SelectionType::Lines)];
                let (ours, theirs) = kinds[r.below(4)];
                let b = if ours == Kind::Word && r.below(2) == 0 { a } else { b };
                // Between words, rutty selects just that character.
                let between = |p: (i32, usize, bool)| {
                    let mut row = vec![];
                    t.0.read(p.0, &mut row);
                    row[p.1].is_spacer() || row[p.1].is_leading() || ",│`|:\"' ()[]{}<>\t".contains(t.0.char(row[p.1]))
                };
                if ours == Kind::Word && (between(a) || between(b)) {
                    continue;
                }
                let mut x = Selection::new(ours, Point { line: a.0, col: a.1 }, a.2);
                x.update(Point { line: b.0, col: b.1 }, b.2);
                let mut y = TheirSelection::new(theirs, TheirPoint::new(Line(a.0), Column(a.1)), side(a.2));
                y.update(TheirPoint::new(Line(b.0), Column(b.1)), side(b.2));
                (t.0.selection, t.1.selection) = (Some(x), Some(y));
            }
        }
        same(&t, &what);
        assert_eq!(*la.0.borrow(), *lb.0.borrow(), "answers {what}");
        la.0.borrow_mut().clear();
        lb.0.borrow_mut().clear();
        let ours = t.0.selected().map(|s| ((s.start.line, s.start.col), (s.end.line, s.end.col)));
        let theirs = t.1.selection.as_ref().and_then(|s| s.to_range(&t.1)).filter(|s| if s.is_block { s.start.column <= s.end.column } else { s.start <= s.end }).map(|s| ((s.start.line.0, s.start.column.0), (s.end.line.0, s.end.column.0)));
        let around = |l: i32| { let mut r = vec![]; let w = t.0.read(l, &mut r); (w, r.iter().map(|c| (t.0.char(*c), c.is_leading())).collect::<Vec<_>>()) };
        // From the right edge of one line to the left edge of the next there is nothing.
        let theirs = theirs.filter(|s| ours.is_some() || s.0 != s.1);
        if ours != theirs {
            let line = t.0.selection.map_or(0, |_| ours.or(theirs).map_or(0, |s| s.1.0));
            eprintln!("{:?} {:?} {:?}", t.1.selection, around(line), (line + 1 < lines as i32).then(|| around(line + 1)));
        }
        assert_eq!(ours, theirs, "selection {:?} {what}", t.0.selection);
        // A wide character that did not fit is not in the column where its place is.
        if ours.is_some() && (!wide || t.0.selection.is_none_or(|s| s.kind != Kind::Block)) {
        assert_eq!(t.0.selected_text(), t.1.selection_to_string(), "copied {:?} {what}", t.0.selection);
        }
        t.0.changes(|_| {});
        t.1.reset_damage();
    }
    // Wrapping anew, once: both must keep all of the text, though not in the same place.
    if !t.0.modes().contains(Modes::ALT_SCREEN) && history > 0 {
        let cols = 2 + r.below(140);
        let before = text(&t);
        assert_eq!(before[0], before[1], "seed {seed} before wrapping");
        let full = |t: &Term<Log>| t.history() + 1 >= history;
        let was = full(&t.0);
        t.0.resize(Size { cols, lines });
        if !was && !full(&t.0) {
            let after = text(&t);
            // The cursor may stand in the middle of a full screen, with text below it cut off.
            // That is right only once the cursor has reached the top.
            if before[0] != after[0] && !(before[0].starts_with(&after[0]) && t.0.cursor().line == 0) {
                let at = before[0].chars().zip(after[0].chars()).take_while(|(a, b)| a == b).count();
                let show = |s: &str| s.chars().skip(at.saturating_sub(30)).take(80).collect::<String>();
                panic!("seed {seed} wrapping to {cols} lost text at {at}\n{:?}\n{:?}", show(&before[0]), show(&after[0]));
            }
        }
        for _ in 0..20 {
            let (cols, lines) = (2 + r.below(140), 1 + r.below(60));
            t.0.scroll(Scroll::Lines(r.below(300) as i32 - 100));
            t.0.resize(Size { cols, lines });
            pa.advance(&mut t.0, &r.output(true));
            let c = t.0.cursor();
            assert!(c.line < lines && c.col < cols && t.0.offset() <= t.0.history() && t.0.history() <= history, "seed {seed}");
            t.0.selected_text();
        }
    }
}

fn speed(files: &[String]) {
    let size = (100, 30);
    for f in files {
        let data = std::fs::read(f).unwrap();
        // As a terminal delivers it.
        let data: Vec<u8> = data.iter().flat_map(|b| if *b == b'\n' { vec![b'\r', b'\n'] } else { vec![*b] }).collect();
        let mb = data.len() as f64 / 1e6;
        let time = |run: &mut dyn FnMut()| {
            run();
            let mut best = f64::MAX;
            for _ in 0..7 {
                let t = std::time::Instant::now();
                run();
                best = best.min(t.elapsed().as_secs_f64());
            }
            mb / best
        };
        for history in [10_000, 100_000] {
            let mut a = Term::new(Config { history, commands: 0, graphemes: false, ..Config::default() }, Size { cols: size.0, lines: size.1 }, ());
            let mut p = Parser::new();
            let ours = time(&mut || data.chunks(4095).for_each(|c| p.advance(&mut a, c)));
            let config = TheirConfig { scrolling_history: history, ..Default::default() };
            let mut b = TheirTerm::new(config, &TermSize::new(size.0, size.1), alacritty_terminal::event::VoidListener);
            let mut q: Processor = Processor::new();
            let theirs = time(&mut || data.chunks(4095).for_each(|c| q.advance(&mut b, c)));
            println!("{} {history} lines: rutty {ours:.0} MB/s, before {theirs:.0} MB/s", f.rsplit('/').next().unwrap());
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "speed") {
        return speed(&args[1..]);
    }
    let n = |i: usize, d: u64| args.get(i).and_then(|a| a.parse().ok()).unwrap_or(d);
    let (first, count) = (n(0, 1), n(1, 1000));
    let next = std::sync::atomic::AtomicU64::new(first);
    std::thread::scope(|s| {
        for _ in 0..n(2, 8) {
            s.spawn(|| loop {
                let seed = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if seed >= first + count {
                    break;
                }
                random(seed);
            });
        }
    });
    println!("{count} random sessions, no difference");
}
