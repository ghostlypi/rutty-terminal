//! What a long command costs: cargo run --release --example long FILE [TIMES]
use rutty_term::{Config, Parser, Scroll, Size, Term};
use std::time::Instant;

fn memory() -> f64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let kb = s.lines().find_map(|l| l.strip_prefix("VmRSS:")).and_then(|l| l.split_whitespace().next()?.parse::<f64>().ok());
    kb.unwrap_or(0.0) / 1024.0
}

fn main() {
    let mut args = std::env::args().skip(1);
    let file = std::fs::read(args.next().expect("a file")).expect("a file that can be read");
    // As the system's terminal device does. Without, each line starts where the last one ended.
    let text = file.split_inclusive(|b| *b == b'\n').flat_map(|l| [l.strip_suffix(b"\n").unwrap_or(l), if l.ends_with(b"\n") { b"\r\n" } else { b"" }].concat()).collect::<Vec<u8>>();
    let times = args.next().and_then(|n| n.parse().ok()).unwrap_or(1);
    for commands in [0, 5] {
        let before = memory();
        let mut term = Term::new(Config { commands, ..Config::default() }, Size { cols: 100, lines: 30 }, ());
        let mut parser = Parser::new();
        let t = Instant::now();
        for _ in 0..times {
            text.chunks(64 << 10).for_each(|b| parser.advance(&mut term, b));
        }
        let mb = (text.len() * times) as f64 / 1e6;
        print!("commands {commands}: {:.0} MB/s, {} lines, {:.0} MB more;", mb / t.elapsed().as_secs_f64(), term.history(), memory() - before);
        let t = Instant::now();
        term.resize(Size { cols: 90, lines: 30 });
        print!(" resize {:.0} ms,", t.elapsed().as_secs_f64() * 1e3);
        let t = Instant::now();
        term.scroll(Scroll::Top);
        let mut row = vec![];
        (0..30).for_each(|l| _ = term.read(l - term.offset() as i32, &mut row));
        println!(" to the top {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
    }
}
