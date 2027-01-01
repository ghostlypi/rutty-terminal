//! Tests of histories that grow with a command.
use crate::{Config, Modes, Parser, Scroll, Size, Term};

fn term(config: Config, lines: usize, cols: usize) -> (Term<()>, Parser) {
    (Term::new(config, Size { cols, lines }, ()), Parser::new())
}

fn text(t: &Term<()>, line: i32) -> (String, bool) {
    let mut row = vec![];
    let wrapped = t.read(line, &mut row);
    (row.iter().map(|c| t.char(*c)).collect::<String>().trim_end().to_owned(), wrapped)
}

fn all(t: &Term<()>) -> Vec<(String, bool)> {
    (-(t.history() as i32)..t.lines() as i32).map(|l| text(t, l)).collect()
}

const SMALL: Config = Config { history: 50, commands: 2, memory: 64 << 20, graphemes: true, sixel: false };

fn command(t: &mut Term<()>, p: &mut Parser, marks: bool, name: &str, lines: usize) {
    p.advance(t, if marks { b"\x1b]133;A\x07$ \x1b]133;B\x07" } else { b"$ " });
    p.advance(t, name.as_bytes());
    if !marks {
        t.entered();
    }
    p.advance(t, b"\r\n");
    if marks {
        p.advance(t, b"\x1b]133;C\x07");
    }
    (0..lines).for_each(|i| p.advance(t, format!("{name} {i}\r\n").as_bytes()));
}

#[test]
fn keeps_the_last_commands_whole() {
    for marks in [true, false] {
        let (mut t, mut p) = term(SMALL, 5, 40);
        command(&mut t, &mut p, marks, "first", 1000);
        command(&mut t, &mut p, marks, "second", 1000);
        command(&mut t, &mut p, marks, "third", 1000);
        let oldest = all(&t)[0].0.clone();
        assert_eq!(oldest, "$ second", "marks: {marks}");
        // Widths change, commands stay.
        for cols in [7, 90, 40] {
            t.resize(Size { cols, lines: 5 });
        }
        command(&mut t, &mut p, marks, "fourth", 100);
        assert_eq!(all(&t)[0].0, "$ third", "marks: {marks}");
        // What the alternate screen shows is no command, and is not kept.
        p.advance(&mut t, b"\x1b[?1049h");
        assert!(t.modes().contains(Modes::ALT_SCREEN));
        t.entered();
        (0..50).for_each(|_| p.advance(&mut t, b"x\r\n"));
        p.advance(&mut t, b"\x1b[?1049l");
        assert_eq!(all(&t)[0].0, "$ third", "marks: {marks}");
    }
}

#[test]
fn commands_on_the_screen_count_too() {
    for marks in [true, false] {
        let (mut t, mut p) = term(SMALL, 20, 40);
        command(&mut t, &mut p, marks, "long", 1000);
        command(&mut t, &mut p, marks, "a", 1);
        assert!(t.history() > 900, "marks: {marks}");
        command(&mut t, &mut p, marks, "b", 1);
        // And what came since.
        assert!(t.history() <= 52, "marks: {marks}, {}", t.history());
    }
}

#[test]
fn a_reader_knows_how_much_room_is_left() {
    let (mut t, mut p) = term(SMALL, 5, 40);
    command(&mut t, &mut p, true, "a", 500);
    t.scroll(Scroll::Lines(400));
    assert!(t.room() > 100_000, "{}", t.room());
    let (mut t, mut p) = term(Config { commands: 0, ..SMALL }, 5, 40);
    command(&mut t, &mut p, true, "a", 500);
    t.scroll(Scroll::Lines(30));
    assert_eq!(t.room(), 20);
}

/// Long histories are resized a block at a time where possible, short ones line by line.
#[test]
fn resizing_a_long_history_changes_nothing_else() {
    let (mut t, mut p) = term(Config { history: 1_000_000, memory: 1 << 30, ..SMALL }, 20, 60);
    let mut n = 7u32;
    for i in 0..400_000u32 {
        n = n.wrapping_mul(1664525).wrapping_add(1013904223);
        // Mostly short lines; here and there a stretch of long ones, and blanks that wrap.
        let wide = if i / 20_000 % 4 == 1 { 130 } else { 35 };
        let len = (n >> 8) as usize % wide;
        let fill = if i % 5000 == 17 { " ".repeat(75) } else { "abcdefgh ".repeat(15)[..len].to_owned() };
        p.advance(&mut t, format!("\x1b[3{}m{i} {fill}\x1b[m\r\n", n >> 29).as_bytes());
    }
    let lines = |t: &Term<()>| {
        let mut out: Vec<String> = vec![String::new()];
        let mut row = vec![];
        for l in -(t.history() as i32)..t.lines() as i32 {
            let wrapped = t.read(l, &mut row);
            let last = out.last_mut().unwrap();
            last.extend(row.iter().filter(|c| !c.is_leading()).map(|c| t.char(*c)));
            if !wrapped {
                last.truncate(last.trim_end().len());
                out.push(String::new());
            }
        }
        while out.last().is_some_and(|l| l.is_empty()) {
            out.pop();
        }
        out
    };
    let before = lines(&t);
    assert_eq!(before.len(), 400_000);
    t.scroll(Scroll::Lines(200_000));
    let top = text(&t, -(t.offset() as i32)).0;
    for cols in [50, 45, 140, 60] {
        t.resize(Size { cols, lines: 20 });
        assert!(before == lines(&t), "at {cols}");
        assert!(top.starts_with(text(&t, -(t.offset() as i32)).0.get(..6).unwrap()), "the view moved at {cols}");
    }
}
