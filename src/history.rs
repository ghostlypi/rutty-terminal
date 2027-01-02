//! Lines that scrolled off the screen, written one after another into large blocks.
//!
//! Each line is stored in the narrowest of three widths that holds all of its cells: one byte
//! for plain text in one style, four for palette colors, eight for anything. This is a fixed
//! rule for a whole line and not compression; the point is that writing less memory is faster,
//! and memory is what a flood of output waits for.
//!
//! Compression comes later and elsewhere: a block that is well off the screen waits until a processor
//! has nothing else to do, so a long command costs little memory and its output is not slowed down. Only
//! when too much waits it is urgent, and nothing that would fit once packed is ever let go.
use crate::save::{Extent, In, Out, Vault};
use crate::cell::{CLUSTER, Cell, STYLE, TABLE, Tables, Used};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::mpsc::{Sender, channel};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use zstd::bulk::{Compressor, Decompressor};

/// Words in a block.
const BLOCK: usize = 32 << 10;
/// The newest blocks stay as they are.
const LOOSE: usize = 4;
const SPARE: usize = 2;
/// Bytes of one.
const SIZE: usize = BLOCK * 8;
/// Output that fills blocks faster than this is a flood, and nothing is packed next to it.
const QUIET: Duration = Duration::from_millis(50);

/// Bits a four-byte cell keeps: a character below 256, palette colors, six attributes.
const NARROW: u64 = 0xff | 0x3_ffff << 24 | 0x3f << 53;

const BYTES: u64 = 0;
const HALVES: u64 = 1;
const WORDS: u64 = 2;

type Words = Box<[u64]>;

/// What goes to the other thread.
struct Job {
    words: Raw,
    used: usize,
    /// See `History::rows`, without the places.
    rows: Box<[u32]>,
    /// Somebody is at it.
    taken: AtomicBool,
    packed: OnceLock<Packed>,
    /// The words and the rows are in the vault too by now.
    stored: OnceLock<Extent>,
}

enum Raw {
    Here(Words),
    There(Extent, Arc<Vault>),
}

/// Bytes of all jobs of this process.
static ALL: AtomicUsize = AtomicUsize::new(0);

/// And of everything else in all histories of this process. Always up to date: several panes fill up
/// much faster than anybody asks each of them.
static FIRM: AtomicUsize = AtomicUsize::new(0);

/// What a history has in `FIRM`.
#[derive(Default)]
struct Told(usize);

impl Told {
    fn tell(&mut self, bytes: usize) {
        FIRM.fetch_add(bytes, Relaxed);
        FIRM.fetch_sub(std::mem::replace(&mut self.0, bytes), Relaxed);
    }
}

impl Drop for Told {
    fn drop(&mut self) {
        FIRM.fetch_sub(self.0, Relaxed);
    }
}

/// The most that `ALL` was since the system got memory back.
static HIGH: AtomicUsize = AtomicUsize::new(0);
/// What is packed grows while what waits shrinks. If it shrinks by this much, the system gets that at once.
const EBB: usize = 16 << 20;

/// What all histories of this process take right now.
pub fn in_use() -> usize {
    ALL.load(Relaxed) + FIRM.load(Relaxed)
}

impl Drop for Job {
    fn drop(&mut self) {
        ALL.fetch_sub(SIZE, Relaxed);
    }
}

impl Job {
    fn new(words: Raw, used: usize, rows: Box<[u32]>) -> Arc<Job> {
        ALL.fetch_add(SIZE, Relaxed);
        let job = Arc::new(Job { words, used, rows, taken: AtomicBool::default(), packed: OnceLock::new(), stored: OnceLock::new() });
        if let Some(to) = &*PACKER {
            let _ = to.send(Arc::downgrade(&job));
        }
        job
    }

    /// Calls `f` with the words.
    fn with<T>(&self, f: impl FnOnce(&[u64]) -> T) -> T {
        match &self.words {
            Raw::Here(w) => f(&w[..self.used]),
            Raw::There(e, vault) => {
                let mut w = vec![0; self.used];
                let _ok = vault.read(e, bytes_mut(&mut w));
                debug_assert!(_ok.is_ok());
                f(&w)
            }
        }
    }

