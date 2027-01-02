//! Runs the cases in `cases/`: what other terminals test of theirs, and rutty's own.
//! `known.txt` lists the ones where rutty differs, with the reason; one that starts to pass
//! must leave the list. `CASE=text cargo test -p rutty-term --test conformance` shows matching ones.
use rutty_term::{Cell, Color, Config, Event, Listener, Parser, Size, Term, attr};
use serde_json::{Deserializer, Value, json};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Clone, Default)]
struct Replies(Rc<RefCell<String>>);

impl Listener for Replies {
    fn event(&self, e: Event) {
        if let Event::Reply(s) = e {
            self.0.borrow_mut().push_str(&s);
        }
    }
}

struct Run {
    term: Term<Replies>,
    parser: Parser,
    replies: Replies,
    sent: String,
    size: Size,
}

impl Run {
    fn new(lines: usize, cols: usize, history: usize) -> Run {
        let (replies, size) = (Replies::default(), Size { cols, lines });
        Run { term: Term::new(Config { history, commands: 0, graphemes: false, ..Config::default() }, size, replies.clone()), parser: Parser::new(), replies, sent: String::new(), size }
    }
    fn row(&self, line: i32) -> Vec<Cell> {
        let mut v = vec![];
        self.term.read(line, &mut v);
        v
    }
    fn text(&self, line: i32, from: usize, to: usize) -> String {
        let row = self.row(line);
        let cells = row[from.min(row.len())..to.min(row.len())].iter().filter(|c| !c.is_spacer() && !c.is_leading());
        cells.map(|c| cluster(&self.term, *c)).collect()
    }
    /// `at` is whether the line counts from the start of history, the line, the column.
    fn cell(&self, at: &[Value]) -> Cell {
        self.row(self.line(at))[at[2].as_u64().unwrap() as usize]
    }
    fn line(&self, at: &[Value]) -> i32 {
        at[1].as_i64().unwrap() as i32 - if at[0] == json!(true) { self.term.history() as i32 } else { 0 }
    }
    /// What a character written now would look like.
    fn pen(&self, what: &str) -> Value {
        let mut other = Run::new(self.size.lines, self.size.cols, 0);
        other.parser.advance(&mut other.term, format!("{}\x1b[HX", self.sent).as_bytes());
        let c = other.row(0)[0];
        let (fg, bg, a) = other.term.look(c);
        let color = |c| match c {
            Color::Default => json!("default"),
            Color::Named(n) | Color::Indexed(n) => json!(n),
            Color::Rgb(r, g, b) => json!([r, g, b]),
        };
        let has = |bit| json!((a & bit != 0) as u8);
        match what {
            "bold" => has(attr::BOLD),
            "italic" => has(attr::ITALIC),
            "reverse" => has(attr::INVERSE),
            "conceal" => has(attr::HIDDEN),
            "strike" => has(attr::STRIKE),
            "dim" => has(attr::DIM),
            "underline" => json!((a & attr::UNDERLINE) >> attr::UNDERLINE.trailing_zeros()),
            "foreground" => color(fg),
            "background" => color(bg),
            _ => panic!("pen {what}"),
        }
    }

