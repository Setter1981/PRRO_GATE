//! Lane T: a job's bytes on their way. Whatever pieces a port or a connection takes them in, however
//! often it says "try again" and wherever it breaks, it gets them once and in their order — all of
//! them, or the job is failed and it got the first of them only.
//!
//! A port here is written to with the service's own two loops, the one of the Unix ports and the one
//! of Windows, on every platform. Not driven here: the systems' own calls inside them, the look at
//! the send queue after them, and the two systems' own sockets.

use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{self, ErrorKind, Write};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::Router;
use base64::prelude::{Engine, BASE64_STANDARD};
use print_contract::reason;
use print_contract::v2::{self, Flow, Hold, Parity, Ready, SerialPortInfo, StatusQuery};
use print_service::config::Platform;
use print_service::device::{send_whole, Device, DeviceError, TCP_SEND_BUFFER};
use print_service::printers::{device_of, Registry, Systems};
use print_service::serial::{
    write_pieces, write_whole, Clock, Fault, Line, Lines, SerialError, SerialPort, SerialPrinter,
    SerialSettings, SerialSystem, Step, EARLY, PIECE,
};
use print_service::status::Ask;
use print_service::{api, Settings};
use proptest::collection::vec;
use proptest::prelude::*;
use serde_json::json;
use tokio::io::AsyncWrite;

use crate::common::{
    cases, check, check_cases, check_met, ok, post_json, seeds, virtually, word, Tally, Verdict,
};

/// A job of `len` bytes; no two places in it look the same.
fn bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 7 + i / 251) as u8).collect()
}

/// What a port does with one write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Does {
    Takes(usize),
    Interrupted,
    /// Has no room yet.
    Waits,
    /// Has no room until the time is out.
    Stalls,
    Breaks,
    /// Takes nothing and says it is well.
    Lies,
}

fn does() -> impl Strategy<Value = Does> {
    prop_oneof![
        8 => (1..40usize).prop_map(Does::Takes),
        2 => (100..4000usize).prop_map(Does::Takes),
        2 => Just(Does::Interrupted),
        3 => Just(Does::Waits),
        1 => Just(Does::Stalls),
        2 => Just(Does::Breaks),
        1 => Just(Does::Lies),
    ]
}

/// The link that was there is gone: its first write takes nothing, and that of the link made after
/// it may do the same.
fn gone() -> impl Strategy<Value = Vec<Does>> {
    let nothing = || prop_oneof![2 => Just(Does::Breaks), 1 => Just(Does::Lies)];
    let again = prop_oneof![nothing(), does()];
    (nothing(), again, vec(does(), 0..6))
        .prop_map(|(first, second, rest)| [vec![first, second], rest].concat())
}

/// What the last step of a job does, once every byte is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drains {
    Well,
    Breaks,
    Stalls,
}

#[derive(Debug, Clone)]
struct Job {
    len: usize,
    hold: Hold,
    baud: u32,
    /// So many opens find the port held by another program.
    held: usize,
    opens: bool,
    /// The writes; after them everything is taken.
    writes: Vec<Does>,
    drains: Drains,
}

fn job() -> impl Strategy<Value = Job> {
    (
        prop_oneof![1..60usize, 1000..9000usize],
        prop_oneof![1 => Just(Hold::PerJob), 2 => Just(Hold::KeepOpen)],
        prop_oneof![4 => Just(9600), 1 => Just(19200)],
        prop_oneof![3 => Just(0), 1 => 1..4usize],
        prop_oneof![9 => Just(true), 1 => Just(false)],
        prop_oneof![2 => Just(Vec::new()), 3 => vec(does(), 1..12), 3 => gone()],
        prop_oneof![6 => Just(Drains::Well), 1 => Just(Drains::Breaks), 1 => Just(Drains::Stalls)],
    )
        .prop_map(|(len, hold, baud, held, opens, writes, drains)| Job {
            len,
            hold,
            baud,
            held,
            opens,
            writes,
            drains,
        })
}

/// Jobs one after another; in half of the cases one leaves the port open and the next finds it gone.
fn jobs() -> impl Strategy<Value = Vec<Job>> {
    let leaves = job().prop_map(|job| Job {
        hold: Hold::KeepOpen,
        baud: 9600,
        held: 0,
        opens: true,
        writes: Vec::new(),
        drains: Drains::Well,
        ..job
    });
    let finds = (job(), gone()).prop_map(|(job, writes)| Job {
        baud: 9600,
        writes,
        ..job
    });
    let gone = (vec(job(), 0..3), leaves, finds, vec(job(), 0..3))
        .prop_map(|(before, leaves, finds, after)| [before, vec![leaves, finds], after].concat());
    prop_oneof![vec(job(), 1..7), gone]
}

