//! Lines that scrolled off the screen, written one after another into large blocks.
//!
//! Each line is stored in the narrowest of three widths that holds all of its cells: one byte
//! for plain text in one style, four for palette colors, eight for anything. This is a fixed
//! rule for a whole line and not compression; the point is that writing less memory is faster,
//! and memory is what a flood of output waits for.
//!
//! Compression comes later and elsewhere: a block that is well off the screen is packed by another
//! thread, so a long command costs little memory and its output is not slowed down.
use crate::save::{Extent, In, Out, Vault};
use crate::cell::{CLUSTER, Cell, STYLE, TABLE, Tables, Used};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::mpsc::{Sender, channel};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use zstd::bulk::{Compressor, Decompressor};

/// Words in a block.
const BLOCK: usize = 32 << 10;
/// The newest blocks stay as they are.
const LOOSE: usize = 4;
const SPARE: usize = 2;
/// Blocks that may wait for the thread that packs, which only gets the time that nobody else wants.
/// From here on others help, and past the last one whoever writes a block packs one.
const BEHIND: u64 = 4;
const WAITING: u64 = 32;

/// Bits a four-byte cell keeps: a character below 256, palette colors, six attributes.
const NARROW: u64 = 0xff | 0x3_ffff << 24 | 0x3f << 53;

const BYTES: u64 = 0;
const HALVES: u64 = 1;
const WORDS: u64 = 2;

type Words = Box<[u64]>;

/// What goes to the other thread.
struct Job {
    words: Words,
    used: usize,
    /// See `History::rows`, without the places.
    rows: Box<[u32]>,
    /// Somebody is at it.
    taken: AtomicBool,
    packed: OnceLock<Packed>,
}

#[derive(Clone, Default)]
struct Packed {
    words: Box<[u8]>,
    rows: Box<[u8]>,
}

/// A packed block for good: in memory that is shared, if there is a vault.
enum Kept {
    Here(Packed),
    There { all: Extent, words: usize, vault: Arc<Vault> },
}

impl Kept {
    fn new(p: Packed, vault: &Option<Arc<Vault>>) -> Kept {
        let all = vault.as_ref().and_then(|v| Some((v.put([&p.words, &p.rows]).ok()?, v.clone())));
        match all {
            Some((all, vault)) => Kept::There { all, words: p.words.len(), vault },
            None => Kept::Here(p),
        }
    }
    fn len(&self) -> usize {
        match self {
            Kept::Here(p) => p.words.len() + p.rows.len(),
            Kept::There { all, .. } => all.len as usize,
        }
    }
    /// Calls `f` with the words and the rows.
    fn with(&self, f: impl FnOnce(&[u8], &[u8])) {
        match self {
            Kept::Here(p) => f(&p.words, &p.rows),
            Kept::There { all, words, vault } => {
                let mut b = vec![];
                match vault.get(all, &mut b) {
                    Ok(()) => f(&b[..*words], &b[*words..]),
                    Err(_) => f(&[], &[]),
                }
            }
        }
    }
}

enum Data {
    Loose(Words),
    /// Being packed.
    Waiting(Arc<Job>),
    Packed(Kept),
}

/// A packed block that is being read.
struct Open {
    number: u64,
    words: Words,
    rows: Vec<u64>,
}

struct Block {
    data: Data,
    /// Once it is handed over: its first line, counting from the very first, and how many it has.
    line: u64,
    lines: usize,
    /// May have cells whose look is in `Tables`.
    rare: bool,
    /// The longest line, and whether any goes on in the next.
    widest: usize,
    wraps: bool,
}

#[derive(Default)]
pub struct History {
    /// Another one for each, and when it starts over: so are the numbers of its lines.
    pub id: u64,
    /// Nothing is packed.
    plain: bool,
    /// Where packed blocks go, if not into our own memory.
    vault: Option<Arc<Vault>>,
    /// 0..16 cells, 16..18 width, 18 wrapped, 19.. first word, counting from the very first.
    /// Packed blocks have those of their own lines; this is the rest.
    rows: VecDeque<u64>,
    /// How many that is: lines in packed blocks.
    deep: usize,
    blocks: VecDeque<Block>,
    /// Number of `blocks[0]`.
    first: u64,
    end: u64,
    /// Blocks that were emptied, for reuse: memory that was in use just now is faster.
    spare: Vec<Words>,
    /// Number of the first block that is loose, and of the first that is not packed yet.
    loose: u64,
    waiting: u64,
    /// And of the first that the helpers were not told about.
    helped: u64,
    /// Bytes of those that are.
    packed: usize,
    /// Bytes let go since the system got any back.
    freed: usize,
    /// The computer is short of memory, and when that was last looked at.
    scarce: bool,
    looked: Option<Instant>,
    /// For the block that comes next: see there.
    wraps: bool,
    /// Lines that commands start on, counting from the very first line, and how many are gone.
    starts: VecDeque<(u64, bool)>,
    gone: u64,
    /// The packed block that was read last.
    open: RefCell<Option<Open>>,
}

fn bytes(words: &[u64]) -> &[u8] {
    // SAFETY: the same memory; any bytes will do.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), size_of_val(words)) }
}

thread_local! {
    static PACK: RefCell<Compressor<'static>> = RefCell::new(Compressor::new(1).unwrap_or_default());
    static UNPACK: RefCell<Decompressor<'static>> = RefCell::new(Decompressor::new().unwrap_or_default());
}

fn squeeze(data: &[u8]) -> Box<[u8]> {
    PACK.with_borrow_mut(|c| c.compress(data)).map(Vec::into_boxed_slice).unwrap_or_default()
}