    /// Does one line of a case; for a check, says what it wants and what is there.
    fn step(&mut self, verb: &str, a: &[Value]) -> Option<(Value, Value)> {
        let n = |i: usize| a[i].as_u64().unwrap() as usize;
        let at = |i: usize| a[i].clone();
        let cursor = self.term.cursor();
        Some(match verb {
            "size" => {
                *self = Run::new(n(0), n(1), n(2));
                return None;
            }
            "send" => {
                let s = a[0].as_str().unwrap();
                self.sent += s;
                self.parser.advance(&mut self.term, s.as_bytes());
                return None;
            }
            "resize" => {
                self.size = Size { cols: n(1), lines: n(0) };
                self.term.resize(self.size);
                return None;
            }
            "row" => (at(0), json!(cursor.line)),
            "col" => (at(0), json!(cursor.col)),
            "pending" => (at(0), json!(cursor.wrap)),
            "history" => (at(0), json!(self.term.history())),
            "line" => (at(1), json!(self.text(n(0) as i32, 0, usize::MAX).trim_end_matches(' '))),
            "screen" => (at(0), trim((0..self.size.lines).map(|l| self.text(l as i32, 0, usize::MAX)).collect())),
            "rect" => (at(4), trim((n(0)..n(2)).map(|l| self.text(l as i32, n(1), n(3))).collect())),
            "joined" => {
                let mut v = vec![String::new()];
                for l in 0..self.size.lines as i32 {
                    *v.last_mut().unwrap() += &self.text(l, 0, usize::MAX);
                    if !self.term.wrapped(l) {
                        v.push(String::new());
                    }
                }
                (at(0), trim(v))
            }
            "char" => (at(3), json!(self.term.char(self.cell(a)).to_string())),
            "cluster" => (at(3), json!(cluster(&self.term, self.cell(a)))),
            "marked" => (at(3), json!(cluster(&self.term, self.cell(a)).chars().count() > 1)),
            "linked" => (at(3), json!(self.term.link(self.cell(a)).is_some())),
            "wraps" => (at(2), json!(self.line(a) >= -(self.term.history() as i32) && self.term.wrapped(self.line(a)))),
            "width" => {
                let c = self.cell(a);
                (at(3), json!(if c.is_wide() { "wide" } else if c.is_spacer() { "spacer_tail" } else if c.is_leading() { "spacer_head" } else { "narrow" }))
            }
            "back" => match self.term.look(self.cell(a)).1 {
                Color::Rgb(r, g, b) => (at(3), json!([r, g, b])),
                c => (at(3), json!(format!("{c:?}"))),
            },
            "pen" => (at(1), self.pen(a[0].as_str().unwrap())),
            "reply" => (at(0), json!(std::mem::take(&mut *self.replies.0.borrow_mut()))),
            _ => panic!("no such verb: {verb}"),
        })
    }
}

fn cluster(t: &Term<Replies>, c: Cell) -> String {
    let (marks, c) = (t.cluster(c), t.char(c));
    let c = if c == '\t' { ' ' } else { c };
    std::iter::once(c).chain(marks.iter().skip(1).copied()).collect()
}

fn trim(v: Vec<String>) -> Value {
    let mut v: Vec<&str> = v.iter().map(|l| l.trim_end_matches(' ')).collect();
    while v.last().is_some_and(|l| l.is_empty()) {
        v.pop();
    }
    json!(v)
}

/// The first check of a case that fails.
fn failure(steps: &str) -> Option<String> {
    let mut run = Run::new(24, 80, 0);
    for (i, l) in steps.lines().enumerate() {
        let (verb, rest) = l.split_once(' ').unwrap_or((l, ""));
        let args: Vec<Value> = Deserializer::from_str(rest).into_iter().map(|v| v.unwrap_or_else(|e| panic!("{l}: {e}"))).collect();
        if let Some((want, got)) = run.step(verb, &args)
            && want != got
        {
            return Some(format!("step {}: {l}\n      got {got}", i + 1));
        }
    }
    None
}

/// Case name to reason. Lines are `reason:` and, under it, indented names.
fn known() -> BTreeMap<String, String> {
    let (mut m, mut reason) = (BTreeMap::new(), "");
    for l in include_str!("known.txt").lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
        match l.strip_prefix("    ") {
            Some(name) => drop(m.insert(name.to_owned(), reason.to_owned())),
            None => reason = l.trim_end_matches(':'),
        }
    }
    m
}