    /// From then on it need not be written down again. Takes a while, unlike `History::tidy`.
    pub fn store(&self, vault: &Arc<Vault>) {
        if let Raw::Here(w) = &self.words
            && self.packed.get().is_none()
            && self.stored.get().is_none()
            && let Ok(e) = vault.put([bytes(&w[..self.used]), &self.rows.iter().flat_map(|r| r.to_le_bytes()).collect::<Vec<_>>()])
        {
            let _ = self.stored.set(e.for_long());
        }
    }
}

/// A block that is not packed and not in the vault either.
pub struct Unsaved(Arc<Job>);

impl Unsaved {
    pub fn store(self, vault: &Arc<Vault>) {
        self.0.store(vault);
    }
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

impl Default for Open {
    fn default() -> Open {
        Open { number: u64::MAX, words: vec![0; BLOCK].into_boxed_slice(), rows: vec![] }
    }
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
    /// Most memory, and how much there may be in all of this process before what waits is urgent.
    most: usize,
    lax: usize,
    told: Told,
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

fn bytes_mut(words: &mut [u64]) -> &mut [u8] {
    // SAFETY: as above.
    unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast(), size_of_val(words)) }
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
    Packed { words: job.with(|w| squeeze(bytes(w))), rows: squeeze(&rows) }
}

/// What `pack` packed. The places of the lines count from `first`.
fn unpack(packed: &Kept, lines: usize, first: u64, words: &mut [u64], rows: &mut Vec<u64>) {
    packed.with(|w, r| unpack_parts(w, r, lines, first, words, rows));
}

fn unpack_parts(packed_words: &[u8], packed_rows: &[u8], lines: usize, first: u64, words: &mut [u64], rows: &mut Vec<u64>) {
    UNPACK.with_borrow_mut(|d| {
        let _ok = d.decompress_to_buffer(packed_words, bytes_mut(words));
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
/// The thread that packs, for all terminals. It only gets the time that nobody else wants.
static PACKER: LazyLock<Jobs> = LazyLock::new(|| packers(1, true));
/// More of them, for when it is urgent: when all processors are busy, the one above gets nothing done.
static HELPERS: LazyLock<Jobs> = LazyLock::new(|| packers(std::thread::available_parallelism().map_or(1, |n| n.get() / 2).clamp(1, 3), false));

/// When the last block was filled, in milliseconds since something or other.
static FILLED: AtomicU64 = AtomicU64::new(0);

fn clock() -> u64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_millis() as u64 + 1000
}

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
                while last && let Some(wait) = (FILLED.load(Relaxed) + QUIET.as_millis() as u64).checked_sub(clock()).filter(|w| *w > 0) {
                    std::thread::sleep(Duration::from_millis(wait));
                }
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
        let none: libc::sched_param = std::mem::zeroed();
        libc::sched_setscheduler(0, libc::SCHED_IDLE, &none);
    }
    #[cfg(target_os = "macos")]
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0);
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

/// What may wait of so many bytes: the rest is for what is packed, and for what that takes until it is
/// taken back.
pub fn lax(most: usize) -> usize {
    most / 8 * 5
}

fn next_id() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Relaxed) + 1
}

impl History {
    pub fn new(keep: Keep) -> History {
        // A number of lines is small enough as it is.
        History { id: next_id(), plain: keep.commands == 0, most: keep.bytes, lax: lax(keep.bytes), ..History::default() }
    }

    /// An empty one in its place, for the same lines in another width.
    pub fn anew(&self, keep: Keep) -> History {
        History { vault: self.vault.clone(), lax: self.lax, scarce: self.scarce, looked: self.looked, ..History::new(keep) }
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
        self.packed + (self.first + self.blocks.len() as u64 - self.waiting) as usize * SIZE + self.rows.len() * 8
    }

    /// The same without those that wait, which will be much smaller.
    pub fn firm(&self) -> usize {
        self.bytes() - self.waits()
    }

    fn tell(&mut self) {
        // What waits has the lengths of its lines once more.
        let bytes = self.firm() + self.rows.len() * 4;
        self.told.tell(bytes);
    }
    fn waits(&self) -> usize {
        (self.loose - self.waiting) as usize * SIZE
    }

    /// Most memory for it, and how much may wait in this process without hurry.
    pub fn set_most(&mut self, most: usize, lax: usize) {
        (self.most, self.lax) = (most, lax);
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

    /// Whether the computer is short of memory. Asks every second at most.
    fn look(&mut self) {
        if self.bytes() > SCARCE && self.looked.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
            self.scarce = std::fs::read_to_string("/proc/meminfo").is_ok_and(|s| is_scarce(&s));
            self.looked = Some(Instant::now());
        }
    }