fn pack(job: &Job) -> Packed {
    // Like goes with like: all low bytes of the lengths, then the high ones, then the rest.
    let rows: Vec<u8> = (0..3).flat_map(|i| job.rows.iter().map(move |r| (r >> (i * 8)) as u8)).collect();
    Packed { words: squeeze(bytes(&job.words[..job.used])), rows: squeeze(&rows) }
}

/// What `pack` packed. The places of the lines count from `first`.
fn unpack(packed: &Kept, lines: usize, first: u64, words: &mut [u64], rows: &mut Vec<u64>) {
    packed.with(|w, r| unpack_parts(w, r, lines, first, words, rows));
}

fn unpack_parts(packed_words: &[u8], packed_rows: &[u8], lines: usize, first: u64, words: &mut [u64], rows: &mut Vec<u64>) {
    UNPACK.with_borrow_mut(|d| {
        // SAFETY: as above, and any bytes make a number.
        let out = unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast(), size_of_val(words)) };
        let _ok = d.decompress_to_buffer(packed_words, out);
        debug_assert!(_ok.is_ok());
        let mut planes = vec![0; lines * 3];
        let _ok = d.decompress_to_buffer(packed_rows, &mut planes);
        debug_assert_eq!(_ok.ok(), Some(lines * 3));
        rows.clear();
        let mut place = first;
        rows.extend((0..lines).map(|i| {
            let entry = (0..3).fold(0, |e, k| e | (planes[i + k * lines] as u64) << (k * 8));
            let row = entry | place << 19;
            place += self::words(entry) as u64;
            row
        }));
    })
}

/// What is dropped in the meantime is gone at once, no matter how long the queue is.
type Jobs = Option<Sender<Weak<Job>>>;
/// The thread that packs, for all terminals. One is enough for a program's output, and several that
/// take turns make whoever writes it 10 % slower.
static PACKER: LazyLock<Jobs> = LazyLock::new(|| packers(1, true));
/// More of them, for when it falls behind: resizing moves everything at once, and when all
/// processors are busy, the one above gets next to nothing done.
static HELPERS: LazyLock<Jobs> = LazyLock::new(|| packers(std::thread::available_parallelism().map_or(1, |n| n.get() / 2).clamp(1, 3), false));

/// None if they did not start.
fn packers(n: usize, last: bool) -> Jobs {
    let (to, from) = channel::<Weak<Job>>();
    let from = Arc::new(Mutex::new(from));
    let started = (0..n).filter(|_| {
        let from = from.clone();
        let next = move || from.lock().unwrap_or_else(|e| e.into_inner()).recv();
        let work = move || {
            if last {
                yield_to_others();
            }
            while let Ok(job) = next() {
                if let Some(job) = job.upgrade().filter(|j| !j.taken.swap(true, Relaxed)) {
                    let _ = job.packed.set(pack(&job));
                }
            }
        };
        std::thread::Builder::new().name("history".into()).stack_size(256 << 10).spawn(work).is_ok()
    });
    (started.count() > 0).then_some(to)
}

/// This thread gets out of the way of everything else, like somebody's compiler.
fn yield_to_others() {
    // SAFETY: plain numbers. On Linux, this is about the thread and not the process.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
    }
    #[cfg(target_os = "macos")]
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
}

fn at(row: u64) -> u64 {
    row >> 19
}
fn cells(row: u64) -> usize {
    row as usize & 0xffff
}
fn words(row: u64) -> usize {
    match (cells(row), row >> 16 & 3) {
        (0, _) => 0,
        (n, BYTES) => 1 + n.div_ceil(8),
        (n, HALVES) => n.div_ceil(2),
        (n, _) => n,
    }
}

/// Most that commands may take of a computer that is short of memory: others need it more.
const SCARCE: usize = 32 << 20;

/// Whether less than an eighth of all memory is left, by what Linux says in /proc/meminfo.
fn is_scarce(meminfo: &str) -> bool {
    let of = |name| meminfo.lines().find_map(|l| l.strip_prefix(name)?.split_whitespace().next()?.parse::<u64>().ok());
    matches!((of("MemAvailable:"), of("MemTotal:")), (Some(left), Some(all)) if left < all / 8)
}

/// How much to keep.
#[derive(Clone, Copy, Debug)]
pub struct Keep {
    pub lines: usize,
    /// Commands whose output stays complete, however long it is.
    pub commands: usize,
    /// Most memory for that.
    pub bytes: usize,
}

fn next_id() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Relaxed) + 1
}

impl History {
    pub fn new(keep: Keep) -> History {
        // A number of lines is small enough as it is.
        History { id: next_id(), plain: keep.commands == 0, ..History::default() }
    }

    /// An empty one in its place, for the same lines in another width.
    pub fn anew(&self, keep: Keep) -> History {
        History { vault: self.vault.clone(), ..History::new(keep) }
    }

    /// Put what is packed from now on into `vault`.
    pub fn share(&mut self, vault: Arc<Vault>) {
        self.vault = Some(vault);
    }

    pub fn len(&self) -> usize {
        self.deep + self.rows.len()
    }

    /// Number of the first line in `rows`, counting from the very first.
    fn near(&self) -> u64 {
        self.gone + self.deep as u64
    }

    /// Bytes set aside for lines.
    pub fn bytes(&self) -> usize {
        self.packed + (self.first + self.blocks.len() as u64 - self.waiting) as usize * BLOCK * 8 + self.rows.len() * 8
    }

    /// A command starts on the line that is pushed next. Says if it failed, as far as is known.
    pub fn start(&mut self, failed: bool) {
        let line = self.gone + self.len() as u64;
        match self.starts.back_mut() {
            Some(last) if last.0 == line => last.1 |= failed,
            _ => self.starts.push_back((line, failed)),
        }
    }

    /// Whether a command starts on line `i`, and if so whether it failed.
    pub fn starts_at(&self, i: usize) -> Option<bool> {
        self.starts.binary_search_by_key(&(self.gone + i as u64), |s| s.0).ok().map(|s| self.starts[s].1)
    }

