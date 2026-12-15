//! The relay: two listeners, a coordinator and four workers per connection, the mode. The
//! crate documentation has the design; the rule that matters is in [`Shared::set_mode`] and
//! [`Shared::decide`].

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use crate::clock;
use crate::control;
use crate::log::Log;
use crate::mode::{Dir, Mode};

/// One read: the most bytes taken from a socket at once.
pub const READ_BUFFER: usize = 16 * 1024;
/// Bytes read but not yet passed on (or dropped), per direction of a connection, beyond which
/// the reading side waits. Reached only under a long `delay` or with a peer that stops reading.
pub const QUEUE_LIMIT: usize = 8 * 1024 * 1024;
/// How long one upstream address may take to accept a connection.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// After one side ended its stream (passed on), how long the other may stay open.
pub const DEFAULT_HALF_CLOSE_GRACE: Duration = Duration::from_secs(30);
/// How long a reader waits for bytes before it looks whether its connection is being closed.
/// The wait is a PEEK (see `read_side`), so its timing out never takes a byte off the socket.
pub const READ_POLL: Duration = Duration::from_millis(50);
/// After a connection was closed, how long its workers may take to end. Readers end within
/// [`READ_POLL`]; only a writer blocked in a write to a peer that stopped reading can take
/// longer — it is then left behind, and keeps that socket open until its write fails.
const CLOSE_WAIT: Duration = Duration::from_secs(2);
const STOP_WAIT: Duration = Duration::from_secs(5);
const LISTENER_STOP_WAIT: Duration = Duration::from_secs(2);
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
const WAKE_TIMEOUT: Duration = Duration::from_secs(1);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the relay is told.
#[derive(Debug, Clone)]
pub struct Config {
    /// Where clients connect (loopback; port 0: any free port).
    pub listen: SocketAddr,
    /// Where `ctl` connects (loopback; port 0: any free port).
    pub control: SocketAddr,
    /// The upstream as given (`cabinet.tax.gov.ua:9443`), for the log and `status`.
    pub upstream_name: String,
    /// What it resolved to, once, before the start; tried in this order for each connection.
    pub upstream: Vec<SocketAddr>,
    /// Appended to, besides stdout.
    pub log_file: Option<PathBuf>,
    /// Log to stdout as well (the program: yes; the in-process tests: no).
    pub log_stdout: bool,
    pub connect_timeout: Duration,
    pub half_close_grace: Duration,
    /// Test hook (always `false` in the program): the relay's close does NOT call
    /// `shutdown()`, as on a platform where shutting a socket down reaches neither the peer
    /// nor a read blocked on it. The close must then reach both peers by the sockets being
    /// CLOSED — every reader leaves within [`READ_POLL`], the last handle is dropped.
    pub close_without_shutdown: bool,
}

impl Config {
    pub fn new(
        listen: SocketAddr,
        control: SocketAddr,
        upstream_name: impl Into<String>,
        upstream: Vec<SocketAddr>,
    ) -> Self {
        Self {
            listen,
            control,
            upstream_name: upstream_name.into(),
            upstream,
            log_file: None,
            log_stdout: false,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            half_close_grace: DEFAULT_HALF_CLOSE_GRACE,
            close_without_shutdown: false,
        }
    }
}

/// Counted since the last mode change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    /// Client connections accepted (under `cut`: accepted and closed at once).
    pub accepted: u64,
    /// Bytes passed on, by [`Dir::index`] — counted when the relay decides to pass a chunk on,
    /// just before it writes it.
    pub bytes: [u64; 2],
    /// Bytes read and thrown away, by [`Dir::index`].
    pub dropped: [u64; 2],
}

/// What `status` reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub mode: Mode,
    /// When the mode was last set.
    pub since: SystemTime,
    /// Open connections the relay is not already closing.
    pub open_connections: usize,
    /// Of those, the ones that dropped at least one byte: closed when the mode leaves a mute
    /// or hold mode.
    pub open_with_dropped_bytes: usize,
    pub counters: Counters,
}

impl Status {
    pub fn to_json(&self, upstream: &str) -> String {
        format!(
            "{{\"ok\":true,\"mode\":\"{}\",\"delay_ms\":{},\"remaining\":{},\"since\":\"{}\",\
             \"open_connections\":{},\"open_with_dropped_bytes\":{},\"accepted\":{},\
             \"bytes_c2s\":{},\"bytes_s2c\":{},\"dropped_c2s\":{},\"dropped_s2c\":{},\
             \"upstream\":{}}}",
            self.mode.name(),
            delay_json(self.mode),
            remaining_json(self.mode),
            clock::utc(self.since),
            self.open_connections,
            self.open_with_dropped_bytes,
            self.counters.accepted,
            self.counters.bytes[0],
            self.counters.bytes[1],
            self.counters.dropped[0],
            self.counters.dropped[1],
            control::json_string(upstream),
        )
    }
}