fn check(file: &str, results: Vec<(String, Option<String>)>) {
    let (known, show) = (known(), std::env::var("CASE").ok());
    let (mut bad, mut skipped) = (vec![], 0);
    let total = results.len();
    let mut names = vec![];
    for (name, failure) in results {
        let id = format!("{file}: {name}");
        if show.as_ref().is_some_and(|s| id.contains(s.as_str())) {
            println!("{id}: {}", failure.as_deref().unwrap_or("passes"));
        }
        match (failure, known.contains_key(&id)) {
            (Some(f), false) => bad.push(format!("{id}\n   {f}")),
            (None, true) => bad.push(format!("{id}\n   passes now: take it out of known.txt")),
            (Some(_), true) => skipped += 1,
            _ => {}
        }
        names.push(id);
    }
    bad.extend(known.keys().filter(|k| k.starts_with(&format!("{file}: ")) && !names.contains(k)).map(|k| format!("{k}\n   is in known.txt but does not exist")));
    println!("{file}: {total} cases, {} pass, {skipped} known differences", total - skipped);
    assert!(bad.is_empty(), "{} of {total} in {file}:\n{}", bad.len(), bad.join("\n"));
}

fn file(name: &str, text: &str) {
    let cases = text.split("\n# ").skip(1).map(|c| {
        let (title, steps) = c.split_once('\n').unwrap();
        let steps = steps.trim_end();
        let r = std::panic::catch_unwind(|| failure(steps));
        (title.to_owned(), r.unwrap_or_else(|_| Some("panicked".into())))
    });
    check(name, cases.collect());
}

#[test]
fn ghostty() {
    file("ghostty", include_str!("cases/ghostty.case"));
}

#[test]
fn libvterm() {
    file("libvterm", include_str!("cases/libvterm.case"));
}

#[test]
fn rutty() {
    file("rutty", include_str!("cases/rutty.case"));
}

/// Recordings of vim, tmux, htop, vttest and others, and every cell they must leave.
#[test]
fn alacritty() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/cases/alacritty");
    let read = |p| miniz_oxide::inflate::decompress_to_vec_zlib(&std::fs::read(p).unwrap()).unwrap();
    let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().filter_map(|f| f.unwrap().file_name().to_str()?.strip_suffix(".in.z").map(str::to_owned)).collect();
    names.sort();
    assert!(names.len() >= 45);
    let run = |name: String| {
        let want = String::from_utf8(read(format!("{dir}/{name}.screen.z"))).unwrap();
        let input = read(format!("{dir}/{name}.in.z"));
        let head: Vec<usize> = want.lines().next().unwrap().split(' ').map(|n| n.parse().unwrap()).collect();
        // However the output is cut up.
        for piece in [input.len(), 4095, 7] {
            let mut r = Run::new(head[0], head[1], head[2]);
            input.chunks(piece).for_each(|c| r.parser.advance(&mut r.term, c));
            let first = want.lines().nth(1).unwrap().split(' ').nth(1).unwrap().parse().unwrap();
            let got = dump(&r, first);
            let differs = want.lines().skip(1).zip(got.lines()).enumerate().find(|(_, (a, b))| a != b);
            if let Some((i, (a, b))) = differs {
                let line = want.lines().skip(1).take(i + 1).filter(|l| l.starts_with("line")).last().unwrap();
                return (name, Some(format!("{line}\n   want {a}\n   got  {b}")));
            }
            assert_eq!(want.lines().count() - 1, got.lines().count(), "{name}");
        }
        (name, None)
    };
    check("alacritty", names.into_iter().map(run).collect());
}

