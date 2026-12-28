//! Method `serial`: a printer on a serial port (a real one, or the port a USB adapter makes).
//!
//! Everything but the system's own calls is here: when the port is opened and closed, how long is
//! waited for a port another program holds, what a failure is called, what a look says. The calls
//! are behind the [`SerialSystem`] and [`SerialPort`] traits: `winserial` on Windows, `unixserial`
//! on Unix, a fake in the tests.
//!
//! Those calls block, and some cannot be cancelled. They run on the blocking pool. The call that
//! works on an open port holds the printer's lock until it returns, whether or not the service still
//! waits for it, so an abandoned call never blocks the printer's worker for good and never has
//! another one beside it. It is given the job's deadline and ends by itself soon after it; what had
//! not left the port by then is thrown away with it.
//!
//! An OPEN is different: on a Bluetooth port it is the connecting itself, takes seconds, and may
//! not come back while the printer is off. It holds no lock and has a time of its own; one that is
//! given up is left to end by itself, and the port it may still give is closed at once, unused.
//! At most [`OPENS_IN_FLIGHT`] of one printer are waited out like that.

use std::io::{self, ErrorKind, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use print_contract::v2::{
    self, Flow, Hold, Parity, Ready, SerialPortInfo, Status, StatusQuery, StatusReason,
};
use print_contract::{reason, DriverPage};

use crate::device::{Device, DeviceError, DeviceFuture, Handover, PortLook};
use crate::driver::Pen;
use crate::spooler::{off_runtime, InFlight, Stopped};
use crate::status::{by_the_connection, unknown, Ask, Asked, Dialogue, ANSWER};

/// How often a port that another program holds is tried again.
pub const BUSY_RETRY: Duration = Duration::from_millis(100);

/// The most opens of one printer's port that have not come back, given up ones included.
pub const OPENS_IN_FLIGHT: usize = 4;

/// How long after a job's deadline its call into the system may still answer. The call watches the
/// deadline itself and says what the matter was; one that does not is given up after this.
const GRACE: Duration = Duration::from_millis(500);

/// How a port is set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SerialSettings {
    /// One of [`v2::BAUD_RATES`].
    pub baud: u32,
    /// 7 or 8.
    pub data_bits: u8,
    pub parity: Parity,
    /// 1 or 2.
    pub stop_bits: u8,
    pub flow: Flow,
}

/// `9600 8N1`.
impl std::fmt::Display for SerialSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let parity = match self.parity {
            Parity::None => 'N',
            Parity::Even => 'E',
            Parity::Odd => 'O',
        };
        write!(
            f,
            "{} {}{parity}{}",
            self.baud, self.data_bits, self.stop_bits
        )
    }
}

/// What one job or look brings for its serial port: how to set it up, and who has it afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Line {
    pub settings: SerialSettings,
    pub hold: Hold,
    /// How long an open may take.
    pub open_timeout: Duration,
    /// What the printer is asked.
    pub ask: Ask,
}

/// A connection as the contract has it, its defaults filled in; what the printer is asked is in its
/// profile.
impl From<&v2::Serial> for Line {
    fn from(s: &v2::Serial) -> Line {
        Line {
            settings: SerialSettings {
                baud: s.baud,
                data_bits: s.data_bits.unwrap_or(8),
                parity: s.parity.unwrap_or_default(),
                stop_bits: s.stop_bits.unwrap_or(1),
                flow: s.flow.unwrap_or_default(),
            },
            hold: s.hold.unwrap_or_default(),
            open_timeout: Duration::from_millis(
                s.open_timeout_ms.unwrap_or(v2::DEFAULT_OPEN_TIMEOUT_MS),
            ),
            ask: Ask::default(),
        }
    }
}

/// Which step failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Open,
    Configure,
    Write,
    Drain,
}

/// How it failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Another program holds the port.
    Busy,
    /// The deadline came first.
    TimedOut,
    Failed,
}

/// A failure of a serial port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialError {
    pub step: Step,
    pub fault: Fault,
    /// The system's own words.
    pub text: String,
    /// How many of the job's bytes the port had taken before it.
    pub taken: usize,
}

impl SerialError {
    pub fn new(step: Step, fault: Fault, text: impl Into<String>) -> SerialError {
        SerialError {
            step,
            fault,
            text: text.into(),
            taken: 0,
        }
    }

    /// This failure, after the port had taken `taken` bytes of the job.
    pub fn after(self, taken: usize) -> SerialError {
        SerialError { taken, ..self }
    }