fn delay_json(mode: Mode) -> String {
    match mode {
        Mode::Delay(ms) => ms.to_string(),
        _ => "null".to_owned(),
    }
}

/// Under `cut-after`: how many more new connections it lets through; `null` otherwise.
fn remaining_json(mode: Mode) -> String {
    match mode {
        Mode::CutAfter(left) => left.to_string(),
        _ => "null".to_owned(),
    }
}

/// What a mode command did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeChange {
    pub was: Mode,
    pub mode: Mode,
    /// Connections this change closed (all under `cut` and `cut-after`; those that dropped
    /// bytes when leaving a mute or hold mode).
    pub closed: usize,
}

impl ModeChange {
    pub fn to_json(&self) -> String {
        format!(
            "{{\"ok\":true,\"mode\":\"{}\",\"delay_ms\":{},\"remaining\":{},\"was\":\"{}\",\
             \"closed_connections\":{}}}",
            self.mode.name(),
            delay_json(self.mode),
            remaining_json(self.mode),
            self.was,
            self.closed,
        )
    }
}

/// How a stop went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopReport {
    /// Every connection was closed and logged in time.
    pub connections_closed: bool,
    /// Both listeners were closed in time.
    pub listeners_closed: bool,
}

/// A chunk read from one side, or that side's end of stream, waiting in its direction's FIFO.
enum Item {
    Chunk { release: Instant, bytes: Vec<u8> },
    End { release: Instant },
}

impl Item {
    /// Not before this may it be passed on.
    fn release(&self) -> Instant {
        match self {
            Item::Chunk { release, .. } | Item::End { release } => *release,
        }
    }

    fn size(&self) -> usize {
        match self {
            Item::Chunk { bytes, .. } => bytes.len(),
            Item::End { .. } => 0,
        }
    }
}

/// One direction's FIFO between its reader and its writer.
#[derive(Default)]
struct Queue {
    waiting: Mutex<Waiting>,
    changed: Condvar,
}

#[derive(Default)]
struct Waiting {
    items: VecDeque<Item>,
    bytes: usize,
}

impl Queue {
    /// Append at the BACK (order is everything), waiting while [`QUEUE_LIMIT`] is reached.
    /// `false` once the connection is closing (the item is not kept).
    fn push(&self, item: Item, closing: &AtomicBool) -> bool {
        let size = item.size();
        let mut waiting = lock(&self.waiting);
        while waiting.bytes > 0 && waiting.bytes + size > QUEUE_LIMIT {
            if closing.load(Ordering::SeqCst) {
                return false;
            }
            waiting = self
                .changed
                .wait(waiting)
                .unwrap_or_else(PoisonError::into_inner);
        }
        if closing.load(Ordering::SeqCst) {
            return false;
        }
        waiting.bytes += size;
        waiting.items.push_back(item);
        self.changed.notify_all();
        true
    }

