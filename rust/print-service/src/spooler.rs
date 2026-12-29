//! The Windows print queue as the service sees it — compiled and tested on every platform.
//!
//! `windows_raw` hands the service's ready ESC/POS bytes to a Windows printer's print queue as
//! they are (data type `RAW`), the printer named by its Windows name — or `@default`: the default
//! printer Windows names at that very job ([`Chosen`]). The Windows calls
//! themselves are in `winspool.rs` (Windows only, the service's only `unsafe` code); this module
//! is everything else:
//!
//! * [`Spooler`] — the seam: what the service asks of a print system. On Windows it
//!   is the print spooler (`winspool::WinSpool`); tests give a fake.
//! * the pure mappings — a printer's status flags → ready or not ([`printer_problems`]); what
//!   the queue shows of a handed-over job → the answer of a `wait` request ([`Follow`]); the
//!   call that failed → the reason code ([`reason_for_step`]).
//! * [`WindowsRaw`] — the [`Device`]: every spooler call runs off the async runtime
//!   (`spawn_blocking`) and under a bound.
//!
//! What the queue says of its printer before a job, and what becomes of a job in it, version 2 answers
//! by [`crate::windows_queue`]; version 1 by [`Follow`], as it always did.
//!
//! **A spooler that hangs.** A Windows call cannot be cancelled. When the bound runs out, the
//! job is answered `failed` / `device_timeout` (a look: `unknown`) and the worker goes on to the
//! next job; the call itself stays blocked in its thread of the runtime's blocking pool until
//! Windows returns — then its handles are closed and its result is dropped. If Windows never
//! returns, that thread is lost until the service exits (the exit does not wait for it: see
//! `main.rs`). So that a hung spooler cannot take thread after thread, a printer has at most ONE
//! hand-over in flight — a next job while the last one is still blocked fails at once
//! (`device_timeout`) and is not sent — and at most [`READS_IN_FLIGHT`] reads (looks, follow-ups);
//! the system printer list too. A hand-over the service stopped waiting for is not started if the
//! printer had not been opened yet when the bound ran out; one whose document had begun is
//! finished (never cut short, never deleted), so it may still print later. Only a job that the queue
//! took whole is ever deleted from it, and only when its version 2 request asks for that
//! ([`JobReader::delete`]).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use print_contract::v2::{QueueSeen, Ready, Status, StuckJob};
use print_contract::{reason, DriverPage, Outcome, SystemPrinter};

use crate::config::DEFAULT_PRINTER;
use crate::device::{Device, DeviceError, DeviceFuture, Handover, LookedAtQueue, QueueJob};
use crate::driver::Pen;
use crate::serial::Line;
use crate::windows_queue::{status_of, Fate, QueueView, Watch, Watched};

/// The most reads (looks, job follow-ups, the system printer list) in flight at once for one
/// printer (for the list: for the service), blocked ones included.
pub const READS_IN_FLIGHT: usize = 4;

/// How often a `wait` request looks at its job in the Windows queue.
pub const FOLLOW_EVERY: Duration = Duration::from_millis(100);

/// How long the queue is given to say its state before a job, and to delete one; the device's write
/// timeout, when that is shorter.
pub const QUEUE_ANSWERS: Duration = Duration::from_secs(2);