#[derive(Default)]
struct Seen {
    /// Written to as Windows is.
    windows: bool,
    /// What is left of the script of the job in hand.
    writes: VecDeque<Does>,
    held: usize,
    opens: bool,
    drains: Option<Drains>,
    /// What each link of this job got; the first one may be of an earlier job.
    got: Vec<Vec<u8>>,
    opened: usize,
    open_now: usize,
    most_at_once: usize,
    /// How often a link was drained.
    drained: usize,
}

#[derive(Clone, Default)]
struct Ports(Arc<Mutex<Seen>>);

impl Ports {
    fn with<T>(&self, f: impl FnOnce(&mut Seen) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }
}

impl SerialSystem for Ports {
    fn open(
        &self,
        _port: &str,
        _settings: &SerialSettings,
        _exclusive: bool,
    ) -> Result<Box<dyn SerialPort>, SerialError> {
        self.with(|s| {
            if s.held > 0 {
                s.held -= 1;
                Err(SerialError::new(Step::Open, Fault::Busy, "held"))
            } else if !s.opens {
                Err(SerialError::new(Step::Open, Fault::Failed, "no such port"))
            } else {
                s.opened += 1;
                s.open_now += 1;
                s.most_at_once = s.most_at_once.max(s.open_now);
                s.got.push(Vec::new());
                Ok(())
            }
        })?;
        Ok(Box::new(Port(self.clone())))
    }

    fn list(&self) -> Result<Vec<SerialPortInfo>, String> {
        Ok(Vec::new())
    }
}

/// An open port.
struct Port(Ports);

impl Drop for Port {
    fn drop(&mut self) {
        self.0.with(|s| s.open_now -= 1);
    }
}

/// The writing end of a port, and whether the last "no room" was for good.
struct End<'a>(&'a Ports, &'a Mutex<bool>);