    /// The deadline came before `step` was done.
    pub fn timed_out(step: Step) -> SerialError {
        SerialError::new(step, Fault::TimedOut, "not done in time")
    }
}

/// The printer's lines as the system reports them: `Some(true)` up, `Some(false)` low, `None` when
/// the system does not tell.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Lines {
    pub cts: Option<bool>,
    pub dsr: Option<bool>,
}

/// The serial ports of the system. Every call may block; none but an open may outlive its deadline
/// by much.
pub trait SerialSystem: Send + Sync + 'static {
    /// Open `port` and set it up; on a Bluetooth port, connect. `exclusive`: nobody else may open
    /// it until it is closed (where the system can say so; on Windows an open port is always
    /// exclusive).
    fn open(
        &self,
        port: &str,
        settings: &SerialSettings,
        exclusive: bool,
    ) -> Result<Box<dyn SerialPort>, SerialError>;

    /// The ports the system knows.
    fn list(&self) -> Result<Vec<SerialPortInfo>, String>;
}

/// An open port. Dropping it closes it; bytes written and not drained are thrown away then, so that
/// neither the close waits for them nor a failed job prints on later.
pub trait SerialPort: Send {
    /// Give the port all of `bytes` by `deadline`. A failure says how many of them it had taken
    /// ([`SerialError::after`]); a port that takes nothing at all without an error is a failure too.
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), SerialError>;

    /// Wait until every byte written has left the port, until `deadline`.
    fn drain(&mut self, deadline: Instant) -> Result<(), SerialError>;

    /// The printer's lines now. An error is a port that is not there any more; a system that does
    /// not tell the lines answers [`Lines::default`].
    fn lines(&self) -> Result<Lines, SerialError>;

    /// Throw away what the printer sent and nobody has read.
    fn forget_input(&mut self) -> Result<(), SerialError>;

    /// The next byte the printer sent or sends until `deadline`; `None`: none came.
    fn read(&mut self, deadline: Instant) -> Result<Option<u8>, SerialError>;
}

/// Write all of `bytes` to a port that takes as much of a write as it has room for and answers
/// `WouldBlock` when it has none: then `wait_for_room` waits, or fails when the time is out. Any
/// other error `failed` names. The failure says how many of the bytes the port had taken.
pub fn write_whole(
    bytes: &[u8],
    mut port: impl Write,
    failed: impl Fn(&io::Error) -> SerialError,
    wait_for_room: impl Fn() -> Result<(), SerialError>,
) -> Result<(), SerialError> {
    let mut taken = 0;
    while taken < bytes.len() {
        let done = match port.write(&bytes[taken..]) {
            // No room is said by WouldBlock.
            Ok(0) => {
                let text = "the port takes nothing and does not say why";
                Err(SerialError::new(Step::Write, Fault::Failed, text))
            }
            Ok(n) => {
                taken += n;
                Ok(())
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => Ok(()),
            Err(e) if e.kind() == ErrorKind::WouldBlock => wait_for_room(),
            Err(e) => Err(failed(&e)),
        };
        done.map_err(|e| e.after(taken))?;
    }
    Ok(())
}

/// The most bytes given to Windows in one write.
pub const PIECE: usize = 1024;

/// A write that took nothing this long before its time was out did not wait for the printer: there
/// is nothing behind the port any more. (Windows keeps the time to some 16 ms.)
pub const EARLY: Duration = Duration::from_millis(100);

/// The time a loop goes by. The system's ([`SystemClock`]) but in tests.
pub trait Clock {
    fn now(&self) -> Instant;
    fn sleep(&self, time: Duration);
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, time: Duration) {
        std::thread::sleep(time);
    }
}