fn dump(r: &Run, first: i32) -> String {
    let color = |c| match c {
        Color::Default => "-".to_owned(),
        Color::Named(n) => n.to_string(),
        Color::Indexed(n) => format!("i{n}"),
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
    };
    let t = &r.term;
    let mut out = String::new();
    for line in first..r.size.lines as i32 {
        out += &format!("line {line}{}\n", if line >= -(t.history() as i32) && t.wrapped(line) { " wraps" } else { "" });
        // History that does not exist yet is blank in the recordings.
        let row = if line >= -(t.history() as i32) { r.row(line) } else { vec![Cell::default(); r.size.cols] };
        let mut runs: Vec<(String, String)> = vec![];
        for c in row {
            let (fg, bg, a) = t.look(c);
            let mut f = vec![];
            f.extend((a & attr::INVERSE != 0).then_some("inverse".to_owned()));
            f.extend((a & attr::BOLD != 0).then_some("bold".into()));
            f.extend((a & attr::ITALIC != 0).then_some("italic".into()));
            f.extend((a & attr::UNDERLINE != 0).then(|| format!("u{}", (a & attr::UNDERLINE) >> attr::UNDERLINE.trailing_zeros())));
            f.extend((a & attr::DIM != 0).then_some("dim".into()));
            f.extend((a & attr::HIDDEN != 0).then_some("hidden".into()));
            f.extend((a & attr::STRIKE != 0).then_some("strike".into()));
            f.extend(c.is_wide().then_some("wide".into()));
            f.extend(c.is_spacer().then_some("spacer".into()));
            f.extend(c.is_leading().then_some("leading".into()));
            let f = if f.is_empty() { "-".to_owned() } else { f.join("+") };
            let style = format!("{} {} {f} {} {}", color(fg), color(bg), t.underline_color(c).map_or("-".into(), color), t.link(c).unwrap_or("-"));
            let text: String = std::iter::once(t.char(c)).chain(t.cluster(c).iter().skip(1).copied()).collect();
            match runs.last_mut() {
                Some((s, all)) if *s == style => *all += &text,
                _ => runs.push((style, text)),
            }
        }
        for (style, text) in runs {
            // As the importer writes it: ASCII only.
            let text: String = json!(text).to_string().chars().flat_map(|c| if (c as u32) < 0x7f { vec![c] } else { escaped(c) }).collect();
            out += &format!("  {style} {text}\n");
        }
    }
    out
}

fn escaped(c: char) -> Vec<char> {
    c.encode_utf16(&mut [0; 2]).iter().flat_map(|u| format!("\\u{u:04x}").chars().collect::<Vec<_>>()).collect()
}

/// Whatever is joined, moved, cut and wrapped: a wide character always has its second half.
#[test]
fn joined_characters_stay_whole() {
    let bits = ["👨", "\u{200d}", "👩", "❤", "\u{fe0f}", "\u{fe0e}", "🏿", "🇮", "🇳", "#", "\u{20e3}", "क", "\u{94d}", "ष", "漢", "a", "e\u{301}", "한", "☔", " ",
        "\r", "\n", "\x08", "\t", "\x1b[2D", "\x1b[3C", "\x1b[A", "\x1b[H", "\x1b[P", "\x1b[2@", "\x1b[K", "\x1b[1K", "\x1b[3X", "\x1b[L", "\x1b[M", "\x1b[4h", "\x1b[4l", "\x1b[?7l", "\x1b[?7h", "\x1b[3b", "\x1b[44m", "\x1b[m"];
    for seed in 1..=3000u64 {
        let mut n = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut next = |max: usize| {
            n ^= n << 13;
            n ^= n >> 7;
            n ^= n << 17;
            (n >> 20) as usize % max
        };
        let size = Size { cols: 2 + next(12), lines: 1 + next(5) };
        let mut term = Term::new(Config { history: 20, commands: 0, ..Config::default() }, size, ());
        let mut parser = Parser::new();
        let mut resized = false;
        for step in 0..120 {
            if next(40) == 0 {
                term.resize(Size { cols: 2 + next(12), lines: 1 + next(5) });
                resized = true;
            } else {
                parser.advance(&mut term, bits[next(bits.len())].as_bytes());
            }
            for line in -(term.history() as i32)..term.lines() as i32 {
                let mut cells = vec![];
                term.read(line, &mut cells);
                for (c, cell) in cells.iter().enumerate() {
                    assert!(!cell.is_wide() || cells.get(c + 1).is_some_and(|n| n.is_spacer()), "seed {seed} step {step}: half a character at {line}, {c}");
                    assert!(!cell.is_spacer() || c > 0 && cells[c - 1].is_wide(), "seed {seed} step {step}: a stray half at {line}, {c}");
                    // A wider window can leave this one, which is an empty cell, in the middle, as in Alacritty.
                    assert!(!cell.is_leading() || resized || c + 1 == cells.len(), "seed {seed} step {step}: a mark in the middle at {line}, {c}");
                }
            }
        }
    }
}

