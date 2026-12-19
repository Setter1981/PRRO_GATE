//! The serial relay: two ports, kept open, and four threads between them while both are.
//!
//! Threads:
//!
//! * `serial` — the coordinator. Opens each port that is not open (retrying every 2 s while it
//!   cannot be: in use, missing — the heartbeat shows why) and KEEPS it: a port is closed only
//!   when it fails, or at the stop. While both are open they form a LINK, numbered like a TCP
//!   connection (`conn`), and the four threads below run. When a port fails the link goes down:
//!   the failed port is closed and opened again when it can be; the other stays open, its
//!   outputs low (they showed the lost port's lines).
//! * `c2d-<n>`, `d2c-<n>` — read from one port, write the bytes to the other at once (a read
//!   returns as soon as any byte arrived: nothing is held back), THEN offer a copy to the spool
//!   — the same bounded queue and non-blocking offer as the TCP mode.
//! * `lines-client-<n>`, `lines-device-<n>` — wait for a line change on one port (an event, not
//!   a poll: [`Port::wait_change`]; a look every [`WATCH_TICK`] anyway) and set the other port's
//!   outputs so its far end sees the same ([`Outputs::relaying`]); then record the change.
//!   Breaks and line errors are counted and recorded; they never stop the relay.
//!
//! At a link's start, before any byte moves: what arrived at either port while the link was
//! down is thrown away (counted, never forwarded late), and each port's input lines are copied
//! to the other's outputs.
//!
//! "1C connected" is the library holding its end of the pair open: com0com raises DSR and DCD
//! at the tap's end when the other end is open with DTR on. It drives the `connected` gauge
//! and the `open` / `close` events — and nothing else: bytes and lines are relayed whatever it
//! says.