/// Write all of `bytes` to a port whose write comes back when it took everything it was given or
/// when its own time is out, and says how many bytes it took either way (Windows). `write` gives the
/// port one piece, with what is left until the `deadline`. The failure says how many of the bytes
/// the port had taken. Used by `winserial`; here, so that it is tested on every platform.
pub fn write_pieces(
    bytes: &[u8],
    deadline: Instant,
    clock: &impl Clock,
    mut write: impl FnMut(&[u8]) -> (usize, Result<(), SerialError>),
) -> Result<(), SerialError> {
    let mut taken = 0;
    while taken < bytes.len() {
        if clock.now() >= deadline {
            return Err(SerialError::timed_out(Step::Write).after(taken));
        }
        // Of a write that failed Windows does not say how much of it went out. So the first one is
        // a single byte: a link that is gone is found by it, with nothing of the job out — or, at
        // worst, with one ESC, which the job sent again begins with too (what a printer makes of
        // the two is in docs/operations/print-service.md, and on the list of what is to be seen on
        // paper).
        let most = if taken == 0 { 1 } else { PIECE };
        let piece = &bytes[taken..bytes.len().min(taken + most)];
        let (written, done) = write(piece);
        let written = written.min(piece.len());
        done.map_err(|e| e.after(taken + written))?;
        if written == 0 {
            if taken == 0 && clock.now() + EARLY < deadline {
                let text = "the port takes nothing and does not say why";
                return Err(SerialError::new(Step::Write, Fault::Failed, text));
            }
            // The timeout ran out, or a driver that has no room yet.
            clock.sleep(LOOK_EVERY);
        }
        taken += written;
    }
    Ok(())
}

/// How often the output queue and the printer's lines are looked at.
pub(crate) const LOOK_EVERY: Duration = Duration::from_millis(5);

/// How long `bytes` take on the wire: 10 bits each, and a quarter on top for a parity bit, a second
/// stop bit and a printer that now and then holds the line.
pub fn wire_time(bytes: usize, baud: u32) -> Duration {
    Duration::from_micros(bytes as u64 * 12_500_000 / u64::from(baud))
}

/// Sleep for `time`, but not beyond `deadline`.
pub(crate) fn pause(time: Duration, deadline: Instant) {
    std::thread::sleep(time.min(deadline.saturating_duration_since(Instant::now())));
}

/// Wait until every byte written has left the port: until the system's queue is empty, and `chip`
/// more, the time of what is in the chip then, which nobody can be asked about without waiting for
/// it without end. `queued` asks for the bytes in the queue; `None`: the system does not tell. A
/// queue that is not empty at the `deadline` is a failure; the wait for the chip only ends there.
pub fn wait_until_sent(
    deadline: Instant,
    chip: Duration,
    mut queued: impl FnMut() -> Result<Option<u32>, SerialError>,
) -> Result<(), SerialError> {
    while queued()?.is_some_and(|n| n > 0) {
        if Instant::now() >= deadline {
            return Err(SerialError::timed_out(Step::Drain));
        }
        std::thread::sleep(LOOK_EVERY);
    }
    pause(chip, deadline);
    Ok(())
}

/// This build's serial ports.
pub fn system() -> Option<Arc<dyn SerialSystem>> {
    #[cfg(windows)]
    let system: Option<Arc<dyn SerialSystem>> = Some(Arc::new(crate::winserial::WinSerial));
    #[cfg(unix)]
    let system: Option<Arc<dyn SerialSystem>> = Some(Arc::new(crate::unixserial::UnixSerial));
    #[cfg(not(any(windows, unix)))]
    let system: Option<Arc<dyn SerialSystem>> = None;
    system
}

/// How much of a port's input queue may fill before XOFF, and drain before XON, as the Windows `DCB`
/// has it (`XonLim`, `XoffLim`): both are set from the size of the `queue`, never given back as they
/// were read — some USB adapters tell values that they then refuse. Used by `winserial`; here, so
/// that it is tested on every platform.
pub fn queue_limit(queue: u32) -> u16 {
    // 0: the driver does not tell. No queue is smaller than this.
    let queue = if queue == 0 { 256 } else { queue };
    u16::try_from(queue / 4).unwrap_or(u16::MAX)
}

/// The bit field of the Windows `DCB` structure (`windows-sys` has it as one number): which bits
/// say what. Used by `winserial`; here, so that it is tested on every platform.
pub mod dcb {
    use super::{Flow, Parity, SerialSettings};

    /// Windows has no other mode.
    pub const BINARY: u32 = 1;
    pub const PARITY: u32 = 1 << 1;
    /// Nothing is sent while the printer holds CTS low.
    pub const OUT_CTS: u32 = 1 << 2;
    /// The same with DSR.
    pub const OUT_DSR: u32 = 1 << 3;
    /// DTR is up while the port is open.
    pub const DTR_ENABLE: u32 = 1 << 4;
    /// An XOFF from the printer stops the sending until its XON.
    pub const OUT_X: u32 = 1 << 8;
    /// RTS is up while the port is open.
    pub const RTS_ENABLE: u32 = 1 << 12;

