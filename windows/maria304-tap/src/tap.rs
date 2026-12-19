//! The tap itself: one listener, one client at a time, one device connection per client, two
//! forwarding threads per connection.
//!
//! Threads:
//!
//! * `accept` — binds the listening address (retrying every 2 s while it cannot: the status
//!   shows why), accepts clients. A client that arrives while another is served is closed at
//!   once (`refused_second_client`), as the device itself admits one client at a time. After
//!   [`ACCEPT_ERRORS_BEFORE_REBIND`] failed accepts in a row the listening socket is closed and
//!   bound again (`listener_reset`); while it is down the heartbeat says `listening: null`.
//! * `conn-<n>` — one per served client: opens the device connection (timeout
//!   [`Config::connect_timeout`]; on failure the client is closed — `device_unreachable`),
//!   starts the two forwarding threads and waits for them. When one direction ends with an
//!   end-of-stream the other may run on as long as it keeps forwarding: it is closed only
//!   after [`HALF_CLOSE_GRACE`] without a byte (a peer that half-closed may still be
//!   answered, however long the answer). When one ends with an error, or the other stays
//!   silent past the grace, both sockets are shut down. A session where neither side ended
//!   is never timed out. The device connection lives exactly as long as the client's.
//! * `c2d-<n>`, `d2c-<n>` — read from one socket, write the bytes to the other (`write_all`,
//!   nothing held back, `TCP_NODELAY` on both), THEN offer a copy to the spool. An
//!   end-of-stream is passed on as one (`shutdown(Write)`) after everything before it.
//! * `spool-writer`, `heartbeat` — see [`crate::spool`] and [`crate::heartbeat`].
//!
//! In the serial mode ([`Config::serial`]) there is no listener: the `serial` thread of
//! [`crate::serial`] keeps the two COM ports open and relays between them, with the same spool
//! writer, heartbeat and stop.
//!
//! Nothing here ever writes a byte to the device that 1C did not send.

use std::io::{self, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs,
};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use crate::heartbeat::{kind, Beat, Identity, SerialIdentity, Snapshot, Stats, Ticker};
use crate::redact::Redactor;
use crate::serial::{self, Opener, SerialConfig};
use crate::spool::{self, panic_text, Dir, Item, Recorder, Writer, WriterHooks};
use crate::stop::Stop;

/// Where 1C connects unless told otherwise: loopback only.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:9104";
/// How long the device may take to accept the connection.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// One read: the most bytes forwarded (and recorded) at once.
pub const READ_BUFFER: usize = 16 * 1024;
/// After one direction ended with an end-of-stream, how long the other may stay silent before
/// both are closed (every byte it forwards starts the period again).
pub const HALF_CLOSE_GRACE: Duration = Duration::from_secs(5);
/// Failed accepts in a row after which the listening socket is closed and bound again.
pub const ACCEPT_ERRORS_BEFORE_REBIND: u32 = 10;
/// After both sockets were shut down, how long a forwarding thread may take to notice.
const CLOSE_WAIT: Duration = Duration::from_secs(1);
const BIND_RETRY: Duration = Duration::from_secs(2);
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
const STOP_SESSION_WAIT: Duration = Duration::from_secs(3);
const STOP_ACCEPT_WAIT: Duration = Duration::from_secs(2);
const STOP_WRITER_WAIT: Duration = Duration::from_secs(5);
const STOP_HEARTBEAT_WAIT: Duration = Duration::from_secs(2);

/// What the tap is told.
#[derive(Debug, Clone)]
pub struct Config {
    /// `IP:port` to listen on.
    pub listen: String,
    /// The device, `host:port`.
    pub device: String,
    /// Spool files and the heartbeat go here.
    pub spool_dir: PathBuf,
    /// A second folder the heartbeat is also written to (`--heartbeat-dir`: the companions
    /// folder the gateway reads); `None`: only the spool folder's.
    pub heartbeat_dir: Option<PathBuf>,
    pub connect_timeout: Duration,
    /// The serial mode's ports; `None`: the TCP mode (`listen`, `device`). In the serial mode
    /// `listen` and `device` hold the two port names (the heartbeat's `listen`, `device`).
    pub serial: Option<SerialConfig>,
    /// The service's name when the service manager runs the tap (`service run`; the
    /// heartbeat's `service`); `None` in a console.
    pub service_name: Option<String>,
    /// Test hooks; all off in the program.
    pub hooks: Hooks,
}