use std::io::{self, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use super::{LineErrors, Lines, Opener, Outputs, Port, SerialConfig};
use crate::heartbeat::{kind, Beat, PortState, SerialState, Stats};
use crate::redact::Redactor;
use crate::spool::{panic_text, Dir, Item, Recorder};
use crate::stop::Stop;
use crate::tap::READ_BUFFER;

/// How long a line watcher waits for an event before it looks at the lines anyway (an event a
/// driver failed to report) — and so how soon it notices its link going down.
pub const WATCH_TICK: Duration = Duration::from_millis(250);
/// After a link went down, how long its threads may take to end before they are left behind.
const CLOSE_WAIT: Duration = Duration::from_secs(1);
/// How often the coordinator looks for a stop while a link runs.
const STOP_POLL: Duration = Duration::from_millis(50);

/// What the relay is given by the tap.
pub(crate) struct Context {
    pub stats: Arc<Stats>,
    pub recorder: Recorder,
    pub stop: Stop,
    pub poke: mpsc::Sender<Beat>,
    pub first_conn: u64,
    pub opener: Arc<dyn Opener>,
    /// Between attempts to open a port (2 s).
    pub retry: Duration,
    pub watch_tick: Duration,
}

impl Context {
    fn poke(&self) {
        let _ = self.poke.send(Beat::Now);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    /// The tap's end of the virtual pair (the library's side).
    Client,
    /// The register's port.
    Device,
}

impl Side {
    fn as_str(self) -> &'static str {
        match self {
            Side::Client => "client",
            Side::Device => "device",
        }
    }

    fn other(self) -> Self {
        match self {
            Side::Client => Side::Device,
            Side::Device => Side::Client,
        }
    }

    fn state(self, serial: &mut SerialState) -> &mut PortState {
        match self {
            Side::Client => &mut serial.client,
            Side::Device => &mut serial.device,
        }
    }
}

/// Start the coordinator. The receiver gets, when it has ended after a stop, whether the link
/// then running (if any) closed in time.
pub(crate) fn spawn(config: SerialConfig, ctx: Context) -> io::Result<mpsc::Receiver<bool>> {
    let (done_tx, done) = mpsc::channel();
    std::thread::Builder::new()
        .name("serial".to_owned())
        .spawn(move || {
            let mut next_conn = ctx.first_conn;
            let closed = loop {
                let run = catch_unwind(AssertUnwindSafe(|| {
                    supervise(&config, &ctx, &mut next_conn)
                }));
                match run {
                    Ok(closed) => break closed,
                    Err(payload) => {
                        // A bug, not a port: the ports it held were closed while unwinding.
                        // Start over, as the service manager would restart a crashed tap.
                        ctx.stats.error(
                            kind::SESSION_FAILED,
                            &format!("serial relay: {}", panic_text(payload.as_ref())),
                        );
                        if ctx.stop.wait_timeout(ctx.retry) {
                            break false;
                        }
                    }
                }
            };
            let _ = done_tx.send(closed);
        })?;
    Ok(done)
}

/// One port: open or not, and the run of failures to open it.
struct Slot {
    side: Side,
    name: String,
    port: Option<Arc<dyn Port>>,
    /// Failed opens in a row (the error is recorded once per run).
    failures: u64,
}

impl Slot {
    fn new(side: Side, name: &str) -> Self {
        Self {
            side,
            name: name.to_owned(),
            port: None,
            failures: 0,
        }
    }

    fn ensure_open(&mut self, ctx: &Context, config: &SerialConfig) {
        if self.port.is_some() {
            return;
        }
        match ctx.opener.open(&self.name, &config.settings, Outputs::LOW) {
            Ok(port) => {
                self.port = Some(port);
                let failed_before = std::mem::take(&mut self.failures);
                ctx.stats.serial(|serial| {
                    *self.side.state(serial) = PortState {
                        open: true,
                        ..PortState::default()
                    };
                });
                if self.side == Side::Client {
                    ctx.stats.set_listening(Some(self.name.clone()));
                }
                ctx.recorder.event(
                    0,
                    "port_open",
                    json!({
                        "side": self.side.as_str(),
                        "port": self.name,
                        "settings": config.settings.describe(),
                        "failed_before": failed_before,
                    }),
                );
                ctx.poke();
            }
            Err(e) => {
                Stats::add(&ctx.stats.port_open_failures, 1);
                self.failures += 1;
                let text = format!("{}: {e} (trying again every {:?})", self.name, ctx.retry);
                ctx.stats.serial(|serial| {
                    *self.side.state(serial) = PortState {
                        open: false,
                        error: Some(text.clone()),
                        ..PortState::default()
                    };
                });
                if self.failures == 1 {
                    // Not `eprintln!`: it panics when stderr is a closed pipe.
                    let _ = writeln!(io::stderr(), "maria304-tap: cannot open {text}");
                    ctx.stats.error(kind::PORT_UNAVAILABLE, &text);
                    ctx.recorder.event(
                        0,
                        "port_unavailable",
                        json!({"side": self.side.as_str(), "port": self.name, "error": e.to_string()}),
                    );
                    ctx.poke();
                }
            }
        }
    }

    /// The port failed: closed (lines low), opened again when it can be.
    fn lost(&mut self, ctx: &Context, text: &str) {
        Stats::add(&ctx.stats.ports_lost, 1);
        let message = format!("{}: {text}; closed, to be opened again", self.name);
        let _ = writeln!(io::stderr(), "maria304-tap: port lost: {message}");
        ctx.stats.error(kind::PORT_LOST, &message);
        if let Some(port) = self.port.take() {
            port.cancel();
            port.lower();
        }
        ctx.stats.serial(|serial| {
            *self.side.state(serial) = PortState {
                open: false,
                error: Some(format!("lost: {text}")),
                ..PortState::default()
            };
        });
        if self.side == Side::Client {
            ctx.stats.set_listening(None);
        }
        ctx.recorder.event(
            0,
            "port_lost",
            json!({"side": self.side.as_str(), "port": self.name, "error": text}),
        );
        ctx.poke();
    }

    /// The stop: DTR and RTS low, closed.
    fn close(&mut self, ctx: &Context) {
        if let Some(port) = self.port.take() {
            port.cancel();
            port.lower();
        }
        ctx.stats
            .serial(|serial| *self.side.state(serial) = PortState::default());
        if self.side == Side::Client {
            ctx.stats.set_listening(None);
        }
    }
}

/// Until the stop: open what is not open, run a link while both are. Returns whether the link
/// running at the stop (if any) closed in time.
fn supervise(config: &SerialConfig, ctx: &Context, next_conn: &mut u64) -> bool {
    let mut client = Slot::new(Side::Client, &config.listen_port);
    let mut device = Slot::new(Side::Device, &config.device_port);
    let mut closed_in_time = true;
    while !ctx.stop.is_requested() {
        client.ensure_open(ctx, config);
        device.ensure_open(ctx, config);
        let (Some(client_port), Some(device_port)) = (client.port.clone(), device.port.clone())
        else {
            if ctx.stop.wait_timeout(ctx.retry) {
                break;
            }
            continue;
        };
        let conn = *next_conn;
        *next_conn += 1;
        let end = run_link(ctx, config, conn, &client_port, &device_port);
        drop((client_port, device_port));
        if end.stopped {
            closed_in_time = !end.detached;
            break;
        }
        for (side, text) in &end.failed {
            match side {
                Side::Client => client.lost(ctx, text),
                Side::Device => device.lost(ctx, text),
            }
        }
        // A port that failed is likely still gone: the next attempt in 2 s.
        if ctx.stop.wait_timeout(ctx.retry) {
            break;
        }
    }
    client.close(ctx);
    device.close(ctx);
    closed_in_time
}

/// How a link ended.
struct LinkEnd {
    /// The ports that failed, and how.
    failed: Vec<(Side, String)>,
    stopped: bool,
    /// A thread did not end in time (both ports were then closed).
    detached: bool,
}

/// A thread's end.
enum End {
    /// It saw the link going down.
    Quiet,
    Failed {
        side: Side,
        text: String,
    },
    /// The tap's own fault.
    Panicked(String),
}

impl End {
    fn describe(&self, role: &str) -> String {
        match self {
            End::Quiet => format!("{role}: ended"),
            End::Failed { side, text } => format!("{role}: {} {text}", side.as_str()),
            End::Panicked(text) => format!("{role}: panicked: {text}"),
        }
    }
}

/// The library's end of the pair, open or not (the `connected` gauge, the `open` / `close`
/// events).
struct Library {
    conn: u64,
    listen_port: String,
    device_port: String,
    seq: Arc<AtomicU64>,
    bytes: [Arc<AtomicU64>; 2],
    recorder: Recorder,
    stats: Arc<Stats>,
    poke: mpsc::Sender<Beat>,
    /// Open, and the link's byte counts when it opened.
    state: Mutex<(bool, [u64; 2])>,
}

impl Library {
    fn counts(&self) -> [u64; 2] {
        [
            self.bytes[0].load(Ordering::SeqCst),
            self.bytes[1].load(Ordering::SeqCst),
        ]
    }

    /// The tap's end of the pair shows `lines`: the library has its end open while DSR or DCD
    /// is on.
    fn seen(&self, lines: Lines, at: SystemTime) {
        let open = lines.dsr || lines.dcd;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.0 == open {
            return;
        }
        let n = self.seq.fetch_add(1, Ordering::SeqCst);
        if open {
            *state = (true, self.counts());
            Stats::add(&self.stats.connections, 1);
            self.stats.set_connected(Some(self.conn));
            self.recorder.wire_event(
                self.conn,
                n,
                at,
                "open",
                json!({"peer": self.listen_port, "device": self.device_port, "seen_as": "DSR/DCD on"}),
            );
        } else {
            let since = state.1;
            *state = (false, [0, 0]);
            self.stats.set_connected(None);
            self.recorder.wire_event(
                self.conn,
                n,
                at,
                "close",
                self.close_detail("client_closed", since),
            );
        }
        drop(state);
        let _ = self.poke.send(Beat::Now);
    }

    fn close_detail(&self, reason: &str, since: [u64; 2]) -> Value {
        let now = self.counts();
        json!({
            "reason": reason,
            "c2d_bytes": now[0] - since[0],
            "d2c_bytes": now[1] - since[1],
        })
    }

    /// The link is going down: a library still connected is closed with `reason`.
    fn end(&self, reason: &str) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.0 {
            return;
        }
        let since = state.1;
        *state = (false, [0, 0]);
        let n = self.seq.fetch_add(1, Ordering::SeqCst);
        self.stats.set_connected(None);
        self.recorder.wire_event(
            self.conn,
            n,
            SystemTime::now(),
            "close",
            self.close_detail(reason, since),
        );
        drop(state);
        let _ = self.poke.send(Beat::Now);
    }
}