    /// The bits for these settings. All the others are off: above all `fAbortOnError`, after which
    /// every call would fail until the error is cleared. Our own two lines are simply up: a printer
    /// sends back a few bytes at most, so there is nothing to hold it for.
    pub fn bits(settings: &SerialSettings) -> u32 {
        let parity = if settings.parity == Parity::None {
            0
        } else {
            PARITY
        };
        let flow = match settings.flow {
            Flow::None => 0,
            Flow::RtsCts => OUT_CTS,
            Flow::DtrDsr => OUT_DSR,
            Flow::XonXoff => OUT_X,
        };
        BINARY | DTR_ENABLE | RTS_ENABLE | parity | flow
    }
}

/// A port as Windows lists it: the name of the device behind it, and the port's own. Used by
/// `winserial`; here, so that it is tested on every platform.
pub fn windows_port(device: String, port: String) -> SerialPortInfo {
    // `\Device\BthModem0`: "Standard Serial over Bluetooth link".
    let bluetooth = device.to_ascii_lowercase().contains("bthmodem");
    let description = if bluetooth {
        format!("{device} (Bluetooth; of a paired printer's two ports the outgoing one prints)")
    } else {
        device
    };
    SerialPortInfo {
        port,
        description: Some(description),
        bluetooth,
    }
}

/// The ports the system knows, within `wait`.
pub async fn ports(
    system: &Arc<dyn SerialSystem>,
    reads: &Arc<InFlight>,
    wait: Duration,
) -> Result<Vec<SerialPortInfo>, DeviceError> {
    let Some(token) = reads.enter() else {
        return Err(DeviceError::new(
            reason::DEVICE_TIMEOUT,
            "earlier requests for the system's serial port list have not been answered yet",
        ));
    };
    let s = system.clone();
    match off_runtime(token, wait, move || s.list()).await {
        Ok(Ok(list)) => Ok(list),
        Ok(Err(e)) | Err(Stopped::Panicked(e)) => Err(DeviceError::new(
            reason::DEVICE_CONNECT,
            format!("the system did not give its serial port list: {e}"),
        )),
        Err(Stopped::TimedOut) => Err(DeviceError::new(
            reason::DEVICE_TIMEOUT,
            format!(
                "the system did not give its serial port list within {} ms",
                wait.as_millis()
            ),
        )),
    }
}

/// A port kept open between jobs, and how it was set up.
struct Kept {
    port: Box<dyn SerialPort>,
    settings: SerialSettings,
}

/// The place of the port between jobs. Whatever works on an open port holds it.
type Place = tokio::sync::OwnedMutexGuard<Option<Kept>>;

/// A job that did not go through, and the printer's lines at that moment, if they say anything.
struct Failure {
    error: SerialError,
    lines: Option<Lines>,
}

/// The time one job or look has: opens have their own, and what they take is not taken from the
/// rest.
struct Time {
    opening: Duration,
    /// The end of the rest: of waiting for a port another program holds, and of the writing, which
    /// has the time its bytes need on the wire besides ([`wire_time`]).
    deadline: Instant,
}

/// The printer's lines, `None` on a Bluetooth port: its driver answers for lines that no wire has.
/// An error is a port that is not there any more.
fn lines_of(
    system: &dyn SerialSystem,
    name: &str,
    port: &dyn SerialPort,
) -> Result<Option<Lines>, SerialError> {
    let lines = port.lines()?;
    let bluetooth = system.list().is_ok_and(|ports| {
        ports
            .iter()
            .any(|p| p.bluetooth && p.port.eq_ignore_ascii_case(name))
    });
    Ok((!bluetooth).then_some(lines))
}

/// Ask the printer on an open port. The port must be drained: a question in the middle of a job would
/// be taken for a part of it.
fn ask(
    port: &mut dyn SerialPort,
    in_doubt: bool,
    deadline: Instant,
) -> Result<Asked, SerialError> {
    let in_time = || deadline.min(Instant::now() + ANSWER);
    let mut dialogue = Dialogue::begin(in_doubt);
    while let Some(question) = dialogue.question() {
        port.forget_input()?;
        let until = in_time();
        match port.write(&question, until) {
            Ok(()) => dialogue.heard(port.read(until)?),
            // Nothing of it has left, so the job that may follow is not taken for its end.
            Err(e) if e.fault == Fault::TimedOut && e.taken == 0 => dialogue.heard(None),
            Err(e) => return Err(e.after(0)),
        }
    }
    if dialogue.may_have_more() && port.read(in_time())?.is_some() {
        dialogue.had_more();
    }
    Ok(dialogue.end())
}