/// The Windows SDK's numbers (`winspool.h`) of the flags this service reads. The Windows build
/// checks each one against `windows-sys`.
pub mod flags {
    // PRINTER_INFO_2.Status
    pub const PRINTER_STATUS_PAUSED: u32 = 0x0000_0001;
    pub const PRINTER_STATUS_ERROR: u32 = 0x0000_0002;
    pub const PRINTER_STATUS_PENDING_DELETION: u32 = 0x0000_0004;
    pub const PRINTER_STATUS_PAPER_JAM: u32 = 0x0000_0008;
    pub const PRINTER_STATUS_PAPER_OUT: u32 = 0x0000_0010;
    pub const PRINTER_STATUS_MANUAL_FEED: u32 = 0x0000_0020;
    pub const PRINTER_STATUS_PAPER_PROBLEM: u32 = 0x0000_0040;
    pub const PRINTER_STATUS_OFFLINE: u32 = 0x0000_0080;
    pub const PRINTER_STATUS_IO_ACTIVE: u32 = 0x0000_0100;
    pub const PRINTER_STATUS_BUSY: u32 = 0x0000_0200;
    pub const PRINTER_STATUS_PRINTING: u32 = 0x0000_0400;
    pub const PRINTER_STATUS_OUTPUT_BIN_FULL: u32 = 0x0000_0800;
    pub const PRINTER_STATUS_NOT_AVAILABLE: u32 = 0x0000_1000;
    pub const PRINTER_STATUS_WAITING: u32 = 0x0000_2000;
    pub const PRINTER_STATUS_PROCESSING: u32 = 0x0000_4000;
    pub const PRINTER_STATUS_INITIALIZING: u32 = 0x0000_8000;
    pub const PRINTER_STATUS_WARMING_UP: u32 = 0x0001_0000;
    pub const PRINTER_STATUS_TONER_LOW: u32 = 0x0002_0000;
    pub const PRINTER_STATUS_NO_TONER: u32 = 0x0004_0000;
    pub const PRINTER_STATUS_PAGE_PUNT: u32 = 0x0008_0000;
    pub const PRINTER_STATUS_USER_INTERVENTION: u32 = 0x0010_0000;
    pub const PRINTER_STATUS_OUT_OF_MEMORY: u32 = 0x0020_0000;
    pub const PRINTER_STATUS_DOOR_OPEN: u32 = 0x0040_0000;
    pub const PRINTER_STATUS_SERVER_UNKNOWN: u32 = 0x0080_0000;
    pub const PRINTER_STATUS_POWER_SAVE: u32 = 0x0100_0000;
    pub const PRINTER_STATUS_SERVER_OFFLINE: u32 = 0x0200_0000;
    pub const PRINTER_STATUS_DRIVER_UPDATE_NEEDED: u32 = 0x0400_0000;
    // PRINTER_INFO_2.Attributes
    pub const PRINTER_ATTRIBUTE_WORK_OFFLINE: u32 = 0x0000_0400;
    // JOB_INFO_1.Status
    pub const JOB_STATUS_PAUSED: u32 = 0x0000_0001;
    pub const JOB_STATUS_ERROR: u32 = 0x0000_0002;
    pub const JOB_STATUS_DELETING: u32 = 0x0000_0004;
    pub const JOB_STATUS_SPOOLING: u32 = 0x0000_0008;
    pub const JOB_STATUS_PRINTING: u32 = 0x0000_0010;
    pub const JOB_STATUS_OFFLINE: u32 = 0x0000_0020;
    pub const JOB_STATUS_PAPEROUT: u32 = 0x0000_0040;
    pub const JOB_STATUS_PRINTED: u32 = 0x0000_0080;
    pub const JOB_STATUS_DELETED: u32 = 0x0000_0100;
    pub const JOB_STATUS_BLOCKED_DEVQ: u32 = 0x0000_0200;
    pub const JOB_STATUS_USER_INTERVENTION: u32 = 0x0000_0400;
    pub const JOB_STATUS_RESTART: u32 = 0x0000_0800;
    pub const JOB_STATUS_COMPLETE: u32 = 0x0000_1000;
    pub const JOB_STATUS_RETAINED: u32 = 0x0000_2000;
    pub const JOB_STATUS_RENDERING_LOCALLY: u32 = 0x0000_4000;
}

use flags::*;

/// A failed call of the print system: which call, the Windows error number, its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpoolError {
    pub call: &'static str,
    pub code: u32,
    pub text: String,
}

impl SpoolError {
    pub fn new(call: &'static str, code: u32, text: impl Into<String>) -> SpoolError {
        SpoolError {
            call,
            code,
            text: text.into(),
        }
    }
}

impl std::fmt::Display for SpoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} failed (Windows error {}): {}",
            self.call, self.code, self.text
        )
    }
}

/// The steps of a hand-over, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// `OpenPrinterW`.
    Open,
    /// `StartDocPrinterW` (data type `RAW`).
    StartDoc,
    /// `StartPagePrinter`.
    StartPage,
    /// `WritePrinter`, until every byte is written.
    Write,
    /// `EndPagePrinter`.
    EndPage,
    /// `EndDocPrinter`: when it succeeds, the queue has the whole job.
    EndDoc,
}

/// The reason code of a hand-over that failed at `step`: before any byte went into the queue it
/// could not be reached (`device_connect`); from the first write on, part of the job may be in
/// the queue (`device_write`).
pub fn reason_for_step(step: Step) -> &'static str {
    match step {
        Step::Open | Step::StartDoc | Step::StartPage => reason::DEVICE_CONNECT,
        Step::Write | Step::EndPage | Step::EndDoc => reason::DEVICE_WRITE,
    }
}

/// Why a hand-over did not end with the whole job in the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandOverError {
    /// A call failed; `written` bytes had gone into the queue.
    Failed {
        step: Step,
        error: SpoolError,
        written: usize,
    },
    /// The service had stopped waiting before the document was started: nothing was handed
    /// over.
    Abandoned,
}

/// What the print system says of a printer (`PRINTER_INFO_2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrinterView {
    pub status: u32,
    pub attributes: u32,
}

/// What the print system says of a job in a queue (`JOB_INFO_1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobView {
    pub status: u32,
    /// The driver's or port's own status text (often empty).
    pub status_text: String,
    /// The document name the queue shows.
    pub document: String,
}

