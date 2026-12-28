//! Lane T: a job's bytes on their way. Whatever pieces a port or a connection takes them in, however
//! often it says "try again" and wherever it breaks, it gets them once and in their order — all of
//! them, or the job is failed and it got the first of them only.
//!
//! Not driven here: `winserial`'s own loop around `WriteFile` and the look at the send queue after
//! it (they call Windows), and the two systems' own sockets.

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Write};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use print_contract::reason;
use print_contract::v2::{self, Flow, Hold, Parity, SerialPortInfo};
use print_service::device::{send_whole, Device, TCP_SEND_BUFFER};
use print_service::serial::{
    write_whole, Fault, Line, Lines, SerialError, SerialPort, SerialPrinter, SerialSettings,
    SerialSystem, Step,
};
use proptest::collection::vec;
use proptest::prelude::*;
use tokio::io::AsyncWrite;

use crate::common::{check, ok, seeds, virtually, Verdict};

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
        prop_oneof![1 => Just(Vec::new()), 3 => vec(does(), 1..12)],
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

#[derive(Default)]
struct Seen {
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

impl SerialPort for Port {
    /// With the loop the Unix ports have.
    fn write(&mut self, bytes: &[u8], _deadline: Instant) -> Result<(), SerialError> {
        let for_good = Mutex::new(false);
        let broken = |e: &io::Error| SerialError::new(Step::Write, Fault::Failed, e.to_string());
        write_whole(bytes, End(&self.0, &for_good), broken, || {
            if *for_good.lock().unwrap() {
                Err(SerialError::timed_out(Step::Write))
            } else {
                Ok(())
            }
        })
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

/// What a job must come to: the failure, how many bytes each link gets, how many are opened.
struct Due {
    failure: Option<&'static str>,
    links: Vec<usize>,
    opened: usize,
}

/// `kept`: a port with the job's settings is open.
fn due(job: &Job, kept: bool) -> Due {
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
        settings: SerialSettings {
            baud: job.baud,
            data_bits: 8,
            parity: Parity::None,
            stop_bits: 1,
            flow: Flow::None,
        },
        hold: job.hold,
        open_timeout: Duration::from_secs(20),
    }
}

async fn on_a_serial_port(jobs: &[Job]) -> Verdict {
    let ports = Ports::default();
    let printer = SerialPrinter::new("COM3", Arc::new(ports.clone()), Duration::from_secs(20));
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
        let id = n.to_string();
        let answer = printer.print_on(&id, &data, &line(job)).await;
        let answer = answer.err().map(|e| e.code);
        let due = due(job, had);
        ok(answer == due.failure, || {
            format!("job {n}: {answer:?} instead of {:?}", due.failure)
        })?;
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
    printer.release().await;
    let left = ports.with(|s| s.open_now);
    ok(left == 0, || {
        "the port is open after the release".to_string()
    })
}

#[test]
fn a_serial_port_gets_the_job_once_and_in_order() {
    check(seeds!("serial"), vec(job(), 1..7), |jobs| {
        virtually(on_a_serial_port(jobs))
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