fn lines_json(lines: Lines) -> Value {
    json!({"cts": lines.cts, "dsr": lines.dsr, "dcd": lines.dcd, "ring": lines.ring})
}

fn outputs_json(outputs: Outputs) -> Value {
    json!({"dtr": outputs.dtr, "rts": outputs.rts})
}

/// What the start of a link found and did.
struct Start {
    client_lines: Lines,
    device_lines: Lines,
}

/// Before any byte moves: errors seen while down counted, what arrived while down thrown away,
/// each port's lines copied to the other's outputs. A failing call names its port.
fn link_up(
    ctx: &Context,
    config: &SerialConfig,
    conn: u64,
    seq: &AtomicU64,
    client: &dyn Port,
    device: &dyn Port,
) -> Result<Start, (Side, String)> {
    let on = |side: Side, what: &str| {
        let what = what.to_owned();
        move |e: io::Error| (side, format!("{what}: {e}"))
    };
    let client_errors = client
        .take_errors()
        .map_err(on(Side::Client, "reading its errors"))?;
    let device_errors = device
        .take_errors()
        .map_err(on(Side::Device, "reading its errors"))?;
    let client_discarded = client
        .discard_input()
        .map_err(on(Side::Client, "clearing its input"))?;
    let device_discarded = device
        .discard_input()
        .map_err(on(Side::Device, "clearing its input"))?;
    let client_lines = client
        .lines()
        .map_err(on(Side::Client, "reading its lines"))?;
    let device_lines = device
        .lines()
        .map_err(on(Side::Device, "reading its lines"))?;
    let to_device = Outputs::relaying(client_lines);
    let to_client = Outputs::relaying(device_lines);
    device
        .set_outputs(to_device)
        .map_err(on(Side::Device, "setting DTR/RTS"))?;
    client
        .set_outputs(to_client)
        .map_err(on(Side::Client, "setting DTR/RTS"))?;
    let at = SystemTime::now();
    Stats::add(
        &ctx.stats.bytes_discarded,
        client_discarded + device_discarded,
    );
    ctx.stats.serial(|serial| {
        serial.client.lines = Some(client_lines);
        serial.client.outputs = Some(to_client);
        serial.device.lines = Some(device_lines);
        serial.device.outputs = Some(to_device);
    });
    ctx.recorder.wire_event(
        conn,
        seq.fetch_add(1, Ordering::SeqCst),
        at,
        "ports_open",
        json!({
            "listen_port": config.listen_port,
            "device_port": config.device_port,
            "settings": config.settings.describe(),
            "client": lines_json(client_lines),
            "device": lines_json(device_lines),
            "set": {"client": outputs_json(to_client), "device": outputs_json(to_device)},
            "discarded": {"client": client_discarded, "device": device_discarded},
        }),
    );
    for (side, port, errors) in [
        (Side::Client, &config.listen_port, client_errors),
        (Side::Device, &config.device_port, device_errors),
    ] {
        record_errors(ctx, conn, seq, side, port, errors, at);
    }
    // The heartbeat shows the link at once.
    ctx.poke();
    Ok(Start {
        client_lines,
        device_lines,
    })
}