/// The print system, as the service uses it. Every call blocks; the service calls them off the
/// async runtime and bounds the wait.
pub trait Spooler: Send + Sync + 'static {
    /// Hand `bytes` to the queue of the printer `printer` as one `RAW` document named
    /// `document`; the queue's job number when the queue has the whole job. `go_on` is asked
    /// once, after the printer is opened and before the document is started: `false` → nothing
    /// is started ([`HandOverError::Abandoned`]).
    fn print_raw(
        &self,
        printer: &str,
        document: &str,
        bytes: &[u8],
        go_on: &dyn Fn() -> bool,
    ) -> Result<u32, HandOverError>;

    /// The printer's status flags and attributes.
    fn printer(&self, printer: &str) -> Result<PrinterView, SpoolError>;

    /// A job of the printer's queue; `Ok(None)` when the queue no longer has it.
    fn job(&self, printer: &str, job: u32) -> Result<Option<JobView>, SpoolError>;

    /// [`Spooler::printer`] with the count of the jobs in the queue, where the system tells it.
    fn queue(&self, printer: &str) -> Result<QueueView, SpoolError> {
        Ok(QueueView {
            printer: self.printer(printer)?,
            jobs: None,
        })
    }

    /// Delete a job from the printer's queue.
    fn delete(&self, printer: &str, job: u32) -> Result<(), SpoolError> {
        let _ = (printer, job);
        let text = "this print system deletes no jobs";
        Err(SpoolError::new("deleting a job", 0, text))
    }

    /// The printers the system knows.
    fn printers(&self) -> Result<Vec<SystemPrinter>, SpoolError>;

    /// The default printer, now, of the account this program runs under; `Ok(None)` when it has
    /// none.
    fn default_printer(&self) -> Result<Option<String>, SpoolError>;
}

/// The print system of this build: the Windows print spooler.
#[cfg(windows)]
pub fn system() -> Option<Arc<dyn Spooler>> {
    Some(Arc::new(crate::winspool::WinSpool))
}

/// The print system of this build: none (only the Windows build has one in this version).
#[cfg(not(windows))]
pub fn system() -> Option<Arc<dyn Spooler>> {
    None
}

/// The printer status flags that stop paper coming out, with the words `last_error` uses. A
/// printer with any of them, or set to "use printer offline"
/// ([`PRINTER_ATTRIBUTE_WORK_OFFLINE`]), is not ready. Every other flag — busy, printing,
/// processing, I/O active, waiting, warming up, initializing, power save, toner low, driver
/// update needed, and any flag this list does not know — leaves it ready.
pub const PRINTER_NOT_READY: [(u32, &str); 17] = [
    (PRINTER_STATUS_PAUSED, "paused"),
    (PRINTER_STATUS_ERROR, "error"),
    (PRINTER_STATUS_PENDING_DELETION, "being deleted"),
    (PRINTER_STATUS_PAPER_JAM, "paper jam"),
    (PRINTER_STATUS_PAPER_OUT, "paper out"),
    (PRINTER_STATUS_MANUAL_FEED, "manual feed"),
    (PRINTER_STATUS_PAPER_PROBLEM, "paper problem"),
    (PRINTER_STATUS_OFFLINE, "offline"),
    (PRINTER_STATUS_OUTPUT_BIN_FULL, "output bin full"),
    (PRINTER_STATUS_NOT_AVAILABLE, "not available"),
    (PRINTER_STATUS_NO_TONER, "no toner"),
    (PRINTER_STATUS_PAGE_PUNT, "cannot print the page"),
    (PRINTER_STATUS_USER_INTERVENTION, "user intervention"),
    (PRINTER_STATUS_OUT_OF_MEMORY, "out of memory"),
    (PRINTER_STATUS_DOOR_OPEN, "door open"),
    (PRINTER_STATUS_SERVER_UNKNOWN, "server unknown"),
    (PRINTER_STATUS_SERVER_OFFLINE, "server offline"),
];

/// Why a printer with these status flags and attributes is not ready, in words; empty: ready.
pub fn printer_problems(status: u32, attributes: u32) -> Vec<&'static str> {
    let mut words: Vec<&'static str> = PRINTER_NOT_READY
        .iter()
        .filter(|(flag, _)| status & flag != 0)
        .map(|(_, word)| *word)
        .collect();
    if attributes & PRINTER_ATTRIBUTE_WORK_OFFLINE != 0 {
        words.push("set to use the printer offline");
    }
    words
}

/// The words of a job's status flags, as the answer of a `wait` request shows them.
pub const JOB_WORDS: [(u32, &str); 15] = [
    (JOB_STATUS_PAUSED, "paused"),
    (JOB_STATUS_ERROR, "error"),
    (JOB_STATUS_DELETING, "deleting"),
    (JOB_STATUS_SPOOLING, "spooling"),
    (JOB_STATUS_PRINTING, "printing"),
    (JOB_STATUS_OFFLINE, "offline"),
    (JOB_STATUS_PAPEROUT, "paper out"),
    (JOB_STATUS_PRINTED, "printed"),
    (JOB_STATUS_DELETED, "deleted"),
    (JOB_STATUS_BLOCKED_DEVQ, "blocked"),
    (JOB_STATUS_USER_INTERVENTION, "user intervention"),
    (JOB_STATUS_RESTART, "restarting"),
    (JOB_STATUS_COMPLETE, "sent to the printer"),
    (JOB_STATUS_RETAINED, "retained"),
    (JOB_STATUS_RENDERING_LOCALLY, "rendering locally"),
];