impl Write for End<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.with(|s| {
            let does = s.writes.pop_front().unwrap_or(Does::Takes(usize::MAX));
            *self.1.lock().unwrap() = does == Does::Stalls;
            match does {
                Does::Takes(most) => {
                    let n = most.min(bytes.len());
                    s.got.last_mut().unwrap().extend_from_slice(&bytes[..n]);
                    Ok(n)
                }
                Does::Interrupted => Err(ErrorKind::Interrupted.into()),
                Does::Waits | Does::Stalls => Err(ErrorKind::WouldBlock.into()),
                Does::Breaks => Err(ErrorKind::BrokenPipe.into()),
                Does::Lies => Ok(0),
            }
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A clock that stands until it is moved.
struct Hands(Cell<Instant>);

impl Hands {
    fn pass(&self, time: Duration) {
        self.0.set(self.0.get() + time);
    }
}

impl Clock for Hands {
    fn now(&self) -> Instant {
        self.0.get()
    }

    fn sleep(&self, time: Duration) {
        self.pass(time);
    }
}

impl Port {
    /// With the loop the Unix ports have.
    fn write_as_unix(&self, bytes: &[u8], deadline: Instant) -> Result<(), SerialError> {
        let for_good = Mutex::new(false);
        let broken = |e: &io::Error| SerialError::new(Step::Write, Fault::Failed, e.to_string());
        write_whole(bytes, deadline, End(&self.0, &for_good), broken, || {
            if *for_good.lock().unwrap() {
                Err(SerialError::timed_out(Step::Write))
            } else {
                Ok(())
            }
        })
    }

    /// With the loop of Windows: there a port that has no room says that it took nothing, and a call
    /// is not interrupted.
    fn write_as_windows(&self, bytes: &[u8], deadline: Instant) -> Result<(), SerialError> {
        let clock = Hands(Cell::new(Instant::now()));
        write_pieces(bytes, deadline, &clock, |piece| {
            self.0.with(|s| {
                let does = s.writes.pop_front();
                match does.unwrap_or(Does::Takes(usize::MAX)) {
                    Does::Takes(most) => {
                        let n = most.min(piece.len());
                        s.got.last_mut().unwrap().extend_from_slice(&piece[..n]);
                        (n, Ok(()))
                    }
                    Does::Interrupted | Does::Waits | Does::Lies => (0, Ok(())),
                    Does::Stalls => {
                        clock.0.set(deadline);
                        (0, Ok(()))
                    }
                    Does::Breaks => {
                        let gone = SerialError::new(Step::Write, Fault::Failed, "gone");
                        (0, Err(gone))
                    }
                }
            })
        })
    }
}

impl SerialPort for Port {
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), SerialError> {
        if self.0.with(|s| s.windows) {
            self.write_as_windows(bytes, deadline)
        } else {
            self.write_as_unix(bytes, deadline)
        }
    }

    fn drain(&mut self, _deadline: Instant) -> Result<(), SerialError> {
        let drains = self.0.with(|s| {
            s.drained += 1;
            s.drains
        });
        match drains {
            Some(Drains::Breaks) => Err(SerialError::new(Step::Drain, Fault::Failed, "gone")),
            Some(Drains::Stalls) => Err(SerialError::timed_out(Step::Drain)),
            Some(Drains::Well) | None => Ok(()),
        }
    }

    fn lines(&self) -> Result<Lines, SerialError> {
        Ok(Lines::default())
    }

    fn forget_input(&mut self) -> Result<(), SerialError> {
        Ok(())
    }

    fn read(&mut self, _deadline: Instant) -> Result<Option<u8>, SerialError> {
        Ok(None)
    }
}

/// What a link makes of a job: how many bytes it takes, and why it stops before the end.
fn link(writes: &mut VecDeque<Does>, len: usize) -> (usize, Option<&'static str>) {
    let mut taken = 0;
    let mut why = None;
    while taken < len && why.is_none() {
        match writes.pop_front().unwrap_or(Does::Takes(usize::MAX)) {
            Does::Takes(most) => taken += most.min(len - taken),
            Does::Interrupted | Does::Waits => {}
            Does::Stalls => why = Some(reason::DEVICE_TIMEOUT),
            Does::Breaks | Does::Lies => why = Some(reason::DEVICE_WRITE),
        }
    }
    (taken, why)
}

/// The same on Windows: the first byte goes alone, and no room before it is a port with nothing
/// behind it.
fn link_on_windows(writes: &mut VecDeque<Does>, len: usize) -> (usize, Option<&'static str>) {
    let mut taken = 0;
    let mut why = None;
    while taken < len && why.is_none() {
        let piece = if taken == 0 { 1 } else { 1024.min(len - taken) };
        match writes.pop_front().unwrap_or(Does::Takes(usize::MAX)) {
            Does::Takes(most) => taken += most.min(piece),
            Does::Stalls => why = Some(reason::DEVICE_TIMEOUT),
            Does::Interrupted | Does::Waits | Does::Lies if taken > 0 => {}
            _ => why = Some(reason::DEVICE_WRITE),
        }
    }
    (taken, why)
}

/// What a job must come to: the failure, how many bytes each link gets, how many are opened.
struct Due {
    failure: Option<&'static str>,
    links: Vec<usize>,
    opened: usize,
}

/// `kept`: a port with the job's settings is open.
fn due(job: &Job, kept: bool, windows: bool) -> Due {
    let link = if windows { link_on_windows } else { link };
    let mut writes: VecDeque<Does> = job.writes.clone().into();
    let mut links = Vec::new();
    let mut opened = 0;
    let mut try_link = |fresh: bool| {
        if fresh && !job.opens {
            Some(reason::DEVICE_CONNECT)
        } else {
            opened += usize::from(fresh);
            let (taken, why) = link(&mut writes, job.len);
            links.push(taken);
            let why = why.or(match job.drains {
                Drains::Well => None,
                Drains::Breaks => Some(reason::DEVICE_WRITE),
                Drains::Stalls => Some(reason::DEVICE_TIMEOUT),
            });
            match why {
                Some(reason::DEVICE_WRITE) if taken == 0 => Some("nothing"),
                why => why,
            }
        }
    };
    let mut failure = try_link(!kept);
    // An open port that took nothing is opened again, once.
    if kept && failure == Some("nothing") {
        failure = try_link(true);
    }
    if failure == Some("nothing") {
        failure = Some(reason::DEVICE_WRITE);
    }
    Due {
        failure,
        links,
        opened,
    }
}

fn line(job: &Job) -> Line {
    Line {
        settings: Some(SerialSettings {
            baud: job.baud,
            data_bits: 8,
            parity: Parity::None,
            stop_bits: 1,
            flow: Flow::None,
        }),
        hold: job.hold,
        open_timeout: Duration::from_secs(20),
        ask: Ask::default(),
    }
}

/// Who gives the port its bytes: the device by itself, or the whole service, asked to print them as a
/// raw job.
enum Way {
    Device(SerialPrinter),
    Service(Arc<Registry>, Router),
}

impl Way {
    fn device(ports: &Ports) -> Way {
        let time = Duration::from_secs(20);
        Way::Device(SerialPrinter::new("COM3", Arc::new(ports.clone()), time))
    }

    fn service(ports: &Ports) -> Way {
        let settings = Settings {
            write_timeout: Duration::from_secs(20),
            max_wait: Duration::from_secs(600),
            idle_printer: Duration::from_secs(86_400),
            ..Settings::default()
        };
        let systems = Systems {
            platform: Platform::Windows,
            spooler: None,
            drawer: None,
            serial: Some(Arc::new(ports.clone())),
            usb: None,
            devices: Arc::new(device_of),
        };
        let reg = Registry::start_on(&settings, systems);
        let app = api::router(reg.clone());
        Way::Service(reg, app)
    }

    /// The reason the job failed for, if it did.
    async fn send(&self, id: &str, data: &[u8], job: &Job) -> Result<Option<String>, String> {
        match self {
            Way::Device(printer) => {
                let answer = printer.print_on(id, data, &line(job)).await;
                Ok(answer.err().map(|e| e.code.to_string()))
            }
            Way::Service(_, app) => {
                let connection = json!({"kind": "serial", "port": "COM3", "baud": job.baud,
                    "hold": job.hold, "open_timeout_ms": 20_000});
                let body = json!({"schema_version": 2, "mode": "wait", "job_id": id,
                    "connection": connection, "data": BASE64_STANDARD.encode(data)});
                let (_, answer) = post_json(app, "/v2/raw", &body).await;
                match word(&answer, "outcome") {
                    "printed" => Ok(None),
                    "failed" => Ok(Some(word(&answer, "reason_code").to_string())),
                    _ => Err(answer.to_string()),
                }
            }
        }
    }

    async fn let_go(self) {
        match self {
            Way::Device(printer) => printer.release().await,
            Way::Service(reg, _) => {
                reg.begin_stop();
                reg.join_workers().await;
            }
        }
    }
}

/// How often a port that was kept open took nothing of a job, and how often neither did the one
/// opened after it.
type Gone = (u32, u32);

async fn on_a_serial_port(windows: bool, raw: bool, jobs: &[Job]) -> Result<Gone, String> {
    let mut gone = (0, 0);
    let ports = Ports::default();
    ports.with(|s| s.windows = windows);
    let printer = if raw {
        Way::service(&ports)
    } else {
        Way::device(&ports)
    };
    // The speed of the port that is kept open.
    let mut kept: Option<u32> = None;
    for (n, job) in jobs.iter().enumerate() {
        let data = bytes(job.len);
        let had = kept == Some(job.baud);
        ports.with(|s| {
            s.writes = job.writes.clone().into();
            (s.held, s.opens) = (job.held, job.opens);
            s.drains = Some(job.drains);
            s.got = if had { vec![Vec::new()] } else { Vec::new() };
            (s.opened, s.drained) = (0, 0);
        });
        let answer = printer.send(&n.to_string(), &data, job).await?;
        let due = due(job, had, windows);
        ok(answer.as_deref() == due.failure, || {
            format!("job {n}: {answer:?} instead of {:?}", due.failure)
        })?;
        if had && due.opened == 1 {
            gone.0 += 1;
            gone.1 += u32::from(due.links == [0, 0]);
        }
        kept = (answer.is_none() && job.hold == Hold::KeepOpen).then_some(job.baud);
        ports.with(|s| {
            let got: Vec<usize> = s.got.iter().map(Vec::len).collect();
            ok(got == due.links, || {
                format!("job {n}: the links got {got:?} bytes, not {:?}", due.links)
            })?;
            ok(s.got.iter().all(|g| data.starts_with(g)), || {
                format!("job {n}: other bytes than the job's")
            })?;
            let whole = got.last() == Some(&job.len);
            ok(answer.is_some() || (whole && s.drained == 1), || {
                format!("job {n}: printed, and yet {got:?} of {}", job.len)
            })?;
            ok(s.opened == due.opened, || {
                format!("job {n}: opened {} times, not {}", s.opened, due.opened)
            })?;
            ok(s.open_now == usize::from(kept.is_some()), || {
                format!("job {n}: {} ports are open after it", s.open_now)
            })?;
            ok(s.most_at_once <= 1, || {
                format!("job {n}: two ports at once")
            })
        })?;
    }
    printer.let_go().await;
    let left = ports.with(|s| s.open_now);
    ok(left == 0, || {
        "the port is open after the release".to_string()
    })?;
    Ok(gone)
}

#[test]
fn a_serial_port_gets_the_job_once_and_in_order() {
    let gone = Tally::of("a kept port took nothing", 16);
    let twice = Tally::of("nor did the one opened after it", 64);
    let ways = (any::<bool>(), any::<bool>(), jobs());
    check_met(seeds!("serial"), ways, &[&gone, &twice], |case| {
        let (windows, raw, jobs) = case;
        let seen = virtually(on_a_serial_port(*windows, *raw, jobs))?;
        gone.when(seen.0 > 0);
        twice.when(seen.1 > 0);
        Ok(())
    });
}

/// What a write on Windows does: how many bytes it takes, in how many milliseconds, and whether it
/// fails after that.
type Call = (usize, u64, bool);

/// The loop of Windows by itself: what it gives the port, and when it stops.
#[test]
fn the_loop_of_windows_gives_the_first_byte_alone_and_stops_in_time() {
    let took = prop_oneof![3 => 1..2000usize, 2 => Just(0)];
    let ms = prop_oneof![2 => Just(0), 3 => 0..150u64];
    let fails = prop_oneof![8 => Just(false), 1 => Just(true)];
    let calls = vec((took, ms, fails), 0..12);
    let time = prop_oneof![Just(50u64), Just(300), Just(5000)];
    let len = prop_oneof![1..60usize, 1000..9000usize];
    let ends = [
        Tally::of("taken whole", 32),
        Tally::of("timed out", 64),
        Tally::of("nothing taken, and too early for that", 64),
        Tally::of("failed", 32),
    ];
    let jobs = (len, calls, time);
    check_met(seeds!("pieces"), jobs, &ends.each_ref(), |case| {
        let (len, calls, time) = case;
        let data = bytes(*len);
        let clock = Hands(Cell::new(Instant::now()));
        let deadline = clock.now() + Duration::from_millis(*time);
        let mut script: VecDeque<Call> = calls.clone().into();
        let mut got = Vec::new();
        let mut wrong = None;
        let mut last = (0, false);
        let done = write_pieces(&data, deadline, &clock, |piece| {
            let first = got.is_empty();
            let right = data[got.len()..].starts_with(piece)
                && !piece.is_empty()
                && piece.len() <= if first { 1 } else { PIECE };
            if !right || clock.now() >= deadline {
                wrong.get_or_insert(format!("{} bytes after {}", piece.len(), got.len()));
            }
            let (took, ms, fails) = script.pop_front().unwrap_or((usize::MAX, 0, false));
            // Its own time ends with the job's.
            let left = deadline.saturating_duration_since(clock.now());
            clock.pass(Duration::from_millis(ms).min(left));
            let took = took.min(piece.len());
            got.extend_from_slice(&piece[..took]);
            last = (took, fails);
            let gone = SerialError::new(Step::Write, Fault::Failed, "gone");
            (took, if fails { Err(gone) } else { Ok(()) })
        });
        ok(wrong.is_none(), || format!("{wrong:?}"))?;
        ok(data.starts_with(&got), || {
            "other bytes than the job's".into()
        })?;
        let early = clock.now() + EARLY < deadline;
        let (end, rightly) = match &done {
            Ok(()) => (0, got == data && !last.1),
            Err(e) if e.fault == Fault::TimedOut => (1, clock.now() >= deadline && !last.1),
            Err(e) if e.text != "gone" => (2, got.is_empty() && early && last == (0, false)),
            Err(_) => (3, last.1),
        };
        ends[end].when(true);
        let n = got.len();
        let counted = done.as_ref().err().is_none_or(|e| e.taken == n);
        ok(rightly && counted, || {
            format!("{done:?} after {n} bytes, the last write {last:?}")
        })
    });
}

/// A port that another program never gives back: tried until the write timeout, not longer, and
/// nothing is sent.
#[test]
fn a_held_port_is_tried_until_the_write_timeout() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let ports = Ports::default();
    ports.with(|s| s.held = usize::MAX);
    let time = Duration::from_millis(250);
    let printer = SerialPrinter::new("COM3", Arc::new(ports.clone()), time);
    let job = Job {
        len: 5,
        hold: Hold::PerJob,
        baud: 9600,
        held: 0,
        opens: true,
        writes: Vec::new(),
        drains: Drains::Well,
    };
    let begun = Instant::now();
    let answer = runtime.block_on(async { printer.print_on("1", b"12345", &line(&job)).await });
    assert_eq!(answer.unwrap_err().code, v2::reason::DEVICE_BUSY);
    assert!(begun.elapsed() >= time, "{:?}", begun.elapsed());
    assert!(begun.elapsed() < 20 * time, "{:?}", begun.elapsed());
    let tries = usize::MAX - ports.with(|s| s.held);
    assert!((2..=5).contains(&tries), "{tries}");
    assert_eq!(ports.with(|s| s.opened), 0);
}