    /// The FRONT item, once it is due; `None` once the connection is closing.
    fn pop_due(&self, closing: &AtomicBool) -> Option<Item> {
        let mut waiting = lock(&self.waiting);
        loop {
            if closing.load(Ordering::SeqCst) {
                return None;
            }
            let wait = match waiting.items.front().map(Item::release) {
                None => None,
                Some(release) => {
                    let now = Instant::now();
                    if release <= now {
                        let item = waiting.items.pop_front()?;
                        waiting.bytes -= item.size();
                        self.changed.notify_all();
                        return Some(item);
                    }
                    Some(release - now)
                }
            };
            waiting = match wait {
                None => self
                    .changed
                    .wait(waiting)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(wait) => {
                    self.changed
                        .wait_timeout(waiting, wait)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }

    /// Wake whoever waits (the connection is closing). Taking the lock first means a waiter
    /// either sees the closing flag or is already waiting and gets the notice.
    fn wake(&self) {
        let _waiting = lock(&self.waiting);
        self.changed.notify_all();
    }
}

/// One client connection.
struct Conn {
    id: u64,
    peer: SocketAddr,
    opened: Instant,
    /// Accepted under `hold`: never connected upstream; closed when the hold ends.
    no_upstream: bool,
    /// Let through by `cut-after`: how many it had left to let through after this one.
    cut_after_left: Option<u64>,
    /// The connection's two sockets. ONE handle each (no `try_clone`), shared through `Arc` by
    /// the workers, the coordinator and this field: a close shuts that very handle down, and
    /// the socket itself is closed when the last holder lets go ([`Conn::release`] is this
    /// field's).
    sockets: Mutex<Sockets>,
    /// Copied from [`Config::close_without_shutdown`] (inverted).
    shutdown_on_close: bool,
    /// Set — under the state lock — when the connection is being closed: from then on none of
    /// its bytes is passed on.
    closing: AtomicBool,
    /// Why it was closed; the first reason given stays.
    reason: OnceLock<String>,
    /// Changed only under the state lock (by [`Shared::decide`]), by [`Dir::index`].
    bytes: [AtomicU64; 2],
    dropped: [AtomicU64; 2],
    queues: [Queue; 2],
    /// To the connection's coordinator.
    events: mpsc::Sender<Event>,
}

#[derive(Default)]
struct Sockets {
    client: Option<Arc<TcpStream>>,
    upstream: Option<Arc<TcpStream>>,
}

impl Conn {
    fn closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    /// Let go of this connection's own hold on its sockets. Called by the coordinator once
    /// its workers have ended and it has dropped its own handles: the sockets are closed here
    /// (the peers see the end even where `shutdown()` showed them nothing).
    fn release(&self) {
        *lock(&self.sockets) = Sockets::default();
    }

    fn dropped_any(&self) -> bool {
        self.dropped.iter().any(|d| d.load(Ordering::SeqCst) > 0)
    }

    /// For its open line: ` (cut-after: let through, N left)`, or nothing.
    fn admitted_note(&self) -> String {
        self.cut_after_left.map_or_else(String::new, |left| {
            format!(" (cut-after: let through, {left} left)")
        })
    }

    fn counts(&self) -> String {
        let get = |a: &AtomicU64| a.load(Ordering::SeqCst);
        format!(
            "c2s={} s2c={} dropped_c2s={} dropped_s2c={}",
            get(&self.bytes[0]),
            get(&self.bytes[1]),
            get(&self.dropped[0]),
            get(&self.dropped[1])
        )
    }
}

/// A connection's four workers.
#[derive(Debug, Clone, Copy)]
enum Role {
    Read(Dir),
    Write(Dir),
}

impl Role {
    fn thread_name(self, id: u64) -> String {
        match self {
            Role::Read(dir) => format!("{}-read-{id}", dir.name()),
            Role::Write(dir) => format!("{}-write-{id}", dir.name()),
        }
    }

    /// The peer whose socket this worker uses: where its failure is.
    fn side(self) -> &'static str {
        match self {
            Role::Read(Dir::C2s) | Role::Write(Dir::S2c) => "client",
            Role::Read(Dir::S2c) | Role::Write(Dir::C2s) => "server",
        }
    }
}

/// How a worker ended.
enum Ended {
    /// Reader: its socket ended (the end was queued). Writer: the end was passed on.
    Eof,
    Failed(String),
    /// The connection was closed under it.
    Closed,
}

/// What wakes a connection's coordinator.
enum Event {
    Ended(Role, Ended),
    /// The relay closed the connection (a mode change, a stop).
    Close,
}

/// A due chunk's fate.
enum Decision {
    Forward,
    Drop,
    /// The connection is closing: stop.
    Stop,
}

struct State {
    mode: Mode,
    since: SystemTime,
    counters: Counters,
    conns: BTreeMap<u64, Arc<Conn>>,
}

struct Shared {
    upstream_name: String,
    upstream: Vec<SocketAddr>,
    connect_timeout: Duration,
    grace: Duration,
    log: Log,
    close_without_shutdown: bool,
    stopping: AtomicBool,
    next_id: AtomicU64,
    state: Mutex<State>,
    state_changed: Condvar,
}

/// Close `conn`; the caller holds the state lock (`_held` is the proof). From now on none of
/// its bytes is passed on ([`Shared::decide`] checks the flag under the same lock). Shuts
/// both sockets down (where the platform honours it the peers see the end at once) and wakes
/// its writers and its coordinator; its readers see the flag within [`READ_POLL`]. Once they
/// have all ended, the coordinator drops the last handles: the sockets are CLOSED, which every
/// platform shows the peers. `true` if this call closed it.
fn close_locked(_held: &State, conn: &Conn, reason: &str) -> bool {
    let _ = conn.reason.set(reason.to_owned());
    if conn.closing.swap(true, Ordering::SeqCst) {
        return false;
    }
    if conn.shutdown_on_close {
        let sockets = lock(&conn.sockets);
        for socket in [&sockets.client, &sockets.upstream].into_iter().flatten() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
    for queue in &conn.queues {
        queue.wake();
    }
    let _ = conn.events.send(Event::Close);
    true
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn mode(&self) -> Mode {
        self.state().mode
    }

    fn status(&self) -> Status {
        let state = self.state();
        let mut open_connections = 0;
        let mut open_with_dropped_bytes = 0;
        for conn in state.conns.values().filter(|c| !c.closing()) {
            open_connections += 1;
            if conn.dropped_any() {
                open_with_dropped_bytes += 1;
            }
        }
        Status {
            mode: state.mode,
            since: state.since,
            open_connections,
            open_with_dropped_bytes,
            counters: state.counters,
        }
    }

    /// Set the mode; the counters start again (and so does a `cut-after` count: the mode
    /// carries it). Under `cut` and `cut-after` every connection is closed. Leaving a mode
    /// that drops bytes (`mute-answers`, `mute-requests`, `hold`) for another mode closes every
    /// connection that dropped at least one byte — its TLS stream is broken for good — and
    /// every connection accepted during `hold` (it has no upstream). Connections that dropped
    /// nothing carry on.
    fn set_mode(&self, mode: Mode) -> ModeChange {
        let mut state = self.state();
        let was = state.mode;
        state.mode = mode;
        state.since = SystemTime::now();
        state.counters = Counters::default();
        let leaving_drops = was != mode && was.drops_bytes();
        let mut closed = 0;
        for conn in state.conns.values() {
            let reason = match mode {
                Mode::Cut => Some("cut"),
                Mode::CutAfter(_) => Some("cut-after"),
                _ if leaving_drops && conn.dropped_any() => Some("dropped-bytes"),
                _ if leaving_drops && conn.no_upstream => Some("hold-ended"),
                _ => None,
            };
            if let Some(reason) = reason {
                if close_locked(&state, conn, reason) {
                    closed += 1;
                }
            }
        }
        drop(state);
        let text = match mode {
            Mode::Cut => format!(
                "mode {was} -> {mode}: closed {closed} open connection(s); new ones are \
                 accepted and closed at once"
            ),
            Mode::CutAfter(left) => format!(
                "mode {was} -> {mode}: closed {closed} open connection(s); the next {left} new \
                 one(s) are let through, every later one is accepted and closed at once"
            ),
            _ if leaving_drops => format!(
                "mode {was} -> {mode}: closed {closed} connection(s) that dropped bytes or had \
                 no upstream"
            ),
            _ => format!("mode {was} -> {mode}"),
        };
        self.log.line(mode, &text);
        ModeChange { was, mode, closed }
    }

    /// The fate of a due chunk, decided AND counted under the state lock — so a mode change
    /// sees every drop that happened before it and closes that connection before any later
    /// byte of it can be passed on.
    fn decide(&self, conn: &Conn, dir: Dir, len: usize) -> Decision {
        let mut state = self.state();
        if conn.closing() {
            return Decision::Stop;
        }
        let i = dir.index();
        let len = len as u64;
        if state.mode.forwards(dir) {
            if conn.no_upstream {
                // Cannot happen: the end of the hold closed it under this lock.
                return Decision::Stop;
            }
            state.counters.bytes[i] += len;
            conn.bytes[i].fetch_add(len, Ordering::SeqCst);
            Decision::Forward
        } else if state.mode == Mode::Cut {
            Decision::Stop
        } else {
            state.counters.dropped[i] += len;
            conn.dropped[i].fetch_add(len, Ordering::SeqCst);
            Decision::Drop
        }
    }

    fn close(&self, conn: &Conn, reason: &str) {
        let state = self.state();
        close_locked(&state, conn, reason);
    }

    /// The connection is over: log its close with its counters, then forget it (in that
    /// order, so a stop's last line comes after every connection's).
    fn finish(&self, conn: &Conn, left_behind: u32) {
        let reason = conn.reason.get().map_or("closed", String::as_str);
        let left = if left_behind > 0 {
            format!(" ({left_behind} worker(s) left to end with their sockets)")
        } else {
            String::new()
        };
        self.log.line(
            self.mode(),
            &format!(
                "conn {} close reason={reason} {} open_for={:.3}s{left}",
                conn.id,
                conn.counts(),
                conn.opened.elapsed().as_secs_f64()
            ),
        );
        let mut state = self.state();
        state.conns.remove(&conn.id);
        self.state_changed.notify_all();
    }

    /// One control command → one answer line.
    fn execute(&self, command: &str) -> String {
        if command == "status" {
            return self.status().to_json(&self.upstream_name);
        }
        match Mode::parse(command) {
            Ok(mode) => self.set_mode(mode).to_json(),
            Err(e) => control::error_json(&e),
        }
    }
}

/// A running relay. Dropping it stops it as [`Relay::stop`] does.
pub struct Relay {
    shared: Arc<Shared>,
    listen: SocketAddr,
    control: SocketAddr,
    accept_done: Option<mpsc::Receiver<()>>,
    control_done: Option<mpsc::Receiver<()>>,
    report: Option<StopReport>,
}

impl Relay {
    /// Bind both listeners (an error if either cannot be bound), log the start, start
    /// accepting. The mode is `pass`.
    pub fn start(config: Config) -> io::Result<Self> {
        let clients = bind(config.listen, "--listen")?;
        let controls = bind(config.control, "--control")?;
        let listen = clients.local_addr()?;
        let control = controls.local_addr()?;
        let log = Log::open(config.log_file.as_deref(), config.log_stdout)?;
        let shared = Arc::new(Shared {
            upstream_name: config.upstream_name.clone(),
            upstream: config.upstream.clone(),
            connect_timeout: config.connect_timeout,
            grace: config.half_close_grace,
            log,
            close_without_shutdown: config.close_without_shutdown,
            stopping: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            state: Mutex::new(State {
                mode: Mode::Pass,
                since: SystemTime::now(),
                counters: Counters::default(),
                conns: BTreeMap::new(),
            }),
            state_changed: Condvar::new(),
        });
        let resolved: Vec<String> = config.upstream.iter().map(|a| a.to_string()).collect();
        shared.log.line(
            Mode::Pass,
            &format!(
                "start listen={listen} control={control} upstream={} -> {} (resolved once, at \
                 start) pid={}",
                config.upstream_name,
                resolved.join(", "),
                std::process::id()
            ),
        );
        let accept_done = spawn_listener("accept", &shared, clients, accept_loop)?;
        let control_done = spawn_listener("control", &shared, controls, control_loop)?;
        Ok(Self {
            shared,
            listen,
            control,
            accept_done: Some(accept_done),
            control_done: Some(control_done),
            report: None,
        })
    }

    /// Where clients connect.
    pub fn listen_addr(&self) -> SocketAddr {
        self.listen
    }

    /// Where `ctl` connects.
    pub fn control_addr(&self) -> SocketAddr {
        self.control
    }

    pub fn status(&self) -> Status {
        self.shared.status()
    }

    pub fn set_mode(&self, mode: Mode) -> ModeChange {
        self.shared.set_mode(mode)
    }

    /// A control command, as the control port takes it.
    pub fn execute(&self, command: &str) -> String {
        self.shared.execute(command)
    }

    /// Stop: refuse new clients, close every connection (both sockets shut down), wait —
    /// bounded — until each is logged closed and the listeners are gone.
    pub fn stop(mut self) -> StopReport {
        self.shutdown()
    }

    fn shutdown(&mut self) -> StopReport {
        if let Some(report) = self.report {
            return report;
        }
        let shared = Arc::clone(&self.shared);
        let mode = {
            let state = shared.state();
            shared.stopping.store(true, Ordering::SeqCst);
            for conn in state.conns.values() {
                close_locked(&state, conn, "stop");
            }
            state.mode
        };
        // The listeners are blocked in `accept`: a connection of our own wakes each; it sees
        // the stop and returns.
        for address in [self.listen, self.control] {
            let _ = TcpStream::connect_timeout(&address, WAKE_TIMEOUT);
        }
        let connections_closed = {
            let state = shared.state();
            let (state, _) = shared
                .state_changed
                .wait_timeout_while(state, STOP_WAIT, |s| !s.conns.is_empty())
                .unwrap_or_else(PoisonError::into_inner);
            state.conns.is_empty()
        };
        let listeners_closed = [self.accept_done.take(), self.control_done.take()]
            .into_iter()
            .all(|done| done.is_some_and(|d| d.recv_timeout(LISTENER_STOP_WAIT).is_ok()));
        shared.log.line(
            mode,
            &format!(
                "stopped (connections closed: {connections_closed}, listeners closed: \
                 {listeners_closed})"
            ),
        );
        let report = StopReport {
            connections_closed,
            listeners_closed,
        };
        self.report = Some(report);
        report
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn bind(address: SocketAddr, flag: &str) -> io::Result<TcpListener> {
    TcpListener::bind(address)
        .map_err(|e| io::Error::new(e.kind(), format!("{flag} {address}: {e}")))
}

fn spawn_listener(
    name: &str,
    shared: &Arc<Shared>,
    listener: TcpListener,
    serve: fn(&Arc<Shared>, &TcpListener),
) -> io::Result<mpsc::Receiver<()>> {
    let (done, finished) = mpsc::channel();
    let shared = Arc::clone(shared);
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            serve(&shared, &listener);
            let _ = done.send(());
        })?;
    Ok(finished)
}

fn accept_loop(shared: &Arc<Shared>, listener: &TcpListener) {
    let mut failing = false;
    loop {
        let accepted = listener.accept();
        if shared.stopping.load(Ordering::SeqCst) {
            return;
        }
        match accepted {
            Ok((client, peer)) => {
                failing = false;
                admit(shared, client, peer);
            }
            Err(e) => {
                if !failing {
                    failing = true;
                    shared
                        .log
                        .line(shared.mode(), &format!("accept failed: {e} (trying again)"));
                }
                std::thread::sleep(ACCEPT_RETRY);
            }
        }
    }
}

fn control_loop(shared: &Arc<Shared>, listener: &TcpListener) {
    loop {
        let accepted = listener.accept();
        if shared.stopping.load(Ordering::SeqCst) {
            return;
        }
        match accepted {
            Ok((stream, _)) => {
                let _ = control::serve(stream, |command| shared.execute(command));
            }
            Err(_) => std::thread::sleep(ACCEPT_RETRY),
        }
    }
}

/// A client was accepted. Under `cut` — and under `cut-after` once its count is used up — it
/// is closed at once; under `cut-after` with connections left to let through it takes one
/// (the count goes down, under the state lock); otherwise it is registered (under `hold`:
/// without an upstream) and served on a thread of its own.
fn admit(shared: &Arc<Shared>, client: TcpStream, peer: SocketAddr) {
    let id = shared.next_id.fetch_add(1, Ordering::SeqCst);
    let (events, woken) = mpsc::channel();
    let mut state = shared.state();
    if shared.stopping.load(Ordering::SeqCst) {
        return;
    }
    state.counters.accepted += 1;
    let cut_after_left = match &mut state.mode {
        Mode::CutAfter(left) if *left > 0 => {
            *left -= 1;
            Some(*left)
        }
        _ => None,
    };
    let mode = state.mode;
    let refused = match mode {
        Mode::Cut => Some("mode cut"),
        Mode::CutAfter(_) if cut_after_left.is_none() => Some("mode cut-after, none left"),
        _ => None,
    };
    if let Some(why) = refused {
        drop(state);
        let _ = client.shutdown(Shutdown::Both);
        drop(client);
        let text = format!("conn {id} refused peer={peer}: {why} (closed at once)");
        shared.log.line(mode, &text);
        return;
    }
    let client = Arc::new(client);
    let conn = Arc::new(Conn {
        id,
        peer,
        opened: Instant::now(),
        no_upstream: mode == Mode::Hold,
        cut_after_left,
        sockets: Mutex::new(Sockets {
            client: Some(Arc::clone(&client)),
            upstream: None,
        }),
        shutdown_on_close: !shared.close_without_shutdown,
        closing: AtomicBool::new(false),
        reason: OnceLock::new(),
        bytes: Default::default(),
        dropped: Default::default(),
        queues: Default::default(),
        events,
    });
    state.conns.insert(id, Arc::clone(&conn));
    drop(state);
    let worker_shared = Arc::clone(shared);
    let worker_conn = Arc::clone(&conn);
    let spawned = std::thread::Builder::new()
        .name(format!("conn-{id}"))
        .spawn(move || serve(&worker_shared, &worker_conn, client, woken));
    if let Err(e) = spawned {
        shared.close(
            &conn,
            &format!("internal-error (cannot start a thread: {e})"),
        );
        conn.release();
        shared.finish(&conn, 0);
    }
}

fn connect_upstream(addresses: &[SocketAddr], timeout: Duration) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no upstream address");
    for address in addresses {
        match TcpStream::connect_timeout(address, timeout) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(e) => last = io::Error::new(e.kind(), format!("{address}: {e}")),
        }
    }
    Err(last)
}

/// A connection's coordinator: connect upstream, start the workers, wait for the end, close,
/// wait (bounded) for the workers, drop every handle it and the connection hold — the
/// sockets are closed there — and log.
fn serve(
    shared: &Arc<Shared>,
    conn: &Arc<Conn>,
    client: Arc<TcpStream>,
    woken: mpsc::Receiver<Event>,
) {
    let _ = client.set_nodelay(true);
    let _ = client.set_read_timeout(Some(READ_POLL));
    if conn.closing() {
        // Closed (a `cut`, a stop) before it was served: no upstream connection for it.
        drop(client);
        conn.release();
        shared.finish(conn, 0);
        return;
    }
    let upstream = if conn.no_upstream {
        None
    } else {
        match connect_upstream(&shared.upstream, shared.connect_timeout) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(READ_POLL));
                Some(Arc::new(stream))
            }
            Err(e) => {
                let text = format!(
                    "conn {} open peer={} upstream UNREACHABLE: {e}{}",
                    conn.id,
                    conn.peer,
                    conn.admitted_note()
                );
                shared.log.line(shared.mode(), &text);
                shared.close(conn, "upstream-unreachable");
                drop(client);
                conn.release();
                shared.finish(conn, 0);
                return;
            }
        }
    };
    // Published under the state lock: a close either sees this socket (and shuts it down) or
    // came first and is seen here.
    let closed_meanwhile = {
        let _state = shared.state();
        lock(&conn.sockets).upstream = upstream.clone();
        conn.closing()
    };
    let target = match &upstream {
        Some(stream) => stream
            .peer_addr()
            .map_or_else(|_| "?".to_owned(), |a| a.to_string()),
        None => "none (accepted under hold: never connected)".to_owned(),
    };
    let text = format!(
        "conn {} open peer={} upstream={target}{}",
        conn.id,
        conn.peer,
        conn.admitted_note()
    );
    shared.log.line(shared.mode(), &text);
    if closed_meanwhile {
        drop(client);
        drop(upstream);
        conn.release();
        shared.finish(conn, 0);
        return;
    }

    let mut workers = Workers::default();
    workers.start_direction(
        shared,
        conn,
        Dir::C2s,
        Arc::clone(&client),
        upstream.clone(),
    );
    if let Some(stream) = &upstream {
        workers.start_direction(
            shared,
            conn,
            Dir::S2c,
            Arc::clone(stream),
            Some(Arc::clone(&client)),
        );
    }
    let reason = watch(shared, &woken, &mut workers, upstream.is_some());
    shared.close(conn, &reason);
    let deadline = Instant::now() + CLOSE_WAIT;
    while workers.running > 0 {
        match woken.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Event::Ended(..)) => workers.running -= 1,
            Ok(Event::Close) => {}
            Err(_) => break,
        }
    }
    // The workers are gone (each dropped its handles): with these, the last ones go, and the
    // sockets are closed — the peers see the end on every platform.
    drop(client);
    drop(upstream);
    conn.release();
    shared.finish(conn, workers.running);
}