/// The words of a job's status flags.
pub fn job_words(status: u32) -> Vec<&'static str> {
    JOB_WORDS
        .iter()
        .filter(|(flag, _)| status & flag != 0)
        .map(|(_, word)| *word)
        .collect()
}

/// What one look at a handed-over job found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobLook {
    /// The queue no longer has the job.
    Gone,
    /// The job is in the queue.
    There(JobView),
    /// The queue could not be read this time (why).
    NotRead(String),
}

/// The answer of a `wait` request about a job handed to a Windows queue, built look by look:
///
/// * the job left the queue → `printed` (unless the queue was deleting it: then nobody knows);
/// * the queue marks it printed or sent to the printer → `printed`;
/// * still there when the wait runs out → `accepted_not_finished`, with the queue's own words.
///
/// Never `failed`: what the queue shows is only told (drivers report such flags unreliably), and
/// the job is never cancelled.
#[derive(Debug, Clone, Default)]
pub struct Follow {
    deleting: bool,
    last: Option<String>,
}

impl Follow {
    pub fn new() -> Follow {
        Follow::default()
    }

    /// One look; `Some` once the answer is known.
    pub fn see(&mut self, look: JobLook) -> Option<(Outcome, Option<String>)> {
        match look {
            JobLook::Gone if self.deleting => Some((
                Outcome::AcceptedNotFinished,
                Some(
                    "the job left the Windows queue while the queue was deleting it (cancelled \
                     there?): whether it was printed is not known"
                        .to_string(),
                ),
            )),
            JobLook::Gone => Some((Outcome::Printed, None)),
            JobLook::There(job) => {
                if job.status & (JOB_STATUS_PRINTED | JOB_STATUS_COMPLETE) != 0 {
                    return Some((Outcome::Printed, None));
                }
                if job.status & (JOB_STATUS_DELETING | JOB_STATUS_DELETED) != 0 {
                    self.deleting = true;
                }
                self.last = still_there(&job);
                None
            }
            JobLook::NotRead(why) => {
                self.last = Some(format!("the Windows queue could not be read: {why}"));
                None
            }
        }
    }

    /// The queue was seen deleting the job.
    pub fn is_being_deleted(&self) -> bool {
        self.deleting
    }

    /// The wait ran out: the job is still in the queue (or was not seen); it stays there.
    pub fn end(self) -> (Outcome, Option<String>) {
        (Outcome::AcceptedNotFinished, self.last)
    }
}

/// "still in the Windows queue: error, offline (\"Printer offline\")" — or nothing when the queue
/// shows neither a flag nor a text.
fn still_there(job: &JobView) -> Option<String> {
    let words = job_words(job.status).join(", ");
    let text = job.status_text.trim();
    match (words.is_empty(), text.is_empty()) {
        (true, true) => None,
        (false, true) => Some(format!("still in the Windows queue: {words}")),
        (true, false) => Some(format!("still in the Windows queue: {text:?}")),
        (false, false) => Some(format!("still in the Windows queue: {words} ({text:?})")),
    }
}

/// A bound on how many calls of one kind may be in flight at once, blocked ones included.
#[derive(Debug)]
pub struct InFlight {
    busy: AtomicUsize,
    max: usize,
}

/// One call in flight; the place is given back when the token is dropped — by the blocking call
/// itself when it returns, not when the service stops waiting for it.
#[derive(Debug)]
pub struct InFlightToken(Arc<InFlight>);

impl InFlight {
    pub fn new(max: usize) -> Arc<InFlight> {
        Arc::new(InFlight {
            busy: AtomicUsize::new(0),
            max,
        })
    }

    /// A place, or `None` when `max` calls are in flight.
    pub fn enter(self: &Arc<Self>) -> Option<InFlightToken> {
        self.busy
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < self.max).then_some(n + 1)
            })
            .ok()
            .map(|_| InFlightToken(self.clone()))
    }

    /// Calls in flight now.
    pub fn busy(&self) -> usize {
        self.busy.load(Ordering::SeqCst)
    }
}