// ── a serial port that is slow, or does not come back ────────────────────────

/// The time a write has, and an open. In real time: a call that blocks is no timer.
const TIME: Duration = Duration::from_millis(500);

/// What the port does with a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slow {
    /// Opens and takes the job, each in so many milliseconds.
    Works(u64, u64),
    /// Takes so many bytes and does not come back, long after its time is out.
    Stuck(usize),
    /// Opens when nobody waits for it any more.
    Late,
}

#[derive(Debug, Clone)]
struct Turn {
    does: Slow,
    keep: bool,
    /// A look is asked for at the same moment.
    looked_at: bool,
}

fn turn(does: impl Strategy<Value = Slow>) -> impl Strategy<Value = Turn> {
    (does, any::<bool>(), any::<bool>()).prop_map(|(does, keep, looked_at)| Turn {
        does,
        keep,
        looked_at,
    })
}

/// Jobs with one of each kind that does not come back among them.
fn turns() -> impl Strategy<Value = Vec<Turn>> {
    let works = || {
        let ms = || prop_oneof![Just(0), 5..50u64];
        let does = (ms(), ms()).prop_map(|(open, write)| Slow::Works(open, write));
        vec(turn(does), 0..3)
    };
    let stuck = turn((0..=40usize).prop_map(Slow::Stuck));
    let late = turn(Just(Slow::Late));
    (works(), stuck, works(), late, works(), any::<bool>()).prop_map(
        |(a, stuck, b, late, c, late_first)| {
            let (one, two) = if late_first {
                (late, stuck)
            } else {
                (stuck, late)
            };
            [a, vec![one], b, vec![two], c].concat()
        },
    )
}