/// What an open port says of its printer.
struct Found {
    status: Status,
    lines: Option<Lines>,
    /// The printer's own answers, in words, when it was asked.
    answers: Option<String>,
}

/// Whether the printer on an open port is ready: its line, where the flow control obeys it, then its
/// own answers. `in_doubt`: [`Asked::in_doubt`] of the last time this printer was asked.
fn find_out(
    system: &dyn SerialSystem,
    name: &str,
    port: &mut dyn SerialPort,
    line: &Line,
    in_doubt: &AtomicBool,
    deadline: Instant,
) -> Result<Found, SerialError> {
    let lines = lines_of(system, name, port)?;
    let obeyed = lines.and_then(|l| obeyed_line(line.settings.flow, &l));
    let mut found = Found {
        status: unknown(),
        lines,
        answers: None,
    };
    if let Some((_, Some(false))) = obeyed {
        // A question would not leave the port.
        found.status = by_the_connection(StatusReason::Offline);
    } else if line.ask.query == StatusQuery::DleEot {
        let asked = ask(port, in_doubt.load(Ordering::SeqCst), deadline)?;
        in_doubt.store(asked.in_doubt, Ordering::SeqCst);
        found.status = asked.status;
        found.answers = Some(asked.text);
    }
    Ok(found)
}

/// A printer on a serial port. Which settings a job is sent with, and whether the port stays open
/// after it, the job itself says ([`Line`]).
pub struct SerialPrinter {
    port: String,
    system: Arc<dyn SerialSystem>,
    write_timeout: Duration,
    /// The port between jobs, if it is kept open.
    kept: Arc<tokio::sync::Mutex<Option<Kept>>>,
    /// The opens that have not come back.
    opening: Arc<InFlight>,
    /// [`Asked::in_doubt`] of the last time the printer was asked. Touched in the port's place only.
    in_doubt: Arc<AtomicBool>,
}

impl SerialPrinter {
    pub fn new(
        port: impl Into<String>,
        system: Arc<dyn SerialSystem>,
        write_timeout: Duration,
    ) -> SerialPrinter {
        SerialPrinter {
            port: port.into(),
            system,
            write_timeout,
            kept: Arc::new(tokio::sync::Mutex::new(None)),
            opening: InFlight::new(OPENS_IN_FLIGHT),
            in_doubt: Arc::default(),
        }
    }

    fn time(&self, line: &Line) -> Time {
        Time {
            opening: line.open_timeout,
            deadline: Instant::now() + self.write_timeout,
        }
    }

    /// The port's place, when nothing else works on the port, waited for at most `wait`. `what`:
    /// "the job", "the look".
    async fn place(&self, what: &str, wait: Duration) -> Result<Place, DeviceError> {
        let lock = self.kept.clone().lock_owned();
        tokio::time::timeout(wait, lock).await.map_err(|_| {
            DeviceError::new(
                reason::DEVICE_TIMEOUT,
                format!(
                    "serial port {}: an earlier job or look has not returned from the system yet; \
                     {what} was not begun",
                    self.port
                ),
            )
        })
    }