impl Config {
    pub fn new(device: impl Into<String>, spool_dir: impl Into<PathBuf>) -> Self {
        Self {
            listen: DEFAULT_LISTEN.to_owned(),
            device: device.into(),
            spool_dir: spool_dir.into(),
            heartbeat_dir: None,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            serial: None,
            service_name: None,
            hooks: Hooks::default(),
        }
    }

    /// The serial mode: relay between `serial.listen_port` (the tap's end of the virtual
    /// pair) and `serial.device_port` (the register's).
    pub fn serial(serial: SerialConfig, spool_dir: impl Into<PathBuf>) -> Self {
        let mut config = Self::new(serial.device_port.clone(), spool_dir);
        config.listen.clone_from(&serial.listen_port);
        config.serial = Some(serial);
        config
    }
}

/// Test hooks (the command line never sets them).
#[derive(Debug, Clone, Default)]
pub struct Hooks {
    pub writer: WriterHooks,
    pub queue_capacity: Option<usize>,
    pub heartbeat_every: Option<Duration>,
    pub half_close_grace: Option<Duration>,
    /// How long to wait between failed binds — in the serial mode between attempts to open a
    /// port (default 2 s).
    pub bind_retry: Option<Duration>,
    /// Listener failures to inject.
    pub faults: Option<Arc<Faults>>,
    /// The tap's own `shutdown` of the sockets being served does nothing, so a forwarding
    /// thread blocked in a read is never woken by it — what Windows does to a read blocked in
    /// another thread, made to happen on any system (stronger: not even the FIN goes out).
    pub sockets_do_not_wake: bool,
    /// Serial mode: open ports with this instead of the system's COM ports.
    pub serial_opener: Option<Arc<dyn Opener>>,
    /// Serial mode: how long a line watcher waits for an event before it looks anyway
    /// (default [`serial::relay::WATCH_TICK`]).
    pub serial_watch_tick: Option<Duration>,
}

/// Listener failures a test injects (the program never does).
#[derive(Debug, Default)]
pub struct Faults {
    /// The next this-many accepted connections are closed and reported as failed accepts.
    pub fail_accepts: AtomicU64,
    /// The next this-many binds fail.
    pub fail_binds: AtomicU64,
}

impl Faults {
    /// Use up one of `counter`'s failures; `true` if there was one.
    fn take(counter: &AtomicU64) -> bool {
        counter
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
    }
}

/// How a stop went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopReport {
    /// The connection being served (if any) ended in time.
    pub session_closed: bool,
    /// The listener was closed in time.
    pub accept_ended: bool,
    /// The spool writer wrote what was queued and synced in time.
    pub spool_flushed: bool,
}

#[derive(Default)]
struct Slot {
    busy: bool,
    active: Option<Arc<Active>>,
}

/// Clones of the sockets being served, so a stop (or a panic) can shut them down, and the
/// session's own wake-up channel, so a stop reaches its coordinator whatever the forwarding
/// threads are doing.
struct Active {
    client: Option<TcpStream>,
    device: Option<TcpStream>,
    wake: Option<mpsc::Sender<Wake>>,
}

impl Active {
    fn close(&self, shared: &Shared) {
        if shared.sockets_do_not_wake {
            return;
        }
        for socket in [&self.client, &self.device].into_iter().flatten() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    /// The tap is stopping: shut both sockets down and tell the coordinator. On Linux the
    /// shutdown alone would do (it wakes a read blocked on the socket); on Windows it does not
    /// wake one, so the coordinator is told directly and does not wait for the forwarding
    /// threads beyond [`CLOSE_WAIT`].
    fn stop(&self, shared: &Shared) {
        self.close(shared);
        if let Some(wake) = &self.wake {
            let _ = wake.send(Wake::Stop);
        }
    }
}

struct Shared {
    device: String,
    connect_timeout: Duration,
    grace: Duration,
    bind_retry: Duration,
    faults: Option<Arc<Faults>>,
    /// Test hook: the tap's own shutdowns do nothing (forwarding threads stay blocked).
    sockets_do_not_wake: bool,
    stats: Arc<Stats>,
    stop: Stop,
    recorder: Recorder,
    poke: mpsc::Sender<Beat>,
    next_conn: AtomicU64,
    slot: Mutex<Slot>,
    slot_changed: Condvar,
    bound: Mutex<Option<SocketAddr>>,
    bound_changed: Condvar,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn poke(&self) {
        let _ = self.poke.send(Beat::Now);
    }

    fn set_bound(&self, address: Option<SocketAddr>) {
        *lock(&self.bound) = address;
        self.stats.set_listening(address.map(|a| a.to_string()));
        self.bound_changed.notify_all();
        self.poke();
    }

