//! Lines on which a program says that something went wrong, for jumping from one to the next.
//! They are looked for afterwards, a little at a time: output itself is not held up by it.
use crate::{Listener, Term};
use memchr::memmem::Finder;
use std::collections::VecDeque;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

/// Lines are numbered from the very first, and keep their number while text comes and goes.
pub type Number = u64;

/// Most that are remembered: the newest.
const MOST: usize = 100_000;
/// Rows that a line is followed over.
const ROWS: usize = 16;

/// Whether a line of text reports an error. It knows how compilers, linkers, test runners and
/// shells put it, and prefers to miss one over stopping at every mention of the word.
pub fn is_error(line: &[u8]) -> bool {
    static FIND: LazyLock<[Finder; 5]> = LazyLock::new(|| [&b"rror"[..], b"ERR", b"FAIL", b"*** ", b"anicked at "].map(Finder::new));
    static SAID: LazyLock<[Finder; 5]> = LazyLock::new(|| {
        [&b"Traceback (most recent"[..], b"egmentation fault", b"(core dumped)", b"undefined reference to", b": command not found"].map(Finder::new)
    });
    let after = |i: usize| line.get(i).copied().unwrap_or(b' ');
    let before = |i: usize| i.checked_sub(1).map_or(b' ', |i| line[i]);
    let part = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let [error, loud, fail, stars, panic] = &*FIND;
    let stop = stars.find(line).is_some();
    error.find_iter(line).any(|i| {
        let end = i + 4;
        matches!(before(i), b'e' | b'E')
            && match after(end) {
                b':' => after(end + 1) != b':',
                b'[' => after(end + 1).is_ascii_alphanumeric(),
                // make: *** [all] Error 2, and error TS2304
                b' ' => stop && after(end + 1).is_ascii_digit() || after(end + 1) == b'T' && after(end + 2) == b'S' && after(end + 3).is_ascii_digit(),
                _ => false,
            }
    }) || loud.find_iter(line).any(|i| {
        let rest = &line[i + 3..];
        !part(before(i)) && (rest.starts_with(b"!") || rest.starts_with(b"OR") && !part(after(i + 5)))
    }) || fail.find_iter(line).any(|i| {
        let end = i + 4 + 2 * line[i + 4..].starts_with(b"ED") as usize;
        // As in "0 FAILED".
        let none = before(i) == b' ' && i >= 2 && line[i - 2] == b'0' && !line.get(i.wrapping_sub(3)).is_some_and(u8::is_ascii_digit);
        !part(before(i)) && !part(after(end)) && !none
    }) || panic.find(line).is_some()
        || SAID.iter().any(|f| f.find(line).is_some())
}

/// The errors in a terminal, as far as it was looked through.
#[derive(Default)]
pub struct Errors {
    /// In what is above the screen, which does not change any more.
    found: VecDeque<Number>,
    /// Up to here, and in which history.
    seen: Number,
    of: u64,
    text: Vec<u8>,
}

impl Errors {
    /// Look on for about so long. True once all of it was looked at.
    pub fn look<L: Listener>(&mut self, term: &Term<L>, time: Duration) -> bool {
        let end = Instant::now() + time;
        let h = term.scrolled();
        if h.id != self.of {
            (self.of, self.seen) = (h.id, 0);
            self.found.clear();
        }
        let (first, last) = (h.first(), h.first() + h.len() as u64);
        // A taller window takes lines back.
        self.seen = self.seen.clamp(first, last);
        while self.found.back().is_some_and(|n| *n >= self.seen) {
            self.found.pop_back();
        }
        while self.found.front().is_some_and(|n| *n < first) {
            self.found.pop_front();
        }
        let mut n = 0;
        while self.seen < last {
            n += 1;
            if n % 64 == 0 && Instant::now() > end {
                return false;
            }
            self.text.clear();
            let start = self.seen;
            let mut goes_on = true;
            while goes_on && self.seen < last && self.seen - start < ROWS as u64 {
                goes_on = h.text((self.seen - first) as usize, term.tables(), &mut self.text);
                self.seen += 1;
            }
            if goes_on && self.seen == last && self.seen - start < ROWS as u64 {
                // The rest of it is still on the screen.
                self.seen = start;
                return true;
            }
            if is_error(&self.text) {
                self.found.push_back(start);
                if self.found.len() > MOST {
                    self.found.pop_front();
                }
            }
        }
        true
    }

