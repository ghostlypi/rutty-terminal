//! Running a program in a terminal of its own, and passing bytes both ways.
use crate::parser::Parser;
use crate::term::{Event, Listener, Term};
use polling::{Event as Poll, Events, PollMode, Poller};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Most that is read before the terminal has to take it.
const BUFFER: usize = 1 << 20;
/// Bytes after which the window gets a turn at the terminal.
const TURN: usize = 64 << 10;
/// And the time, for a `Tap` that works hard and hands on little, as with images.
const TURN_TIME: Duration = Duration::from_millis(5);

/// A mutex that lets the window in between two turns of the reader, however busy that is.
pub struct FairMutex<T> {
    data: Mutex<T>,
    /// How many wait for it, not counting the reader.
    wanted: Mutex<usize>,
    served: Condvar,
}

fn open<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl<T> FairMutex<T> {
    pub fn new(t: T) -> FairMutex<T> {
        FairMutex { data: Mutex::new(t), wanted: Mutex::new(0), served: Condvar::new() }
    }
    pub fn lock(&self) -> MutexGuard<'_, T> {
        *open(&self.wanted) += 1;
        let data = open(&self.data);
        *open(&self.wanted) -= 1;
        self.served.notify_all();
        data
    }
    /// For the reader, between two turns: returns once all who wait have had it. To only let go
    /// for a moment is not enough, since it takes them longer than that to wake up.
    fn make_way(&self) {
        let wanted = open(&self.wanted);
        drop(self.served.wait_while(wanted, |n| *n > 0));
    }
}

pub struct Command {
    pub program: String,
    pub args: Vec<String>,
    pub dir: Option<PathBuf>,
    pub env: Vec<(String, String)>,
}

/// Columns, lines, and the size of a cell in pixels.
pub type Window = [u16; 4];

fn winsize([cols, lines, w, h]: Window) -> libc::winsize {
    libc::winsize { ws_row: lines, ws_col: cols, ws_xpixel: cols.saturating_mul(w), ws_ypixel: lines.saturating_mul(h) }
}

/// A running program and our end of its terminal.
pub struct Child {
    /// None if somebody else started it.
    child: Option<std::process::Child>,
    pub file: File,
    /// Becomes readable when the program ends.
    pidfd: OwnedFd,
}

/// Programs that we started and somebody else has the terminal of: they still end as our children.
static GIVEN: Mutex<Vec<std::process::Child>> = Mutex::new(vec![]);

impl Child {
    /// A program that another process started. `pidfd` is one of it.
    pub fn adopt(file: File, pidfd: OwnedFd) -> Child {
        Child { child: None, file, pidfd }
    }
    /// Another handle on the terminal and on the program.
    pub fn handles(&self) -> io::Result<(File, OwnedFd)> {
        Ok((self.file.try_clone()?, self.pidfd.try_clone()?))
    }
    /// It goes on without us.
    fn give_away(&mut self) {
        let mut given = open(&GIVEN);
        given.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        given.extend(self.child.take());
    }
}

/// Whether the program that the terminal was started with is the one being typed to, rather than
/// one that it runs. If it is a shell, Enter starts a command.
pub fn at_shell(pty: &File) -> bool {
    // SAFETY: only ask.
    unsafe {
        let front = libc::tcgetpgrp(pty.as_raw_fd());
        front > 0 && front == libc::tcgetsid(pty.as_raw_fd())
    }
}

fn check(r: i32) -> io::Result<i32> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