#[derive(Default)]
struct SlowSeen {
    does: Option<Slow>,
    /// Those that do not come back do now.
    let_go: bool,
    /// The bytes the port got in this turn.
    got: Vec<u8>,
    /// Opens that have not come back.
    opening: usize,
    open_now: usize,
    /// Calls on an open port now.
    calls: usize,
    /// How many ports were given to nobody.
    late: usize,
    broken: Vec<&'static str>,
}

#[derive(Clone, Default)]
struct SlowPorts(Arc<Mutex<SlowSeen>>);

impl SlowPorts {
    fn with<T>(&self, f: impl FnOnce(&mut SlowSeen) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }

    /// Block until the test lets go. (One that failed never does.)
    fn hang(&self) {
        let end = Instant::now() + Duration::from_secs(20);
        while !self.with(|s| s.let_go) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// `f` as a call on an open port.
    fn call<T>(&self, f: impl FnOnce() -> T) -> T {
        self.with(|s| {
            s.calls += 1;
            if s.calls > 1 {
                s.broken.push("two calls on an open port at once");
            }
        });
        let done = f();
        self.with(|s| s.calls -= 1);
        done
    }

    /// Until every call has come back and `open` ports are open.
    async fn settle(&self, open: usize) -> Verdict {
        let end = Instant::now() + Duration::from_secs(20);
        let settled = || self.with(|s| (s.opening, s.calls, s.open_now) == (0, 0, open));
        while !settled() && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        ok(settled(), || {
            let now = self.with(|s| s.open_now);
            format!("{now} ports are open, not {open}")
        })
    }
}

impl SerialSystem for SlowPorts {
    fn open(
        &self,
        _port: &str,
        _settings: &SerialSettings,
        _exclusive: bool,
    ) -> Result<Box<dyn SerialPort>, SerialError> {
        let does = self.with(|s| {
            s.opening += 1;
            // The next open is another one.
            let late = s.does == Some(Slow::Late);
            if late {
                s.does.take()
            } else {
                s.does
            }
        });
        match does {
            Some(Slow::Works(ms, _)) => std::thread::sleep(Duration::from_millis(ms)),
            Some(Slow::Late) => self.hang(),
            Some(Slow::Stuck(_)) | None => {}
        }
        self.with(|s| {
            s.opening -= 1;
            if s.open_now > 0 {
                s.broken.push("opened while it was open");
            }
            s.open_now += 1;
            s.late += usize::from(does == Some(Slow::Late));
        });
        Ok(Box::new(SlowPort(self.clone())))
    }