    /// Run `f`, which works on an open port, off the runtime. The place is given back with its
    /// result; a call that does not come back in time (`Err`) keeps it until it does.
    async fn on_port<T: Send + 'static>(
        &self,
        what: &str,
        mut place: Place,
        deadline: Instant,
        f: impl FnOnce(&mut Option<Kept>) -> T + Send + 'static,
    ) -> Result<(Place, T), DeviceError> {
        let time = deadline.saturating_duration_since(Instant::now());
        let bound = time + GRACE;
        let call = tokio::task::spawn_blocking(move || {
            let done = f(&mut place);
            (place, done)
        });
        match tokio::time::timeout(bound, call).await {
            Ok(Ok(done)) => Ok(done),
            Ok(Err(e)) => Err(DeviceError::new(
                reason::DEVICE_WRITE,
                format!("serial port {}: {what} failed: {e}", self.port),
            )),
            Err(_) => Err(DeviceError::new(
                reason::DEVICE_TIMEOUT,
                format!(
                    "serial port {}: the system did not answer within {} ms",
                    self.port,
                    time.as_millis()
                ),
            )),
        }
    }

    /// Open the port. `patient`: one another program holds is tried again until the deadline.
    async fn open(
        &self,
        line: &Line,
        exclusive: bool,
        patient: bool,
        time: &mut Time,
    ) -> Result<Box<dyn SerialPort>, DeviceError> {
        let not_opened = |text: String| Err(DeviceError::new(reason::DEVICE_CONNECT, text));
        loop {
            let Some(token) = self.opening.enter() else {
                return not_opened(format!(
                    "serial port {}: {OPENS_IN_FLIGHT} earlier opens of it have not come back from \
                     the system yet; nothing was sent",
                    self.port
                ));
            };
            let (system, port, settings) = (self.system.clone(), self.port.clone(), line.settings);
            let begun = Instant::now();
            // Given up, the call runs on; the port it may still give is dropped with its result,
            // which closes it.
            let opened = off_runtime(token, time.opening, move || {
                system.open(&port, &settings, exclusive)
            })
            .await;
            let took = begun.elapsed();
            time.opening = time.opening.saturating_sub(took);
            time.deadline += took;
            match opened {
                Ok(Ok(port)) => return Ok(port),
                Ok(Err(e)) if e.fault == Fault::Busy => {
                    let left = time.deadline.saturating_duration_since(Instant::now());
                    if !patient || left.is_zero() || time.opening.is_zero() {
                        return Err(self.busy_port(&e, patient));
                    }
                    tokio::time::sleep(BUSY_RETRY.min(left)).await;
                }
                Ok(Err(e)) => return Err(not_done(&self.port, &e)),
                Err(Stopped::TimedOut) => {
                    return not_opened(format!(
                        "serial port {}: the port did not open in {} ms - a Bluetooth printer that \
                         is off or out of range looks like this; nothing was sent",
                        self.port,
                        line.open_timeout.as_millis()
                    ))
                }
                Err(Stopped::Panicked(e)) => {
                    return not_opened(format!("serial port {}: the open failed: {e}", self.port))
                }
            }
        }
    }

    /// A port that is held.
    fn busy_port(&self, e: &SerialError, waited: bool) -> DeviceError {
        let holder = if self.opening.busy() > 0 {
            "another program, or by an earlier open of this service that has not come back yet"
        } else {
            "another program"
        };
        let tried = if waited {
            format!(
                "; it was tried again for {} ms and nothing was sent",
                self.write_timeout.as_millis()
            )
        } else {
            String::new()
        };
        DeviceError::new(
            v2::reason::DEVICE_BUSY,
            format!(
                "serial port {} is held by {holder} ({}){tried}",
                self.port, e.text
            ),
        )
    }

    async fn send(&self, bytes: &[u8], line: &Line) -> Result<Handover, DeviceError> {
        let what = "the job";
        let keep = line.hold == Hold::KeepOpen;
        let data: Arc<[u8]> = bytes.into();
        // A look that is still connecting is waited out.
        let mut place = self
            .place(what, line.open_timeout + self.write_timeout)
            .await?;
        let mut time = self.time(line);
        // The bytes cannot leave faster than the line goes, however ready the printer is.
        let on_the_wire = wire_time(data.len(), line.settings.baud);
        let mut before = place.take();
        if before.as_ref().is_some_and(|k| k.settings != line.settings) {
            // Closed before it is opened with the other settings.
            let other = before.take();
            let closed = self.on_port(what, place, time.deadline, move |_| drop(other));
            place = closed.await?.0;
        }
        loop {
            let (mut open, had) = match before.take() {
                Some(k) => (k, true),
                None => {
                    let port = match self.open(line, keep, true, &mut time).await {
                        Err(e) if line.ask.before_job && e.code == reason::DEVICE_CONNECT => {
                            return Ok(Handover::NotReady {
                                status: by_the_connection(StatusReason::NotConnected),
                                text: e.text,
                            })
                        }
                        opened => opened?,
                    };
                    let settings = line.settings;
                    (Kept { port, settings }, false)
                }
            };
            let (system, name) = (self.system.clone(), self.port.clone());
            let (data, deadline) = (data.clone(), time.deadline + on_the_wire);
            let (line_now, in_doubt) = (*line, self.in_doubt.clone());
            // The port stays in its place only when nothing failed and the job asked for that; in
            // every other case it is closed here.
            let sent = self.on_port(what, place, deadline, move |place| {
                let port = &mut *open.port;
                let sent = if line_now.ask.before_job {
                    find_out(&*system, &name, port, &line_now, &in_doubt, deadline)
                        .map(|found| Some(found).filter(|f| f.status.ready == Ready::No))
                } else {
                    Ok(None)
                };
                let sent = sent.and_then(|not_ready| {
                    if not_ready.is_none() {
                        port.write(&data, deadline)?;
                        port.drain(deadline).map_err(|e| e.after(data.len()))?;
                    }
                    Ok(not_ready)
                });
                match sent {
                    Ok(not_ready) => {
                        if keep {
                            *place = Some(open);
                        }
                        Ok(not_ready)
                    }
                    Err(error) => {
                        let lines = lines_of(&*system, &name, &*open.port).unwrap_or_default();
                        Err(Failure { error, lines })
                    }
                }
            });
            let (back, sent) = sent.await?;
            match sent {
                Ok(None) => return Ok(Handover::Taken),
                Ok(Some(found)) => {
                    let PortLook { status, text } = seen(&self.port, &line.settings, found);
                    let text = text.unwrap_or_default();
                    return Ok(Handover::NotReady { status, text });
                }
                // The port was open since an earlier job and took nothing of this one: a Bluetooth
                // printer that fell asleep, an adapter plugged in again. The link is made anew,
                // once, and the job sent from its first byte. A job that was taken in part is never
                // sent again: half a receipt would be followed by a whole one.
                Err(f) if had && f.error.fault == Fault::Failed && f.error.taken == 0 => {
                    tracing::info!(
                        port = %self.port,
                        error = %f.error.text,
                        "the open serial port took nothing of the job; opening it again"
                    );
                    place = back;
                }
                Err(f) => {
                    let allowed = self.write_timeout + on_the_wire;
                    return Err(self.failed(&f, line.settings.flow, allowed));
                }
            }
        }
    }

    /// The failure of a job on an open port as the service says it. `allowed`: the time it had.
    fn failed(&self, failure: &Failure, flow: Flow, allowed: Duration) -> DeviceError {
        let Failure { error, lines } = failure;
        if error.fault != Fault::TimedOut {
            return not_done(&self.port, error);
        }
        let low = lines
            .and_then(|lines| low_lines(flow, &lines))
            .map(|l| format!(" ({l}: the printer is off, not connected or not ready)"))
            .unwrap_or_default();
        DeviceError::new(
            reason::DEVICE_TIMEOUT,
            format!(
                "serial port {} did not take the job within {} ms{low}; a part of the job may be on \
                 paper, the rest was thrown away",
                self.port,
                allowed.as_millis()
            ),
        )
    }

    /// What the port and its printer say: by the kept port, else by the port opened for this look and
    /// closed after it. A port another program holds is not waited for.
    async fn look_now(&self, line: &Line) -> Result<PortLook, DeviceError> {
        let what = "the look";
        let mut place = self
            .place(what, line.open_timeout + self.write_timeout)
            .await?;
        let mut time = self.time(line);
        let seen = |found: Found| seen(&self.port, &line.settings, found);
        let looking = |deadline: Instant| {
            let (system, name) = (self.system.clone(), self.port.clone());
            let (line, in_doubt) = (*line, self.in_doubt.clone());
            move |port: &mut dyn SerialPort| {
                find_out(&*system, &name, port, &line, &in_doubt, deadline)
            }
        };
        if place.is_some() {
            let look = looking(time.deadline);
            let looked = self.on_port(what, place, time.deadline, move |place| {
                let found = look(&mut *place.as_mut()?.port).ok();
                if found.is_none() {
                    // The device behind the kept port is gone (an adapter pulled out): see what the
                    // port is now.
                    *place = None;
                }
                found
            });
            let (back, found) = looked.await?;
            if let Some(found) = found {
                return Ok(seen(found));
            }
            place = back;
        }
        let mut port = self.open(line, false, false, &mut time).await?;
        let look = looking(time.deadline);
        let looked = self.on_port(what, place, time.deadline, move |_| look(&mut *port));
        match looked.await?.1 {
            Ok(found) => Ok(seen(found)),
            Err(e) => Err(not_done(&self.port, &e)),
        }
    }
}