pub fn spawn(c: Command, size: Window) -> io::Result<Child> {
    let (mut ours, mut theirs) = (-1, -1);
    let mut size = winsize(size);
    // SAFETY: plain system calls on our own variables and on descriptors nobody else has.
    let (ours, theirs) = unsafe {
        check(libc::openpty(&mut ours, &mut theirs, std::ptr::null_mut(), std::ptr::null_mut(), &mut size))?;
        let fds = (File::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs));
        for fd in [ours, theirs] {
            check(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC))?;
        }
        check(libc::fcntl(ours, libc::F_SETFL, libc::fcntl(ours, libc::F_GETFL) | libc::O_NONBLOCK))?;
        // The kernel must know about UTF-8 to erase whole characters.
        let mut t = std::mem::zeroed();
        if libc::tcgetattr(ours, &mut t) == 0 {
            t.c_iflag |= libc::IUTF8;
            libc::tcsetattr(ours, libc::TCSANOW, &t);
        }
        fds
    };
    let mut cmd = std::process::Command::new(&c.program);
    cmd.args(&c.args).envs(c.env).env_remove("XDG_ACTIVATION_TOKEN").env_remove("DESKTOP_STARTUP_ID");
    cmd.stdin(theirs.try_clone()?).stdout(theirs.try_clone()?).stderr(theirs);
    if let Some(d) = c.dir.filter(|d| d.is_dir()) {
        cmd.current_dir(d);
    }
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            check(libc::setsid())?;
            check(libc::ioctl(0, libc::TIOCSCTTY as _, 0))?;
            for s in [libc::SIGCHLD, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGALRM] {
                libc::signal(s, libc::SIG_DFL);
            }
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(|e| io::Error::new(e.kind(), format!("cannot run {}: {e}", c.program)))?;
    let pidfd = watch(child.id())?;
    Ok(Child { child: Some(child), file: ours, pidfd })
}

#[cfg(target_os = "linux")]
fn watch(pid: u32) -> io::Result<OwnedFd> {
    // SAFETY: the child has not been waited for, so the number is still its own.
    unsafe { Ok(OwnedFd::from_raw_fd(check(libc::syscall(libc::SYS_pidfd_open, pid, 0) as i32)?)) }
}

/// Elsewhere a thread waits, and then closes the other end of a pipe.
#[cfg(not(target_os = "linux"))]
fn watch(pid: u32) -> io::Result<OwnedFd> {
    let (ours, theirs) = io::pipe()?;
    std::thread::Builder::new().name("child".into()).stack_size(64 << 10).spawn(move || {
        // SAFETY: writes to our own variable. WNOWAIT leaves the child for `try_wait`.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            while libc::waitid(libc::P_PID, pid as _, &mut info, libc::WEXITED | libc::WNOWAIT) != 0
                && io::Error::last_os_error().kind() == ErrorKind::Interrupted {}
        }
        drop(theirs);
    })?;
    Ok(ours.into())
}

impl Drop for Child {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child && let Ok(None) = child.try_wait() {
            // SAFETY: it has not been waited for, so the number is still its own.
            unsafe { libc::kill(child.id() as i32, libc::SIGHUP) };
            let _ = child.wait();
        }
    }
}

/// What stands between the terminal and its bytes: it can hold them back or change them.
pub trait Tap: Send + 'static {
    /// Like `Read`. May say `WouldBlock` while it holds something back; it is asked again with
    /// more room once the terminal has taken what was read.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    /// It holds nothing back.
    fn idle(&self) -> bool {
        true
    }
    /// Reading and writing is about to be waited for like this; `file` only the first time.
    fn waiting(&mut self, _: &Arc<Poller>, _file: Option<File>, e: Poll) -> Poll {
        e
    }
}