/// The workers started for a connection.
#[derive(Default)]
struct Workers {
    running: u32,
    failed: Option<String>,
}

impl Workers {
    fn start(&mut self, conn: &Conn, role: Role, work: impl FnOnce() -> Ended + Send + 'static) {
        let events = conn.events.clone();
        let spawned = std::thread::Builder::new()
            .name(role.thread_name(conn.id))
            .spawn(move || {
                let ended = catch_unwind(AssertUnwindSafe(work))
                    .unwrap_or_else(|_| Ended::Failed("the worker panicked".to_owned()));
                let _ = events.send(Event::Ended(role, ended));
            });
        match spawned {
            Ok(_) => self.running += 1,
            Err(e) => {
                let text = format!("cannot start {}: {e}", role.thread_name(conn.id));
                self.failed.get_or_insert(text);
            }
        }
    }

    /// The reader and the writer of one direction.
    fn start_direction(
        &mut self,
        shared: &Arc<Shared>,
        conn: &Arc<Conn>,
        dir: Dir,
        src: Arc<TcpStream>,
        dst: Option<Arc<TcpStream>>,
    ) {
        let (s, c) = (Arc::clone(shared), Arc::clone(conn));
        self.start(conn, Role::Read(dir), move || read_side(&s, &c, dir, src));
        let (s, c) = (Arc::clone(shared), Arc::clone(conn));
        self.start(conn, Role::Write(dir), move || write_side(&s, &c, dir, dst));
    }
}