    /// All that were found, those on the screen, and commands that failed. Not while the alternate one is in use.
    pub fn all<L: Listener>(&self, term: &Term<L>) -> Vec<Number> {
        let mut all: Vec<Number> = self.found.iter().copied().collect();
        let top = term.top();
        // From where the search stopped: a line that is partly above the screen.
        let mut line = if term.scrolled().id == self.of && top - self.seen < ROWS as u64 { -((top - self.seen) as i32) } else { 0 };
        while line < term.lines() as i32 {
            let start = line;
            let mut text = vec![];
            while term.text(line, &mut text) && line - start < ROWS as i32 && line + 1 < term.lines() as i32 {
                line += 1;
            }
            line += 1;
            if is_error(&text) {
                all.push((top as i64 + start as i64) as u64);
            }
        }
        all.extend(term.starts().filter(|c| c.1).map(|c| c.0));
        all.sort_unstable();
        all.dedup();
        all
    }
}

impl<L: Listener> Term<L> {
    /// Number of the line at the top of the screen, when that is not scrolled back.
    pub fn top(&self) -> Number {
        let h = self.scrolled();
        h.first() + h.len() as u64
    }

    /// Show line `n`, if possible `below` rows from the top.
    pub fn show(&mut self, n: Number, below: usize) {
        let back = (self.top() + below as u64).saturating_sub(n);
        self.scroll(crate::Scroll::To(back as usize));
    }