/// Text that comes in one piece is written many characters at a time. Byte by byte it is not, and
/// has to look the same.
#[test]
fn many_characters_at_once_look_the_same() {
    fn same(graphemes: bool, size: Size, pieces: &[String], what: &str) {
        let mut runs = [true, false].map(|whole| {
            let mut r = Run::new(size.lines, size.cols, 50);
            r.term = Term::new(Config { history: 50, commands: 0, graphemes, ..Config::default() }, size, r.replies.clone());
            (r, whole)
        });
        for (i, piece) in pieces.iter().enumerate() {
            let [a, b] = runs.each_mut().map(|(r, whole)| {
                piece.as_bytes().chunks(if *whole { piece.len() } else { 1 }).for_each(|c| r.parser.advance(&mut r.term, c));
                let c = r.term.cursor();
                (dump(r, -(r.term.history() as i32)), c.line, c.col, c.wrap)
            });
            assert!(a == b, "{what}, piece {i}: {piece:?}\n{}", a.0.lines().zip(b.0.lines()).find(|(a, b)| a != b).map_or(format!("{:?} {:?}", (a.1, a.2, a.3), (b.1, b.2, b.3)), |(a, b)| format!("one piece {a}\nbytes     {b}")));
        }
    }
    let mut n = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move |max: usize| {
        n ^= n << 13;
        n ^= n >> 7;
        n ^= n << 17;
        (n >> 20) as usize % max
    };
    // Every character there is, each next to some others.
    let mut all: Vec<char> = (0xa0..0x110000).filter_map(char::from_u32).collect();
    for i in 1..all.len() {
        all.swap(i, next(i + 1));
    }
    let pieces: Vec<String> = all.chunks(900).map(|c| c.iter().collect()).collect();
    std::thread::scope(|s| {
        for (i, p) in pieces.chunks(pieces.len().div_ceil(8)).enumerate() {
            s.spawn(move || same(i % 4 != 0, Size { cols: 40, lines: 30 }, p, "every character"));
        }
    });
    let bits = ["é", "ß", "Привет", "漢字", "漢", "한국", "ᄒ", "ᅡ", "ᆫ", "🎉", "👨", "\u{200d}", "👩", "❤", "\u{fe0f}", "\u{fe0e}", "🏿", "🇮", "🇳", "\u{20e3}", "क", "\u{94d}", "ष", "\u{301}", "\u{600}", "─│┌",
        "a", "1", "some words ", "a line that is longer than sixteen bytes", " ", "\r", "\n", "\r\n", "\x08", "\t", "\x7f", "\u{85}", "\x1b[2D", "\x1b[3C", "\x1b[A", "\x1b[H", "\x1b[2;5H", "\x1b[K", "\x1b[1K", "\x1b[3X", "\x1b[P",
        "\x1b[4h", "\x1b[4l", "\x1b[4l", "\x1b[?7l", "\x1b[?7h", "\x1b[?7h", "\x1b[3b", "\x1b[44m", "\x1b[38;2;1;2;3;48;5;9;4m", "\x1b[m", "\x1b(0", "\x1b(B", "\x1b(B", "\x1b[2;3r", "\x1b[r"];
    for seed in 0..3000 {
        let size = Size { cols: if seed % 50 == 0 { 300 + next(300) } else { 1 + next(14) }, lines: 1 + next(5) };
        // Mostly text, now and then something else.
        let pieces: Vec<String> = (0..12)
            .map(|_| {
                let many = 1 + next(25);
                (0..many).map(|_| if next(3) == 0 { bits[next(bits.len())] } else { bits[next(30)] }).collect()
            })
            .collect();
        same(seed % 3 != 0, size, &pieces, &format!("seed {seed}, {} columns", size.cols));
    }
}