/// A step that failed at once.
fn not_done(port: &str, e: &SerialError) -> DeviceError {
    let (code, what) = match e.step {
        Step::Open => (reason::DEVICE_CONNECT, "cannot be opened"),
        Step::Configure => (reason::DEVICE_CONNECT, "does not take these settings"),
        Step::Write | Step::Drain if e.taken == 0 => (
            reason::DEVICE_WRITE,
            "failed before it took anything of the job",
        ),
        Step::Write | Step::Drain => (
            reason::DEVICE_WRITE,
            "failed while the job was being sent (a part of it may be on paper)",
        ),
    };
    DeviceError::new(code, format!("serial port {port} {what}: {}", e.text))
}

/// The printer's line that the flow control obeys, and what it shows. With the other two the lines
/// are not looked at: many cables have only the data wires.
fn obeyed_line(flow: Flow, lines: &Lines) -> Option<(&'static str, Option<bool>)> {
    match flow {
        Flow::RtsCts => Some(("CTS", lines.cts)),
        Flow::DtrDsr => Some(("DSR", lines.dsr)),
        Flow::None | Flow::XonXoff => None,
    }
}

/// The lines that are low, for a job that did not go through: the one the flow control obeys, or —
/// when it obeys none — any the system shows low.
fn low_lines(flow: Flow, lines: &Lines) -> Option<String> {
    let shown: Vec<(&str, Option<bool>)> = match obeyed_line(flow, lines) {
        Some(line) => vec![line],
        None => vec![("CTS", lines.cts), ("DSR", lines.dsr)],
    };
    let low = |(name, up): (&str, Option<bool>)| (up == Some(false)).then(|| format!("{name} low"));
    let low: Vec<String> = shown.into_iter().filter_map(low).collect();
    (!low.is_empty()).then(|| low.join(", "))
}