impl Drop for InFlightToken {
    fn drop(&mut self) {
        self.0.busy.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Why a blocking call gave no result.
pub(crate) enum Stopped {
    /// The bound ran out (the call may still be running).
    TimedOut,
    /// The call panicked.
    Panicked(String),
}

/// Run `f` on the blocking pool within `bound`; `token` is held by the call until it returns.
pub(crate) async fn off_runtime<T: Send + 'static>(
    token: InFlightToken,
    bound: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Stopped> {
    let task = tokio::task::spawn_blocking(move || {
        let _token = token;
        f()
    });
    match tokio::time::timeout(bound, task).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(Stopped::Panicked(e.to_string())),
        Err(_) => Err(Stopped::TimedOut),
    }
}

/// The printers the system knows, within `wait`.
pub async fn system_printers(
    spooler: &Arc<dyn Spooler>,
    reads: &Arc<InFlight>,
    wait: Duration,
) -> Result<Vec<SystemPrinter>, DeviceError> {
    let Some(token) = reads.enter() else {
        return Err(DeviceError::new(
            reason::DEVICE_TIMEOUT,
            "earlier requests for the system's printer list have not been answered by the \
             print system yet",
        ));
    };
    let s = spooler.clone();
    match off_runtime(token, wait, move || s.printers()).await {
        Ok(Ok(list)) => Ok(list),
        Ok(Err(e)) => Err(DeviceError::new(
            reason::DEVICE_CONNECT,
            format!("the print system did not give its printer list: {e}"),
        )),
        Err(Stopped::TimedOut) => Err(DeviceError::new(
            reason::DEVICE_TIMEOUT,
            format!(
                "the print system did not give its printer list within {} ms",
                wait.as_millis()
            ),
        )),
        Err(Stopped::Panicked(e)) => Err(DeviceError::new(
            reason::DEVICE_CONNECT,
            format!("reading the system's printer list failed: {e}"),
        )),
    }
}

/// Which Windows printer ONE call (a job, a look) is about: the name of the settings, or — for
/// [`DEFAULT_PRINTER`] — the default printer Windows names while the call runs. Made anew for
/// every call and dropped with it, so a changed default printer is seen by the very next job.
#[derive(Debug, Clone)]
pub(crate) struct Chosen {
    /// The name in the settings, or in the request that described the printer.
    entry: String,
    /// What Windows said the default printer is, once this call has asked.
    default: Arc<OnceLock<Option<String>>>,
}

impl Chosen {
    pub(crate) fn new(entry: &str) -> Chosen {
        Chosen {
            entry: entry.to_string(),
            default: Arc::new(OnceLock::new()),
        }
    }

    /// The printer's Windows name. May ask Windows, so it blocks: called inside the blocking
    /// call the job or the look is.
    pub(crate) fn name(&self, spooler: &dyn Spooler) -> Result<String, DeviceError> {
        if self.entry != DEFAULT_PRINTER {
            return Ok(self.entry.clone());
        }
        let found = spooler.default_printer().map_err(|e| {
            DeviceError::new(
                reason::DEVICE_CONNECT,
                format!("Windows did not say which printer is the default one: {e}"),
            )
        })?;
        let _ = self.default.set(found.clone());
        found.ok_or_else(|| {
            DeviceError::new(
                reason::DEVICE_CONNECT,
                "there is no default printer now for the Windows account this program runs under \
                 (this printer is \"@default\"): set one in Windows, or give the printer's name \
                 instead of \"@default\"",
            )
        })
    }

    /// The Windows printer `@default` was; `None` for a printer the settings name, and while
    /// Windows has not said.
    pub(crate) fn system_printer(&self) -> Option<String> {
        self.default.get().cloned().flatten()
    }

    /// The printer's name for messages.
    pub(crate) fn shown(&self) -> String {
        self.system_printer().unwrap_or_else(|| self.entry.clone())
    }
}

/// Looks at the jobs handed to one printer's queue: apart from the printer, so that a job that is to be
/// deleted is, whether or not somebody still waits for the answer.
#[derive(Clone)]
struct JobReader {
    /// The name in the settings, or in the request that described the printer.
    printer: String,
    spooler: Arc<dyn Spooler>,
    reading: Arc<InFlight>,
    write_timeout: Duration,
}

/// Said of a job that another request is having deleted.
const IS_BEING_DELETED: &str = "the service is deleting it from the queue";

impl JobReader {
    /// The queue the job went to: a default printer that has changed since is not asked about it.
    fn queue_of(&self, job: &QueueJob) -> String {
        job.system_printer
            .clone()
            .unwrap_or_else(|| self.printer.clone())
    }

    /// A look at a handed-over job.
    async fn read(&self, job: &QueueJob, bound: Duration) -> JobLook {
        let Some(token) = self.reading.enter() else {
            return JobLook::NotRead(
                "earlier reads of the queue have not been answered yet".into(),
            );
        };
        let (name, s, number) = (self.queue_of(job), self.spooler.clone(), job.number);
        match off_runtime(token, bound, move || s.job(&name, number)).await {
            Ok(Ok(None)) => JobLook::Gone,
            Ok(Ok(Some(job))) => JobLook::There(job),
            Ok(Err(e)) => JobLook::NotRead(e.to_string()),
            Err(Stopped::TimedOut) => {
                JobLook::NotRead("the print system did not answer in time".into())
            }
            Err(Stopped::Panicked(e)) => JobLook::NotRead(e),
        }
    }