pub enum Input {
    Bytes(Cow<'static, [u8]>),
    Resize(Window),
    /// Let go of the terminal without ending the program, and say when that is done. Output that came
    /// until then is in `Term`.
    Stop(mpsc::Sender<()>),
    /// End the program, as when its terminal is closed.
    End,
}

#[derive(Clone)]
pub struct Sender {
    to: mpsc::Sender<Input>,
    poller: Arc<Poller>,
}

impl Sender {
    pub fn send(&self, i: Input) {
        if self.to.send(i).is_ok() {
            let _ = self.poller.notify();
        }
    }
}

struct Reader<T, L> {
    child: Child,
    tap: T,
    term: Arc<FairMutex<Term<L>>>,
    listener: L,
    parser: Parser,
    buf: Vec<u8>,
    poller: Arc<Poller>,
    from: Receiver<Input>,
    /// Bytes for the program, and how many of the first are gone.
    out: VecDeque<Cow<'static, [u8]>>,
    sent: usize,
}

/// Pass the program's output to `term` on a thread of its own, until the program ends.
pub fn run<T: Tap, L: Listener + Send + 'static>(child: Child, tap: T, term: Arc<FairMutex<Term<L>>>, listener: L) -> io::Result<Sender> {
    let poller = Arc::new(Poller::new()?);
    let (to, from) = mpsc::channel();
    let sender = Sender { to, poller: poller.clone() };
    let reader = Reader { child, tap, term, listener, parser: Parser::new(), buf: vec![0; BUFFER], poller, from, out: VecDeque::new(), sent: 0 };
    std::thread::Builder::new().name("terminal".into()).spawn(move || {
        if let Err(e) = reader.run() {
            eprintln!("rutty: terminal: {e}");
        }
    })?;
    Ok(sender)
}

const PTY: usize = 0;
const CHILD: usize = 1;

impl<T: Tap, L: Listener> Reader<T, L> {
    fn run(mut self) -> io::Result<()> {
        let mut interest = Poll::readable(PTY);
        let first = self.tap.waiting(&self.poller, Some(self.child.file.try_clone()?), interest);
        // SAFETY: both live as long as `self`, which has the poller, and are removed at the end.
        unsafe {
            self.poller.add_with_mode(&self.child.file, first, PollMode::Level)?;
            self.poller.add_with_mode(&self.child.pidfd, Poll::readable(CHILD), PollMode::Level)?;
        }
        let mut events = Events::new();
        let result = loop {
            events.clear();
            let time = self.parser.deadline().map(|t| t.saturating_duration_since(Instant::now()));
            match self.poller.wait(&mut events, time) {
                Err(e) if e.kind() != ErrorKind::Interrupted => break Err(e),
                _ => {}
            }
            if self.parser.deadline().is_some_and(|t| t <= Instant::now()) {
                self.parser.stop_waiting(&mut self.term.lock());
                self.listener.event(Event::Wakeup);
            }
            let mut stop = None;
            while let Ok(i) = self.from.try_recv() {
                match i {
                    Input::Bytes(b) if !b.is_empty() => self.out.push_back(b),
                    Input::Bytes(_) => {}
                    Input::Stop(done) => stop = Some(done),
                    Input::End => {
                        #[cfg(target_os = "linux")]
                        // SAFETY: a plain system call on our own descriptor.
                        unsafe {
                            libc::syscall(libc::SYS_pidfd_send_signal, self.child.pidfd.as_raw_fd(), libc::SIGHUP, 0, 0);
                        }
                        let _ = self.poller.delete(&self.child.file);
                        let _ = self.poller.delete(&self.child.pidfd);
                        // Dropping it waits for the program, which may take its time. Nothing else does.
                        return Ok(());
                    }
                    Input::Resize(s) => {
                        let s = winsize(s);
                        // SAFETY: the kernel reads `s` during the call.
                        unsafe { libc::ioctl(self.child.file.as_raw_fd(), libc::TIOCSWINSZ, &s) };
                    }
                }
            }
            if let Some(done) = stop {
                self.finish();
                let _ = self.poller.delete(&self.child.file);
                let _ = self.poller.delete(&self.child.pidfd);
                self.child.give_away();
                drop(self);
                let _ = done.send(());
                return Ok(());
            }
            let mut ended = false;
            for e in events.iter() {
                match e.key {
                    CHILD => ended = true,
                    // EIO only means that nobody has the other end open; the program's end follows.
                    _ if e.readable => match self.read() {
                        Err(e) if e.raw_os_error() != Some(libc::EIO) => return Err(e),
                        _ => {}
                    },
                    _ => {}
                }
            }
            if ended {
                if let Some(Ok(Some(status))) = self.child.child.as_mut().map(|c| c.try_wait()) {
                    self.listener.event(Event::ChildExit(status));
                }
                // What it wrote last. Something it left running may go on forever, so not for long.
                for _ in 0..64 {
                    if !self.read().is_ok_and(|n| n > 0) {
                        break;
                    }
                }
                if self.parser.deadline().is_some() {
                    self.parser.stop_waiting(&mut self.term.lock());
                }
                self.listener.event(Event::Exit);
                self.listener.event(Event::Wakeup);
                break Ok(());
            }
            self.write()?;
            if interest.writable == self.out.is_empty() {
                interest.writable = !self.out.is_empty();
                let e = self.tap.waiting(&self.poller, None, interest);
                self.poller.modify_with_mode(&self.child.file, e, PollMode::Level)?;
            }
        };
        let _ = self.poller.delete(&self.child.file);
        let _ = self.poller.delete(&self.child.pidfd);
        result
    }