/// Wait until the connection is over; why.
fn watch(
    shared: &Shared,
    woken: &mpsc::Receiver<Event>,
    workers: &mut Workers,
    two_ways: bool,
) -> String {
    if let Some(failed) = workers.failed.take() {
        return format!("internal-error ({failed})");
    }
    let mut passed_on = [false; 2];
    let mut first_end: Option<&'static str> = None;
    let mut grace_until: Option<Instant> = None;
    loop {
        let event = match grace_until {
            None => woken
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            Some(until) => woken.recv_timeout(until.saturating_duration_since(Instant::now())),
        };
        match event {
            Ok(Event::Ended(role, ended)) => {
                workers.running -= 1;
                match ended {
                    Ended::Failed(text) => return format!("{}-error ({text})", role.side()),
                    Ended::Eof => match role {
                        Role::Read(dir) => {
                            first_end.get_or_insert(match dir {
                                Dir::C2s => "client-closed",
                                Dir::S2c => "server-closed",
                            });
                        }
                        Role::Write(dir) => {
                            passed_on[dir.index()] = true;
                            if passed_on[0] && (passed_on[1] || !two_ways) {
                                return first_end.unwrap_or("closed").to_owned();
                            }
                            grace_until.get_or_insert(Instant::now() + shared.grace);
                        }
                    },
                    Ended::Closed => {}
                }
            }
            Ok(Event::Close) => return "closed".to_owned(),
            Err(mpsc::RecvTimeoutError::Timeout) => return "half-close-timeout".to_owned(),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return "internal-error (no events)".to_owned();
            }
        }
    }
}