fn record_errors(
    ctx_like: &impl ErrorSink,
    conn: u64,
    seq: &AtomicU64,
    side: Side,
    port: &str,
    errors: LineErrors,
    at: SystemTime,
) {
    if errors.is_empty() {
        return;
    }
    let stats = ctx_like.stats();
    Stats::add(&stats.breaks, u64::from(errors.breaks));
    Stats::add(&stats.parity_errors, u64::from(errors.parity));
    Stats::add(&stats.framing_errors, u64::from(errors.framing));
    Stats::add(&stats.overruns, u64::from(errors.overrun));
    ctx_like.recorder().wire_event(
        conn,
        seq.fetch_add(1, Ordering::SeqCst),
        at,
        "line_error",
        json!({
            "side": side.as_str(),
            "port": port,
            "breaks": errors.breaks,
            "parity": errors.parity,
            "framing": errors.framing,
            "overrun": errors.overrun,
        }),
    );
}

/// Where line errors are counted and recorded (the coordinator's context or a watcher).
trait ErrorSink {
    fn stats(&self) -> &Stats;
    fn recorder(&self) -> &Recorder;
}

impl ErrorSink for Context {
    fn stats(&self) -> &Stats {
        &self.stats
    }
    fn recorder(&self) -> &Recorder {
        &self.recorder
    }
}