    /// The client's slot is free again: close whatever is left, say so.
    fn release_slot(&self) {
        let active = {
            let mut slot = lock(&self.slot);
            slot.busy = false;
            slot.active.take()
        };
        if let Some(active) = active {
            active.close(self);
        }
        self.stats.set_connected(None);
        self.slot_changed.notify_all();
        self.poke();
    }

    fn wait_idle(&self, wait: Duration) -> bool {
        let slot = lock(&self.slot);
        let (slot, _) = self
            .slot_changed
            .wait_timeout_while(slot, wait, |s| s.busy)
            .unwrap_or_else(PoisonError::into_inner);
        !slot.busy
    }
}

/// Releases the slot when a connection's thread ends — normally or by a panic.
struct SlotGuard(Arc<Shared>);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.0.release_slot();
    }
}

/// A running tap. Dropping it stops it as [`Tap::stop`] does.
pub struct Tap {
    shared: Arc<Shared>,
    accept_done: Option<mpsc::Receiver<()>>,
    /// Serial mode: the relay's end, and whether its link closed in time.
    serial_done: Option<mpsc::Receiver<bool>>,
    writer: Option<Writer>,
    ticker: Option<Ticker>,
    spool_dir: PathBuf,
    report: Option<StopReport>,
}

impl Tap {
    /// Start the tap: spool writer, heartbeat, listener. Returns at once; the listener may
    /// still be binding — see [`Tap::local_addr`].
    pub fn start(config: Config) -> io::Result<Self> {
        Self::start_with(config, Stop::new())
    }

    /// As [`Tap::start`], stopped (gracefully) when `stop` is requested and
    /// [`Tap::stop`] is called.
    pub fn start_with(config: Config, stop: Stop) -> io::Result<Self> {
        let stats = Arc::new(Stats::default());
        if let Err(e) = std::fs::create_dir_all(&config.spool_dir) {
            // Not fatal: bytes pass without a spool; the writer keeps trying.
            stats.error(
                kind::SPOOL_WRITE_FAILED,
                &format!("{}: {e}", config.spool_dir.display()),
            );
        }
        let first_conn = spool::first_conn(&config.spool_dir);
        let (recorder, writer) = spool::start(
            config.spool_dir.clone(),
            config
                .hooks
                .queue_capacity
                .unwrap_or(spool::QUEUE_CAPACITY)
                .max(1),
            Arc::clone(&stats),
            config.hooks.writer.clone(),
        )?;
        let identity = Identity {
            pid: std::process::id(),
            started_at: crate::heartbeat::utc_now(),
            listen: config.listen.clone(),
            device: config.device.clone(),
            spool: config.spool_dir.display().to_string(),
            heartbeat_copy: config
                .heartbeat_dir
                .as_ref()
                .map(|dir| dir.display().to_string()),
            service: config.service_name.clone(),
            serial: config.serial.as_ref().map(|serial| SerialIdentity {
                listen_port: serial.listen_port.clone(),
                device_port: serial.device_port.clone(),
                settings: serial.settings.describe(),
            }),
        };
        let ticker = Ticker::spawn(
            &config.spool_dir,
            config.heartbeat_dir.as_deref(),
            identity,
            Arc::clone(&stats),
            config
                .hooks
                .heartbeat_every
                .unwrap_or(crate::heartbeat::EVERY),
        )?;
        let mut start = json!({
            "version": crate::BUILD_IDENTITY,
            "pid": std::process::id(),
            "mode": if config.serial.is_some() { "serial" } else { "tcp" },
            "listen": config.listen,
            "device": config.device,
        });
        if let Some(serial) = &config.serial {
            start["settings"] = json!(serial.settings.describe());
        }
        recorder.event(0, "start", start);
        let shared = Arc::new(Shared {
            device: config.device.clone(),
            connect_timeout: config.connect_timeout,
            grace: config.hooks.half_close_grace.unwrap_or(HALF_CLOSE_GRACE),
            bind_retry: config.hooks.bind_retry.unwrap_or(BIND_RETRY),
            faults: config.hooks.faults.clone(),
            sockets_do_not_wake: config.hooks.sockets_do_not_wake,
            stats,
            stop,
            recorder,
            poke: ticker.poker(),
            next_conn: AtomicU64::new(first_conn),
            slot: Mutex::new(Slot::default()),
            slot_changed: Condvar::new(),
            bound: Mutex::new(None),
            bound_changed: Condvar::new(),
        });
        if let Some(serial_config) = config.serial.clone() {
            let context = serial::relay::Context {
                stats: Arc::clone(&shared.stats),
                recorder: shared.recorder.clone(),
                stop: shared.stop.clone(),
                poke: shared.poke.clone(),
                first_conn,
                opener: config
                    .hooks
                    .serial_opener
                    .clone()
                    .unwrap_or_else(serial::system_opener),
                retry: shared.bind_retry,
                watch_tick: config
                    .hooks
                    .serial_watch_tick
                    .unwrap_or(serial::relay::WATCH_TICK),
            };
            let serial_done = serial::relay::spawn(serial_config, context)?;
            return Ok(Self {
                shared,
                accept_done: None,
                serial_done: Some(serial_done),
                writer: Some(writer),
                ticker: Some(ticker),
                spool_dir: config.spool_dir,
                report: None,
            });
        }
        let (done_tx, accept_done) = mpsc::channel::<()>();
        let accept_shared = Arc::clone(&shared);
        let listen = config.listen.clone();
        std::thread::Builder::new()
            .name("accept".to_owned())
            .spawn(move || {
                accept_loop(&accept_shared, &listen);
                let _ = done_tx.send(());
            })?;
        Ok(Self {
            shared,
            accept_done: Some(accept_done),
            serial_done: None,
            writer: Some(writer),
            ticker: Some(ticker),
            spool_dir: config.spool_dir,
            report: None,
        })
    }