    /// Whether a row, counted as for `read`, belongs to a line with an error.
    pub fn is_error(&self, line: i32, text: &mut Vec<u8>) -> bool {
        let oldest = -(self.history() as i32);
        let mut start = line;
        while start > oldest && line - start < ROWS as i32 && self.wrapped(start - 1) {
            start -= 1;
        }
        if self.failed_at(start) {
            return true;
        }
        text.clear();
        let last = (line + ROWS as i32).min(self.lines() as i32 - 1);
        for l in start..=last {
            if !self.text(l, text) {
                break;
            }
        }
        is_error(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, Parser, Size};

    #[test]
    fn knows_an_error_from_a_mention() {
        for yes in [
            "error[E0308]: mismatched types", "error: could not compile `x` (lib)", "src/a.c:3:5: error: expected ';'", "a.c:1:10: fatal error: x.h: No such file",
            "src/a.ts(3,1): error TS2304: Cannot find name 'x'.", "make: *** [Makefile:3: all] Error 2", "TypeError: x is not a function", "[ERROR] Failed to execute goal",
            "npm ERR! code ELIFECYCLE", "test tests::a ... FAILED", "FAILED: src/a.o", "--- FAIL: TestA (0.00s)", "FAIL", "thread 'main' panicked at src/main.rs:2:5:",
            "Traceback (most recent call last):", "/usr/bin/ld: a.o: undefined reference to `f'", "Segmentation fault (core dumped)", "bash: foo: command not found", "ERROR",
        ] {
            assert!(is_error(yes.as_bytes()), "{yes}");
        }
        for no in [
            "", "0 errors", "   Compiling thiserror v1.0.0", "no errors, 3 warnings", "src/error.rs", "use std::io::Error::new;", "warning: unused variable", "errors = []",
            "-Werror -Wall", "ERROR_CODE = 3", "10 passed; 0 failed; 0 FAILED", "FAILSAFE", "terror", "*** done ***", "Error handling in C", "{\"error\": null}",
        ] {
            assert!(!is_error(no.as_bytes()), "{no}");
        }
        assert!(is_error(b"10 FAILED") && !is_error(b"0 FAILED"));
    }

    fn with(lines: usize, cols: usize) -> Term<()> {
        Term::new(Config { history: 1000, commands: 0, ..Default::default() }, Size { cols, lines }, ())
    }

    #[test]
    fn finds_each_once_and_as_they_come() {
        let (mut t, mut p, mut e) = (with(5, 40), Parser::new(), Errors::default());
        let mut want = vec![];
        for i in 0..3000u64 {
            let text = if i % 70 == 3 { "error: no" } else if i % 70 == 9 { "漢 \x1b[38;2;1;2;3merror\x1b[0m: no" } else { "fine" };
            if text != "fine" {
                want.push(i);
            }
            p.advance(&mut t, format!("{text}\r\n").as_bytes());
            if i % 13 == 0 {
                e.look(&t, Duration::from_secs(9));
                want.retain(|n| *n >= t.scrolled().first());
                assert_eq!(e.all(&t), want);
            }
        }
        assert!(want.len() > 20);
        // Shown where it was asked for, and the text there is the one meant.
        let n = want[3];
        t.show(n, 2);
        let mut text = vec![];
        let line = 2 - t.offset() as i32;
        t.text(line, &mut text);
        assert!(is_error(&text) && t.is_error(line, &mut text) && !t.is_error(line + 1, &mut text));
        // A taller window takes lines back to the screen, a cleared one has none.
        t.resize(Size { cols: 40, lines: 50 });
        e.look(&t, Duration::from_secs(9));
        assert_eq!(e.all(&t), want);
        p.advance(&mut t, b"\x1b[H\x1b[2J\x1b[3J");
        e.look(&t, Duration::from_secs(9));
        assert_eq!(e.all(&t), []);
    }

    #[test]
    fn follows_a_line_over_rows() {
        let (mut t, mut p, mut e) = (with(4, 10), Parser::new(), Errors::default());
        p.advance(&mut t, b"fine\r\nsrc/a.c:10:20: error: no\r\nfine\r\nfine");
        for end in [&b""[..], b"\r\n\r\n\r\n\r\n\r\n"] {
            p.advance(&mut t, end);
            e.look(&t, Duration::from_secs(9));
            assert_eq!(e.all(&t), [1]);
        }
        let line = |n: i32| n - t.top() as i32;
        let mut text = vec![];
        assert_eq!([0, 1, 2, 3, 4].map(|n| t.is_error(line(n), &mut text)), [false, true, true, true, false]);
        // Other rows, other numbers.
        t.resize(Size { cols: 40, lines: 4 });
        e.look(&t, Duration::from_secs(9));
        assert_eq!(e.all(&t), [1]);
    }

    #[test]
    fn a_failed_command_is_one() {
        for more in [0, 3, 500] {
            let (mut t, mut p, mut e) = (Term::new(Config::default(), Size { cols: 20, lines: 6 }, ()), Parser::new(), Errors::default());
            let mut run = |t: &mut Term<()>, e: &mut Errors, end: &str| {
                p.advance(t, b"\x1b]133;A\x07$ \x1b]133;B\x07some command that is long\r\n\x1b]133;C\x07");
                (0..more).for_each(|_| p.advance(t, b"fine\r\n"));
                e.look(t, Duration::from_secs(9));
                p.advance(t, end.as_bytes());
                e.look(t, Duration::from_secs(9));
            };
            let long = 2 + more;
            run(&mut t, &mut e, "\x1b]133;D;0\x07");
            assert_eq!(e.all(&t), []);
            // Said again by an empty prompt, which is not the command's.
            run(&mut t, &mut e, "\x1b]133;D;1\x07\x1b]133;D;1\x07");
            run(&mut t, &mut e, "\x1b]133;D;130\x07\x1b]133;D;1\x07");
            run(&mut t, &mut e, "\x1b]133;D\x07");
            run(&mut t, &mut e, "\x1b]133;D;127;aid=3\x1b\\");
            assert_eq!(e.all(&t), [long, 4 * long], "{more}");
            let (line, mut text) = (long as i32 - t.top() as i32, vec![]);
            assert_eq!([-1, 0, 1, 2].map(|l| t.is_error(line + l, &mut text)), [false, true, true, false]);
            // Each is one row now.
            t.resize(Size { cols: 50, lines: 6 });
            e.look(&t, Duration::from_secs(9));
            assert_eq!(e.all(&t), [1 + more, 4 * (1 + more)], "{more}");
        }
    }

    #[test]
    fn long_output_takes_several_looks() {
        let (mut t, mut p, mut e) = (Term::new(Config::default(), Size { cols: 80, lines: 5 }, ()), Parser::new(), Errors::default());
        t.entered();
        for i in 0..200_000 {
            p.advance(&mut t, if i % 50_000 == 7 { b"error: no\r\n" } else { b"some other text, for a while\r\n" });
        }
        let mut looks = 1;
        while !e.look(&t, Duration::from_micros(200)) {
            looks += 1;
        }
        assert!(looks > 2);
        assert_eq!(e.all(&t), [7, 50_007, 100_007, 150_007]);
        assert!(t.commands().contains(&0));
    }
}
