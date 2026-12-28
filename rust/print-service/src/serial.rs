//! Method `serial`: a printer on a serial port (a real one, or the port a USB adapter makes).
//!
//! Everything but the system's own calls is here: when the port is opened and closed, how long is
//! waited for a port another program holds, what a failure is called, what a look says. The calls
//! are behind the [`SerialSystem`] and [`SerialPort`] traits: `winserial` on Windows, `unixserial`
//! on Unix, a fake in the tests.
//!
//! Those calls block, and some cannot be cancelled. They run on the blocking pool, one at a time
//! per printer: the call that works on the port holds its lock until it returns, whether or not the
//! service still waits for it, so an abandoned call never blocks the printer's worker for good and
//! never has another one beside it. Every call is given the job's deadline and ends by itself soon
//! after it; what had not left the port by then is thrown away with it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use print_contract::v2::{self, Flow, Hold, Parity, SerialPortInfo};
use print_contract::{reason, DriverPage};

use crate::device::{Device, DeviceError, DeviceFuture, Handover};
use crate::driver::Pen;
use crate::spooler::{off_runtime, InFlight, Stopped};

/// How often a port that another program holds is tried again.
pub const BUSY_RETRY: Duration = Duration::from_millis(100);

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
}

/// A connection as the contract has it, its defaults filled in.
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
}

impl SerialError {
    pub fn new(step: Step, fault: Fault, text: impl Into<String>) -> SerialError {
        SerialError {
            step,
            fault,
            text: text.into(),
        }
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

/// The serial ports of the system. Every call may block; none may outlive its deadline by much.
pub trait SerialSystem: Send + Sync + 'static {
    /// Open `port` and set it up. `exclusive`: nobody else may open it until it is closed (where
    /// the system can say so; on Windows an open port is always exclusive).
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
    /// Give the port all of `bytes` by `deadline`.
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), SerialError>;

    /// Wait until every byte written has left the port, until `deadline`.
    fn drain(&mut self, deadline: Instant) -> Result<(), SerialError>;