    /// Serial mode: wait up to `wait` until both ports are open; how they are then.
    pub fn wait_ports(&self, wait: Duration) -> crate::heartbeat::SerialState {
        let until = Instant::now() + wait;
        loop {
            let state = self.shared.stats.snapshot().serial;
            let both = state.client.open && state.device.open;
            if both || Instant::now() >= until || self.shared.stop.is_requested() {
                return state;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The address the tap listens on, waiting up to `wait` for the bind.
    pub fn local_addr(&self, wait: Duration) -> Option<SocketAddr> {
        let bound = lock(&self.shared.bound);
        let (bound, _) = self
            .shared
            .bound_changed
            .wait_timeout_while(bound, wait, |b| {
                b.is_none() && !self.shared.stop.is_requested()
            })
            .unwrap_or_else(PoisonError::into_inner);
        *bound
    }

    pub fn stats(&self) -> Snapshot {
        self.shared.stats.snapshot()
    }

    /// The stop this tap obeys.
    pub fn stop_handle(&self) -> Stop {
        self.shared.stop.clone()
    }

    /// Wait up to `wait` until no client is being served.
    pub fn wait_idle(&self, wait: Duration) -> bool {
        self.shared.wait_idle(wait)
    }

    pub fn spool_dir(&self) -> &std::path::Path {
        &self.spool_dir
    }

    /// Stop gracefully: stop accepting, shut down both sockets of the connection being
    /// served, write what is queued to the spool and sync it, write the last heartbeat.
    /// Every wait is bounded: a hung disk or a socket that does not wake cannot hang it.
    pub fn stop(mut self) -> StopReport {
        self.shutdown()
    }

    fn shutdown(&mut self) -> StopReport {
        if let Some(report) = self.report {
            return report;
        }
        let shared = Arc::clone(&self.shared);
        shared.stop.request();
        // The accept loop is blocked in `accept`: one connection of our own wakes it (it
        // sees the stop and closes the listener without serving it).
        let bound = *lock(&shared.bound);
        if let Some(address) = bound {
            let _ = TcpStream::connect_timeout(&wake_target(address), Duration::from_secs(1));
        }
        if let Some(active) = &lock(&shared.slot).active {
            active.stop(&shared);
        }
        let (session_closed, accept_ended) = match self.serial_done.take() {
            // Serial mode: the relay closes its link (bounded) and both ports itself.
            Some(done) => match done.recv_timeout(STOP_SESSION_WAIT + STOP_ACCEPT_WAIT) {
                Ok(link_closed) => (link_closed, true),
                Err(_) => (false, false),
            },
            None => {
                let session_closed = shared.wait_idle(STOP_SESSION_WAIT);
                let accept_ended = self
                    .accept_done
                    .take()
                    .is_some_and(|done| done.recv_timeout(STOP_ACCEPT_WAIT).is_ok());
                (session_closed, accept_ended)
            }
        };
        shared.recorder.event(
            0,
            "stop",
            json!({"session_closed": session_closed, "accept_ended": accept_ended}),
        );
        let spool_flushed = self
            .writer
            .take()
            .is_some_and(|writer| writer.finish(STOP_WRITER_WAIT));
        if let Some(ticker) = self.ticker.take() {
            ticker.finish(STOP_HEARTBEAT_WAIT);
        }
        let report = StopReport {
            session_closed,
            accept_ended,
            spool_flushed,
        };
        self.report = Some(report);
        report
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Run until `stop` is requested, then stop gracefully (the console run and the service).
pub fn run(config: Config, stop: Stop) -> io::Result<StopReport> {
    let tap = Tap::start_with(config, stop.clone())?;
    stop.wait();
    Ok(tap.stop())
}

fn wake_target(bound: SocketAddr) -> SocketAddr {
    let ip = match bound.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, bound.port())
}

/// Bind, serve, and bind again when the listening socket keeps failing — until the stop.
fn accept_loop(shared: &Arc<Shared>, listen: &str) {
    while let Some(listener) = bind(shared, listen) {
        shared.set_bound(listener.local_addr().ok());
        let again = serve(shared, &listener);
        drop(listener);
        // Down: the heartbeat says `listening: null`, the newest error says why.
        shared.set_bound(None);
        if !again {
            return;
        }
    }
}

/// The listening socket, retrying while it cannot be bound; `None` on a stop.
fn bind(shared: &Shared, listen: &str) -> Option<TcpListener> {
    let mut failing = false;
    loop {
        if shared.stop.is_requested() {
            return None;
        }
        let bound = match &shared.faults {
            Some(faults) if Faults::take(&faults.fail_binds) => {
                Err(io::Error::other("injected bind failure"))
            }
            _ => TcpListener::bind(listen),
        };
        match bound {
            Ok(listener) => return Some(listener),
            Err(e) => {
                if !failing {
                    failing = true;
                    let text =
                        format!("{listen}: {e} (trying again every {:?})", shared.bind_retry);
                    // Not `eprintln!`: it panics when stderr is a closed pipe.
                    let _ = writeln!(io::stderr(), "maria304-tap: cannot listen on {text}");
                    shared.stats.error(kind::LISTEN_FAILED, &text);
                    shared.poke();
                }
                if shared.stop.wait_timeout(shared.bind_retry) {
                    return None;
                }
            }
        }
    }
}

/// Accept clients until the stop (`false`) or until accepting failed
/// [`ACCEPT_ERRORS_BEFORE_REBIND`] times in a row (`true`: bind again).
fn serve(shared: &Arc<Shared>, listener: &TcpListener) -> bool {
    let mut failed_in_a_row: u32 = 0;
    loop {
        let accepted = match listener.accept() {
            Ok((client, _))
                if shared
                    .faults
                    .as_ref()
                    .is_some_and(|faults| Faults::take(&faults.fail_accepts)) =>
            {
                drop(client);
                Err(io::Error::other("injected accept failure"))
            }
            other => other,
        };
        match accepted {
            Ok((client, peer)) => {
                failed_in_a_row = 0;
                if shared.stop.is_requested() {
                    // Our own wake-up, or a client arriving during the stop.
                    drop(client);
                    return false;
                }
                if let Err(payload) = catch_unwind(AssertUnwindSafe(|| admit(shared, client, peer)))
                {
                    shared.stats.error(
                        kind::SESSION_FAILED,
                        &format!("admitting a client: {}", panic_text(payload.as_ref())),
                    );
                }
            }
            Err(e) => {
                if shared.stop.is_requested() {
                    return false;
                }
                failed_in_a_row += 1;
                if failed_in_a_row == 1 {
                    shared.stats.error(kind::ACCEPT_FAILED, &e.to_string());
                }
                if failed_in_a_row >= ACCEPT_ERRORS_BEFORE_REBIND {
                    shared.stats.error(
                        kind::LISTENER_RESET,
                        &format!(
                            "accepting failed {failed_in_a_row} times in a row (last: {e}); \
                             closing the listening socket and listening again"
                        ),
                    );
                    return true;
                }
                if shared.stop.wait_timeout(ACCEPT_RETRY) {
                    return false;
                }
            }
        }
    }
}

/// A client was accepted: serve it on a thread of its own, or refuse it if another is served.
fn admit(shared: &Arc<Shared>, client: TcpStream, peer: SocketAddr) {
    let conn = shared.next_conn.fetch_add(1, Ordering::SeqCst);
    {
        let mut slot = lock(&shared.slot);
        if slot.busy || shared.stop.is_requested() {
            drop(slot);
            let busy_with = shared.stats.current_conn();
            Stats::add(&shared.stats.refused_second_client, 1);
            let _ = client.shutdown(Shutdown::Both);
            drop(client);
            shared.recorder.event(
                conn,
                "refused_second_client",
                json!({"peer": peer.to_string(), "busy_with": busy_with}),
            );
            return;
        }
        slot.busy = true;
        slot.active = Some(Arc::new(Active {
            client: client.try_clone().ok(),
            device: None,
            wake: None,
        }));
    }
    Stats::add(&shared.stats.connections, 1);
    let session_shared = Arc::clone(shared);
    let spawned = std::thread::Builder::new()
        .name(format!("conn-{conn}"))
        .spawn(move || {
            let guard = SlotGuard(Arc::clone(&session_shared));
            let served = catch_unwind(AssertUnwindSafe(|| {
                session(&session_shared, client, peer, conn);
            }));
            if let Err(payload) = served {
                session_shared.stats.error(
                    kind::SESSION_FAILED,
                    &format!("connection {conn}: {}", panic_text(payload.as_ref())),
                );
            }
            // Closes what is left of both sockets and frees the slot.
            drop(guard);
        });
    if let Err(e) = spawned {
        // The closure — and the client socket in it — is gone: the client is closed.
        shared
            .stats
            .error(kind::SESSION_FAILED, &format!("connection {conn}: {e}"));
        shared.release_slot();
    }
}

/// Which socket a failure was on.
#[derive(Debug, Clone, Copy)]
enum Side {
    Client,
    Device,
    /// The tap's own fault (a panic).
    Tap,
}

#[derive(Debug)]
enum Outcome {
    /// The source sent end-of-stream; it was passed on.
    Eof,
    Failed {
        side: Side,
        text: String,
    },
}

/// What wakes a connection's coordinator.
enum Wake {
    /// A forwarding thread ended, and how.
    Ended(Dir, Outcome),
    /// The tap is stopping.
    Stop,
}

fn session(shared: &Shared, client: TcpStream, peer: SocketAddr, conn: u64) {
    let _ = client.set_nodelay(true);
    let device = match connect_device(&shared.device, shared.connect_timeout) {
        Ok(device) => device,
        Err(e) => {
            Stats::add(&shared.stats.device_unreachable, 1);
            shared.stats.error(
                kind::DEVICE_UNREACHABLE,
                &format!("connection {conn}: {}: {e}", shared.device),
            );
            shared.recorder.event(
                conn,
                "device_unreachable",
                json!({"peer": peer.to_string(), "device": shared.device, "error": e.to_string()}),
            );
            // The DLL sees what it would see from a dead device: the connection ends.
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
    };
    let _ = device.set_nodelay(true);
    let (wake, woken) = mpsc::channel::<Wake>();
    {
        // Under the slot's lock, so a stop either sees this device socket and wake-up channel
        // or this thread sees the stop.
        let mut slot = lock(&shared.slot);
        if let Some(active) = slot.active.take() {
            slot.active = Some(Arc::new(Active {
                client: active.client.as_ref().and_then(|c| c.try_clone().ok()),
                device: device.try_clone().ok(),
                wake: Some(wake.clone()),
            }));
        }
        if shared.stop.is_requested() {
            drop(slot);
            let _ = client.shutdown(Shutdown::Both);
            let _ = device.shutdown(Shutdown::Both);
            shared.recorder.event(
                conn,
                "close",
                json!({"reason": "stop", "c2d_bytes": 0, "d2c_bytes": 0}),
            );
            return;
        }
    }
    shared.stats.set_connected(Some(conn));
    shared.poke();
    shared.recorder.event(
        conn,
        "open",
        json!({
            "peer": peer.to_string(),
            "device": device.peer_addr().map_or_else(|_| shared.device.clone(), |a| a.to_string()),
        }),
    );
    let detail = forward(shared, conn, client, device, wake, woken);
    shared.recorder.event(conn, "close", detail);
}

fn connect_device(device: &str, timeout: Duration) -> io::Result<TcpStream> {
    let mut last = io::Error::new(
        io::ErrorKind::NotFound,
        "the device address resolves to nothing",
    );
    for address in device.to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// What one forwarding thread needs.
struct Pump {
    conn: u64,
    dir: Dir,
    /// The connection's read counter, both directions together.
    seq: Arc<AtomicU64>,
    /// This direction's bytes on this connection.
    bytes: Arc<AtomicU64>,
    /// When this direction last forwarded, in milliseconds since `epoch` (the half-close grace
    /// counts from it).
    last_forward: Arc<AtomicU64>,
    epoch: Instant,
    recorder: Recorder,
    stats: Arc<Stats>,
}

/// Milliseconds from `epoch` to now.
fn millis_since(epoch: Instant) -> u64 {
    u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl Pump {
    fn run(&self, src: &mut TcpStream, dst: &mut TcpStream) -> Outcome {
        let (from, to) = match self.dir {
            Dir::C2d => (Side::Client, Side::Device),
            Dir::D2c => (Side::Device, Side::Client),
        };
        let total = match self.dir {
            Dir::C2d => &self.stats.bytes_c2d,
            Dir::D2c => &self.stats.bytes_d2c,
        };
        let mut buffer = vec![0u8; READ_BUFFER];
        let mut redactor = Redactor::new();
        let mut recording = true;
        loop {
            let count = match src.read(&mut buffer) {
                Ok(0) => {
                    // Everything before it was written already. The end is passed on by the
                    // caller, AFTER it has told the coordinator (see `forward`).
                    return Outcome::Eof;
                }
                Ok(count) => count,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Outcome::Failed {
                        side: from,
                        text: format!("read: {e}"),
                    }
                }
            };
            // Time and order are taken at the read, before the bytes go on: a request's
            // reads are numbered before the answer they cause.
            let at = SystemTime::now();
            let n = self.seq.fetch_add(1, Ordering::SeqCst);
            if let Err(e) = dst.write_all(&buffer[..count]) {
                return Outcome::Failed {
                    side: to,
                    text: format!("write: {e}"),
                };
            }
            Stats::add(total, count as u64);
            Stats::add(&self.bytes, count as u64);
            self.last_forward
                .store(millis_since(self.epoch), Ordering::SeqCst);
            // Only now, with the bytes gone on, the copy for the spool.
            if recording {
                let offered = catch_unwind(AssertUnwindSafe(|| {
                    let mut copy = buffer[..count].to_vec();
                    redactor.redact(&mut copy);
                    self.recorder.offer(Item::Bytes {
                        conn: self.conn,
                        n,
                        dir: self.dir,
                        at,
                        bytes: copy,
                    });
                }));
                if let Err(payload) = offered {
                    recording = false;
                    self.recorder.dropped();
                    self.stats.error(
                        kind::RECORDER_PANICKED,
                        &format!(
                            "connection {} {}: {}",
                            self.conn,
                            self.dir.as_str(),
                            panic_text(payload.as_ref())
                        ),
                    );
                }
            } else {
                self.recorder.dropped();
            }
        }
    }
}

fn shut_both(shared: &Shared, client: &TcpStream, device: &TcpStream) {
    if shared.sockets_do_not_wake {
        return;
    }
    let _ = client.shutdown(Shutdown::Both);
    let _ = device.shutdown(Shutdown::Both);
}

/// Forward both ways until both directions ended, or the tap stops; the `close` event's
/// detail.
///
/// Only while both directions are healthy does the coordinator wait without a limit: such a
/// session is never timed out. Once anything ended — an error, the half-close grace run out, a
/// stop — both sockets are shut down and the forwarding threads get [`CLOSE_WAIT`] to report.
/// One whose blocked read is not woken by that shutdown (Windows does not wake a `recv`
/// blocked in another thread; Linux does) is left behind (`detached`): it holds only its own
/// socket clones and ends when its peer closes. So neither a stop nor the next client ever
/// waits for it.
fn forward(
    shared: &Shared,
    conn: u64,
    client: TcpStream,
    device: TcpStream,
    wake: mpsc::Sender<Wake>,
    woken: mpsc::Receiver<Wake>,
) -> Value {
    let seq = Arc::new(AtomicU64::new(0));
    let c2d_bytes = Arc::new(AtomicU64::new(0));
    let d2c_bytes = Arc::new(AtomicU64::new(0));
    let epoch = Instant::now();
    let c2d_last = Arc::new(AtomicU64::new(0));
    let d2c_last = Arc::new(AtomicU64::new(0));
    let mut started: u32 = 0;
    for (dir, src, dst, bytes, last) in [
        (
            Dir::C2d,
            client.try_clone(),
            device.try_clone(),
            &c2d_bytes,
            &c2d_last,
        ),
        (
            Dir::D2c,
            device.try_clone(),
            client.try_clone(),
            &d2c_bytes,
            &d2c_last,
        ),
    ] {
        let (Ok(mut src), Ok(mut dst)) = (src, dst) else {
            continue;
        };
        let pump = Pump {
            conn,
            dir,
            seq: Arc::clone(&seq),
            bytes: Arc::clone(bytes),
            last_forward: Arc::clone(last),
            epoch,
            recorder: shared.recorder.clone(),
            stats: Arc::clone(&shared.stats),
        };
        let tx = wake.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("{}-{conn}", dir.as_str()))
            .spawn(move || {
                let outcome = catch_unwind(AssertUnwindSafe(|| pump.run(&mut src, &mut dst)))
                    .unwrap_or_else(|payload| Outcome::Failed {
                        side: Side::Tap,
                        text: format!("forwarding panicked: {}", panic_text(payload.as_ref())),
                    });
                let eof = matches!(outcome, Outcome::Eof);
                // Tell the coordinator FIRST, then let the other side see it: a peer that
                // reacts at once (closes its own side) must not be reported as the one that
                // ended first.
                let _ = tx.send(Wake::Ended(dir, outcome));
                if eof {
                    let _ = dst.shutdown(Shutdown::Write);
                } else {
                    let _ = src.shutdown(Shutdown::Both);
                    let _ = dst.shutdown(Shutdown::Both);
                }
            });
        if spawned.is_ok() {
            started += 1;
        }
    }
    // Only the forwarding threads and the slot's `Active` hold senders now.
    drop(wake);

    let mut outcomes: Vec<(Dir, Outcome)> = Vec::new();
    let mut closed_after_grace = false;
    let mut detached = false;
    let mut stopped = false;
    let mut running = started;
    if started < 2 {
        outcomes.push((
            Dir::C2d,
            Outcome::Failed {
                side: Side::Tap,
                text: "a forwarding thread could not start".to_owned(),
            },
        ));
    }

    // Both directions healthy: no time limit — until the first end, or a stop.
    let mut first_eof: Option<Dir> = None;
    if running == 2 {
        match woken.recv() {
            Ok(Wake::Ended(dir, outcome)) => {
                running -= 1;
                if matches!(outcome, Outcome::Eof) {
                    first_eof = Some(dir);
                }
                outcomes.push((dir, outcome));
            }
            Ok(Wake::Stop) => stopped = true,
            // Cannot happen: a forwarding thread always reports, and `Active` holds a sender.
            Err(_) => running = 0,
        }
    }

    // After an end-of-stream the other direction runs on while it keeps forwarding: the
    // grace counts from the end or from its latest forwarded byte, whichever is later.
    if let (Some(ended), 1, false) = (first_eof, running, stopped) {
        let survivor_last = match ended {
            Dir::C2d => &d2c_last,
            Dir::D2c => &c2d_last,
        };
        let ended_at = epoch.elapsed();
        loop {
            let last = Duration::from_millis(survivor_last.load(Ordering::SeqCst));
            let wait = (last.max(ended_at) + shared.grace).saturating_sub(epoch.elapsed());
            if wait.is_zero() {
                closed_after_grace = true;
                break;
            }
            match woken.recv_timeout(wait) {
                Ok(Wake::Ended(dir, outcome)) => {
                    running -= 1;
                    outcomes.push((dir, outcome));
                    break;
                }
                Ok(Wake::Stop) => {
                    stopped = true;
                    break;
                }
                // Look again: bytes may have moved meanwhile.
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    running = 0;
                    break;
                }
            }
        }
    }

    // Whatever still runs — after an error, the grace, a stop — gets both sockets shut down
    // and CLOSE_WAIT to report; then it is left behind.
    if running > 0 {
        shut_both(shared, &client, &device);
        let deadline = Instant::now() + CLOSE_WAIT;
        while running > 0 {
            match woken.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Wake::Ended(dir, outcome)) => {
                    running -= 1;
                    outcomes.push((dir, outcome));
                }
                Ok(Wake::Stop) => stopped = true,
                Err(_) => {
                    detached = true;
                    break;
                }
            }
        }
    }
    shut_both(shared, &client, &device);

    let reason = if stopped || shared.stop.is_requested() {
        "stop"
    } else {
        match outcomes.first() {
            Some((Dir::C2d, Outcome::Eof)) => "client_closed",
            Some((Dir::D2c, Outcome::Eof)) => "device_closed",
            Some((
                _,
                Outcome::Failed {
                    side: Side::Client, ..
                },
            )) => "client_error",
            Some((
                _,
                Outcome::Failed {
                    side: Side::Device, ..
                },
            )) => "device_error",
            _ => "tap_error",
        }
    };
    let describe = |(dir, outcome): &(Dir, Outcome)| match outcome {
        Outcome::Eof => format!("{}: end of stream", dir.as_str()),
        Outcome::Failed { side, text } => format!("{}: {side:?} {text}", dir.as_str()),
    };
    json!({
        "reason": reason,
        "ends": outcomes.iter().map(describe).collect::<Vec<_>>(),
        "closed_after_grace": closed_after_grace,
        "detached": detached,
        "c2d_bytes": c2d_bytes.load(Ordering::SeqCst),
        "d2c_bytes": d2c_bytes.load(Ordering::SeqCst),
    })
}