/// Run one link until a port fails or the stop.
fn run_link(
    ctx: &Context,
    config: &SerialConfig,
    conn: u64,
    client: &Arc<dyn Port>,
    device: &Arc<dyn Port>,
) -> LinkEnd {
    let seq = Arc::new(AtomicU64::new(0));
    let start = match link_up(ctx, config, conn, &seq, client.as_ref(), device.as_ref()) {
        Ok(start) => start,
        Err((side, text)) => {
            return LinkEnd {
                failed: vec![(side, text)],
                stopped: false,
                detached: false,
            }
        }
    };
    let down = Arc::new(AtomicBool::new(false));
    let bytes = [Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0))];
    let library = Arc::new(Library {
        conn,
        listen_port: config.listen_port.clone(),
        device_port: config.device_port.clone(),
        seq: Arc::clone(&seq),
        bytes: [Arc::clone(&bytes[0]), Arc::clone(&bytes[1])],
        recorder: ctx.recorder.clone(),
        stats: Arc::clone(&ctx.stats),
        poke: ctx.poke.clone(),
        state: Mutex::new((false, [0, 0])),
    });
    library.seen(start.client_lines, SystemTime::now());

    let (ended_tx, ended) = mpsc::channel::<(&'static str, End)>();
    let mut started: u32 = 0;
    let mut outcomes: Vec<(&'static str, End)> = Vec::new();
    let mut spawn = |name: String, role: &'static str, body: Box<dyn FnOnce() -> End + Send>| {
        let tx = ended_tx.clone();
        let spawned = std::thread::Builder::new().name(name).spawn(move || {
            let end = catch_unwind(AssertUnwindSafe(body))
                .unwrap_or_else(|payload| End::Panicked(panic_text(payload.as_ref())));
            let _ = tx.send((role, end));
        });
        match spawned {
            Ok(_) => started += 1,
            Err(e) => outcomes.push((role, End::Panicked(format!("could not start: {e}")))),
        }
    };
    for (dir, src, dst) in [
        (Dir::C2d, Arc::clone(client), Arc::clone(device)),
        (Dir::D2c, Arc::clone(device), Arc::clone(client)),
    ] {
        let pump = Pump {
            conn,
            dir,
            seq: Arc::clone(&seq),
            bytes: Arc::clone(&bytes[usize::from(dir == Dir::D2c)]),
            down: Arc::clone(&down),
            recorder: ctx.recorder.clone(),
            stats: Arc::clone(&ctx.stats),
        };
        spawn(
            format!("{}-{conn}", dir.as_str()),
            dir.as_str(),
            Box::new(move || pump.run(src.as_ref(), dst.as_ref())),
        );
    }
    for (side, port, peer, last) in [
        (
            Side::Client,
            Arc::clone(client),
            Arc::clone(device),
            start.client_lines,
        ),
        (
            Side::Device,
            Arc::clone(device),
            Arc::clone(client),
            start.device_lines,
        ),
    ] {
        let watcher = Watcher {
            conn,
            side,
            port_name: match side {
                Side::Client => config.listen_port.clone(),
                Side::Device => config.device_port.clone(),
            },
            peer_name: match side {
                Side::Client => config.device_port.clone(),
                Side::Device => config.listen_port.clone(),
            },
            seq: Arc::clone(&seq),
            down: Arc::clone(&down),
            recorder: ctx.recorder.clone(),
            stats: Arc::clone(&ctx.stats),
            tick: ctx.watch_tick,
            library: (side == Side::Client).then(|| Arc::clone(&library)),
        };
        let role = match side {
            Side::Client => "lines-client",
            Side::Device => "lines-device",
        };
        spawn(
            format!("{role}-{conn}"),
            role,
            Box::new(move || watcher.run(port.as_ref(), peer.as_ref(), last)),
        );
    }
    // Only the threads hold senders now: a thread's end always reaches the receiver.
    drop(ended_tx);

    // While every thread runs: until the first one ends, or the stop.
    let mut running = started;
    let mut stopped = false;
    if outcomes.is_empty() {
        loop {
            match ended.recv_timeout(STOP_POLL) {
                Ok(outcome) => {
                    running -= 1;
                    outcomes.push(outcome);
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if ctx.stop.is_requested() {
                        stopped = true;
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    running = 0;
                    break;
                }
            }
        }
    }
    down.store(true, Ordering::SeqCst);

    // The ports at fault: the first end names one (a failure after `down` is a consequence).
    let mut failed: Vec<(Side, String)> = Vec::new();
    let mut both = stopped;
    match outcomes.first() {
        Some((role, End::Failed { side, text })) => {
            failed.push((*side, format!("{role}: {text}")));
        }
        Some((_, End::Panicked(_))) | Some((_, End::Quiet)) => both = true,
        None => {}
    }
    let cancel = |side: Side| match side {
        Side::Client => client.cancel(),
        Side::Device => device.cancel(),
    };
    if both {
        cancel(Side::Client);
        cancel(Side::Device);
    } else {
        for (side, _) in &failed {
            cancel(*side);
        }
    }
    // The others end within a read wait or a watch tick; one that does not is left behind.
    let deadline = Instant::now() + CLOSE_WAIT;
    let mut detached = false;
    while running > 0 {
        match ended.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(outcome) => {
                running -= 1;
                outcomes.push(outcome);
            }
            Err(_) => {
                detached = true;
                break;
            }
        }
    }
    if detached && !stopped {
        // Which port holds it is not known: neither is used again until reopened (two readers
        // of one port would share its bytes).
        both = true;
        cancel(Side::Client);
        cancel(Side::Device);
    }
    if both && !stopped {
        let mut why = outcomes.first().map_or_else(
            || "the link's threads could not start".to_owned(),
            |(role, end)| end.describe(role),
        );
        if detached {
            why = format!("{why}; a thread did not end within {CLOSE_WAIT:?}");
        }
        for side in [Side::Client, Side::Device] {
            if !failed.iter().any(|(s, _)| *s == side) {
                failed.push((side, why.clone()));
            }
        }
    }
    // Outputs low: on a port being closed (also after its cancel), and on one that stays —
    // they showed the other port's lines. No thread can raise them again now: a cancelled
    // port refuses every call, and the threads on a kept one have ended.
    for (side, port) in [(Side::Client, client), (Side::Device, device)] {
        let closing = stopped || failed.iter().any(|(s, _)| *s == side);
        if closing {
            port.lower();
        } else if let Err(e) = port.set_outputs(Outputs::LOW) {
            failed.push((side, format!("setting DTR/RTS low: {e}")));
            port.cancel();
            port.lower();
        }
    }

    // As the TCP mode's `close` reasons: which side's port the first end was on.
    let reason = if stopped {
        "stop"
    } else {
        match outcomes.first() {
            Some((
                _,
                End::Failed {
                    side: Side::Client, ..
                },
            )) => "client_error",
            Some((
                _,
                End::Failed {
                    side: Side::Device, ..
                },
            )) => "device_error",
            _ => "tap_error",
        }
    };
    library.end(reason);
    ctx.stats.serial(|serial| {
        for port in [&mut serial.client, &mut serial.device] {
            port.lines = None;
            port.outputs = None;
        }
    });
    ctx.recorder.wire_event(
        conn,
        seq.fetch_add(1, Ordering::SeqCst),
        SystemTime::now(),
        "ports_closed",
        json!({
            "reason": reason,
            "ends": outcomes.iter().map(|(role, end)| end.describe(role)).collect::<Vec<_>>(),
            "detached": detached,
            "c2d_bytes": bytes[0].load(Ordering::SeqCst),
            "d2c_bytes": bytes[1].load(Ordering::SeqCst),
        }),
    );
    ctx.poke();
    LinkEnd {
        failed: if stopped { Vec::new() } else { failed },
        stopped,
        detached,
    }
}