/// What a look at a port that opens says. No more than is known: the port opens, what the printer's
/// line shows where the flow control obeys it (a Bluetooth port has no lines), and what the printer
/// answered if it was asked.
fn seen(port: &str, settings: &SerialSettings, found: Found) -> PortLook {
    let obeyed = found.lines.map(|l| obeyed_line(settings.flow, &l));
    let shows = match (obeyed, &found.answers) {
        (Some(Some((name, Some(true)))), _) => {
            format!("{name} is up: the printer is ready to take data")
        }
        (Some(Some((name, Some(false)))), _) => {
            format!("{name} is low: the printer is off, not connected or not ready to take data")
        }
        (Some(Some((name, None))), _) => format!("the system does not tell whether {name} is up"),
        // Its answers say more than what cannot be seen without them.
        (Some(None) | None, Some(_)) => String::new(),
        (Some(None), None) => {
            let how = if settings.flow == Flow::XonXoff {
                "with XON/XOFF"
            } else {
                "without flow control"
            };
            format!("{how} a printer cannot be told from a port with nothing on it")
        }
        (None, None) => "it is a Bluetooth port, which has no lines of the printer: whether the \
                         printer is ready is not known without asking it (status = \"dle_eot\" in \
                         its profile)"
            .to_string(),
    };
    let opens = format!("serial port {port} opens ({settings})");
    let said = [opens, shows, found.answers.unwrap_or_default()];
    let said: Vec<String> = said.into_iter().filter(|s| !s.is_empty()).collect();
    PortLook {
        status: found.status,
        text: Some(said.join("; ")),
    }
}

impl Device for SerialPrinter {
    /// Only a job that brings its line can be sent ([`Device::print_on`]): the port alone does not
    /// say how fast it is.
    fn print<'a>(
        &'a self,
        _job_id: &'a str,
        _bytes: &'a [u8],
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        Box::pin(async { Err(no_line()) })
    }

    fn look<'a>(
        &'a self,
        _pen: Option<&'a Pen>,
    ) -> DeviceFuture<'a, Result<Option<DriverPage>, DeviceError>> {
        Box::pin(async { Err(no_line()) })
    }

    fn print_on<'a>(
        &'a self,
        _job_id: &'a str,
        bytes: &'a [u8],
        line: &'a Line,
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        Box::pin(self.send(bytes, line))
    }

    fn look_on<'a>(&'a self, line: &'a Line) -> DeviceFuture<'a, Result<PortLook, DeviceError>> {
        Box::pin(self.look_now(line))
    }

    fn release(&self) -> DeviceFuture<'_, ()> {
        Box::pin(async {
            // One that cannot be closed now is closed by the call that still works on it, or by the
            // end of the program.
            let what = "the close";
            if let Ok(place) = self.place(what, self.write_timeout).await {
                let deadline = Instant::now() + self.write_timeout;
                let _ = self
                    .on_port(what, place, deadline, |kept| *kept = None)
                    .await;
            }
        })
    }

    fn busy(&self) -> bool {
        self.kept.try_lock().is_err() || self.opening.busy() > 0
    }
}

fn no_line() -> DeviceError {
    DeviceError::new(
        reason::DEVICE_CONNECT,
        "a serial printer needs the settings of its port with every job",
    )
}