    /// Look at the job every [`FOLLOW_EVERY`] for at most `wait`, until `see` knows the end of it. The
    /// looks at one that the service is deleting, or has deleted, are not shown to it: what is told of
    /// such a job is the word of the call that deletes it. `false`: the wait ran out.
    async fn look_on(
        &self,
        job: &QueueJob,
        wait: Duration,
        mut see: impl FnMut(JobLook) -> bool,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + wait;
        let left = || deadline.saturating_duration_since(tokio::time::Instant::now());
        while !left().is_zero() {
            let look = self.read(job, left()).await;
            if job.fate.cancelled().is_some() || (!job.fate.is_taken() && see(look)) {
                return true;
            }
            if left().is_zero() {
                break;
            }
            tokio::time::sleep(FOLLOW_EVERY.min(left())).await;
        }
        false
    }

    /// Version 1's answer about a job.
    async fn follow(&self, job: &QueueJob, wait: Duration) -> (Outcome, Option<String>) {
        let (mut follow, mut end) = (Follow::new(), None);
        self.look_on(job, wait, |look| {
            end = follow.see(look);
            end.is_some()
        })
        .await;
        match job.fate.cancelled() {
            Some(cancelled) => (cancelled.outcome(), cancelled.text),
            None => end.unwrap_or_else(|| follow.end()),
        }
    }

    /// Version 2's: a job is left in the queue, or deleted there (`stuck`).
    async fn watch(&self, job: &QueueJob, wait: Duration, stuck: StuckJob) -> Watched {
        let (mut watch, mut end) = (Watch::new(), None);
        self.look_on(job, wait, |look| {
            end = watch.see(look, tokio::time::Instant::now().into_std());
            end.is_some()
        })
        .await;
        if let Some(cancelled) = job.fate.cancelled() {
            return cancelled;
        }
        let end = end.unwrap_or_else(|| watch.end());
        match stuck {
            StuckJob::Cancel if end.is_left_there() => self.delete(job, end).await,
            StuckJob::Leave if end.is_left_there() && job.fate.is_taken() => {
                end.and(IS_BEING_DELETED)
            }
            StuckJob::Cancel | StuckJob::Leave => end,
        }
    }

    /// Have a job deleted that was `seen` in the queue. The answer waits for that for no longer than
    /// [`QUEUE_ANSWERS`]; a job that is deleted later is remembered as deleted all the same.
    async fn delete(&self, job: &QueueJob, seen: Watched) -> Watched {
        let bound = self.write_timeout.min(QUEUE_ANSWERS);
        if !job.fate.take() {
            // Another request with this job's id has it deleted.
            let deadline = tokio::time::Instant::now() + bound;
            while job.fate.cancelled().is_none() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(FOLLOW_EVERY).await;
            }
            let cancelled = job.fate.cancelled();
            return cancelled.unwrap_or_else(|| seen.and(IS_BEING_DELETED));
        }
        let Some(token) = self.reading.enter() else {
            job.fate.settle(&seen);
            return seen.and(
                "the service could not delete it: earlier reads of the queue have not been answered yet",
            );
        };
        let (name, s, ours, was) = (
            self.queue_of(job),
            self.spooler.clone(),
            job.clone(),
            seen.clone(),
        );
        let call = move || {
            let end = delete_ours(&*s, &name, &ours, was);
            ours.fate.settle(&end);
            let deleted = end.queue == QueueSeen::Cancelled;
            tracing::info!(windows_printer = %name, queue_job = ours.number, job_id = %ours.document, deleted, "queue_stuck_job = cancel");
            end
        };
        match off_runtime(token, bound, call).await {
            Ok(end) => end,
            Err(Stopped::TimedOut) => seen.and(&format!(
                "the service asked Windows to delete it, which has not answered within {} ms: it may \
                 still print, or be deleted",
                bound.as_millis()
            )),
            Err(Stopped::Panicked(e)) => {
                job.fate.settle(&seen);
                seen.and(&format!("the service could not delete it: {e}"))
            }
        }
    }
}

/// Delete OUR job from the queue: the one with its number, if it has its name too. Blocking.
fn delete_ours(spooler: &dyn Spooler, printer: &str, job: &QueueJob, seen: Watched) -> Watched {
    let could_not = |seen: Watched, e: SpoolError| {
        seen.and(&format!("the service could not delete it: {e}"))
    };
    match spooler.job(printer, job.number) {
        // It has printed after all.
        Ok(None) => return Watched::delivered(),
        Ok(Some(there)) if there.document != job.document => {
            return seen.and(&format!(
                "the service did not delete it: job {} of the queue is now called {:?}",
                job.number, there.document
            ))
        }
        Ok(Some(there)) => {
            let mut watch = Watch::new();
            if let Some(end) = watch.see(JobLook::There(there), Instant::now()) {
                return end;
            }
            if watch.is_being_deleted() {
                return watch.end();
            }
        }
        Err(e) => return could_not(seen, e),
    }
    match spooler.delete(printer, job.number) {
        Ok(()) => seen.cancelled(),
        // Printed between the two calls.
        Err(_) if matches!(spooler.job(printer, job.number), Ok(None)) => Watched::delivered(),
        Err(e) => could_not(seen, e),
    }
}