    /// The last command failed.
    pub fn failed(&mut self) {
        if let Some(last) = self.starts.back_mut() {
            last.1 = true;
        }
    }

    /// Whether line `i` is part of the last `n` commands, or of what was there before any.
    pub fn recent(&self, i: usize, n: usize) -> bool {
        n > 0 && self.starts.len().checked_sub(n).is_none_or(|k| self.starts[k].0 <= self.gone + i as u64)
    }

    /// Hand over all but the newest `keep` blocks, and take back those that are done. With 0,
    /// wait for all of them.
    #[cold]
    fn pack_old(&mut self, keep: usize) {
        if self.bytes() > SCARCE && self.looked.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
            self.scarce = std::fs::read_to_string("/proc/meminfo").is_ok_and(|s| is_scarce(&s));
            self.looked = Some(Instant::now());
        }
        while self.loose + (keep as u64) < self.first + self.blocks.len() as u64 {
            // The lines that are neither packed nor in a block before this one.
            let end = (self.loose + 1) * BLOCK as u64;
            let from = self.rows.partition_point(|r| at(*r) < self.loose * BLOCK as u64);
            let to = self.rows.partition_point(|r| at(*r) < end);
            let rows: Box<[u32]> = self.rows.range(from..to).map(|r| *r as u32 & 0x7ffff).collect();
            // Its oldest lines may be gone, and what is left starts later.
            let start = self.rows.get(from).map_or(0, |r| at(*r) as usize % BLOCK);
            let used = start + rows.iter().map(|r| words(*r as u64)).sum::<usize>();
            let near = self.near();
            let b = &mut self.blocks[(self.loose - self.first) as usize];
            (b.line, b.lines) = (near + from as u64, rows.len());
            if let Data::Loose(words) = &mut b.data {
                if start > 0 {
                    words.copy_within(start..used, 0);
                }
                let (taken, packed) = Default::default();
                let job = Arc::new(Job { words: std::mem::take(words), used: used - start, rows, taken, packed });
                if let Some(to) = &*PACKER {
                    let _ = to.send(Arc::downgrade(&job));
                }
                b.data = Data::Waiting(job);
            }
            if start > 0 {
                self.rows.range_mut(from..to).for_each(|r| *r -= (start as u64) << 19);
            }
            self.loose += 1;
        }
        if self.loose - self.waiting >= BEHIND && let Some(to) = &*HELPERS {
            for number in self.helped.max(self.waiting)..self.loose {
                if let Data::Waiting(job) = &self.blocks[(number - self.first) as usize].data {
                    let _ = to.send(Arc::downgrade(job));
                }
            }
            self.helped = self.loose;
        }
        while self.waiting < self.loose {
            if let Data::Waiting(job) = &self.blocks[(self.waiting - self.first) as usize].data
                && job.packed.get().is_none()
                && keep > 0
                && self.loose - self.waiting <= WAITING
                && PACKER.is_some()
            {
                break;
            }
            self.settle();
        }
    }

    /// The oldest block that waits is packed from now on, here if need be.
    fn settle(&mut self) {
        let b = &mut self.blocks[(self.waiting - self.first) as usize];
        if let Data::Waiting(job) = &b.data {
            let job = job.clone();
            if job.packed.get().is_none() && (!job.taken.swap(true, Relaxed) || self.loose - self.waiting > WAITING) {
                // If somebody is at it already, they may not get the time to finish.
                let _ = job.packed.set(pack(&job));
            }
            b.data = Data::Packed(Kept::Here(Packed::default()));
            let packed = match Arc::try_unwrap(job) {
                Ok(mut job) => {
                    if self.spare.len() < SPARE {
                        self.spare.push(job.words);
                    }
                    job.packed.take().unwrap_or_default()
                }
                // The other thread lets go of it just after, or is still at it.
                Err(job) => job.packed.get_or_init(|| pack(&job)).clone(),
            };
            let packed = Kept::new(packed, &self.vault);
            self.packed += packed.len();
            b.data = Data::Packed(packed);
            let end = b.line + b.lines as u64;
            let lines = (end - self.near()) as usize;
            self.rows.drain(..lines);
            self.deep += lines;
        }
        self.waiting += 1;
    }

    /// Move the oldest lines of `old` here as they are, a block at a time, for as long as they fit
    /// into `cols` and do not wrap, and at most `most` of them. Returns how many.
    pub fn adopt(&mut self, old: &mut History, cols: usize, most: usize) -> usize {
        let mut lines = 0;
        // Only whole blocks, and none that is still written to.
        while let Some(b) = old.blocks.front().filter(|b| !b.wraps && b.widest <= cols && old.loose > old.first && b.line == old.gone) {
            let n = b.lines;
            if lines + n > most {
                break;
            }
            if old.waiting == old.first {
                old.settle();
            }
            self.pack_old(0);
            if !self.rows.is_empty() {
                break; // blanks at the start of a block that is not there yet
            }
            self.end = self.end.next_multiple_of(BLOCK as u64);
            let number = self.end / BLOCK as u64;
            if self.blocks.is_empty() {
                (self.first, self.loose, self.waiting) = (number, number, number);
            }
            while let Some((line, failed)) = old.starts.pop_front_if(|l| l.0 < old.gone + n as u64) {
                self.starts.push_back((line - old.gone + self.near(), failed));
            }
            let Some(mut b) = old.blocks.pop_front() else { break };
            if let Data::Packed(p) = &b.data {
                old.packed -= p.len();
                self.packed += p.len();
            }
            b.line = self.near();
            self.blocks.push_back(b);
            self.deep += n;
            self.end += BLOCK as u64;
            self.loose += 1;
            self.waiting += 1;
            lines += n;
            old.gone += n as u64;
            old.deep -= n;
            old.first += 1;
            old.open.take();
            self.open.take();
        }
        lines
    }

    /// Make the last block one that can be written to.
    fn loosen_last(&mut self) {
        let last = self.first + self.blocks.len() as u64;
        if last <= self.loose && let Some(b) = self.blocks.back_mut() {
            let mut words = vec![0; BLOCK].into_boxed_slice();
            match &b.data {
                Data::Loose(w) => words.copy_from_slice(w),
                Data::Waiting(job) => words.copy_from_slice(&job.words),
                Data::Packed(p) => {
                    let mut rows = vec![];
                    unpack(p, b.lines, (last - 1) * BLOCK as u64, &mut words, &mut rows);
                    self.packed -= p.len();
                    let from = b.line.max(self.gone);
                    rows.drain(..((from - b.line) as usize).min(b.lines)).for_each(drop);
                    rows.into_iter().rev().for_each(|r| self.rows.push_front(r));
                    self.deep = (from - self.gone) as usize;
                }
            }
            b.data = Data::Loose(words);
            self.open.take();
        }
        self.loose = self.loose.min(last.saturating_sub(1).max(self.first));
        self.waiting = self.waiting.min(self.loose);
    }

    /// Room for a line of `n` cells, described by `entry`. `all` has the bits of all of them.
    #[inline]
    fn place(&mut self, entry: u64, n: usize, all: u64) -> Option<&mut [u64]> {
        let size = words(entry);
        if self.end as usize % BLOCK + size > BLOCK {
            self.end = self.end.next_multiple_of(BLOCK as u64);
        }
        self.rows.push_back(entry | self.end << 19);
        if size == 0 {
            // Nothing but blanks, which may still go on in the next line.
            let block = (self.end / BLOCK as u64 - self.first) as usize;
            match self.blocks.get_mut(block) {
                Some(b) => b.wraps |= entry >> 18 & 1 != 0,
                None => self.wraps |= entry >> 18 & 1 != 0,
            }
            return None;
        }
        let block = (self.end / BLOCK as u64 - self.first) as usize;
        if block == self.blocks.len() {
            let words = self.spare.pop().unwrap_or_else(|| vec![0; BLOCK].into_boxed_slice());
            self.blocks.push_back(Block { data: Data::Loose(words), line: 0, lines: 0, rare: false, widest: 0, wraps: std::mem::take(&mut self.wraps) });
            if self.blocks.len() > LOOSE && !self.plain {
                self.pack_old(LOOSE);
            }
        }
        let b = &mut self.blocks[block];
        b.rare |= all & (TABLE | CLUSTER) != 0;
        b.wraps |= entry >> 18 & 1 != 0;
        b.widest = b.widest.max(n);
        let Data::Loose(words) = &mut b.data else { unreachable!("the last block is loose") };
        let out = &mut words[self.end as usize % BLOCK..][..size];
        self.end += size as u64;
        Some(out)
    }

    /// Move the oldest line of `old` here as it is, if it fits into `cols` and does not go on.
    pub fn carry(&mut self, old: &mut History, cols: usize) -> bool {
        if old.len() == 0 {
            return false;
        }
        let start = old.starts_at(0);
        let carried = old.with(0, |row, rare, data| {
            if row >> 18 & 1 != 0 || cells(row) > cols {
                return false;
            }
            if let Some(failed) = start {
                self.start(failed);
            }
            if let Some(out) = self.place(row & 0x7ffff, cells(row), if rare { TABLE } else { 0 }) {
                out.copy_from_slice(data);
            }
            true
        });
        if carried {
            old.pop_oldest();
        }
        carried
    }

    pub fn push(&mut self, mut row: &[Cell], wrapped: bool) {
        while let [rest @ .., Cell(0)] = row {
            row = rest;
        }
        let n = row.len();
        debug_assert!(n <= BLOCK);
        let style = row.first().map_or(0, |c| c.0 & STYLE);
        // Cells differ early if at all, so look at a few before looking at all.
        let differ = |r: &[Cell]| r.iter().fold(0, |d, c| d | (c.0 ^ style)) & !0xff != 0;
        let (kind, all) = if !differ(&row[..n.min(16)]) && !differ(row) {
            (BYTES, style)
        } else {
            let all = row.iter().fold(0, |all, c| all | c.0);
            (if all & !NARROW == 0 { HALVES } else { WORDS }, all)
        };
        let entry = n as u64 | kind << 16 | (wrapped as u64) << 18;
        let Some(out) = self.place(entry, n, all) else { return };
        let last = out.len() - 1;
        match kind {
            BYTES => {
                out[0] = style;
                let (chunks, rest) = row.as_chunks::<8>();
                for (w, c) in out[1..].iter_mut().zip(chunks) {
                    *w = u64::from_le_bytes(c.map(|c| c.0 as u8));
                }
                if !rest.is_empty() {
                    out[last] = rest.iter().rev().fold(0, |w, c| w << 8 | c.0 & 0xff);
                }
            }
            HALVES => {
                let half = |c: Cell| c.0 & 0xff | (c.0 >> 24 & 0x3_ffff) << 8 | (c.0 >> 53 & 0x3f) << 26;
                let (pairs, rest) = row.as_chunks::<2>();
                for (w, c) in out.iter_mut().zip(pairs) {
                    *w = half(c[0]) | half(c[1]) << 32;
                }
                if let [c] = rest {
                    out[last] = half(*c);
                }
            }
            _ => out.iter_mut().zip(row).for_each(|(w, c)| *w = c.0),
        }
    }

    /// The block that line `i` is in, if that is packed.
    fn packed_at(&self, i: usize) -> Option<usize> {
        if i >= self.deep {
            return None;
        }
        let line = self.gone + i as u64;
        let (mut from, mut to) = (0, (self.waiting - self.first) as usize);
        while to - from > 1 {
            let middle = (from + to) / 2;
            if self.blocks[middle].line <= line { from = middle } else { to = middle }
        }
        Some(from)
    }

    /// Line `i`, whether its block has rare cells, and its words.
    fn with<T>(&self, i: usize, f: impl FnOnce(u64, bool, &[u64]) -> T) -> T {
        let Some(block) = self.packed_at(i) else {
            let row = self.rows[i - self.deep];
            if words(row) == 0 {
                return f(row, false, &[]);
            }
            let b = &self.blocks[(at(row) / BLOCK as u64 - self.first) as usize];
            let all: &[u64] = match &b.data {
                Data::Loose(w) => w,
                Data::Waiting(job) => &job.words,
                Data::Packed(_) => unreachable!("its lines are not in `rows`"),
            };
            return f(row, b.rare, &all[at(row) as usize % BLOCK..][..words(row)]);
        };
        let (b, number) = (&self.blocks[block], self.first + block as u64);
        let mut open = self.open.borrow_mut();
        let open = open.get_or_insert_with(|| Open { number: u64::MAX, words: vec![0; BLOCK].into_boxed_slice(), rows: vec![] });
        if open.number != number && let Data::Packed(p) = &b.data {
            unpack(p, b.lines, number * BLOCK as u64, &mut open.words, &mut open.rows);
            open.number = number;
        }
        let row = open.rows[(self.gone + i as u64 - b.line) as usize];
        f(row, b.rare, if words(row) == 0 { &[] } else { &open.words[at(row) as usize % BLOCK..][..words(row)] })
    }

    fn decode(row: u64, data: &[u64], out: &mut Vec<Cell>) -> bool {
        out.clear();
        match row >> 16 & 3 {
            _ if data.is_empty() => {}
            BYTES => out.extend((0..cells(row)).map(|i| Cell(data[0] | data[1 + i / 8] >> (i % 8 * 8) & 0xff))),
            HALVES => out.extend((0..cells(row)).map(|i| {
                let h = data[i / 2] >> (i % 2 * 32) & 0xffff_ffff;
                Cell(h & 0xff | (h >> 8 & 0x3_ffff) << 24 | (h >> 26) << 53)
            })),
            _ => out.extend(data.iter().map(|w| Cell(*w))),
        }
        row >> 18 & 1 != 0
    }

    /// Line `i`, counting from the oldest, without the blanks at its end. Says if it wrapped.
    pub fn get(&self, i: usize, out: &mut Vec<Cell>) -> bool {
        self.with(i, |row, _, data| Self::decode(row, data, out))
    }

    /// Number of the oldest line, counting from the very first.
    pub fn first(&self) -> u64 {
        self.gone
    }

    /// Lines that commands start on, in such numbers, and whether those failed.
    pub fn commands(&self) -> impl Iterator<Item = (u64, bool)> {
        self.starts.iter().copied()
    }

    /// Adds the ASCII of line `i` to `out`, and something else for every other character.
    pub fn text(&self, i: usize, tables: &Tables, out: &mut Vec<u8>) -> bool {
        self.with(i, |row, _, data| {
            match row >> 16 & 3 {
                _ if data.is_empty() => {}
                BYTES => out.extend(bytes(&data[1..])[..cells(row)].iter().map(|b| b ^ 0x20)),
                HALVES => out.extend((0..cells(row)).map(|i| (data[i / 2] >> (i % 2 * 32)) as u8 ^ 0x20)),
                _ => out.extend(data.iter().map(|w| tables.ascii(Cell(*w)))),
            }
            row >> 18 & 1 != 0
        })
    }

    pub fn wrapped(&self, i: usize) -> bool {
        self.with(i, |row, _, _| row >> 18 & 1 != 0)
    }

    #[inline]
    pub fn pop_oldest(&mut self) {
        if self.deep > 0 {
            self.deep -= 1;
            self.gone += 1;
        } else if self.rows.pop_front().is_some() {
            self.gone += 1;
        }
        if self.starts.front().is_some_and(|l| l.0 < self.gone) {
            self.starts.pop_front();
        }
        // The number of the block that the oldest line is in now.
        let done = match self.deep > 0 {
            true => self.blocks.front().is_some_and(|b| b.line + b.lines as u64 <= self.gone),
            false => self.rows.front().map_or(self.end, |r| at(*r)) / BLOCK as u64 > self.first,
        };
        if done {
            self.drop_blocks();
        }
    }

    #[cold]
    fn drop_blocks(&mut self) {
        let keep = match self.packed_at(0) {
            Some(block) => self.first + block as u64,
            None => self.rows.front().map_or(self.end, |r| at(*r)) / BLOCK as u64,
        };
        while self.first < keep && !self.blocks.is_empty() {
            match self.blocks.pop_front().map(|b| b.data) {
                Some(Data::Loose(w)) if self.spare.len() < SPARE => self.spare.push(w),
                Some(Data::Packed(p)) => {
                    self.packed -= p.len();
                    self.freed += p.len();
                }
                _ => {}
            }
            self.first += 1;
            self.loose = self.loose.max(self.first);
            self.waiting = self.waiting.max(self.first);
        }
        self.give_back(16 << 20);
    }

    #[cold]
    #[inline(never)]
    fn too_much(&self, keep: Keep) -> bool {
        self.bytes() > if self.scarce { keep.bytes.min(SCARCE) } else { keep.bytes }
    }

    /// Forget the oldest lines past `keep.lines`, but not of the last commands, unless all of it
    /// gets too big.
    #[inline]
    pub fn trim(&mut self, keep: Keep) {
        while self.len() > keep.lines && (!self.recent(0, keep.commands) || self.too_much(keep)) {
            self.pop_oldest();
        }
    }

    pub fn pop_newest(&mut self, out: &mut Vec<Cell>) -> Option<bool> {
        if self.rows.is_empty() {
            // Nothing is left of the blocks that are not packed. Have the lines of the last one that is.
            while self.blocks.back().is_some_and(|b| !matches!(b.data, Data::Packed(_))) {
                self.blocks.pop_back();
            }
            self.loosen_last();
        }
        let wrapped = self.len().checked_sub(1).map(|last| self.get(last, out))?;
        let row = self.rows.pop_back()?;
        if self.starts.back().is_some_and(|l| l.0 == self.gone + self.len() as u64) {
            self.starts.pop_back();
        }
        self.end = at(row);
        while self.blocks.len() > (self.end / BLOCK as u64 - self.first) as usize + 1 {
            if let Some(Block { data: Data::Packed(p), .. }) = self.blocks.pop_back() {
                self.packed -= p.len();
            }
        }
        if self.first + self.blocks.len() as u64 <= self.loose {
            self.loosen_last();
        }
        Some(wrapped)
    }

    /// Memory that was let go is the system's again, if it is more than `least`. Otherwise the
    /// allocator holds on to it.
    pub fn give_back(&mut self, least: usize) {
        if self.freed > least {
            self.freed = 0;
            // SAFETY: always is.
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            unsafe {
                libc::malloc_trim(0);
            }
        }
    }

    pub fn clear(&mut self) {
        let freed = self.packed;
        *self = History { id: next_id(), plain: self.plain, vault: self.vault.take(), ..History::default() };
        self.freed = freed;
        self.give_back(1 << 20);
    }

    /// All blocks are packed, also the one that is written to.
    pub fn pack(&mut self) {
        if !self.plain {
            self.pack_old(0);
            // What comes next goes into a block of its own.
            if self.loose == self.first + self.blocks.len() as u64 {
                self.end = self.end.max(self.loose * BLOCK as u64);
            }
            // Nothing is being written just now.
            self.spare.clear();
            self.open.take();
        }
    }

    /// Write it down. Packed blocks that are in a vault are only mentioned, unless `all` is to go along.
    pub fn save(&self, o: &mut Out, all: bool) {
        for n in [self.gone, self.deep as u64, self.first, self.end, self.loose, self.waiting] {
            o.num(n);
        }
        o.flag(self.plain);
        o.flag(self.wraps);
        o.num(self.starts.len());
        for (line, failed) in &self.starts {
            o.num(*line);
            o.flag(*failed);
        }
        o.words(self.rows.iter().copied());
        o.num(self.blocks.len());
        for (i, b) in self.blocks.iter().enumerate() {
            for n in [b.line, b.lines as u64, b.widest as u64, b.rare as u64 | (b.wraps as u64) << 1] {
                o.num(n);
            }
            match &b.data {
                Data::Loose(w) => {
                    o.num(0u64);
                    let used = (self.end - (self.first + i as u64) * BLOCK as u64).min(BLOCK as u64);
                    o.bytes(bytes(&w[..used as usize]));
                }
                Data::Waiting(job) => {
                    o.num(1u64);
                    o.bytes(bytes(&job.words[..job.used]));
                    o.words(job.rows.iter().map(|r| *r as u64));
                }
                Data::Packed(Kept::There { all: e, words, .. }) if !all => {
                    o.num(2u64);
                    o.num(e.at);
                    o.num(*words);
                    o.num(e.len as usize - 8 - words);
                }
                Data::Packed(p) => {
                    o.num(3u64);
                    p.with(|w, r| {
                        o.bytes(w);
                        o.bytes(r);
                    });
                }
            }
        }
    }

    /// What was written down. Packed blocks that are gone by now take all before them along: those
    /// were the oldest.
    pub fn load(i: &mut In, keep: Keep, vault: Option<Arc<Vault>>) -> Option<History> {
        let mut h = History::new(keep);
        h.vault = vault;
        h.gone = i.num()?;
        h.deep = i.size()?;
        (h.first, h.end, h.loose, h.waiting) = (i.num()?, i.num()?, i.num()?, i.num()?);
        h.helped = h.waiting;
        let plain = i.flag()?;
        h.wraps = i.flag()?;
        for _ in 0..i.num()? {
            h.starts.push_back((i.num()?, i.flag()?));
        }
        h.rows = i.words()?.collect();
        let whole = |b: &[u8]| {
            let mut w = vec![0u64; BLOCK].into_boxed_slice();
            b.as_chunks::<8>().0.iter().zip(&mut w).for_each(|(b, w)| *w = u64::from_ne_bytes(*b));
            w
        };
        let mut lost = None;
        for n in 0..i.num()? {
            let (line, lines, widest, flags) = (i.num()?, i.size()?, i.size()?, i.num()?);
            let data = match i.num()? {
                0 => Data::Loose(whole(i.bytes()?)),
                1 => {
                    let b = i.bytes()?;
                    let rows: Box<[u32]> = i.words()?.map(|r| r as u32).collect();
                    let job = Arc::new(Job { words: whole(b), used: b.len() / 8, rows, taken: Default::default(), packed: Default::default() });
                    if let Some(to) = &*PACKER {
                        let _ = to.send(Arc::downgrade(&job));
                    }
                    Data::Waiting(job)
                }
                2 => {
                    let (at, words, rows) = (i.num()?, i.size()?, i.size()?);
                    let vault = h.vault.clone()?;
                    Data::Packed(match vault.find(at, [words, rows]) {
                        Some(all) => Kept::There { all, words, vault },
                        None => {
                            lost = Some(n);
                            Kept::Here(Packed::default())
                        }
                    })
                }
                3 => Data::Packed(Kept::new(Packed { words: i.bytes()?.into(), rows: i.bytes()?.into() }, &h.vault)),
                _ => return None,
            };
            if let Data::Packed(p) = &data {
                h.packed += p.len();
            }
            h.blocks.push_back(Block { data, line, lines, rare: flags & 1 != 0, widest, wraps: flags & 2 != 0 });
        }
        // What the rest relies on.
        let blocks = h.first + h.blocks.len() as u64;
        let sound = h.first <= h.waiting && h.waiting <= h.loose && h.loose <= blocks && h.end <= blocks * BLOCK as u64 + BLOCK as u64;
        let placed = h.rows.iter().all(|r| words(*r) == 0 || (h.waiting..blocks).contains(&(at(*r) / BLOCK as u64)));
        let kinds = h.blocks.iter().enumerate().all(|(n, b)| matches!(b.data, Data::Packed(_)) == (h.first + (n as u64) < h.waiting));
        if !sound || !placed || !kinds {
            return None;
        }
        if let Some(n) = lost {
            let b = &h.blocks[n as usize];
            for _ in h.gone..(b.line + b.lines as u64).min(h.near()) {
                h.pop_oldest();
            }
        }
        if plain != h.plain && !h.plain {
            h.pack_old(LOOSE);
        }
        Some(h)
    }

    pub(crate) fn mark(&self, used: &mut Used) {
        let (mut i, lines) = (0, self.len());
        while i < lines {
            if let Some(block) = self.packed_at(i)
                && let b = &self.blocks[block]
                && !b.rare
            {
                i = (b.line + b.lines as u64 - self.gone) as usize;
                continue;
            }
            self.with(i, |row, rare, data| match row >> 16 & 3 {
                _ if !rare => {}
                BYTES => data.iter().take(1).for_each(|w| used.see(Cell(*w))),
                HALVES => {}
                _ => data.iter().for_each(|w| used.see(Cell(*w))),
            });
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell::{Color, Style};

    #[test]
    fn every_width_comes_back_the_same() {
        let mut t = Tables::default();
        let mut pens = vec![0];
        for (fg, bg, attrs) in [
            (Color::Named(3), Color::Default, 0x3f),
            (Color::Indexed(255), Color::Indexed(254), 0x15),
            (Color::Rgb(1, 2, 3), Color::Default, 0x1ff),
            (Color::Rgb(1, 2, 3), Color::Rgb(255, 254, 253), 1),
        ] {
            pens.push(t.encode(&Style { fg, bg, attrs, ..Default::default() }));
        }
        let mut h = History::default();
        let (mut all, mut out) = (VecDeque::new(), vec![]);
        for i in 0..60_000usize {
            let row: Vec<Cell> = (0..i * 7 % 131)
                .map(|c| {
                    let text = if i % 11 == 0 && c == 40 { '漢' } else { (33 + (i + c) as u8 % 90) as char };
                    let pen = if i % 3 == 0 { 0 } else { c / (1 + i % 50) };
                    Cell::new(text, pens[(i + pen) % pens.len()])
                })
                .collect();
            h.push(&row, i % 5 == 0);
            all.push_back((row, i % 5 == 0));
            if all.len() > 5000 {
                (h.pop_oldest(), all.pop_front());
            }
            if i % 1000 == 7 {
                for _ in 0..i % 77 {
                    assert_eq!(h.pop_newest(&mut out), all.back().map(|r| r.1));
                    assert_eq!(Some(&out), all.pop_back().as_ref().map(|r| &r.0));
                }
            }
        }
        assert_eq!(h.len(), all.len());
        for (i, (row, wrapped)) in all.iter().enumerate() {
            assert_eq!((h.get(i, &mut out), &out), (*wrapped, row), "{i}");
        }
        assert!(h.bytes() < 4 << 20, "{}", h.bytes());
        h.trim(Keep { lines: 0, commands: 0, bytes: 0 });
        assert!(h.bytes() < 1 << 20);
    }

    #[test]
    fn long_output_is_packed_and_reads_the_same() {
        let line = |i: usize| -> Vec<Cell> {
            format!("{i} compiling something or other, warning {}", i % 97).chars().enumerate().map(|(c, t)| Cell::new(t, ((c / 9 + i) as u64 % 7) << 24)).collect()
        };
        let (mut h, mut out) = (History::default(), vec![]);
        for i in 0..200_000 {
            h.push(&line(i), i % 3 == 0);
        }
        // The other thread may still be at it.
        while h.waiting < h.loose {
            std::thread::yield_now();
            h.pack_old(LOOSE);
        }
        let loose = h.blocks.len() * BLOCK * 8;
        assert!(h.bytes() - h.len() * 8 < loose / 3, "{} of {loose}", h.bytes());
        for i in (0..200_000).step_by(37).chain((0..200_000).rev().step_by(4001)) {
            assert_eq!((h.get(i, &mut out), &out), (i % 3 == 0, &line(i)), "{i}");
        }
        // Back into what is packed, and on from there.
        for i in (50_000..200_000).rev() {
            assert_eq!((h.pop_newest(&mut out), &out), (Some(i % 3 == 0), &line(i)));
        }
        (50_000..90_000).for_each(|i| h.push(&line(i), false));
        for i in (0..90_000).step_by(11) {
            h.get(i, &mut out);
            assert_eq!(out, line(i), "{i}");
        }
        (0..90_000).for_each(|_| h.pop_oldest());
        assert_eq!((h.len(), h.packed), (0, 0));
    }

    #[test]
    fn others_need_the_memory_more() {
        assert!(!is_scarce("MemTotal: 800 kB\nMemFree: 1 kB\nMemAvailable: 100 kB\n"));
        assert!(is_scarce("MemTotal: 800 kB\nMemFree: 1 kB\nMemAvailable: 99 kB\n"));
        assert!(!is_scarce("something else"));
        let keep = Keep { lines: 100, commands: 2, bytes: 1 << 30 };
        let (mut h, mut n) = (History::new(keep), 1u64);
        // Nothing that packs well.
        while h.bytes() < 40 << 20 {
            let row: Vec<Cell> = (0..100)
                .map(|_| {
                    n = n.wrapping_mul(6364136223846793005).wrapping_add(1);
                    Cell::new((33 + (n >> 40) as u8 % 90) as char, 0)
                })
                .collect();
            h.push(&row, false);
        }
        (h.scarce, h.looked) = (false, Some(Instant::now()));
        h.trim(keep);
        assert!(h.bytes() >= 40 << 20);
        h.scarce = true;
        h.trim(keep);
        assert!(h.bytes() <= SCARCE && h.len() > 10_000, "{} {}", h.bytes(), h.len());
    }

    #[test]
    fn a_number_of_lines_is_not_packed() {
        let text = [Cell::new('x', 0); 90];
        for (commands, packs) in [(0, false), (1, true)] {
            let mut h = History::new(Keep { lines: 50_000, commands, bytes: 1 << 30 });
            for cleared in [false, true] {
                (0..50_000).for_each(|_| h.push(&text, false));
                assert_eq!(h.loose > h.first, packs, "{commands} {cleared}");
                h.clear();
            }
        }
    }

    #[test]
    fn the_last_commands_stay_complete() {
        let text = [Cell::new('x', 0); 20];
        let keep = Keep { lines: 100, commands: 2, bytes: 1 << 20 };
        let mut h = History::default();
        let run = |h: &mut History, n: usize| {
            h.start(false);
            (0..n).for_each(|_| (h.push(&text, false), h.trim(keep)).1);
        };
        run(&mut h, 5000);
        assert_eq!(h.len(), 5000);
        run(&mut h, 10);
        assert_eq!(h.len(), 5010);
        run(&mut h, 10); // the long one is now the third from last
        assert_eq!(h.len(), 100);
        run(&mut h, 2_000_000); // too much even so
        assert!(h.len() > 20_000 && h.bytes() <= keep.bytes, "{} {}", h.len(), h.bytes());
    }

    /// Everything that can be done to a history, in any order, next to a list that is easy to get right.
    #[test]
    fn whatever_is_done_the_lines_stay_the_same() {
        check(None);
        check(Vault::new().ok());
    }

    fn check(vault: Option<Arc<Vault>>) {
        let mut seed = 7u64;
        let mut random = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 20) as usize % n
        };
        let (mut h, mut all, mut out) = (History { vault: vault.clone(), ..History::default() }, VecDeque::<(Vec<Cell>, bool, Option<bool>)>::new(), vec![]);
        for step in 0..3000 {
            match random(13) {
                0..6 => {
                    let (n, longest, blank) = (random(3000), 1 + random(300), 1 + random(4));
                    for i in 0..n {
                        let len = if random(blank) > 0 { 0 } else { random(longest) };
                        let color = [0, 5 << 24, 300 << 24][random(3)];
                        let mut row: Vec<Cell> = (0..len).map(|c| Cell::new((b'a' + (c * i % 26) as u8) as char, color * (c as u64 % 2))).collect();
                        row.extend((len > 0).then(|| Cell::new('.', 0)));
                        let (wrapped, start) = (random(9) == 0, (random(500) == 0).then(|| random(2) == 0));
                        if let Some(failed) = start {
                            h.start(failed);
                        }
                        h.push(&row, wrapped);
                        all.push_back((row, wrapped, start));
                    }
                }
                6 | 7 => (0..random(6000)).for_each(|_| (h.pop_oldest(), all.pop_front()).0),
                8 => {
                    for _ in 0..random(5000) {
                        let want = all.pop_back();
                        assert_eq!(h.pop_newest(&mut out), want.as_ref().map(|w| w.1), "step {step}");
                        assert!(want.is_none_or(|w| w.0 == out), "step {step}");
                    }
                }
                9 => h.pack_old(1 + random(3)),
                12 => {
                    // Another process goes on with it, or nobody does and it was only written down.
                    let (mut o, all) = (Out::default(), random(2) == 0);
                    if random(2) == 0 {
                        h.pack();
                    }
                    h.save(&mut o, all);
                    let keep = Keep { lines: usize::MAX, commands: 1, bytes: usize::MAX };
                    let new = History::load(&mut In(&o.0), keep, vault.clone());
                    std::mem::forget(std::mem::replace(&mut h, new.unwrap_or_else(|| panic!("step {step}"))));
                }
                10 if random(4) == 0 => {
                    // As resizing does.
                    let (mut old, cols) = (std::mem::replace(&mut h, History { vault: vault.clone(), ..History::default() }), 1 + random(300));
                    while old.len() > 0 {
                        h.adopt(&mut old, cols, 1 + random(20_000));
                        if old.len() > 0 && !h.carry(&mut old, cols) {
                            let start = old.starts_at(0);
                            let wrapped = old.get(0, &mut out);
                            old.pop_oldest();
                            if let Some(failed) = start {
                                h.start(failed);
                            }
                            h.push(&out, wrapped);
                        }
                    }
                }
                _ => {}
            }
            assert_eq!(h.len(), all.len(), "step {step}");
            for _ in 0..20.min(all.len()) {
                let i = random(all.len());
                assert_eq!((h.get(i, &mut out), h.wrapped(i), h.starts_at(i)), (all[i].1, all[i].1, all[i].2), "step {step}, line {i}");
                assert_eq!(out, all[i].0, "step {step}, line {i}");
            }
        }
        let packed: usize = h.blocks.iter().map(|b| if let Data::Packed(p) = &b.data { p.len() } else { 0 }).sum();
        assert_eq!(packed, h.packed);
    }
}