/// One direction's bytes.
struct Pump {
    conn: u64,
    dir: Dir,
    seq: Arc<AtomicU64>,
    /// This direction's bytes on this link.
    bytes: Arc<AtomicU64>,
    down: Arc<AtomicBool>,
    recorder: Recorder,
    stats: Arc<Stats>,
}

impl Pump {
    fn failed(&self, side: Side, text: String) -> End {
        if self.down.load(Ordering::SeqCst) {
            End::Quiet
        } else {
            End::Failed { side, text }
        }
    }

    fn run(&self, src: &dyn Port, dst: &dyn Port) -> End {
        let (from, to) = match self.dir {
            Dir::C2d => (Side::Client, Side::Device),
            Dir::D2c => (Side::Device, Side::Client),
        };
        let total = match self.dir {
            Dir::C2d => &self.stats.bytes_c2d,
            Dir::D2c => &self.stats.bytes_d2c,
        };
        let mut buffer = vec![0u8; READ_BUFFER];
        let mut copier = Copier {
            conn: self.conn,
            dir: self.dir,
            recorder: &self.recorder,
            stats: &self.stats,
            redactor: Redactor::new(),
            recording: true,
        };
        loop {
            if self.down.load(Ordering::SeqCst) {
                return End::Quiet;
            }
            let count = match src.read(&mut buffer) {
                // Nothing arrived within the read wait.
                Ok(0) => continue,
                Ok(count) => count,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return self.failed(from, format!("read: {e}")),
            };
            // Time and order are taken at the read, before the bytes go on.
            let at = SystemTime::now();
            let n = self.seq.fetch_add(1, Ordering::SeqCst);
            if let Err(e) = dst.write_all(&buffer[..count]) {
                return self.failed(to, format!("write: {e}"));
            }
            Stats::add(total, count as u64);
            Stats::add(&self.bytes, count as u64);
            // Only now, with the bytes gone on, the copy for the spool.
            copier.record(&buffer[..count], n, at);
        }
    }
}