/// A printer of the Windows print system, by its Windows name or [`DEFAULT_PRINTER`] (method
/// `windows_raw`).
pub struct WindowsRaw {
    printer: String,
    spooler: Arc<dyn Spooler>,
    write_timeout: Duration,
    sending: Arc<InFlight>,
    reading: Arc<InFlight>,
    /// What `@default` was at the last call Windows answered — only told in the printer's state,
    /// never printed to.
    last_default: Mutex<Option<String>>,
}

impl WindowsRaw {
    pub fn new(
        printer: impl Into<String>,
        spooler: Arc<dyn Spooler>,
        write_timeout: Duration,
    ) -> WindowsRaw {
        WindowsRaw {
            printer: printer.into(),
            spooler,
            write_timeout,
            sending: InFlight::new(1),
            reading: InFlight::new(READS_IN_FLIGHT),
            last_default: Mutex::new(None),
        }
    }

    /// The print system (`windows_driver` asks it for the default printer too).
    pub(crate) fn spooler(&self) -> Arc<dyn Spooler> {
        self.spooler.clone()
    }

    /// Keep what `chosen`'s call learned of the default printer, for the printer's state.
    pub(crate) fn remember(&self, chosen: &Chosen) {
        if let Some(found) = chosen.default.get() {
            *self.last_default.lock().expect("the default printer") = found.clone();
        }
    }

    async fn hand_over(
        &self,
        job_id: &str,
        bytes: &[u8],
        within: Duration,
    ) -> Result<Handover, DeviceError> {
        let Some(token) = self.sending.enter() else {
            return Err(DeviceError::new(
                reason::DEVICE_TIMEOUT,
                format!(
                    "the Windows queue of {:?} has not answered for an earlier job yet (its print \
                     spooler hangs?); this job was not sent",
                    self.printer
                ),
            ));
        };
        let abandoned = Arc::new(AtomicBool::new(false));
        let chosen = Chosen::new(&self.printer);
        let (spooler, which, document, data, gave_up) = (
            self.spooler.clone(),
            chosen.clone(),
            job_id.to_string(),
            bytes.to_vec(),
            abandoned.clone(),
        );
        let call = move || -> Result<_, DeviceError> {
            let printer = which.name(&*spooler)?;
            Ok(spooler.print_raw(&printer, &document, &data, &|| {
                !gave_up.load(Ordering::SeqCst)
            }))
        };
        let handed = off_runtime(token, within, call).await;
        self.remember(&chosen);
        let (printer, system_printer) = (chosen.shown(), chosen.system_printer());
        let result = match handed {
            Ok(Err(no_printer)) => Err(no_printer),
            Ok(Ok(Ok(number))) => Ok(Handover::Queued(QueueJob {
                number,
                document: job_id.to_string(),
                system_printer: system_printer.clone(),
                fate: Fate::default(),
            })),
            Ok(Ok(Err(HandOverError::Failed {
                step,
                error,
                written,
            }))) => {
                let part = if written > 0 || reason_for_step(step) == reason::DEVICE_WRITE {
                    format!(
                        "; {written} of {} bytes had gone into the queue, which may still print them",
                        bytes.len()
                    )
                } else {
                    String::new()
                };
                Err(DeviceError::new(
                    reason_for_step(step),
                    format!("Windows printer {printer:?}: {error}{part}"),
                ))
            }
            Ok(Ok(Err(HandOverError::Abandoned))) => Err(DeviceError::new(
                reason::DEVICE_TIMEOUT,
                format!(
                    "the job was not started in the Windows queue of {printer:?}: the service had \
                     stopped waiting"
                ),
            )),
            Err(Stopped::TimedOut) => {
                abandoned.store(true, Ordering::SeqCst);
                Err(DeviceError::new(
                    reason::DEVICE_TIMEOUT,
                    format!(
                        "the Windows queue of {printer:?} did not take the job within {} ms; if it \
                         had begun taking it, it may still print it later (look at the Windows \
                         queue before printing again)",
                        within.as_millis()
                    ),
                ))
            }
            Err(Stopped::Panicked(e)) => Err(DeviceError::new(
                reason::DEVICE_WRITE,
                format!("handing the job to the Windows queue of {printer:?} failed: {e}"),
            )),
        };
        result.map_err(|e| e.of(system_printer))
    }

