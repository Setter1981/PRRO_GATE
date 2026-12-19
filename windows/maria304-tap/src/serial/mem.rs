//! An in-memory stand-in for COM ports, for the tests (the program never uses it): the relay
//! is tested against it on every system.
//!
//! A [`Wire`] is the far end of one named port — the library behind the virtual pair, or the
//! register behind the real port — and outlives the opens of that port: what the test sends
//! arrives at whichever instance is open, what the tap writes is collected. Like a Windows COM
//! port it is exclusive (a second open while one is alive fails, "in use"), it can be unplugged
//! (the open instance fails every call, opens fail until it is plugged back), its reads return
//! as soon as a byte is there, and a line change or an error wakes [`Port::wait_change`] —
//! also one that happened while nobody waited. Closing it (dropping the last handle) leaves its
//! outputs low.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::{LineErrors, LineSettings, Lines, Opener, Outputs, Port};

/// How long a read waits for a first byte unless a test says otherwise.
pub const DEFAULT_READ_WAIT: Duration = Duration::from_millis(20);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the tap did to a port, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Logged {
    /// Opened with these outputs.
    Opened(Outputs),
    /// Outputs set.
    Outputs(Outputs),
    /// Bytes written.
    Wrote(Vec<u8>),
    /// Closed (the outputs went low).
    Closed,
}

/// The ports a test has, by name; made on first use.
#[derive(Debug, Default)]
pub struct MemOpener {
    wires: Mutex<HashMap<String, Arc<Wire>>>,
}

impl MemOpener {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The far end of port `name`.
    pub fn wire(&self, name: &str) -> Arc<Wire> {
        Arc::clone(
            lock(&self.wires)
                .entry(name.to_owned())
                .or_insert_with(|| Arc::new(Wire::new(name))),
        )
    }
}

impl Opener for MemOpener {
    fn open(
        &self,
        name: &str,
        settings: &LineSettings,
        outputs: Outputs,
    ) -> io::Result<Arc<dyn Port>> {
        let wire = self.wire(name);
        Wire::open(&wire, settings, outputs)
    }
}

#[derive(Debug)]
struct WireState {
    plugged: bool,
    fail_opens: u32,
    /// Successful opens so far.
    opens: u64,
    /// The instance now open (its number), if any.
    open: Option<u64>,
    /// Bytes arrived, not read yet.
    input: VecDeque<u8>,
    /// Everything the tap wrote, ever.
    received: Vec<u8>,
    log: Vec<Logged>,
    /// The inputs the far end shows the port.
    lines: Lines,
    outputs: Outputs,
    errors: LineErrors,
    /// Counts line changes and errors (what wakes `wait_change`).
    changes: u64,
    read_wait: Duration,
    /// Reads and waits block (ignoring a cancel) until this is cleared: a driver that hangs.
    hang: bool,
    /// Calls blocked by `hang` now.
    hung: u32,
    settings: Option<LineSettings>,
}

/// The far end of one named port.
#[derive(Debug)]
pub struct Wire {
    name: String,
    state: Mutex<WireState>,
    changed: Condvar,
}

impl Wire {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            state: Mutex::new(WireState {
                plugged: true,
                fail_opens: 0,
                opens: 0,
                open: None,
                input: VecDeque::new(),
                received: Vec::new(),
                log: Vec::new(),
                lines: Lines::default(),
                outputs: Outputs::LOW,
                errors: LineErrors::default(),
                changes: 0,
                read_wait: DEFAULT_READ_WAIT,
                hang: false,
                hung: 0,
                settings: None,
            }),
            changed: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, WireState> {
        lock(&self.state)
    }

    /// The port's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    fn open(
        wire: &Arc<Self>,
        settings: &LineSettings,
        outputs: Outputs,
    ) -> io::Result<Arc<dyn Port>> {
        let mut s = wire.state();
        if !s.plugged {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no such port (unplugged)",
            ));
        }
        if s.fail_opens > 0 {
            s.fail_opens -= 1;
            return Err(io::Error::other("injected open failure"));
        }
        if s.open.is_some() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "in use"));
        }
        s.opens += 1;
        let instance = s.opens;
        s.open = Some(instance);
        s.outputs = outputs;
        s.settings = Some(*settings);
        s.log.push(Logged::Opened(outputs));
        let seen = s.changes;
        drop(s);
        wire.changed.notify_all();
        Ok(Arc::new(MemPort {
            wire: Arc::clone(wire),
            instance,
            cancelled: AtomicBool::new(false),
            seen: AtomicU64::new(seen),
        }))
    }

    /// Bytes arrive at the port (the library or the register sent them). Lost when the port
    /// is not open — like bytes into a cable nobody listens on.
    pub fn send(&self, bytes: &[u8]) {
        let mut s = self.state();
        if s.open.is_some() {
            s.input.extend(bytes);
        }
        drop(s);
        self.changed.notify_all();
    }

    /// Everything the tap wrote to the port, ever.
    pub fn received(&self) -> Vec<u8> {
        self.state().received.clone()
    }

    /// The far end changes its outputs: the port's inputs become `lines`.
    pub fn set_lines(&self, lines: Lines) {
        let mut s = self.state();
        if s.lines != lines {
            s.lines = lines;
            s.changes += 1;
        }
        drop(s);
        self.changed.notify_all();
    }

    pub fn lines(&self) -> Lines {
        self.state().lines
    }

    /// The port's outputs now (low when it is closed).
    pub fn outputs(&self) -> Outputs {
        self.state().outputs
    }

    /// What the tap did to the port, in order.
    pub fn log(&self) -> Vec<Logged> {
        self.state().log.clone()
    }

    /// The port sees `errors` (a break, a parity error …).
    pub fn inject_errors(&self, errors: LineErrors) {
        let mut s = self.state();
        s.errors.breaks += errors.breaks;
        s.errors.parity += errors.parity;
        s.errors.framing += errors.framing;
        s.errors.overrun += errors.overrun;
        s.changes += 1;
        drop(s);
        self.changed.notify_all();
    }

    /// The adapter is pulled: the open instance fails every call from now on (also after the
    /// port is plugged back — a new open makes a new instance), opens fail until [`Wire::plug`].
    pub fn unplug(&self) {
        let mut s = self.state();
        s.plugged = false;
        s.input.clear();
        if s.open.take().is_some() {
            s.outputs = Outputs::LOW;
            s.log.push(Logged::Closed);
        }
        drop(s);
        self.changed.notify_all();
    }

    /// Plugged back: the next open succeeds (once the old instance is closed).
    pub fn plug(&self) {
        self.state().plugged = true;
        self.changed.notify_all();
    }

    /// The next `count` opens fail.
    pub fn fail_next_opens(&self, count: u32) {
        self.state().fail_opens = count;
    }

    /// Successful opens so far.
    pub fn opens(&self) -> u64 {
        self.state().opens
    }

    pub fn is_open(&self) -> bool {
        self.state().open.is_some()
    }

    /// How long a read waits for a first byte.
    pub fn set_read_wait(&self, wait: Duration) {
        self.state().read_wait = wait;
    }

    /// Reads and waits block until `false` again, ignoring a cancel: a driver that hangs.
    pub fn hang(&self, on: bool) {
        self.state().hang = on;
        self.changed.notify_all();
    }

    /// How many calls are blocked by [`Wire::hang`] now.
    pub fn hung_calls(&self) -> u32 {
        self.state().hung
    }

    /// The line format the port was last opened with.
    pub fn settings(&self) -> Option<LineSettings> {
        self.state().settings
    }
}