    /// The printer's lines now. An error is a port that is not there any more; a system that does
    /// not tell the lines answers [`Lines::default`].
    fn lines(&self) -> Result<Lines, SerialError>;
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
    /// every call would fail until the error is cleared. Our own two lines are simply up: what a
    /// printer sends back is not read, so there is nothing to hold it for.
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

/// A failure, and the printer's lines at that moment (while the port was still open).
struct Failure {
    error: SerialError,
    lines: Lines,
}

impl From<SerialError> for Failure {
    fn from(error: SerialError) -> Failure {
        Failure {
            error,
            lines: Lines::default(),
        }
    }
}

/// What one call on the port works with.
struct Call {
    system: Arc<dyn SerialSystem>,
    port: String,
    line: Line,
    deadline: Instant,
}

impl Call {
    /// The port set up for this job: the kept one if it is set up so already, else opened anew. A
    /// port another program holds is tried again until the deadline.
    fn open(&self, kept: &mut Option<Kept>) -> Result<Kept, SerialError> {
        if let Some(k) = kept.take() {
            if k.settings == self.line.settings {
                return Ok(k);
            }
            // Dropped here: closed before it is opened with the other settings.
        }
        let exclusive = self.line.hold == Hold::KeepOpen;
        loop {
            match self.system.open(&self.port, &self.line.settings, exclusive) {
                Ok(port) => {
                    return Ok(Kept {
                        port,
                        settings: self.line.settings,
                    })
                }
                Err(e) if e.fault == Fault::Busy => {
                    let left = self.deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(e);
                    }
                    std::thread::sleep(BUSY_RETRY.min(left));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Send a job. The port stays in `kept` only when the job went through and asked for that; in
    /// every other case it is closed here.
    fn send(&self, kept: &mut Option<Kept>, bytes: &[u8]) -> Result<(), Failure> {
        let mut open = self.open(kept)?;
        // An open that took too long: the service has given the job up and has said so.
        if Instant::now() >= self.deadline {
            return Err(SerialError::timed_out(Step::Open).into());
        }
        let sent = open
            .port
            .write(bytes, self.deadline)
            .and_then(|()| open.port.drain(self.deadline));
        if let Err(error) = sent {
            let lines = open.port.lines().unwrap_or_default();
            return Err(Failure { error, lines });
        }
        if self.line.hold == Hold::KeepOpen {
            *kept = Some(open);
        }
        Ok(())
    }

    /// The printer's lines: of the kept port, else of the port opened for this look and closed
    /// after it. A port another program holds is not waited for.
    fn look(&self, kept: &mut Option<Kept>) -> Result<Lines, SerialError> {
        if let Some(k) = kept {
            if let Ok(lines) = k.port.lines() {
                return Ok(lines);
            }
            // The device behind the kept port is gone (an adapter pulled out): see what the port
            // is now.
            *kept = None;
        }
        self.system
            .open(&self.port, &self.line.settings, false)?
            .lines()
    }
}

/// A printer on a serial port. Which settings a job is sent with, and whether the port stays open
/// after it, the job itself says ([`Line`]).
pub struct SerialPrinter {
    port: String,
    system: Arc<dyn SerialSystem>,
    write_timeout: Duration,
    /// The port between jobs, if it is kept open. Whatever works on the port holds this lock.
    kept: Arc<tokio::sync::Mutex<Option<Kept>>>,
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
        }
    }

    /// Run `f` on the port, off the runtime, when nothing else works on it. `Err`: no result —
    /// `what` ("the job", "the look") was not done in time, or it panicked.
    async fn on_port<T: Send + 'static>(
        &self,
        what: &str,
        f: impl FnOnce(&mut Option<Kept>, Instant) -> T + Send + 'static,
    ) -> Result<T, DeviceError> {
        let deadline = Instant::now() + self.write_timeout;
        let late = |text: String| Err(DeviceError::new(reason::DEVICE_TIMEOUT, text));
        let lock = self.kept.clone().lock_owned();
        let Ok(mut kept) = tokio::time::timeout(self.write_timeout, lock).await else {
            return late(format!(
                "serial port {}: an earlier job or look has not returned from the system yet; \
                 {what} was not begun",
                self.port
            ));
        };
        let bound = deadline.saturating_duration_since(Instant::now()) + GRACE;
        let call = tokio::task::spawn_blocking(move || f(&mut kept, deadline));
        match tokio::time::timeout(bound, call).await {
            Ok(Ok(done)) => Ok(done),
            Ok(Err(e)) => Err(DeviceError::new(
                reason::DEVICE_WRITE,
                format!("serial port {}: {what} failed: {e}", self.port),
            )),
            Err(_) => late(format!(
                "serial port {}: the system did not answer within {} ms",
                self.port,
                self.write_timeout.as_millis()
            )),
        }
    }

    /// A call on the port, once its deadline is known.
    fn call(&self, line: &Line) -> impl FnOnce(Instant) -> Call + Send + 'static {
        let (system, port, line) = (self.system.clone(), self.port.clone(), *line);
        move |deadline| Call {
            system,
            port,
            line,
            deadline,
        }
    }

    async fn send(&self, bytes: &[u8], line: &Line) -> Result<Handover, DeviceError> {
        let (call, data) = (self.call(line), bytes.to_vec());
        self.on_port("the job", move |kept, deadline| {
            call(deadline).send(kept, &data)
        })
        .await?
        .map(|()| Handover::Taken)
        .map_err(|f| self.failed(&f, line.settings.flow))
    }

    /// A job's failure as the service says it.
    fn failed(&self, failure: &Failure, flow: Flow) -> DeviceError {
        let Failure { error, lines } = failure;
        let (port, ms) = (&self.port, self.write_timeout.as_millis());
        match (error.fault, error.step) {
            (Fault::TimedOut, step) => {
                let part = if matches!(step, Step::Write | Step::Drain) {
                    "; a part of the job may be on paper, the rest was thrown away"
                } else {
                    ""
                };
                let low = low_lines(flow, lines)
                    .map(|l| format!(" ({l}: the printer is off, not connected or not ready)"))
                    .unwrap_or_default();
                DeviceError::new(
                    reason::DEVICE_TIMEOUT,
                    format!("serial port {port} did not take the job within {ms} ms{low}{part}"),
                )
            }
            (Fault::Busy, _) => DeviceError::new(
                v2::reason::DEVICE_BUSY,
                format!(
                    "{}; it was tried again for {ms} ms and nothing was sent",
                    busy_text(port, &error.text)
                ),
            ),
            (Fault::Failed, _) => not_done(port, error),
        }
    }