    /// Read until no sequence is cut in half, and write what is typed already. Programs rarely stop in
    /// the middle of something, so not for long.
    fn finish(&mut self) {
        let end = Instant::now() + Duration::from_millis(200);
        while Instant::now() < end {
            let _ = self.write();
            if self.parser.idle() && self.tap.idle() && self.out.is_empty() {
                return;
            }
            if !self.read().is_ok_and(|n| n > 0) {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        self.parser.stop_waiting(&mut self.term.lock());
    }

    /// Returns how many bytes the terminal took.
    fn read(&mut self) -> io::Result<usize> {
        self.term.make_way();
        let mut term = None;
        let (mut had, mut done) = (0, 0);
        let mut waited = false;
        let mut result = Ok(());
        let start = Instant::now();
        while done < TURN && (done == 0 || start.elapsed() < TURN_TIME) {
            match self.tap.read(&mut self.buf[had..]) {
                Ok(0) if had == 0 => break,
                Ok(n) => had += n,
                Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {
                    if had == 0 {
                        break;
                    }
                    waited = true;
                }
                Err(e) => {
                    result = Err(e);
                    if had == 0 {
                        break;
                    }
                    waited = true;
                }
            }
            // While the window has the terminal, keep the program busy by reading on.
            let term = match &mut term {
                Some(t) => t,
                None => match self.term.data.try_lock() {
                    Ok(t) => term.insert(t),
                    Err(_) if had < BUFFER && !waited => continue,
                    Err(_) => term.insert(open(&self.term.data)),
                },
            };
            self.parser.advance(term, &self.buf[..had]);
            done += had;
            (had, waited) = (0, false);
            if result.is_err() {
                break;
            }
        }
        drop(term);
        if done > 0 && self.parser.waiting() < done {
            self.listener.event(Event::Wakeup);
        }
        result.map(|()| done)
    }

    fn write(&mut self) -> io::Result<()> {
        while let Some(b) = self.out.front() {
            match self.child.file.write(&b[self.sent..]) {
                Ok(n) => self.sent += n,
                Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => return Ok(()),
                Err(e) if e.raw_os_error() == Some(libc::EIO) => self.sent = b.len(),
                Err(e) => return Err(e),
            }
            if self.sent == b.len() {
                self.out.pop_front();
                self.sent = 0;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    #[test]
    fn the_window_gets_its_turn() {
        let m = Arc::new(FairMutex::new(()));
        let shared = Arc::new((AtomicBool::new(false), AtomicUsize::new(0)));
        let (theirs, state) = (m.clone(), shared.clone());
        let reader = std::thread::spawn(move || {
            while !state.0.load(SeqCst) {
                theirs.make_way();
                let _data = open(&theirs.data);
                state.1.fetch_add(1, SeqCst);
                std::thread::sleep(Duration::from_millis(3)); // a busy turn, and no pause after it
            }
        });
        let mut most = 0;
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(1));
            let before = shared.1.load(SeqCst);
            let _data = m.lock();
            most = most.max(shared.1.load(SeqCst) - before);
        }
        shared.0.store(true, SeqCst);
        reader.join().unwrap();
        // Only what had begun when we asked, or was just about to.
        assert!(most <= 1, "waited for {most} turns");
    }
}