    /// Look at the printer: what its queue showed, if it could be read, and which printer it was, for a
    /// look that goes on with its driver (`windows_driver`) — an error when it is not ready.
    pub(crate) async fn look_now(
        &self,
        bound: Duration,
    ) -> (Option<QueueView>, Result<Chosen, DeviceError>) {
        let Some(token) = self.reading.enter() else {
            let e = DeviceError::new(
                reason::DEVICE_TIMEOUT,
                format!(
                    "earlier looks at the Windows printer {:?} have not been answered yet",
                    self.printer
                ),
            );
            return (None, Err(e));
        };
        let chosen = Chosen::new(&self.printer);
        let (s, which) = (self.spooler.clone(), chosen.clone());
        let call = move || -> Result<_, DeviceError> { Ok(s.queue(&which.name(&*s)?)) };
        let looked = off_runtime(token, bound, call).await;
        self.remember(&chosen);
        let printer = chosen.shown();
        let view = match looked {
            Ok(Ok(Ok(view))) => view,
            Ok(Err(no_printer)) => return (None, Err(no_printer)),
            Ok(Ok(Err(e))) => {
                let e = DeviceError::new(
                    reason::DEVICE_CONNECT,
                    format!("Windows printer {printer:?}: {e}"),
                );
                return (None, Err(e));
            }
            Err(Stopped::TimedOut) => {
                let e = DeviceError::new(
                    reason::DEVICE_TIMEOUT,
                    format!(
                        "the print system did not tell the state of {printer:?} within {} ms",
                        bound.as_millis()
                    ),
                );
                return (None, Err(e));
            }
            Err(Stopped::Panicked(e)) => {
                let e = DeviceError::new(
                    reason::DEVICE_CONNECT,
                    format!("looking at the Windows printer {printer:?} failed: {e}"),
                );
                return (None, Err(e));
            }
        };
        let PrinterView { status, attributes } = view.printer;
        let problems = printer_problems(status, attributes);
        let looked = if problems.is_empty() {
            Ok(chosen)
        } else {
            Err(DeviceError::new(
                reason::DEVICE_CONNECT,
                format!(
                    "Windows printer {printer:?} is not ready: {} (status 0x{status:08X}, attributes 0x{attributes:08X})",
                    problems.join(", ")
                ),
            ))
        };
        (Some(view), looked)
    }

    fn jobs(&self) -> JobReader {
        JobReader {
            printer: self.printer.clone(),
            spooler: self.spooler.clone(),
            reading: self.reading.clone(),
            write_timeout: self.write_timeout,
        }
    }
}

impl Device for WindowsRaw {
    fn print<'a>(
        &'a self,
        job_id: &'a str,
        bytes: &'a [u8],
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        Box::pin(self.hand_over(job_id, bytes, self.write_timeout))
    }

    fn print_within<'a>(
        &'a self,
        job_id: &'a str,
        bytes: &'a [u8],
        _line: Option<&'a Line>,
        within: Duration,
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        Box::pin(self.hand_over(job_id, bytes, within))
    }

    fn look<'a>(
        &'a self,
        pen: Option<&'a Pen>,
    ) -> DeviceFuture<'a, Result<Option<DriverPage>, DeviceError>> {
        Box::pin(async move { self.look_at_queue(pen).await.1 })
    }

    fn look_at_queue<'a>(&'a self, _pen: Option<&'a Pen>) -> DeviceFuture<'a, LookedAtQueue> {
        Box::pin(async move {
            let (view, looked) = self.look_now(self.write_timeout).await;
            (view, looked.map(|_| None))
        })
    }

    fn queue_trouble(&self) -> DeviceFuture<'_, Option<(Status, String)>> {
        Box::pin(async {
            let bound = self.write_timeout.min(QUEUE_ANSWERS);
            let (view, looked) = self.look_now(bound).await;
            let status = status_of(&view?);
            let text = looked.err().map(|e| e.text).unwrap_or_default();
            (status.ready == Ready::No).then_some((status, text))
        })
    }

    fn busy(&self) -> bool {
        self.sending.busy() + self.reading.busy() > 0
    }

    fn follow<'a>(
        &'a self,
        job: &'a QueueJob,
        wait: Duration,
    ) -> DeviceFuture<'a, (Outcome, Option<String>)> {
        Box::pin(async move { self.jobs().follow(job, wait).await })
    }

    fn watch<'a>(
        &'a self,
        job: &'a QueueJob,
        wait: Duration,
        stuck: StuckJob,
    ) -> DeviceFuture<'a, Watched> {
        let jobs = self.jobs();
        match stuck {
            StuckJob::Leave => Box::pin(async move { jobs.watch(job, wait, stuck).await }),
            // Its own task: a caller that went away is no reason to leave the job there.
            StuckJob::Cancel => Box::pin(async move {
                let job = job.clone();
                let watched = tokio::spawn(async move { jobs.watch(&job, wait, stuck).await });
                watched
                    .await
                    .unwrap_or_else(|e| Watched::waiting(Some(e.to_string())))
            }),
        }
    }

    fn system_printer(&self) -> Option<String> {
        self.last_default
            .lock()
            .expect("the default printer")
            .clone()
    }
}