    fn list(&self) -> Result<Vec<SerialPortInfo>, String> {
        Ok(Vec::new())
    }
}

struct SlowPort(SlowPorts);

impl Drop for SlowPort {
    fn drop(&mut self) {
        self.0.with(|s| s.open_now -= 1);
    }
}

impl SerialPort for SlowPort {
    fn write(&mut self, bytes: &[u8], _deadline: Instant) -> Result<(), SerialError> {
        let ports = &self.0;
        ports.call(|| {
            let take = |bytes: &[u8]| ports.with(|s| s.got.extend_from_slice(bytes));
            match ports.with(|s| s.does.take()) {
                // A look's question; no job is this short.
                None if bytes.len() == 3 => Ok(()),
                Some(Slow::Works(_, ms)) => {
                    let (first, rest) = bytes.split_at(bytes.len() / 2);
                    take(first);
                    std::thread::sleep(Duration::from_millis(ms));
                    take(rest);
                    Ok(())
                }
                Some(Slow::Stuck(n)) => {
                    take(&bytes[..n]);
                    ports.hang();
                    Err(SerialError::timed_out(Step::Write).after(n))
                }
                Some(Slow::Late) | None => {
                    take(bytes);
                    Ok(())
                }
            }
        })
    }

    fn drain(&mut self, _deadline: Instant) -> Result<(), SerialError> {
        self.0.call(|| Ok(()))
    }