    /// All but the newest `keep` blocks wait from now on.
    fn hand_over(&mut self, keep: usize) {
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
                FILLED.store(clock(), Relaxed);
                b.data = Data::Waiting(Job::new(Raw::Here(std::mem::take(words)), used - start, rows));
            }
            if start > 0 {
                self.rows.range_mut(from..to).for_each(|r| *r -= (start as u64) << 19);
            }
            self.loose += 1;
        }
    }

    fn job(&self, number: u64) -> Option<&Arc<Job>> {
        match &self.blocks.get((number - self.first) as usize)?.data {
            Data::Waiting(job) => Some(job),
            _ => None,
        }
    }

    /// Take back what is packed, and have others help if it is urgent.
    fn catch_up(&mut self) {
        while self.waiting < self.loose && self.job(self.waiting).is_none_or(|j| j.packed.get().is_some()) {
            self.settle();
        }
        self.tell();
        let (most, lax) = if self.scarce { (self.most.min(SCARCE), 0) } else { (self.most, self.lax) };
        let over = self.bytes().saturating_sub(self::lax(most)).max(in_use().saturating_sub(lax));
        if over == 0 || self.waiting == self.loose {
            return;
        }
        // As many as it takes, oldest first.
        let until = (self.waiting + over.div_ceil(SIZE) as u64).min(self.loose);
        for number in self.helped.max(self.waiting)..until {
            if let (Some(to), Some(job)) = (&*HELPERS, self.job(number)) {
                let _ = to.send(Arc::downgrade(job));
            }
        }
        self.helped = self.helped.max(until);
        // They do not keep up: whoever writes a block packs one, or two if it is really tight.
        if HELPERS.is_none() || self.bytes() > most / 16 * 15 || in_use() > lax + lax / 4 {
            (0..2).for_each(|_| if self.waiting < self.loose { self.settle() });
            self.tell();
        }
        let now = ALL.load(Relaxed);
        if HIGH.fetch_max(now, Relaxed).saturating_sub(now) > EBB {
            self.freed = self.freed.max(1);
            self.give_back(0);
        }
    }

    /// Everything that waits is packed once this returns.
    fn pack_waiting(&mut self) {
        if self.loose - self.waiting > 2 && let Some(to) = &*HELPERS {
            (self.waiting..self.loose).filter_map(|n| self.job(n)).for_each(|j| drop(to.send(Arc::downgrade(j))));
        }
        for job in (self.waiting..self.loose).filter_map(|n| self.job(n)) {
            if !job.taken.swap(true, Relaxed) {
                let _ = job.packed.set(pack(job));
            }
        }
        while self.waiting < self.loose {
            self.settle();
        }
    }

    #[cold]
    fn pack_old(&mut self, keep: usize) {
        self.look();
        self.hand_over(keep);
        if keep == 0 { self.pack_waiting() } else { self.catch_up() }
    }

    /// From time to time, also if nothing comes: take back what is packed and what is in the vault.
    /// Returns whether there will be more of it.
    pub fn tidy(&mut self) -> bool {
        self.look();
        self.catch_up();
        self.take_stored();
        if self.rows.capacity() > 1 << 16 && self.rows.len() < self.rows.capacity() / 4 {
            self.freed += (self.rows.capacity() - self.rows.len()) * 8;
            self.rows.shrink_to(self.rows.len() * 2);
        }
        self.give_back(1 << 20);
        self.waiting < self.loose
    }

    /// What is in the vault need not be here too.
    pub fn take_stored(&mut self) {
        for number in self.waiting..self.loose {
            let Data::Waiting(job) = &mut self.blocks[(number - self.first) as usize].data else { continue };
            // Not while somebody is at it, which does not take long.
            if let Some(vault) = &self.vault
                && job.stored.get().is_some()
                && !job.taken.swap(true, Relaxed)
            {
                let old = std::mem::replace(job, Job::new(Raw::Here(Box::default()), 0, Box::default()));
                *job = match Arc::try_unwrap(old) {
                    Ok(mut old) => {
                        self.freed += SIZE;
                        self.helped = self.helped.min(number);
                        let words = match old.stored.take() {
                            Some(e) => Raw::There(e, vault.clone()),
                            None => unreachable!("it is stored"),
                        };
                        Job::new(words, old.used, std::mem::take(&mut old.rows))
                    }
                    Err(old) => {
                        // Somebody just looked at it, and leaves it alone because it is taken.
                        old.taken.store(false, Relaxed);
                        if let Some(to) = &*PACKER {
                            let _ = to.send(Arc::downgrade(&old));
                        }
                        old
                    }
                };
            }
        }
        // Or it is there twice all the same.
        self.give_back(8 << 20);
    }

    /// Blocks to `store` before the next `tidy`, without keeping anybody from writing.
    pub fn unsaved(&self) -> Vec<Unsaved> {
        let new = |j: &&Arc<Job>| matches!(j.words, Raw::Here(_)) && j.stored.get().is_none() && j.packed.get().is_none();
        (self.waiting..self.loose).filter_map(|n| self.job(n)).filter(new).map(|j| Unsaved(j.clone())).collect()
    }

    /// The oldest block that waits is packed from now on, here if need be.
    fn settle(&mut self) {
        let b = &mut self.blocks[(self.waiting - self.first) as usize];
        if let Data::Waiting(job) = &b.data {
            let job = job.clone();
            // If somebody is at it already, they may not get the time to finish.
            job.taken.store(true, Relaxed);
            if job.packed.get().is_none() {
                let _ = job.packed.set(pack(&job));
            }
            b.data = Data::Packed(Kept::Here(Packed::default()));
            let mut old = None;
            let packed = match Arc::try_unwrap(job) {
                Ok(mut job) => {
                    match std::mem::replace(&mut job.words, Raw::Here(Box::default())) {
                        Raw::Here(words) if self.spare.len() < SPARE => self.spare.push(words),
                        Raw::Here(_) => self.freed += SIZE,
                        Raw::There(e, _) => old = Some(e),
                    }
                    job.packed.take().unwrap_or_default()
                }
                // The other thread lets go of it just after, or is still at it.
                Err(job) => job.packed.get().cloned().unwrap_or_default(),
            };
            let packed = Kept::new(packed, &self.vault);
            if let (Some(old), Kept::There { all, words, vault }) = (old, &packed) {
                vault.forward(old, all, *words);
            }
            self.packed += packed.len();
            b.data = Data::Packed(packed);
            let end = b.line + b.lines as u64;
            let lines = (end - self.near()) as usize;
            self.rows.drain(..lines);
            self.deep += lines;
            if self.open.get_mut().as_ref().is_some_and(|o| o.number == self.waiting) {
                self.open.take();
            }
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
            let waits = old.waiting == old.first;
            self.hand_over(0);
            if !waits {
                self.pack_waiting(); // the packed ones come first
            }
            if self.rows.back().is_some_and(|r| at(*r) >= (self.first + self.blocks.len() as u64) * BLOCK as u64) {
                break; // blanks at the start of a block that is not there yet
            }
            self.end = self.end.next_multiple_of(BLOCK as u64);
            let number = self.end / BLOCK as u64;
            if self.blocks.is_empty() {
                (self.first, self.loose, self.waiting) = (number, number, number);
            }
            let line = self.gone + self.len() as u64;
            while let Some((l, failed)) = old.starts.pop_front_if(|l| l.0 < old.gone + n as u64) {
                self.starts.push_back((l - old.gone + line, failed));
            }
            let Some(mut b) = old.blocks.pop_front() else { break };
            if let Data::Packed(p) = &b.data {
                old.packed -= p.len();
                self.packed += p.len();
            }
            b.line = line;
            self.blocks.push_back(b);
            if waits {
                let moved = (number as i64 - old.first as i64) * BLOCK as i64;
                self.rows.extend(old.rows.drain(..n).map(|r| r & 0x7ffff | ((at(r) as i64 + moved) as u64) << 19));
                old.waiting += 1;
            } else {
                self.deep += n;
                self.waiting += 1;
                old.deep -= n;
            }
            self.end += BLOCK as u64;
            self.loose += 1;
            lines += n;
            old.gone += n as u64;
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
                Data::Waiting(job) => job.with(|w| words[..w.len()].copy_from_slice(w)),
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
            let here = at(row) as usize % BLOCK..at(row) as usize % BLOCK + words(row);
            return match &b.data {
                Data::Loose(w) => f(row, b.rare, &w[here]),
                Data::Waiting(job) => match &job.words {
                    Raw::Here(w) => f(row, b.rare, &w[here]),
                    Raw::There(..) => {
                        let (mut open, number) = (self.open.borrow_mut(), at(row) / BLOCK as u64);
                        let open = open.get_or_insert_with(Open::default);
                        if open.number != number {
                            job.with(|w| open.words[..w.len()].copy_from_slice(w));
                            (open.number, open.rows) = (number, vec![]);
                        }
                        f(row, b.rare, &open.words[here])
                    }
                },
                Data::Packed(_) => unreachable!("its lines are not in `rows`"),
            };
        };
        let (b, number) = (&self.blocks[block], self.first + block as u64);
        let mut open = self.open.borrow_mut();
        let open = open.get_or_insert_with(Open::default);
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
    fn too_much(&mut self, keep: Keep) -> bool {
        let most = if self.scarce { keep.bytes.min(SCARCE) } else { keep.bytes };
        // Nothing is let go that would fit once it is packed.
        while self.bytes() > most && self.waiting < self.loose {
            self.settle();
        }
        self.bytes() > most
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
    /// Nothing comes, but others need the memory: as if something did. Returns whether lines went.
    /// Not while anything waits to be packed: that comes first and takes a while. Whoever writes does it,
    /// or it is done by the next time.
    pub fn shrink(&mut self, keep: Keep) -> bool {
        if self.waiting < self.loose {
            return false;
        }
        let gone = self.gone;
        self.look();
        self.trim(keep);
        if self.gone != gone {
            self.tell();
            self.give_back(1 << 20);
        }
        self.gone != gone
    }
    pub fn give_back(&mut self, least: usize) {
        if self.freed > least {
            self.freed = 0;
            HIGH.store(ALL.load(Relaxed), Relaxed);
            // SAFETY: always is.
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            unsafe {
                libc::malloc_trim(0);
            }
        }
    }

    pub fn clear(&mut self) {
        let freed = self.bytes();
        *self = History { id: next_id(), plain: self.plain, vault: self.vault.take(), most: self.most, lax: self.lax, ..History::default() };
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
        // Those in the vault have their rows there.
        let there = |b: &&Block| !all && matches!(&b.data, Data::Waiting(j) if matches!(j.words, Raw::There(..)));
        let stored = self.blocks.range((self.waiting - self.first) as usize..).take_while(there);
        let (stored, skip) = stored.fold((self.waiting, 0), |(n, _), b| (n + 1, (b.line + b.lines as u64 - self.near()) as usize));
        o.words(self.rows.range(skip..).copied());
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
                Data::Waiting(job) if self.first + (i as u64) < stored && let Raw::There(e, _) = &job.words => {
                    o.num(4u64);
                    o.num(e.at);
                    o.num(job.used);
                }
                Data::Waiting(job) => {
                    o.num(1u64);
                    job.with(|w| o.bytes(bytes(w)));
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
        let rest: Vec<u64> = i.words()?.collect();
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
                    Data::Waiting(Job::new(Raw::Here(whole(b)), b.len() / 8, rows))
                }
                4 => {
                    let (at, used) = (i.num()?, i.size()?);
                    let vault = h.vault.clone()?;
                    let found = vault.find(at, [used.checked_mul(8)?, lines.checked_mul(4)?]);
                    // It was packed after this was written. So were all before it.
                    if found.is_none() && h.waiting == h.first + n && let Some((all, words)) = vault.follow(at) {
                        h.waiting += 1;
                        h.deep = (line + lines as u64).checked_sub(h.gone)? as usize;
                        let p = Kept::There { all, words, vault };
                        h.packed += p.len();
                        h.blocks.push_back(Block { data: Data::Packed(p), line, lines, rare: flags & 1 != 0, widest, wraps: flags & 2 != 0 });
                        continue;
                    }
                    let mut all = vec![];
                    let rows: Box<[u32]> = match &found {
                        Some(e) if used <= BLOCK && vault.get(e, &mut all).is_ok() => all[used * 8..].as_chunks::<4>().0.iter().map(|r| u32::from_le_bytes(*r)).collect(),
                        _ => vec![0; lines].into(),
                    };
                    if rows.iter().map(|r| self::words(*r as u64)).sum::<usize>() > BLOCK {
                        return None;
                    }
                    let mut place = (h.first + n) * BLOCK as u64;
                    for (k, r) in rows.iter().enumerate() {
                        if line + k as u64 >= h.near() {
                            h.rows.push_back(*r as u64 | place << 19);
                        }
                        place += self::words(*r as u64) as u64;
                    }
                    Data::Waiting(match found {
                        Some(e) => Job::new(Raw::There(e.for_long(), vault), used, rows),
                        None => {
                            lost = Some(n);
                            Job::new(Raw::Here(vec![0; BLOCK].into()), 0, rows)
                        }
                    })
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
        h.rows.extend(rest);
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
            for _ in h.gone..(b.line + b.lines as u64).min(h.gone + h.len() as u64) {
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

    fn noise(n: &mut u64, kinds: u64) -> Vec<Cell> {
        let next = |n: &mut u64| {
            *n = n.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            *n >> 33
        };
        (0..80).map(|_| Cell::new((33 + next(n) % kinds) as u8 as char, 0)).collect()
    }

    /// Text that waits takes more room than it will, but no line is let go for that.
    #[test]
    fn waiting_costs_no_lines() {
        for (scarce, most) in [(false, 24 << 20), (true, 1 << 30)] {
            let keep = Keep { lines: 100, commands: 5, bytes: most };
            let kept = |urgent: bool| {
                let mut h = History::new(keep);
                h.set_most(most, if urgent { 0 } else { lax(most) });
                (h.scarce, h.looked) = (scarce, Some(Instant::now() + Duration::from_secs(1000)));
                let (mut n, mut out, mut most_bytes) = (5, vec![], 0);
                h.start(false);
                for i in 0..900_000 {
                    h.push(&noise(&mut n, 60), false);
                    if urgent && i % 1000 == 0 {
                        h.pack_waiting();
                    }
                    h.trim(keep);
                    most_bytes = most_bytes.max(h.bytes());
                }
                assert!(most_bytes <= most.min(if scarce { SCARCE } else { most }) + 2 * SIZE, "{most_bytes}");
                h.pack_waiting();
                h.get(0, &mut out);
                (h.len(), out)
            };
            let ((a, _), (b, _)) = (kept(true), kept(false));
            assert!(a < 900_000, "the limit counts");
            // Not to the line, since a whole block more or less may wait when it is counted.
            assert!(a.abs_diff(b) < 2 * SIZE / 20, "{a} lines if packed at once, {b} if not");
        }
        // Three times as much as may be there, which fits once it is packed: all of it stays.
        let keep = Keep { lines: 100, commands: 5, bytes: 32 << 20 };
        let (mut h, mut n, mut out) = (History::new(keep), 9, vec![]);
        h.start(false);
        for _ in 0..1_000_000 {
            h.push(&noise(&mut n, 2), false);
            h.trim(keep);
        }
        assert_eq!(h.len(), 1_000_000);
        n = 9;
        for i in 0..1_000_000 {
            let want = noise(&mut n, 2);
            if i % 997 == 0 {
                h.get(i, &mut out);
                assert_eq!(out, want, "{i}");
            }
        }
    }

    /// Several at once fill up long before anybody tells each of them about the others.
    #[test]
    fn several_share_the_limit() {
        let most = 24 << 20;
        let keep = Keep { lines: 100, commands: 5, bytes: most };
        let mut all: Vec<_> = (0..4).map(|_| History::new(keep)).collect();
        all.iter_mut().for_each(|h| h.start(false));
        let (mut n, mut peak) = (11, 0);
        for i in 0..250_000 {
            for h in &mut all {
                h.push(&noise(&mut n, 2), false);
                h.trim(keep);
            }
            if i % 100 == 0 {
                peak = peak.max(all.iter().map(|h| h.bytes()).sum());
            }
        }
        assert!(all.iter().all(|h| h.len() == 250_000), "nothing is lost");
        assert!(peak <= most, "{peak} bytes in all");
    }

    /// A quiet one gives up its oldest lines, but never the last ones and nothing that is being read.
    #[test]
    fn a_quiet_one_makes_room() {
        let keep = Keep { lines: 1000, commands: 5, bytes: usize::MAX };
        let (mut h, mut n, mut all, mut out) = (History::new(keep), 21, vec![], vec![]);
        h.start(false);
        for _ in 0..100_000 {
            all.push(noise(&mut n, 60));
            h.push(all.last().unwrap(), false);
        }
        assert!(h.waiting == h.loose || !h.shrink(Keep { bytes: 2 << 20, ..keep }), "what waits is packed first");
        h.pack_waiting();
        let before = h.bytes();
        assert!(!h.shrink(Keep { bytes: before, ..keep }) && h.len() == 100_000);
        assert!(h.shrink(Keep { bytes: before / 2, ..keep }));
        assert!(h.bytes() <= before / 2 && h.bytes() > before / 2 - SIZE, "{} of {before}", h.bytes());
        assert!(h.shrink(Keep { lines: 20_000, bytes: 0, ..keep }) && h.len() == 20_000);
        assert!(h.shrink(Keep { bytes: 0, ..keep }) && h.len() == 1000);
        for (i, want) in all[99_000..].iter().enumerate() {
            h.get(i, &mut out);
            assert_eq!(&out, want, "{i}");
        }
    }

    /// Killed at any moment, all that was there at the last save is still there.
    #[cfg(target_os = "linux")]
    #[test]
    fn what_waits_survives_as_well() {
        let keep = Keep { lines: 100, commands: 5, bytes: usize::MAX };
        for after in 0..6 {
            let vault = Vault::new().unwrap();
            let mut h = History { vault: Some(vault.clone()), ..History::new(keep) };
            let (mut n, mut all, mut out) = (3, vec![], vec![]);
            let mut more = |h: &mut History, all: &mut Vec<Vec<Cell>>| {
                for _ in 0..30_000 {
                    all.push(noise(&mut n, 60));
                    h.push(all.last().unwrap(), false);
                }
            };
            let save = |h: &mut History| {
                h.unsaved().into_iter().for_each(|b| b.store(&vault));
                h.tidy();
                let (late, mut o) = (vault.late(), Out::default());
                h.save(&mut o, false);
                assert!(o.0.len() < 1500 << 10, "{} bytes each second", o.0.len());
                (o.0, late)
            };
            more(&mut h, &mut all);
            (0..3).for_each(|_| h.pop_oldest());
            all.drain(..3);
            let (state, late) = save(&mut h);
            vault.save_without(&state, late).unwrap();
            let mut saved = all.len();
            if after > 0 {
                h.pack_waiting();
            }
            if after > 1 {
                more(&mut h, &mut all);
            }
            if after > 2 {
                // Not complete when it happens.
                let (state, late) = save(&mut h);
                if after > 3 {
                    vault.save_without(&state, late).unwrap();
                    saved = all.len();
                }
            }
            if after > 4 {
                h.pack_waiting();
                let (state, late) = save(&mut h);
                vault.save_without(&state, late).unwrap();
                assert!(vault.bytes() < 6 << 20, "{}", vault.bytes());
            }
            let file = vault.file().try_clone().unwrap();
            vault.give_away();
            let (v, state) = Vault::open(file).unwrap();
            let mut h = History::load(&mut In(&state), keep, Some(v.clone())).unwrap();
            v.read_all();
            if after == 2 {
                assert!(h.waiting > h.first, "packed in the meantime, and found");
            }
            assert_eq!(h.len(), saved, "{after}");
            for (i, want) in all[..saved].iter().enumerate() {
                h.get(i, &mut out);
                assert_eq!(&out, want, "{after}, line {i}");
            }
            // And nothing else is left in there.
            h.pack_waiting();
            let (late, mut o) = (v.late(), Out::default());
            h.save(&mut o, false);
            v.save_without(&o.0, late).unwrap();
            assert!((v.bytes() as usize) < h.packed + o.0.len() + (1 << 20), "{after}: {} bytes for {}", v.bytes(), h.packed + o.0.len());
        }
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
            match random(15) {
                // As the window does every second. Now and then it is urgent.
                13 => {
                    if let (Some(v), true) = (&vault, random(3) > 0) {
                        h.unsaved().into_iter().for_each(|b| b.store(v));
                    }
                    h.tidy();
                }
                14 => {
                    (h.scarce, h.looked) = (random(6) == 0, Some(Instant::now() + Duration::from_secs(1000)));
                    h.set_most([usize::MAX, 6 << 20][random(2)], [usize::MAX, 2 << 20, 0][random(3)]);
                }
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