/// Read `src` and queue every chunk, stamped with its release time: when it was read, plus
/// the delay if the mode is `delay` at that moment. The mode is not otherwise looked at here.
///
/// It never blocks without a limit: it waits for bytes with a `peek` bounded by
/// [`READ_POLL`] (the socket's read timeout) and, each time that wait times out, looks
/// whether the connection is being closed — then it ends and lets go of its handle. Nothing
/// has to wake it: on Windows shutting a socket down does not wake a read blocked on it in
/// another thread, and a reader stuck there would keep the socket open, so the peer would
/// never see the close. The wait is a PEEK because Windows documents that a receive which
/// times out may lose the bytes arriving at that moment; a peek takes nothing off the socket.
/// The `read` that follows a successful peek finds the bytes there and returns at once.
fn read_side(shared: &Shared, conn: &Conn, dir: Dir, src: Arc<TcpStream>) -> Ended {
    let queue = &conn.queues[dir.index()];
    let mut buffer = vec![0u8; READ_BUFFER];
    let mut probe = [0u8; 1];
    let mut reader: &TcpStream = &src;
    loop {
        let waited = match src.peek(&mut probe) {
            Ok(0) => Ok(0),
            Ok(_) => reader.read(&mut buffer),
            Err(e) => Err(e),
        };
        let count = match waited {
            Ok(0) => {
                if conn.closing() {
                    return Ended::Closed;
                }
                let release = Instant::now() + shared.mode().delay();
                queue.push(Item::End { release }, &conn.closing);
                return Ended::Eof;
            }
            Ok(count) => count,
            Err(e) if is_wait_over(&e) => {
                if conn.closing() {
                    return Ended::Closed;
                }
                continue;
            }
            Err(e) => {
                return if conn.closing() {
                    Ended::Closed
                } else {
                    Ended::Failed(format!("read: {e}"))
                };
            }
        };
        let read_at = Instant::now();
        let release = read_at + shared.mode().delay();
        let chunk = Item::Chunk {
            release,
            bytes: buffer[..count].to_vec(),
        };
        if !queue.push(chunk, &conn.closing) {
            return Ended::Closed;
        }
    }
}