struct MemPort {
    wire: Arc<Wire>,
    instance: u64,
    cancelled: AtomicBool,
    /// The wire's change count at the last return of `wait_change`.
    seen: AtomicU64,
}

impl MemPort {
    /// The state, if this instance may still be used.
    fn usable(&self) -> io::Result<MutexGuard<'_, WireState>> {
        let s = self.wait_while_hung(self.wire.state());
        self.check(&s)?;
        Ok(s)
    }

    fn check(&self, s: &WireState) -> io::Result<()> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(io::Error::other("closed by the tap"));
        }
        if !s.plugged || s.open != Some(self.instance) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the port is gone",
            ));
        }
        Ok(())
    }

    fn wait_while_hung<'a>(&self, mut s: MutexGuard<'a, WireState>) -> MutexGuard<'a, WireState> {
        if !s.hang {
            return s;
        }
        s.hung += 1;
        while s.hang {
            s = self
                .wire
                .changed
                .wait(s)
                .unwrap_or_else(PoisonError::into_inner);
        }
        s.hung -= 1;
        s
    }
}

impl Port for MemPort {
    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut s = self.usable()?;
        let deadline = Instant::now() + s.read_wait;
        loop {
            if !s.input.is_empty() {
                let count = buf.len().min(s.input.len());
                for (slot, byte) in buf.iter_mut().zip(s.input.drain(..count)) {
                    *slot = byte;
                }
                return Ok(count);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(0);
            }
            s = self
                .wire
                .changed
                .wait_timeout(s, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            s = self.wait_while_hung(s);
            self.check(&s)?;
        }
    }

    fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        let mut s = self.usable()?;
        s.received.extend_from_slice(bytes);
        s.log.push(Logged::Wrote(bytes.to_vec()));
        drop(s);
        self.wire.changed.notify_all();
        Ok(())
    }

    fn lines(&self) -> io::Result<Lines> {
        Ok(self.usable()?.lines)
    }

    fn set_outputs(&self, outputs: Outputs) -> io::Result<()> {
        let mut s = self.usable()?;
        s.outputs = outputs;
        s.log.push(Logged::Outputs(outputs));
        drop(s);
        self.wire.changed.notify_all();
        Ok(())
    }

    fn wait_change(&self, timeout: Duration) -> io::Result<()> {
        let mut s = self.usable()?;
        let deadline = Instant::now() + timeout;
        loop {
            if s.changes != self.seen.load(Ordering::SeqCst) {
                self.seen.store(s.changes, Ordering::SeqCst);
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(());
            }
            s = self
                .wire
                .changed
                .wait_timeout(s, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            s = self.wait_while_hung(s);
            self.check(&s)?;
        }
    }

    fn take_errors(&self) -> io::Result<LineErrors> {
        Ok(std::mem::take(&mut self.usable()?.errors))
    }

    fn discard_input(&self) -> io::Result<u64> {
        let mut s = self.usable()?;
        let count = s.input.len() as u64;
        s.input.clear();
        Ok(count)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.wire.changed.notify_all();
    }

    fn lower(&self) {
        let mut s = self.wire.state();
        if s.open == Some(self.instance) {
            s.outputs = Outputs::LOW;
            s.log.push(Logged::Outputs(Outputs::LOW));
        }
        drop(s);
        self.wire.changed.notify_all();
    }
}

impl Drop for MemPort {
    fn drop(&mut self) {
        let mut s = self.wire.state();
        if s.open == Some(self.instance) {
            s.open = None;
            s.outputs = Outputs::LOW;
            s.input.clear();
            s.log.push(Logged::Closed);
        }
        drop(s);
        self.wire.changed.notify_all();
    }
}