    fn lines(&self) -> Result<Lines, SerialError> {
        self.0.call(|| Ok(Lines::default()))
    }

    fn forget_input(&mut self) -> Result<(), SerialError> {
        self.0.call(|| Ok(()))
    }

    /// A printer that is well.
    fn read(&mut self, _deadline: Instant) -> Result<Option<u8>, SerialError> {
        self.0.call(|| Ok(Some(0x12)))
    }
}

async fn on_a_slow_port(turns: Vec<Turn>) -> Verdict {
    let ports = SlowPorts::default();
    let printer = SerialPrinter::new("COM3", Arc::new(ports.clone()), TIME);
    let mut kept: Option<u32> = None;
    for (n, turn) in turns.iter().enumerate() {
        let here = |e: String| format!("job {n}: {e}");
        let data = [vec![n as u8 + 1], bytes(40)].concat();
        // An open that comes late needs a port that is not open with these settings.
        let baud = match kept {
            Some(9600) if turn.does == Slow::Late => 19200,
            Some(baud) if turn.does != Slow::Late => baud,
            _ => 9600,
        };
        ports.with(|s| {
            (s.does, s.let_go) = (Some(turn.does), false);
            s.got.clear();
        });
        let line = Line {
            settings: Some(SerialSettings {
                baud,
                data_bits: 8,
                parity: Parity::None,
                stop_bits: 1,
                flow: Flow::None,
            }),
            hold: if turn.keep {
                Hold::KeepOpen
            } else {
                Hold::PerJob
            },
            open_timeout: TIME,
            ask: Ask {
                query: StatusQuery::DleEot,
                before_job: false,
            },
        };
        // The look comes second: it waits for the job.
        let job = printer.print_on("job", &data, &line);
        let (answer, looked) = if turn.looked_at {
            let (answer, looked) = tokio::join!(job, printer.look_on(&line));
            (answer, Some(looked.map(|look| look.status.ready)))
        } else {
            (job.await, None)
        };
        let (want, taken) = match turn.does {
            Slow::Works(..) => (None, data.len()),
            Slow::Stuck(n) => (Some(reason::DEVICE_TIMEOUT), n),
            Slow::Late => (Some(reason::DEVICE_CONNECT), 0),
        };
        let code = answer.as_ref().err().map(|e| e.code);
        ok(code == want, || {
            here(format!("{answer:?} instead of {want:?}"))
        })?;
        if let Slow::Stuck(_) = turn.does {
            // The call still has the port: the next one, a look or a job, is not begun.
            let next = match looked {
                Some(looked) => looked.map(|_| ()),
                None => printer.print_on("next", b"next", &line).await.map(|_| ()),
            };
            let not_begun = |e: &DeviceError| {
                e.code == reason::DEVICE_TIMEOUT && e.text.contains("was not begun")
            };
            ok(next.as_ref().is_err_and(not_begun), || {
                here(format!("the next one: {next:?}"))
            })?;
        } else if let Some(looked) = looked {
            ok(looked == Ok(Ready::Yes), || {
                here(format!("the look: {looked:?}"))
            })?;
        }
        kept = (answer.is_ok() && turn.keep).then_some(baud);
        ports.with(|s| s.let_go = true);
        let open = usize::from(kept.is_some());
        ports.settle(open).await.map_err(here)?;
        ports.with(|s| {
            ok(s.got == data[..taken], || {
                here(format!("{} bytes, not the first {taken}", s.got.len()))
            })?;
            ok(s.broken.is_empty(), || here(s.broken.join("; ")))
        })?;
    }
    printer.release().await;
    ports.settle(0).await?;
    // The open that came late did give a port, and nobody has it.
    let late = ports.with(|s| s.late);
    ok(late == 1, || format!("{late} opens came late"))
}

/// Every case has several printers at once, each with an open and a write that do not come back.
#[test]
fn a_call_that_does_not_come_back_harms_no_other_job() {
    let printers = vec(turns(), 12);
    check_cases(cases().div_ceil(32), seeds!("slow"), printers, |printers| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let begin = |turns: &Vec<Turn>| tokio::spawn(on_a_slow_port(turns.clone()));
            let running: Vec<_> = printers.iter().map(begin).collect();
            for (n, printer) in running.into_iter().enumerate() {
                let done = printer.await.map_err(|e| e.to_string())?;
                done.map_err(|e| format!("printer {n}: {e}"))?;
            }
            Ok(())
        })
    });
}