    async fn look_now(&self, line: &Line) -> Result<String, DeviceError> {
        let call = self.call(line);
        let looked = self
            .on_port("the look", move |kept, deadline| call(deadline).look(kept))
            .await?;
        match looked {
            Ok(lines) => Ok(ready_text(&self.port, &line.settings, &lines)),
            Err(e) if e.fault == Fault::Busy => Err(DeviceError::new(
                v2::reason::DEVICE_BUSY,
                busy_text(&self.port, &e.text),
            )),
            Err(e) => Err(not_done(&self.port, &e)),
        }
    }
}

fn busy_text(port: &str, said: &str) -> String {
    format!("serial port {port} is held by another program ({said})")
}

/// A step that failed at once.
fn not_done(port: &str, e: &SerialError) -> DeviceError {
    let (code, what) = match e.step {
        Step::Open => (reason::DEVICE_CONNECT, "cannot be opened"),
        Step::Configure => (reason::DEVICE_CONNECT, "does not take these settings"),
        Step::Write | Step::Drain => (
            reason::DEVICE_WRITE,
            "failed while the job was being sent (a part of it may be on paper)",
        ),
    };
    DeviceError::new(code, format!("serial port {port} {what}: {}", e.text))
}

/// The lines that are low, for a job that did not go through: the one the flow control obeys, or —
/// when it obeys none — any the system shows low.
fn low_lines(flow: Flow, lines: &Lines) -> Option<String> {
    let low = |up: Option<bool>, name: &str| (up == Some(false)).then(|| format!("{name} low"));
    let (cts, dsr) = (low(lines.cts, "CTS"), low(lines.dsr, "DSR"));
    let shown: Vec<String> = match flow {
        Flow::RtsCts => cts.into_iter().collect(),
        Flow::DtrDsr => dsr.into_iter().collect(),
        Flow::None | Flow::XonXoff => cts.into_iter().chain(dsr).collect(),
    };
    (!shown.is_empty()).then(|| shown.join(", "))
}

/// What a look at a port that opens says. No more than is known: the port opens, and what the
/// printer's lines show where the flow control uses them.
fn ready_text(port: &str, settings: &SerialSettings, lines: &Lines) -> String {
    let line = |name: &str, up: Option<bool>| match up {
        Some(true) => format!("{name} is up: the printer is ready to take data"),
        Some(false) => {
            format!("{name} is low: the printer is off, not connected or not ready to take data")
        }
        None => format!("the system does not tell whether {name} is up"),
    };
    let shows = match settings.flow {
        Flow::RtsCts => line("CTS", lines.cts),
        Flow::DtrDsr => line("DSR", lines.dsr),
        Flow::None => {
            "without flow control a printer cannot be told from a port with nothing on it".into()
        }
        Flow::XonXoff => {
            "with XON/XOFF a printer cannot be told from a port with nothing on it".into()
        }
    };
    format!("serial port {port} opens ({settings}); {shows}")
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

    fn look_on<'a>(&'a self, line: &'a Line) -> DeviceFuture<'a, Result<String, DeviceError>> {
        Box::pin(self.look_now(line))
    }

    fn release(&self) -> DeviceFuture<'_, ()> {
        Box::pin(async {
            // One that cannot be closed now is closed by the call that still works on it, or by the
            // end of the program.
            let _ = self.on_port("the close", |kept, _| *kept = None).await;
        })
    }

    fn busy(&self) -> bool {
        self.kept.try_lock().is_err()
    }
}

fn no_line() -> DeviceError {
    DeviceError::new(
        reason::DEVICE_CONNECT,
        "a serial printer needs the settings of its port with every job",
    )
}
