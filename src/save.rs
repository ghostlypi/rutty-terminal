//! Writing a terminal down and reading it back, so that another process can go on with it.
//!
//! A `Vault` is memory that outlives whoever filled it, for as long as somebody else has its
//! file open too. Packed history is stored there in the first place. All the rest, which is small,
//! is written next to it from time to time.
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::fd::FromRawFd;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex};

/// Changes whenever what is written does. What older ones wrote must stay readable.
pub const FORMAT: u64 = 2;

#[derive(Default)]
pub struct Out(pub Vec<u8>);

impl Out {
    /// Small numbers take one byte.
    pub fn num(&mut self, n: impl TryInto<u64>) {
        let mut n = n.try_into().unwrap_or(0);
        while n > 0x7f {
            self.0.push(n as u8 | 0x80);
            n >>= 7;
        }
        self.0.push(n as u8);
    }
    pub fn flag(&mut self, b: bool) {
        self.0.push(b as u8);
    }
    pub fn bytes(&mut self, b: &[u8]) {
        self.num(b.len());
        self.0.extend_from_slice(b);
    }
    pub fn words(&mut self, w: impl ExactSizeIterator<Item = u64>) {
        self.num(w.len());
        self.0.reserve(w.len() * 8);
        w.for_each(|w| self.0.extend_from_slice(&w.to_le_bytes()));
    }
    pub fn maybe<T>(&mut self, v: Option<T>, f: impl FnOnce(&mut Out, T)) {
        self.flag(v.is_some());
        if let Some(v) = v {
            f(self, v);
        }
    }
}

/// None wherever it makes no sense.
pub struct In<'a>(pub &'a [u8]);

impl<'a> In<'a> {
    pub fn num(&mut self) -> Option<u64> {
        let mut n = 0;
        for shift in (0..64).step_by(7) {
            let (b, rest) = self.0.split_first()?;
            self.0 = rest;
            n |= (*b as u64 & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Some(n);
            }
        }
        None
    }
    pub fn size(&mut self) -> Option<usize> {
        usize::try_from(self.num()?).ok()
    }
    pub fn flag(&mut self) -> Option<bool> {
        let (b, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(*b != 0)
    }
    pub fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.size()?;
        let (b, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(b)
    }
    pub fn text(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?.to_vec()).ok()
    }
    pub fn words(&mut self) -> Option<impl ExactSizeIterator<Item = u64> + use<'a>> {
        let n = self.size()?;
        let (b, rest) = self.0.split_at_checked(n.checked_mul(8)?)?;
        self.0 = rest;
        Some(b.as_chunks::<8>().0.iter().map(|w| u64::from_le_bytes(*w)))
    }
    /// The outer None is for what makes no sense.
    pub fn maybe<T>(&mut self, f: impl FnOnce(&mut Self) -> Option<T>) -> Option<Option<T>> {
        if self.flag()? { f(self).map(Some) } else { Some(None) }
    }
}

const PAGE: u64 = 4096;
const MAGIC: u64 = 0x7275_7474_7976_6c74;
const NOTE: u64 = 0x7275_7474_796e_6f74;
/// Freed memory goes back in pieces of at least this.
const PIECE: u64 = 256 << 10;

/// Places in the file are used once: it only ever gets longer, and what is freed becomes a hole, which
/// takes no memory. The first page says where the newest state is.
pub struct Vault {
    file: File,
    end: AtomicU64,
    /// A stretch that is free but still takes memory.
    hole: Mutex<(u64, u64)>,
    /// It belongs to somebody else now.
    given: AtomicBool,
    /// What the newest state may still need, although we do not.
    late: Mutex<Vec<(u64, u64)>>,
    /// What came after the state that we opened it with, and what is needed of that.
    after: Mutex<Option<(u64, u64)>>,
    found: Mutex<Vec<(u64, u64)>>,
    /// The newest state, and how many there have been.
    state: Mutex<(Option<(u64, u64)>, u64)>,
}