/// A wait that ended without bytes and without an error of the socket: the read timeout
/// (`WouldBlock` on Unix, `TimedOut` on Windows) or a signal.
fn is_wait_over(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

/// Take the queue's front item once it is due; decide its fate under the mode in force NOW;
/// pass it on or drop it. An end of stream is passed on (after everything before it) in
/// every mode: the relay never keeps alive a connection one side has closed.
fn write_side(shared: &Shared, conn: &Conn, dir: Dir, dst: Option<Arc<TcpStream>>) -> Ended {
    let queue = &conn.queues[dir.index()];
    loop {
        let Some(item) = queue.pop_due(&conn.closing) else {
            return Ended::Closed;
        };
        let bytes = match item {
            Item::End { .. } => {
                if let Some(dst) = &dst {
                    let _ = dst.shutdown(Shutdown::Write);
                }
                return Ended::Eof;
            }
            Item::Chunk { bytes, .. } => bytes,
        };
        match shared.decide(conn, dir, bytes.len()) {
            Decision::Forward => {
                let Some(dst) = dst.as_deref() else {
                    return Ended::Closed;
                };
                let mut writer: &TcpStream = dst;
                if let Err(e) = writer.write_all(&bytes) {
                    return if conn.closing() {
                        Ended::Closed
                    } else {
                        Ended::Failed(format!("write: {e}"))
                    };
                }
            }
            Decision::Drop => {}
            Decision::Stop => return Ended::Closed,
        }
    }
}