/// The spool copy of one direction's reads — exactly the TCP mode's: the password hidden, a
/// non-blocking offer, a panic ends recording of this direction, never its forwarding.
struct Copier<'a> {
    conn: u64,
    dir: Dir,
    recorder: &'a Recorder,
    stats: &'a Stats,
    redactor: Redactor,
    recording: bool,
}

impl Copier<'_> {
    fn record(&mut self, bytes: &[u8], n: u64, at: SystemTime) {
        if !self.recording {
            self.recorder.dropped();
            return;
        }
        let (conn, dir, recorder, redactor) =
            (self.conn, self.dir, self.recorder, &mut self.redactor);
        let offered = catch_unwind(AssertUnwindSafe(|| {
            let mut copy = bytes.to_vec();
            redactor.redact(&mut copy);
            recorder.offer(Item::Bytes {
                conn,
                n,
                dir,
                at,
                bytes: copy,
            });
        }));
        if let Err(payload) = offered {
            self.recording = false;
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
    }
}

/// One port's input lines, relayed to the other port's outputs.
struct Watcher {
    conn: u64,
    side: Side,
    port_name: String,
    peer_name: String,
    seq: Arc<AtomicU64>,
    down: Arc<AtomicBool>,
    recorder: Recorder,
    stats: Arc<Stats>,
    tick: Duration,
    /// The client side's: the library's end open or not.
    library: Option<Arc<Library>>,
}