/// A part of it. Free once dropped, if it has a vault and that is still ours.
pub struct Extent {
    vault: Option<Arc<Vault>>,
    pub at: u64,
    pub len: u64,
    /// It is mentioned in what is saved, and has nothing else there that would do instead.
    long: bool,
}

impl Extent {
    /// Once dropped, it stays until a state is saved that does without it.
    pub(crate) fn for_long(mut self) -> Extent {
        self.long = true;
        self
    }
}

impl Drop for Extent {
    fn drop(&mut self) {
        if let Some(v) = self.vault.take() {
            match self.long {
                true => v.late.lock().unwrap().push((self.at, self.at + self.len)),
                false => v.free(self.at, self.at + self.len),
            }
        }
    }
}

impl Vault {
    #[cfg(target_os = "linux")]
    pub fn new() -> io::Result<Arc<Vault>> {
        // SAFETY: a plain system call, and the descriptor is nobody else's.
        let file = unsafe {
            let fd = libc::memfd_create(c"rutty".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            File::from_raw_fd(fd)
        };
        Ok(Arc::new(Vault { file, end: PAGE.into(), hole: Mutex::default(), given: false.into(), late: Mutex::default(), after: Mutex::default(), found: Mutex::default(), state: Mutex::default() }))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn new() -> io::Result<Arc<Vault>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Somebody else's, which from now on is ours. And the newest state in it. Once that is read: `read_all`.
    pub fn open(file: File) -> Option<(Arc<Vault>, Vec<u8>)> {
        let (at, len, count) = Self::newest(&file)?;
        let mut state = vec![0; usize::try_from(len).ok()?];
        file.read_exact_at(&mut state, at).ok()?;
        let size = file.metadata().ok()?.len();
        let v = Arc::new(Vault { file, end: size.max(at + len).into(), hole: Mutex::default(), given: false.into(), late: Mutex::default(), after: Mutex::default(), found: Mutex::default(), state: Mutex::default() });
        *v.after.lock().unwrap() = Some((at + len, size));
        *v.state.lock().unwrap() = (Some((at, at + len)), count);
        Some((v, state))
    }

    /// The same without changing anything: it stays with whoever has it.
    pub fn peek(file: File) -> Option<(Arc<Vault>, Vec<u8>)> {
        let (at, len, _) = Self::newest(&file)?;
        let mut state = vec![0; usize::try_from(len).ok()?];
        file.read_exact_at(&mut state, at).ok()?;
        Some((Arc::new(Vault { file, end: 0.into(), hole: Mutex::default(), given: true.into(), late: Mutex::default(), after: Mutex::default(), found: Mutex::default(), state: Mutex::default() }), state))
    }

    /// Where the newest state is, how long it is, and how many there were.
    fn newest(file: &File) -> Option<(u64, u64, u64)> {
        let mut page = [0; 64];
        file.read_exact_at(&mut page, 0).ok()?;
        let heads = [0, 1].map(|i| [0, 1, 2, 3].map(|k| u64::from_le_bytes(page[i * 32 + k * 8..][..8].try_into().unwrap())));
        let [count, at, len, _] = *heads.iter().filter(|h| h[0] > 0 && h[0] ^ h[1] ^ h[2] ^ MAGIC == h[3]).max_by_key(|h| h[0])?;
        Some((at, len, count))
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    /// From now on, nothing in it is freed or changed by us.
    pub fn give_away(&self) {
        self.given.store(true, Release);
    }

    /// Memory that it takes.
    pub fn bytes(&self) -> u64 {
        use std::os::unix::fs::MetadataExt;
        self.file.metadata().map_or(0, |m| m.blocks() * 512)
    }

    fn write(self: &Arc<Self>, parts: &[&[u8]]) -> io::Result<Extent> {
        if self.given.load(Acquire) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let len = parts.iter().map(|p| p.len() as u64).sum();
        let e = Extent { vault: Some(self.clone()), at: self.end.fetch_add(len, AcqRel), len, long: false };
        let mut at = e.at;
        for p in parts {
            self.file.write_all_at(p, at)?;
            at += p.len() as u64;
        }
        Ok(e)
    }

    /// Something to keep, which can be told from a hole.
    pub(crate) fn put(self: &Arc<Self>, parts: [&[u8]; 2]) -> io::Result<Extent> {
        let mark = (MAGIC ^ (parts[0].len() as u64) << 32 ^ parts[1].len() as u64).to_le_bytes();
        self.write(&[&mark, parts[0], parts[1]])
    }

    pub(crate) fn get(&self, e: &Extent, out: &mut Vec<u8>) -> io::Result<()> {
        out.resize(e.len as usize - 8, 0);
        self.file.read_exact_at(out, e.at + 8)
    }

    /// The beginning of it.
    pub(crate) fn read(&self, e: &Extent, out: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(out, e.at + 8)
    }

    /// What was there is now at `new`, with parts of these lengths. What is saved may still name the old
    /// place, so a note stays there until something newer is saved. The rest of it is free at once.
    pub(crate) fn forward(&self, mut old: Extent, new: &Extent, words: usize) {
        if old.vault.take().is_none() || self.given.load(Acquire) {
            return;
        }
        let note: Vec<u8> = [NOTE, new.at, words as u64, new.len - 8 - words as u64].iter().flat_map(|n| n.to_le_bytes()).collect();
        let (from, to) = (old.at, old.at + old.len);
        let there = from + note.len() as u64;
        if there < to && self.file.write_all_at(&note, from).is_ok() {
            self.free(there, to);
            self.late.lock().unwrap().push((from, there));
        } else {
            self.late.lock().unwrap().push((from, to));
        }
    }

    /// Where a note at this place leads, and the length of the first part there.
    pub(crate) fn follow(self: &Arc<Self>, at: u64) -> Option<(Extent, usize)> {
        let mut note = [0; 32];
        self.file.read_exact_at(&mut note, at).ok()?;
        let [mark, at, words, rows] = [0, 1, 2, 3].map(|k| u64::from_le_bytes(note[k * 8..][..8].try_into().unwrap()));
        let (words, rows) = (usize::try_from(words).ok()?, usize::try_from(rows).ok()?);
        let e = self.find(at, [words, rows]).filter(|_| mark == NOTE)?;
        self.found.lock().unwrap().push((e.at, e.at + e.len));
        Some((e, words))
    }

    /// Everything is read, and what came after the state and was not needed for it can go.
    pub fn read_all(&self) {
        let Some((mut from, to)) = self.after.lock().unwrap().take() else { return };
        let mut found = std::mem::take(&mut *self.found.lock().unwrap());
        found.sort();
        for (a, b) in found {
            if a >= from {
                self.punch(from, a);
                from = b;
            }
        }
        self.punch(from, to);
    }

    /// What `put` put there, if it still is.
    pub(crate) fn find(self: &Arc<Self>, at: u64, parts: [usize; 2]) -> Option<Extent> {
        let mut mark = [0; 8];
        self.file.read_exact_at(&mut mark, at).ok()?;
        let good = u64::from_le_bytes(mark) == MAGIC ^ (parts[0] as u64) << 32 ^ parts[1] as u64;
        good.then(|| Extent { vault: Some(self.clone()), at, len: 8 + (parts[0] + parts[1]) as u64, long: false })
    }

    /// What nobody needs once a state is saved that is made after this.
    pub fn late(&self) -> Vec<(u64, u64)> {
        std::mem::take(&mut *self.late.lock().unwrap())
    }

    /// `save`, and then let go of these. Returns whether there are more by now.
    pub fn save_without(self: &Arc<Self>, state: &[u8], late: Vec<(u64, u64)>) -> io::Result<bool> {
        let saved = self.save(state);
        match saved {
            Ok(()) => late.into_iter().for_each(|(from, to)| self.free(from, to)),
            Err(_) => self.late.lock().unwrap().extend(late),
        }
        saved.map(|()| !self.late.lock().unwrap().is_empty())
    }

    /// The last one stays until this one is complete, no matter when we are killed.
    pub fn save(self: &Arc<Self>, state: &[u8]) -> io::Result<()> {
        if self.given.load(Acquire) {
            return Ok(());
        }
        let mut new = self.write(&[state])?;
        new.vault = None;
        let mut last = self.state.lock().unwrap();
        let count = last.1 + 1;
        let head: Vec<u8> = [count, new.at, new.len, count ^ new.at ^ new.len ^ MAGIC].iter().flat_map(|n| n.to_le_bytes()).collect();
        self.file.write_all_at(&head, count % 2 * 32)?;
        let old = std::mem::replace(&mut *last, (Some((new.at, new.at + new.len)), count)).0;
        drop(last);
        if let Some((from, to)) = old {
            self.free(from, to);
        }
        Ok(())
    }

    fn free(&self, from: u64, to: u64) {
        if self.given.load(Acquire) {
            return;
        }
        let mut hole = self.hole.lock().unwrap();
        if from == hole.1 {
            hole.1 = to;
        } else if to == hole.0 {
            hole.0 = from;
        } else {
            self.punch(hole.0, hole.1);
            *hole = (from, to);
        }
        if hole.1 - hole.0 >= PIECE {
            self.punch(hole.0, hole.1);
            // Its last page may have something else on it, so that stays part of it.
            hole.0 = hole.0.max(hole.1 / PAGE * PAGE);
        }
    }

    /// Whole pages in between are memory no more.
    fn punch(&self, from: u64, to: u64) {
        let (a, b) = (from.next_multiple_of(PAGE), to / PAGE * PAGE);
        #[cfg(target_os = "linux")]
        if a < b {
            // SAFETY: a plain system call on our own file.
            unsafe {
                libc::fallocate(self.file.as_raw_fd(), libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, a as i64, (b - a) as i64);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (a, b, self.file.as_raw_fd());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_goes_in_comes_out() {
        let mut o = Out::default();
        for n in [0, 127, 128, 1 << 40, u64::MAX] {
            o.num(n);
        }
        o.bytes(b"text");
        o.words([1, u64::MAX].into_iter());
        o.maybe(Some(7u64), |o, v| o.num(v));
        o.maybe(None::<u64>, |o, v| o.num(v));
        let mut i = In(&o.0);
        assert_eq!([0; 5].map(|_| i.num().unwrap()), [0, 127, 128, 1 << 40, u64::MAX]);
        assert_eq!(i.text().unwrap(), "text");
        assert_eq!(i.words().unwrap().collect::<Vec<_>>(), [1, u64::MAX]);
        assert_eq!((i.maybe(|i| i.num()), i.maybe(|i| i.num())), (Some(Some(7)), Some(None)));
        assert!(i.num().is_none() && i.bytes().is_none() && In(&[9, 1]).bytes().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_vault_is_as_big_as_what_is_in_it() {
        let v = Vault::new().unwrap();
        let data = vec![7u8; 20_000];
        let mut kept = std::collections::VecDeque::new();
        for i in 0..2000 {
            kept.push_back(v.put([&data, b"rows"]).unwrap());
            if i % 50 == 0 {
                v.save(&data).unwrap();
            }
            if kept.len() > 50 {
                kept.pop_front();
            }
        }
        assert!(v.bytes() < 2 << 20, "{}", v.bytes());
        let mut out = vec![];
        v.get(&kept[0], &mut out).unwrap();
        assert!(out.starts_with(&data) && out.ends_with(b"rows"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_vault_survives_its_owner() {
        let v = Vault::new().unwrap();
        let (a, b) = (v.put([b"old", b"1"]).unwrap(), v.put([b"new", b"2"]).unwrap());
        let (a_at, b_at) = (a.at, b.at);
        v.save(b"first").unwrap();
        v.save(b"second").unwrap();
        // Killed while it writes the next one: that one does not count.
        v.write(&[b"half a th"]).unwrap();
        let file = v.file.try_clone().unwrap();
        v.give_away();
        drop((a, b, v));
        let (v, state) = Vault::open(file.try_clone().unwrap()).unwrap();
        assert_eq!(state, b"second");
        let mut out = vec![];
        v.get(&v.find(a_at, [3, 1]).unwrap(), &mut out).unwrap();
        assert_eq!(out, b"old1");
        assert!(v.find(b_at, [3, 2]).is_none() && v.find(b_at + 1, [3, 1]).is_none());
        v.save(b"third").unwrap();
        assert_eq!(Vault::open(file).unwrap().1, b"third");
    }

    /// A terminal that was written down and read back goes on exactly like the one it was.
    #[test]
    fn a_terminal_comes_back() {
        use crate::{Config, Parser, Scroll, Size, Term};
        let mut seed = 99u64;
        let mut random = move |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        let parts = [
            "text and more text ", "\r\n", "\r\n\r\n\r\n", "\x1b[1;31m", "\x1b[38;2;1;2;3;48;5;99m", "\x1b[4:3;58;2;9;9;9m", "\x1b[m", "漢字", "e\u{301}", "👩‍👩‍👧",
            "\x1b]8;;http://a.b\x1b\\link\x1b]8;;\x1b\\", "\x1b[?1049h", "\x1b[?1049l", "\x1b[3;9r", "\x1b[r", "\x1b[5;5H", "\x1b7", "\x1b8", "\x1b(0qqq", "\x1b(B", "\x1b[2J", "\x1b[3g\x1bH",
            "\x1b]2;title\x1b\\", "\x1b[22t", "\x1b[23t", "\x1b]11;#102030\x1b\\", "\x1b]133;A\x07$ \x1b]133;C\x07", "\x1b]133;D;1\x07", "\x1b[3b", "\x1b[5 q", "\x1b[?2004h\x1b[?1h", "\x1b[>1u",
        ];
        for session in 0..60 {
            let vault = Vault::new().ok();
            let config = || Config { history: 200, ..Config::default() };
            let mut t = Term::new(config(), Size { cols: 20 + random(90), lines: 2 + random(30) }, ());
            if let Some(v) = vault.clone().filter(|_| session % 2 == 0) {
                t.share(v);
            }
            let mut p = Parser::new();
            let mut feed = |ts: &mut [&mut Term<()>], n| {
                for _ in 0..n {
                    let s = if random(40) == 0 { "a long line of plain output\r\n".repeat(random(3000)) } else { parts[random(parts.len())].into() };
                    ts.iter_mut().for_each(|t| p.advance(t, s.as_bytes()));
                }
            };
            feed(&mut [&mut t], 300);
            t.scroll(Scroll::Lines(session));
            let save = |t: &Term<()>, all| {
                let mut o = Out::default();
                t.save(&mut o, all);
                o.0
            };
            if session % 4 > 1 {
                t.pack();
            }
            let bytes = save(&t, session % 3 == 0);
            // As another process gets it: the first one leaves it alone from now on.
            vault.iter().for_each(|v| v.save(&bytes).unwrap());
            let theirs = vault.as_ref().and_then(|v| Vault::open(v.file().try_clone().ok()?)).map(|v| v.0);
            vault.iter().for_each(|v| v.give_away());
            let mut back = Term::load(&mut In(&bytes), config(), (), theirs.filter(|_| session % 2 == 0)).unwrap_or_else(|| panic!("session {session}"));
            assert!(save(&t, true) == save(&back, true), "session {session}");
            feed(&mut [&mut t, &mut back], 100);
            for t in [&mut t, &mut back] {
                t.resize(Size { cols: 50, lines: 12 });
            }
            feed(&mut [&mut t, &mut back], 100);
            let all = |t: &Term<()>| {
                let mut row = vec![];
                (-(t.history() as i32)..t.lines() as i32).map(|l| (t.read(l, &mut row), row.iter().map(|c| (t.char(*c), t.look(*c), t.link(*c).map(str::to_owned))).collect::<Vec<_>>())).collect::<Vec<_>>()
            };
            assert!(all(&t) == all(&back), "session {session}");
            assert_eq!((t.commands(), t.title(), t.modes(), t.cursor().col), (back.commands(), back.title(), back.modes(), back.cursor().col));
            // Cut short anywhere it says no, and does not fall over.
            for n in 0..40 {
                let _ = Term::load(&mut In(&bytes[..bytes.len() * n / 41]), config(), (), None);
            }
            std::mem::forget(back);
        }
    }
}