// ── a network printer ────────────────────────────────────────────────────────

/// A connection that follows a script.
struct Connection {
    writes: VecDeque<Does>,
    got: Vec<u8>,
    /// The most bytes one write was given.
    most: usize,
    /// How many bytes it had when it was shut down.
    shut: Option<usize>,
    shuts: bool,
}

impl AsyncWrite for Connection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.most = self.most.max(bytes.len());
        match self.writes.pop_front().unwrap_or(Does::Takes(usize::MAX)) {
            Does::Takes(most) => {
                let n = most.min(bytes.len());
                self.got.extend_from_slice(&bytes[..n]);
                Poll::Ready(Ok(n))
            }
            Does::Interrupted | Does::Waits => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            Does::Stalls | Does::Breaks => Poll::Ready(Err(ErrorKind::ConnectionReset.into())),
            Does::Lies => Poll::Ready(Ok(0)),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.shut = Some(self.got.len());
        Poll::Ready(if self.shuts {
            Ok(())
        } else {
            Err(ErrorKind::ConnectionReset.into())
        })
    }
}

#[test]
fn a_connection_gets_the_job_once_and_in_order() {
    let len = prop_oneof![1..200usize, 10_000..60_000usize];
    let shuts = prop_oneof![5 => Just(true), 1 => Just(false)];
    let cases = (len, vec(does(), 0..12), shuts);
    check(seeds!("tcp"), cases, |(len, writes, shuts)| {
        let data = bytes(*len);
        let mut to = Connection {
            writes: writes.clone().into(),
            got: Vec::new(),
            most: 0,
            shut: None,
            shuts: *shuts,
        };
        let sent = virtually(send_whole(&mut to, &data)).is_ok();
        let (taken, why) = link(&mut writes.clone().into(), *len);
        ok(to.got == data[..taken], || {
            format!("{} bytes, not the first {taken}", to.got.len())
        })?;
        ok(sent == (why.is_none() && *shuts), || {
            format!("sent: {sent}, and yet {why:?}")
        })?;
        ok(to.shut == why.is_none().then_some(*len), || {
            format!("shut down at {:?}", to.shut)
        })?;
        ok(to.most <= TCP_SEND_BUFFER as usize, || {
            format!("{} bytes in one write", to.most)
        })
    });
}