impl ErrorSink for Watcher {
    fn stats(&self) -> &Stats {
        &self.stats
    }
    fn recorder(&self) -> &Recorder {
        &self.recorder
    }
}

impl Watcher {
    fn failed(&self, side: Side, text: String) -> End {
        if self.down.load(Ordering::SeqCst) {
            End::Quiet
        } else {
            End::Failed { side, text }
        }
    }

    fn run(&self, port: &dyn Port, peer: &dyn Port, mut last: Lines) -> End {
        let peer_side = self.side.other();
        loop {
            if self.down.load(Ordering::SeqCst) {
                return End::Quiet;
            }
            if let Err(e) = port.wait_change(self.tick) {
                return self.failed(self.side, format!("waiting for a line change: {e}"));
            }
            if self.down.load(Ordering::SeqCst) {
                return End::Quiet;
            }
            let now = match port.lines() {
                Ok(lines) => lines,
                Err(e) => return self.failed(self.side, format!("reading its lines: {e}")),
            };
            if now != last {
                let at = SystemTime::now();
                let n = self.seq.fetch_add(1, Ordering::SeqCst);
                let set = Outputs::relaying(now);
                let relay = set != Outputs::relaying(last);
                // The other port first, then the record.
                if relay {
                    if let Err(e) = peer.set_outputs(set) {
                        return self.failed(peer_side, format!("setting DTR/RTS: {e}"));
                    }
                }
                Stats::add(&self.stats.line_changes, 1);
                self.stats.serial(|serial| {
                    self.side.state(serial).lines = Some(now);
                    if relay {
                        peer_side.state(serial).outputs = Some(set);
                    }
                });
                let mut detail = lines_json(now);
                detail["side"] = json!(self.side.as_str());
                detail["port"] = json!(self.port_name);
                detail["set"] = if relay {
                    json!({"port": self.peer_name, "dtr": set.dtr, "rts": set.rts})
                } else {
                    Value::Null
                };
                self.recorder.wire_event(self.conn, n, at, "lines", detail);
                if let Some(library) = &self.library {
                    library.seen(now, at);
                }
                last = now;
            }
            match port.take_errors() {
                Ok(errors) => record_errors(
                    self,
                    self.conn,
                    &self.seq,
                    self.side,
                    &self.port_name,
                    errors,
                    SystemTime::now(),
                ),
                Err(e) => return self.failed(self.side, format!("reading its errors: {e}")),
            }
        }
    }
}
