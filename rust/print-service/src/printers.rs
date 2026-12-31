//! The printers: one bounded queue and one worker task per printer.
//!
//! A job is accepted already laid out: its bytes, or — for a printer whose driver draws the page —
//! its layout ([`Payload`]). The worker sends one job at a time to its
//! device; a failed job is not retried and does not stop the worker. A printer that hangs holds
//! only its own worker: every printer has its own. The queues, and the recent job ids
//! ([`Memory`]), live in memory only — a restart drops them.
//!
//! Three kinds of printers, one [`Printer`]: the named ones of the settings; the ones version 1
//! requests describe (`allow_inline_printer`), kept until the stop; and the ones version 2
//! requests describe ([`Registry::described`]), one per physical printer, made at the first
//! request that names it and dropped when idle ([`Described`] is what a request says of one). A
//! version 2 request that describes a printer of the first two kinds uses that one: a physical
//! printer has one queue, whichever version its jobs come by.
//!
//! The core knows a printer's device only as a [`Device`].

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use print_contract::v2::{
    Item, Status, StatusQuery, StatusReason, StatusSource, StuckJob, Unencodable,
};
use print_contract::{
    reason, v2, DriverPage, InlinePrinter, Method, Outcome, PrinterStatus, SkippedItem, State,
    SystemPrinter, SCHEMA_VERSION,
};
use tokio::sync::{mpsc, watch, Notify};
use tokio::task::JoinHandle;

use crate::caps::{Capabilities, Overrides};
use crate::config::{valid_address, Platform, PrinterSettings, Settings, Target};
use crate::described::{check_label_printer, key_of, Described, Host};
use crate::device::{
    Device, DeviceError, EscposTcp, FileDir, Handover, PortLook, QueueJob, Unavailable,
};
use crate::drawn::Fonts;
use crate::driver::{Drawer, Pen, WindowsDriver};
use crate::fit::{self, Notes, Ready};
use crate::label_printers::LabelPrinterSettings;
use crate::origins::Origins;
use crate::render::{esc, Block, Frame, Layout, Refusal};
use crate::serial::{Line, SerialPrinter, SerialSystem};
use crate::spooler::{InFlight, Spooler, WindowsRaw, READS_IN_FLIGHT};
use crate::status::{by_the_connection, unknown, Ask};
use crate::time::rfc3339;
use crate::usb::UsbSystem;
use crate::windows_queue::{shown_by, status_of, QueueView, Watched, NOTHING_TOLD};

/// How many of a named printer's last accepted jobs a repeated `job_id` is looked for in.
pub const RECENT_JOBS: usize = 200;

/// How many job ids the service remembers for all the printers that requests describe.
pub const REMEMBERED_JOBS: usize = 2000;

/// The most printers that requests may describe (each gets a queue and a worker).
pub const MAX_INLINE_PRINTERS: usize = 32;

/// Where an accepted job is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobStatus {
    /// In the queue, or being sent.
    Pending,
    /// The device took the bytes (a print queue of the system: it took the whole job).
    Printed(Handover),
    /// The device failed; not retried.
    Failed(DeviceError),
    /// The printer was asked first and is not ready: it got nothing of the job. In words too.
    NotReady(Status, String),
}

impl JobStatus {
    pub fn is_final(&self) -> bool {
        !matches!(self, JobStatus::Pending)
    }
}

/// How ONE job is laid out: a described printer's jobs each bring their own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Style {
    pub caps: Capabilities,
    /// What is fed and cut around the job.
    pub frame: Frame,
    /// What a `windows_driver` job is drawn with; `None`: the printer's own.
    pub pen: Option<Pen>,
    /// How a serial printer's port is set up for the job, and who has it — or a USB printer —
    /// afterwards; `None` for every other printer.
    pub line: Option<Line>,
    /// What is done with a character the printer cannot print.
    pub unencodable: Unencodable,
    /// What the printer is asked; a serial printer's is in `line` too.
    pub ask: Ask,
    /// What becomes of a job that stays in a Windows queue; `None`: a version 1 job, which is answered
    /// as that version always was.
    pub stuck: Option<StuckJob>,
}

/// A job laid out with these capabilities and nothing else (version 1).
impl From<Capabilities> for Style {
    fn from(caps: Capabilities) -> Style {
        Style {
            caps,
            frame: Frame::default(),
            pen: None,
            line: None,
            unencodable: Unencodable::Refuse,
            ask: Ask::default(),
            stuck: None,
        }
    }
}

/// What a queued job carries to its device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Payload {
    /// The printer's own commands (ESC/POS bytes).
    Bytes(Vec<u8>),
    /// The same, for a printer that is asked first whether it is ready.
    IfReady(Vec<u8>, StatusQuery),
    /// The same, for a serial port set up as the job says.
    Serial(Vec<u8>, Line),
    /// The bytes of either kind, for a job that has a time of its own instead of the device's.
    Within(Duration, Vec<u8>, Option<Line>),
    /// The job's layout, for a device that draws it (`windows_driver`), and what with (`None`:
    /// the printer's own pen).
    Drawing(Layout, Option<Pen>),
    /// Any of them, for a printer whose Windows queue is looked at first.
    IfQueueReady(Box<Payload>),
}

impl Payload {
    /// The printer's bytes as they are: a laid out job's, or a raw one's. `line`: a serial
    /// printer's.
    fn of_bytes(bytes: Vec<u8>, line: Option<Line>) -> Payload {
        match line {
            Some(line) => Payload::Serial(bytes, line),
            None => Payload::Bytes(bytes),
        }
    }

    /// The bytes of the job, for the log (a drawing has none of its own).
    fn len(&self) -> usize {
        match self {
            Payload::Bytes(b)
            | Payload::IfReady(b, _)
            | Payload::Serial(b, _)
            | Payload::Within(_, b, _) => b.len(),
            Payload::Drawing(..) => 0,
            Payload::IfQueueReady(job) => job.len(),
        }
    }

    /// The memory the job has while it is queued, near enough: a drawing's pictures are kept a byte a
    /// dot, and the rest of it is text.
    fn held(&self) -> usize {
        match self {
            Payload::Drawing(layout, _) => {
                let blocks = layout.blocks.iter().map(|b| match b {
                    Block::Image { picture, .. } => {
                        picture.width() as usize * picture.height() as usize
                    }
                    b => format!("{b:?}").len(),
                });
                blocks.sum()
            }
            Payload::IfQueueReady(job) => job.held(),
            _ => self.len(),
        }
    }

    /// What tells two jobs of one id apart: a hash of what goes on paper, kept in memory only. The
    /// settings of a serial port are not on it, nor whether the printer is asked first, nor the
    /// width of the paper a job of items told the printer (`print_area`): version 1 tells it none, and
    /// the same job by the other version is a repeat.
    fn mark(&self, print_area: Option<u16>) -> u64 {
        let mut h = DefaultHasher::new();
        match self {
            Payload::Bytes(b)
            | Payload::IfReady(b, _)
            | Payload::Serial(b, _)
            | Payload::Within(_, b, _) => {
                match print_area.and_then(|dots| esc::without_print_area(b, dots)) {
                    Some(b) => b.hash(&mut h),
                    None => b.hash(&mut h),
                }
            }
            Payload::Drawing(layout, pen) => format!("{layout:?} {pen:?}").hash(&mut h),
            Payload::IfQueueReady(job) => return job.mark(print_area),
        }
        h.finish()
    }
}

/// When a job is the repeat of a remembered one, and not printed again. Both versions look in one
/// [`Memory`]; the rule is that of the version the request in hand came through, whichever the
/// remembered job came through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repeats {
    /// Its id was made up by the service.
    Never,
    /// Version 1: the id is the same, whatever the job carries.
    ById,
    /// Version 2: the id is the same and so is the payload. With another one it is a new job, to
    /// which its caller gave a used id.
    ByIdAndPayload,
}

/// A job made ready for a printer at acceptance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    pub payload: Payload,
    /// [`Payload::mark`] of it.
    pub mark: u64,
    pub skipped: Vec<SkippedItem>,
    pub notes: Notes,
}

impl Prepared {
    /// A raw job: the caller's bytes as they came. `line`: a serial printer's. `within`: the time the
    /// device may take over it; `None`: the device's own.
    pub fn raw(bytes: Vec<u8>, line: Option<Line>, within: Option<Duration>) -> Prepared {
        let payload = match within {
            Some(within) => Payload::Within(within, bytes, line),
            None => Payload::of_bytes(bytes, line),
        };
        Prepared {
            mark: payload.mark(None),
            payload,
            skipped: Vec::new(),
            notes: Notes::default(),
        }
    }

    /// The same job, for a printer whose Windows queue is looked at first.
    pub fn if_the_queue_is_ready(self) -> Prepared {
        Prepared {
            payload: Payload::IfQueueReady(Box::new(self.payload)),
            ..self
        }
    }
}

/// The bytes of the jobs in all the service's queues, those in hand included: a queue is held to a
/// number of jobs, and one job may have megabytes.
struct QueuedBytes {
    held: AtomicUsize,
    max: usize,
}

/// A job's part of [`QueuedBytes`], given back when it is dropped.
struct Held {
    of: Arc<QueuedBytes>,
    bytes: usize,
}

impl QueuedBytes {
    fn at_most(max: usize) -> Arc<QueuedBytes> {
        Arc::new(QueuedBytes {
            held: AtomicUsize::new(0),
            max,
        })
    }

    /// `None`: with so many more there would be too many.
    fn take(self: &Arc<QueuedBytes>, bytes: usize) -> Option<Held> {
        let fit = |held: usize| held.checked_add(bytes).filter(|all| *all <= self.max);
        self.held
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, fit)
            .ok()?;
        Some(Held {
            of: self.clone(),
            bytes,
        })
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.of.held.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

struct Job {
    id: String,
    payload: Payload,
    held: Held,
    status: watch::Sender<JobStatus>,
}

struct Recent {
    /// The printer's key.
    printer: String,
    /// The caller's id; `None` for a job without one.
    job_id: Option<String>,
    /// [`Payload::mark`] of the job.
    mark: u64,
    status: watch::Receiver<JobStatus>,
    notes: Notes,
}

/// The last accepted jobs, the oldest out first: what a repeated `job_id` is looked for in. It
/// outlives the printers a request describes, which are dropped when idle; a restart forgets it.
struct Memory {
    jobs: Mutex<VecDeque<Recent>>,
    size: usize,
    /// Whether a job without an id takes a place too.
    nameless: bool,
}

impl Memory {
    /// A named printer's own, as version 1 has it: its last [`RECENT_JOBS`] jobs.
    fn of_one_printer() -> Arc<Memory> {
        Arc::new(Memory {
            jobs: Mutex::default(),
            size: RECENT_JOBS,
            nameless: true,
        })
    }

    /// The service's, for every printer that requests describe.
    fn of_the_service() -> Arc<Memory> {
        Arc::new(Memory {
            jobs: Mutex::default(),
            size: REMEMBERED_JOBS,
            nameless: false,
        })
    }
}

struct Inner {
    state: State,
    last_error: Option<String>,
    last_error_at: Option<SystemTime>,
    last_printed_at: Option<SystemTime>,
    /// When a job or a request last let go of the printer (a described printer's idle time
    /// counts from here).
    last_used: tokio::time::Instant,
}

/// An accepted job: follow `status` for its outcome.
pub struct Accepted {
    pub status: watch::Receiver<JobStatus>,
    /// `true` when the `job_id` repeated an accepted job: nothing new was queued.
    pub duplicate: bool,
    /// `true` when the `job_id` was that of an accepted job that carried something else: this one is
    /// queued, and has the id from now on.
    pub reused: bool,
    /// Of the job that is printed: the first one's, when this one repeats it.
    pub notes: Notes,
}

/// Why a job was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotAccepted {
    QueueFull,
    /// The queued jobs of all printers have as many bytes as they may (`max_queued_bytes`).
    TooManyBytes,
    Stopping,
}

/// What a fresh look learned besides the printer's state.
#[derive(Debug)]
pub struct Looked {
    /// The driver's page with this look's grid on it, when the look measured it.
    pub page: Option<DriverPage>,
    /// What was found, in words: why the printer cannot be reached, what a serial port shows, what
    /// the printer answered.
    pub text: Option<String>,
    /// Whether it can print now (version 1 does not say it).
    pub status: Status,
    /// What the printer's Windows queue shows, when it has one that was read.
    pub windows_queue: Option<v2::WindowsQueue>,
}

impl Looked {
    fn port(PortLook { status, text }: PortLook) -> Looked {
        Looked {
            page: None,
            text,
            status,
            windows_queue: None,
        }
    }

    /// Nothing is known but, perhaps, the driver's page.
    fn page(page: Option<DriverPage>) -> Looked {
        Looked {
            page,
            text: None,
            status: unknown(),
            windows_queue: None,
        }
    }

    /// The same, of a printer whose Windows queue showed `view`.
    fn with_the_queue(self, view: Option<QueueView>) -> Looked {
        match view {
            Some(view) => Looked {
                text: self.text.or(Some(NOTHING_TOLD.into())),
                status: status_of(&view),
                windows_queue: Some(shown_by(&view)),
                ..self
            },
            None => self,
        }
    }
}

/// One printer: its device, its capabilities, its queue.
pub struct Printer {
    pub name: String,
    pub method: Method,
    pub caps: Capabilities,
    /// Where its jobs go, as the settings or the request that described it say.
    pub target: Target,
    /// Which physical printer it is ([`crate::described::key_of`]).
    key: String,
    /// The version 1 name of a printer that a version 2 request described first and a version 1
    /// request then described too.
    inline_name: OnceLock<String>,
    /// Its place among the described printers was given to another: its worker ends.
    replaced: Notify,
    device: Arc<dyn Device>,
    queue: mpsc::Sender<Job>,
    /// Of all the service's printers.
    queued: Arc<QueuedBytes>,
    /// Jobs accepted and not finished (the one in hand included).
    pending: AtomicUsize,
    /// Requests that hold it now ([`InUse`]; described printers only).
    users: AtomicUsize,
    memory: Arc<Memory>,
    inner: Mutex<Inner>,
}

impl Printer {
    /// The name version 1 knows it by.
    pub fn v1_name(&self) -> &str {
        self.inline_name.get().unwrap_or(&self.name)
    }

    /// Its jobs go into the queue of a Windows printer.
    pub fn has_a_windows_queue(&self) -> bool {
        matches!(self.method, Method::WindowsRaw | Method::WindowsDriver)
    }

    /// Make a job ready for this printer, laid out in `style` (the printer's own, or a
    /// described printer's): ESC/POS bytes, or — for a printer whose driver draws the page — the
    /// layout, checked against the page the driver last gave. A job that cannot be printed is
    /// refused here, before it is queued.
    pub fn prepare(&self, items: &[Item], style: &Style) -> Result<Prepared, Refusal> {
        let Style {
            caps,
            frame,
            pen,
            line,
            unencodable,
            ask,
            stuck: _,
        } = style;
        let drawn = self.method == Method::WindowsDriver;
        let Ready {
            layout,
            bytes,
            notes,
        } = fit::ready(items, caps, frame, *unencodable, drawn)?;
        let skipped = layout.skipped.clone();
        let payload = if drawn {
            self.device.check(&layout, pen.as_ref())?;
            Payload::Drawing(layout, pen.clone())
        } else if ask.before_job && line.is_none() && !self.has_a_windows_queue() {
            Payload::IfReady(bytes, ask.query)
        } else {
            Payload::of_bytes(bytes, *line)
        };
        Ok(Prepared {
            mark: payload.mark(caps.print_area_dots),
            payload,
            skipped,
            notes,
        })
    }

    /// Queue a job made ready ([`Prepared`]). One that by `repeats` is the repeat of a job this
    /// printer's memory still has is not queued again: the first job is followed instead — unless the
    /// printer was not ready for that one ([`JobStatus::NotReady`]), which then counts for nothing.
    /// (The memory is locked to the end: two requests with one id at the same moment are one job.)
    pub fn submit(
        &self,
        job_id: &str,
        repeats: Repeats,
        mark: u64,
        payload: Payload,
        notes: Notes,
    ) -> Result<Accepted, NotAccepted> {
        let from_caller = repeats != Repeats::Never;
        let mut jobs = self.memory.jobs.lock().expect("job ids");
        let known = |r: &Recent| r.job_id.as_deref() == Some(job_id) && r.printer == self.key;
        let used = jobs.iter().position(known).filter(|_| from_caller);
        let same = |r: &Recent| repeats == Repeats::ById || r.mark == mark;
        let reused = used.is_some_and(|i| !same(&jobs[i]));
        let not_sent = |r: &Recent| matches!(*r.status.borrow(), JobStatus::NotReady(..));
        let first = used.map(|i| &jobs[i]);
        if let Some(r) = first.filter(|r| same(r) && !not_sent(r)) {
            return Ok(Accepted {
                status: r.status.clone(),
                duplicate: true,
                reused: false,
                notes: r.notes.clone(),
            });
        }
        let held = self.queued.take(payload.held());
        let held = held.ok_or(NotAccepted::TooManyBytes)?;
        let (tx, rx) = watch::channel(JobStatus::Pending);
        self.pending.fetch_add(1, Ordering::SeqCst);
        let job = Job {
            id: job_id.to_string(),
            payload,
            held,
            status: tx,
        };
        match self.queue.try_send(job) {
            Ok(()) => {
                if let Some(i) = used {
                    jobs.remove(i);
                }
                if from_caller || self.memory.nameless {
                    if jobs.len() >= self.memory.size {
                        jobs.pop_front();
                    }
                    jobs.push_back(Recent {
                        printer: self.key.clone(),
                        job_id: from_caller.then(|| job_id.to_string()),
                        mark,
                        status: rx.clone(),
                        notes: notes.clone(),
                    });
                }
                Ok(Accepted {
                    status: rx,
                    duplicate: false,
                    reused,
                    notes,
                })
            }
            Err(e) => {
                self.pending.fetch_sub(1, Ordering::SeqCst);
                Err(match e {
                    mpsc::error::TrySendError::Full(_) => NotAccepted::QueueFull,
                    mpsc::error::TrySendError::Closed(_) => NotAccepted::Stopping,
                })
            }
        }
    }

    /// The last known state, without looking at the device.
    pub fn status(&self) -> PrinterStatus {
        let capabilities = wire_capabilities(self.method, &self.caps);
        let page = self.device.page();
        let inner = self.inner.lock().expect("printer state");
        PrinterStatus {
            schema_version: SCHEMA_VERSION,
            name: self.v1_name().to_string(),
            method: self.method,
            state: inner.state,
            queued: self.pending.load(Ordering::SeqCst),
            capabilities,
            last_error: inner.last_error.clone(),
            last_error_at: inner.last_error_at.map(rfc3339),
            last_printed_at: inner.last_printed_at.map(rfc3339),
            page,
            system_printer: self.device.system_printer(),
        }
    }

    /// A fresh look at the device within `wait`: `ready` when it can be reached, `unreachable`
    /// when it cannot, `unknown` when the look did not finish in time.
    pub async fn look(&self, wait: Duration) -> PrinterStatus {
        self.look_with(None, wait).await.0
    }

    /// [`Printer::look`] the way a job in `style` would go (`None`: the printer's own pen), and
    /// what the look learned besides the state.
    pub async fn look_with(
        &self,
        style: Option<&Style>,
        wait: Duration,
    ) -> (PrinterStatus, Looked) {
        let look = async {
            match style.and_then(|s| s.line.as_ref()) {
                Some(line) => (None, self.device.look_on(line).await.map(Looked::port)),
                None if style.is_some_and(|s| s.ask.query != StatusQuery::None) => {
                    (None, self.device.look_asking().await.map(Looked::port))
                }
                None => {
                    let pen = style.and_then(|s| s.pen.as_ref());
                    let (view, looked) = self.device.look_at_queue(pen).await;
                    (view, looked.map(Looked::page))
                }
            }
        };
        let (view, result) = match tokio::time::timeout(wait, look).await {
            Ok((view, result)) => (view, Ok(result)),
            Err(late) => (None, Err(late)),
        };
        let mut looked = Looked::page(None);
        {
            let mut inner = self.inner.lock().expect("printer state");
            match result {
                Ok(Ok(found)) => {
                    inner.state = State::Ready;
                    looked = found;
                }
                Ok(Err(e)) => {
                    inner.state = state_after(&e);
                    inner.last_error = Some(e.to_string());
                    inner.last_error_at = Some(SystemTime::now());
                    // Of a Windows printer or a folder nothing is said but that it was not reached.
                    let asked = matches!(
                        self.method,
                        Method::EscposTcp | Method::Serial | Method::Usb
                    );
                    let not_reached = [reason::DEVICE_CONNECT, reason::ADDRESS_NOT_ALLOWED];
                    if asked && not_reached.contains(&e.code) {
                        looked.status = by_the_connection(StatusReason::NotConnected);
                    }
                    looked.text = Some(e.text);
                }
                Err(_) => inner.state = State::Unknown,
            }
        }
        (self.status(), looked.with_the_queue(view))
    }

    /// Nothing is queued, in hand, held by a request or still in the system's hands.
    fn is_idle(&self) -> bool {
        self.users.load(Ordering::SeqCst) == 0
            && self.pending.load(Ordering::SeqCst) == 0
            && !self.device.busy()
    }

    fn touch(&self) {
        self.inner.lock().expect("printer state").last_used = tokio::time::Instant::now();
    }

    fn last_used(&self) -> tokio::time::Instant {
        self.inner.lock().expect("printer state").last_used
    }

    /// `wait` mode, after the job went into a print queue of the system: follow it there for at
    /// most `wait` (see [`Device::follow`]).
    pub async fn follow(&self, job: &QueueJob, wait: Duration) -> (Outcome, Option<String>) {
        self.device.follow(job, wait).await
    }

    /// The same for a version 2 request ([`Device::watch`]).
    pub async fn watch(&self, job: &QueueJob, wait: Duration, stuck: StuckJob) -> Watched {
        self.device.watch(job, wait, stuck).await
    }

    fn finish(&self, job: Job, result: Result<Handover, DeviceError>, ms: u64) {
        let now = SystemTime::now();
        {
            let mut inner = self.inner.lock().expect("printer state");
            inner.last_used = tokio::time::Instant::now();
            match &result {
                Ok(Handover::NotReady { status, text }) => {
                    // Of a Windows queue with a trouble version 1's look says the same.
                    inner.state = if status.reasons.contains(&StatusReason::NotConnected)
                        || status.source == StatusSource::WindowsQueue
                    {
                        State::Unreachable
                    } else {
                        State::Ready
                    };
                    inner.last_error = Some(format!("not_ready: {text}"));
                    inner.last_error_at = Some(now);
                }
                Ok(_) => {
                    inner.state = State::Ready;
                    inner.last_printed_at = Some(now);
                }
                Err(e) => {
                    inner.state = state_after(e);
                    inner.last_error = Some(e.to_string());
                    inner.last_error_at = Some(now);
                }
            }
        }
        self.pending.fetch_sub(1, Ordering::SeqCst);
        let bytes = job.payload.len();
        // Before anybody hears that the job is done: the next one has its place.
        drop(job.held);
        match result {
            Ok(Handover::NotReady { status, text }) => {
                tracing::warn!(printer = %self.name, job_id = %job.id, outcome = "not_ready", reasons = ?status.reasons, bytes, ms, "job");
                job.status.send_replace(JobStatus::NotReady(status, text));
            }
            Ok(h) => {
                // `system_printer` (what `@default` was) is in the line only when there is one.
                let system_printer = h.system_printer();
                match &h {
                    Handover::Taken | Handover::NotReady { .. } => {
                        tracing::info!(printer = %self.name, job_id = %job.id, outcome = "printed", bytes, ms, "job");
                    }
                    Handover::Queued(q) => {
                        tracing::info!(printer = %self.name, system_printer, job_id = %job.id, outcome = "printed", queue_job = q.number, bytes, ms, "job");
                    }
                    Handover::Drawn { job: q, pages } => {
                        tracing::info!(printer = %self.name, system_printer, job_id = %job.id, outcome = "printed", queue_job = q.number, pages, ms, "job");
                    }
                }
                job.status.send_replace(JobStatus::Printed(h));
            }
            Err(e) => {
                let system_printer = e.system_printer.as_deref();
                tracing::warn!(printer = %self.name, system_printer, job_id = %job.id, outcome = "failed", reason = e.code, bytes, ms, "job");
                job.status.send_replace(JobStatus::Failed(e));
            }
        }
    }
}

/// What a failed job or look says of the printer. The device's own bound ran out (or an earlier
/// call is still blocked), another program has the port, or a USB printer is there and cannot be
/// opened or told from another one: the printer was not seen, which is "unknown", not "unreachable".
fn state_after(e: &DeviceError) -> State {
    match e.code {
        reason::DEVICE_TIMEOUT
        | v2::reason::DEVICE_BUSY
        | v2::reason::USB_AMBIGUOUS
        | v2::reason::USB_DESCRIBED_TWICE
        | v2::reason::USB_INTERFACE_TAKEN
        | v2::reason::USB_OPEN_FAILED => State::Unknown,
        _ => State::Unreachable,
    }
}

/// The capabilities as the answers show them.
pub fn wire_capabilities(method: Method, caps: &Capabilities) -> print_contract::Capabilities {
    let mut capabilities = caps.to_wire();
    if method == Method::WindowsDriver {
        // The driver draws the letters: no code page of the service's own.
        capabilities.code_page = "unicode".into();
        capabilities.code_page_number = 0;
    }
    capabilities
}

/// The printers version 2 requests described, by their keys.
struct DescribedPrinters {
    by_key: Mutex<HashMap<String, Arc<Printer>>>,
    /// How long one is kept with nothing to do.
    keep: Duration,
}

impl DescribedPrinters {
    /// How long until `p` can have been idle long enough; zero when it has been.
    fn left(&self, p: &Printer) -> Duration {
        if p.is_idle() {
            self.keep.saturating_sub(p.last_used().elapsed())
        } else {
            self.keep.max(LOOK_AGAIN)
        }
    }

    /// Drop `p` if it has been idle long enough (`None`: it is gone, its worker ends); else how
    /// long until that can be so. A request takes a printer ([`InUse`]) under the same lock, so
    /// one that is dropped here has no request that could still queue a job.
    async fn drop_if_idle(&self, p: &Printer) -> Option<Duration> {
        if self.left(p).is_zero() {
            // Before the printer is gone: the next one on the same port must find it free. A job
            // that comes meanwhile opens the port again.
            p.device.release().await;
        }
        let mut by_key = self.by_key.lock().expect("described printers");
        if !by_key.get(&p.key).is_some_and(|q| std::ptr::eq(&**q, p)) {
            // Not here any more: its place was given to another — or it is version 1's now and
            // stays until the stop.
            return p.inline_name.get().map(|_| self.keep.max(LOOK_AGAIN));
        }
        let left = self.left(p);
        if left.is_zero() {
            by_key.remove(&p.key);
            return None;
        }
        Some(left)
    }
}

/// Take the place of the described printer that has been idle longest, whose worker then ends.
/// `false`: every one of them is busy.
fn make_room(by_key: &mut HashMap<String, Arc<Printer>>) -> bool {
    let idle = by_key.values().filter(|p| p.is_idle());
    let Some(oldest) = idle.min_by_key(|p| p.last_used()).cloned() else {
        return false;
    };
    by_key.remove(&oldest.key);
    oldest.replaced.notify_one();
    true
}

/// The shortest time after which a busy described printer is looked at again, however short the
/// time an idle one is kept.
const LOOK_AGAIN: Duration = Duration::from_millis(10);

/// A described printer held by one request: it is not dropped as idle meanwhile.
pub struct InUse(Arc<Printer>);

impl InUse {
    fn new(p: Arc<Printer>) -> InUse {
        p.users.fetch_add(1, Ordering::SeqCst);
        InUse(p)
    }
}

impl std::ops::Deref for InUse {
    type Target = Printer;

    fn deref(&self) -> &Printer {
        &self.0
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        self.0.touch();
        self.0.users.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `time` from now; never without one.
async fn after(time: Option<Duration>) {
    match time {
        Some(time) => tokio::time::sleep(time).await,
        None => std::future::pending().await,
    }
}

/// Give a job to the printer's device.
async fn hand_over(
    device: &dyn Device,
    id: &str,
    payload: &Payload,
) -> Result<Handover, DeviceError> {
    let payload = match payload {
        Payload::IfQueueReady(job) => {
            if let Some((status, text)) = device.queue_trouble().await {
                return Ok(Handover::NotReady { status, text });
            }
            job
        }
        payload => payload,
    };
    match payload {
        Payload::Bytes(bytes) => device.print(id, bytes).await,
        Payload::IfReady(bytes, query) => device.print_if_ready(id, bytes, *query).await,
        Payload::Serial(bytes, line) => device.print_on(id, bytes, line).await,
        Payload::Within(within, bytes, line) => {
            let (line, within) = (line.as_ref(), *within);
            device.print_within(id, bytes, line, within).await
        }
        Payload::Drawing(layout, pen) => device.draw(id, layout, pen.as_ref()).await,
        // One look is enough: it is never made of another such.
        Payload::IfQueueReady(_) => unreachable!("a job waits for its queue once"),
    }
}

/// The worker of one printer: one job at a time, until the stop — or, for a printer of
/// `described`, until it has been idle long enough or gave its place to another. On the stop it
/// finishes the job in hand (the caller bounds how long that may take) and takes no other; what is
/// still queued is dropped.
async fn worker(
    p: Arc<Printer>,
    mut rx: mpsc::Receiver<Job>,
    mut stop: watch::Receiver<bool>,
    described: Option<Arc<DescribedPrinters>>,
) {
    let keep = described.as_ref().map(|d| d.keep);
    let mut look_again = keep;
    loop {
        let job = tokio::select! {
            biased;
            // Its answer is a lock's guard, which must not live while a branch below waits.
            () = async { drop(stop.wait_for(|s| *s).await) } => break,
            job = rx.recv() => match job {
                Some(job) => job,
                None => break,
            },
            () = p.replaced.notified() => {
                tracing::info!(printer = %p.name, "idle: the described printer gave its place to another");
                break;
            }
            () = after(look_again) => {
                look_again = match &described {
                    Some(d) => d.drop_if_idle(&p).await,
                    None => None,
                };
                if look_again.is_none() {
                    tracing::info!(printer = %p.name, "idle: the described printer is dropped");
                    break;
                }
                continue;
            }
        };
        look_again = keep;
        let started = Instant::now();
        let result = hand_over(&*p.device, &job.id, &job.payload).await;
        p.finish(job, result, started.elapsed().as_millis() as u64);
    }
    rx.close();
    let mut dropped = 0usize;
    while let Ok(job) = rx.try_recv() {
        p.pending.fetch_sub(1, Ordering::SeqCst);
        tracing::info!(printer = %p.name, job_id = %job.id, outcome = "dropped_at_stop", bytes = job.payload.len(), ms = 0u64, "job");
        dropped += 1;
    }
    if dropped > 0 {
        tracing::info!(printer = %p.name, dropped, "stop: queued jobs dropped (the queue is in memory)");
    }
    p.device.release().await;
}

/// What the service prints through besides the network and folders, and the operating system its
/// printers are described for: those of this build ([`Systems::this`]) or a test's.
#[derive(Clone)]
pub struct Systems {
    pub platform: Platform,
    /// The print system (`windows_raw` printers and the system's printer list).
    pub spooler: Option<Arc<dyn Spooler>>,
    /// The driver seam (`windows_driver` printers, which need the print system too).
    pub drawer: Option<Arc<dyn Drawer>>,
    /// The serial ports.
    pub serial: Option<Arc<dyn SerialSystem>>,
    /// The USB printers.
    pub usb: Option<Arc<dyn UsbSystem>>,
    /// What makes a printer's device out of all these.
    pub devices: Arc<DeviceMaker>,
}

/// Makes the device of a printer that the settings name or a request describes: which printer, what
/// there is to print through, and how long a device may take to take one job.
pub type DeviceMaker =
    dyn Fn(&PrinterSettings, &Systems, Duration) -> Arc<dyn Device> + Send + Sync;

impl Systems {
    /// What this build has: [`crate::spooler::system`], [`crate::driver::system`],
    /// [`crate::serial::system`], [`crate::usb::system`], [`device_of`].
    pub fn this() -> Systems {
        Systems {
            platform: Platform::THIS,
            spooler: crate::spooler::system(),
            drawer: crate::driver::system(),
            serial: crate::serial::system(),
            usb: crate::usb::system(),
            devices: Arc::new(device_of),
        }
    }
}

/// The service's limits that requests are held to.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_wait: Duration,
    pub queue_len: usize,
    pub write_timeout: Duration,
    pub font_write_timeout: Duration,
    pub label_time: Duration,
    pub stop_grace: Duration,
    pub allow_inline_printer: bool,
    pub allow_described_printer: bool,
    pub max_described_printers: usize,
    pub allow_file_connection: bool,
    pub allow_local_described_printers: bool,
    pub allow_raw: bool,
}

/// Every printer of the service, and the stop.
pub struct Registry {
    pub limits: Limits,
    /// Where the service listens, and the Windows session it runs in (`GET /v2/about`).
    pub listen: SocketAddr,
    pub session: Option<u32>,
    /// The keys of the settings file that were passed over ([`Settings::ignored`]).
    pub ignored_settings: Vec<String>,
    /// The web pages that may call.
    pub origins: Origins,
    /// The label printers of the settings. Such a one is described to the service by them instead of by
    /// the request, and has its queue among the described ones.
    pub label_printers: Vec<LabelPrinterSettings>,
    /// The fonts the service draws with.
    pub fonts: Fonts,
    named: Vec<Arc<Printer>>,
    /// The keys of every printer the settings name, the label printers too: what is refused of a
    /// printer that only a request describes is the installer's word here.
    own_keys: HashSet<String>,
    queued: Arc<QueuedBytes>,
    inline: Mutex<Vec<Arc<Printer>>>,
    described: Arc<DescribedPrinters>,
    /// The job ids of the inline and the described printers.
    memory: Arc<Memory>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    stop_tx: watch::Sender<bool>,
    stopping: AtomicBool,
    stop_started: Mutex<Option<tokio::time::Instant>>,
    job_seq: AtomicU64,
    systems: Systems,
    windows_service: bool,
    /// Requests for the system's printer list, for its serial port list and for its list of USB
    /// printers, in flight.
    system_reads: Arc<InFlight>,
    serial_reads: Arc<InFlight>,
    usb_reads: Arc<InFlight>,
}

impl Registry {
    /// Build the printers of the settings and start their workers, with what this build prints
    /// through ([`Systems::this`]). Must run inside the Tokio runtime.
    pub fn start(settings: &Settings) -> Arc<Registry> {
        Registry::start_on(settings, Systems::this())
    }

    /// [`Registry::start`] with the given print system (`None`: a build without one).
    pub fn start_with(settings: &Settings, spooler: Option<Arc<dyn Spooler>>) -> Arc<Registry> {
        Registry::start_with_drawer(settings, spooler, crate::driver::system())
    }

    /// [`Registry::start`] with the given print system and driver seam (`windows_driver`
    /// printers need both).
    pub fn start_with_drawer(
        settings: &Settings,
        spooler: Option<Arc<dyn Spooler>>,
        drawer: Option<Arc<dyn Drawer>>,
    ) -> Arc<Registry> {
        let systems = Systems {
            spooler,
            drawer,
            ..Systems::this()
        };
        Registry::start_on(settings, systems)
    }

    /// [`Registry::start`] with the given systems.
    pub fn start_on(settings: &Settings, systems: Systems) -> Arc<Registry> {
        let limits = Limits {
            max_wait: settings.max_wait,
            queue_len: settings.queue_len,
            write_timeout: settings.write_timeout,
            font_write_timeout: settings.font_write_timeout,
            label_time: settings.label_time,
            stop_grace: settings.stop_grace,
            allow_inline_printer: settings.allow_inline_printer,
            allow_described_printer: settings.allow_described_printer,
            max_described_printers: settings.max_described_printers,
            allow_file_connection: settings.allow_file_connection,
            allow_local_described_printers: settings.allow_local_described_printers,
            allow_raw: settings.allow_raw,
        };
        let (stop_tx, _) = watch::channel(false);
        let mut workers = Vec::new();
        let queued = QueuedBytes::at_most(settings.max_queued_bytes);
        let named: Vec<Arc<Printer>> = settings
            .printers
            .iter()
            .map(|ps| {
                let memory = Memory::of_one_printer();
                let queued = queued.clone();
                let (p, handle) =
                    spawn_printer(ps, &limits, &stop_tx, &systems, queued, memory, None);
                workers.push(handle);
                p
            })
            .collect();
        let host = Host {
            platform: systems.platform,
            windows_service: settings.windows_service,
        };
        let labels = settings.label_printers.iter();
        let own_keys = labels
            .filter_map(|p| check_label_printer(&p.printer, host, "").ok())
            .map(|p| p.key().to_string())
            .chain(named.iter().map(|p| p.key.clone()))
            .collect();
        Arc::new(Registry {
            own_keys,
            queued,
            limits,
            listen: settings.listen,
            session: settings.session,
            ignored_settings: settings.ignored.clone(),
            origins: settings.allowed_origins.clone(),
            label_printers: settings.label_printers.clone(),
            fonts: Fonts::of(settings.fonts_dir.clone()),
            named,
            inline: Mutex::new(Vec::new()),
            described: Arc::new(DescribedPrinters {
                by_key: Mutex::new(HashMap::new()),
                keep: settings.idle_printer,
            }),
            memory: Memory::of_the_service(),
            workers: Mutex::new(workers),
            stop_tx,
            stopping: AtomicBool::new(false),
            stop_started: Mutex::new(None),
            job_seq: AtomicU64::new(0),
            systems,
            windows_service: settings.windows_service,
            system_reads: InFlight::new(READS_IN_FLIGHT),
            serial_reads: InFlight::new(READS_IN_FLIGHT),
            usb_reads: InFlight::new(READS_IN_FLIGHT),
        })
    }

    /// Where the program runs, as far as a printer's description is held to it.
    pub fn host(&self) -> Host {
        Host {
            platform: self.systems.platform,
            windows_service: self.windows_service,
        }
    }

    /// The connection kinds a version 2 request may describe here: what this build prints
    /// through, `file` only when the settings allow it.
    pub fn connections(&self) -> Vec<&'static str> {
        let s = &self.systems;
        let (raw, drawn) = (s.spooler.is_some(), s.drawer.is_some());
        [
            ("tcp", true),
            ("windows_raw", raw),
            ("windows_driver", raw && drawn),
            ("serial", s.serial.is_some()),
            ("usb", s.usb.is_some()),
            ("file", self.limits.allow_file_connection),
        ]
        .into_iter()
        .filter_map(|(kind, have)| have.then_some(kind))
        .collect()
    }

    /// The abilities added to version 2 since its first form that this service has
    /// (`GET /v2/about`; their names: [`v2::feature`]).
    pub fn features(&self) -> Vec<&'static str> {
        [
            (v2::feature::SERIAL, self.systems.serial.is_some()),
            (v2::feature::UNENCODABLE, true),
            (v2::feature::QR_PICTURE, true),
            (v2::feature::BARCODE, true),
            (v2::feature::CONDENSED, true),
            (v2::feature::BEEP, true),
            (v2::feature::DENSITY, true),
            (v2::feature::PREVIEW, true),
            (v2::feature::TEXT_SCALE, true),
            (v2::feature::UNDERLINE, true),
            (v2::feature::INVERSE, true),
            (v2::feature::TABLE, true),
            (v2::feature::IMAGE, true),
            (v2::feature::LOGO, true),
            (v2::feature::RAW, self.limits.allow_raw),
            (v2::feature::STATUS, true),
            (v2::feature::USB, self.systems.usb.is_some()),
            (v2::feature::PRINT_AREA, true),
            (v2::feature::LABEL, true),
            (v2::feature::DRAWN_TEXT, true),
            (v2::feature::WINDOWS_QUEUE, self.systems.spooler.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, have)| have.then_some(name))
        .collect()
    }

    /// The printer a version 2 request describes, held for that request. One queue per physical
    /// printer, the versions together: the settings' or a version 1 request's printer with the
    /// same key, if there is one (the job is laid out by the request all the same); else the one
    /// made here at the first request, found again until it has been idle for
    /// `idle_printer_secs`.
    pub fn described(&self, d: &Described) -> Result<InUse, Refusal> {
        if self.is_stopping() {
            return Err(Refusal::new(reason::STOPPING, "the service is stopping"));
        }
        if let Some(p) = self.named.iter().find(|p| p.key == d.key) {
            return Ok(InUse::new(p.clone()));
        }
        let of_the_settings = self.own_keys.contains(&d.key);
        if !of_the_settings && d.target.is_on_another_computer() {
            return Err(Refusal::new(
                reason::BAD_PRINTER,
                "printer begins with \\\\, another computer's name: Windows would sign in there \
                 as this service; a request may describe only a printer in this computer's own \
                 list (the settings may name any)",
            ));
        }
        // Held to the end: a version 1 request must not make the same printer meanwhile.
        let inline = self.inline.lock().expect("inline printers");
        if let Some(p) = inline.iter().find(|p| p.key == d.key) {
            return Ok(InUse::new(p.clone()));
        }
        let mut by_key = self.described.by_key.lock().expect("described printers");
        if let Some(p) = by_key.get(&d.key) {
            return Ok(InUse::new(p.clone()));
        }
        let max = self.limits.max_described_printers;
        if by_key.len() >= max && !make_room(&mut by_key) {
            return Err(Refusal::new(
                v2::reason::TOO_MANY_PRINTERS,
                format!(
                    "all the {max} described printers the service may keep \
                     (max_described_printers) are busy; try again later"
                ),
            ));
        }
        let ps = PrinterSettings {
            name: d.key.clone(),
            method: d.method,
            target: d.target.clone(),
            caps: d.style.caps.clone(),
            may_be_here: self.limits.allow_local_described_printers || of_the_settings,
        };
        let (p, handle) = spawn_printer(
            &ps,
            &self.limits,
            &self.stop_tx,
            &self.systems,
            self.queued.clone(),
            self.memory.clone(),
            Some(self.described.clone()),
        );
        {
            let mut workers = self.workers.lock().expect("workers");
            // The workers of printers dropped as idle have ended.
            workers.retain(|w| !w.is_finished());
            workers.push(handle);
        }
        by_key.insert(d.key.clone(), p.clone());
        Ok(InUse::new(p))
    }

    /// The printers the operating system knows, within `wait`; `Ok(None)` on a build without a
    /// print system.
    pub async fn system_printers(
        &self,
        wait: Duration,
    ) -> Result<Option<Vec<SystemPrinter>>, DeviceError> {
        match &self.systems.spooler {
            None => Ok(None),
            Some(s) => crate::spooler::system_printers(s, &self.system_reads, wait)
                .await
                .map(Some),
        }
    }

    /// The serial ports the operating system knows, within `wait`; `Ok(None)` on a build without
    /// serial ports.
    pub async fn system_serial(
        &self,
        wait: Duration,
    ) -> Result<Option<Vec<v2::SerialPortInfo>>, DeviceError> {
        match &self.systems.serial {
            None => Ok(None),
            Some(s) => crate::serial::ports(s, &self.serial_reads, wait)
                .await
                .map(Some),
        }
    }

    /// The USB printers connected to this computer, within `wait`; `Ok(None)` on a build that cannot
    /// print to them.
    pub async fn system_usb(
        &self,
        wait: Duration,
    ) -> Result<Option<Vec<v2::UsbPrinterInfo>>, DeviceError> {
        match &self.systems.usb {
            None => Ok(None),
            Some(s) => crate::usb::printers(s, &self.usb_reads, wait)
                .await
                .map(Some),
        }
    }

    /// A printer by name (settings first, then the ones requests described).
    pub fn find(&self, name: &str) -> Option<Arc<Printer>> {
        if let Some(p) = self.named.iter().find(|p| p.name == name) {
            return Some(p.clone());
        }
        let inline = self.inline.lock().expect("inline printers");
        inline.iter().find(|p| p.v1_name() == name).cloned()
    }

    /// Every printer, settings order, then the described ones.
    pub fn all(&self) -> Vec<Arc<Printer>> {
        let mut all = self.named.clone();
        all.extend(self.inline.lock().expect("inline printers").iter().cloned());
        all
    }

    /// The printer a request describes, and the capabilities to lay its job out with. One
    /// queue per address: two requests describing one address share it.
    pub fn inline(&self, d: &InlinePrinter) -> Result<(Arc<Printer>, Capabilities), Refusal> {
        let bad = |text: String| Refusal::new(reason::BAD_PRINTER, text);
        if d.method != Method::EscposTcp {
            return Err(bad(
                "only method \"escpos_tcp\" may be described in a request".into(),
            ));
        }
        if !valid_address(&d.address) {
            return Err(bad(format!(
                "address {:?} is not host:port (for example \"192.0.2.10:9100\")",
                d.address
            )));
        }
        let overrides = Overrides {
            chars_per_line: d.chars_per_line,
            code_page: d.code_page.clone(),
            code_page_number: d.code_page_number,
            cut: d.cut,
            qr: d.qr,
            drawer: d.drawer,
        };
        let caps = Capabilities::build(d.base, &overrides).map_err(bad)?;
        let name = format!("inline:{}", d.address);
        let mut inline = self.inline.lock().expect("inline printers");
        if let Some(p) = inline.iter().find(|p| p.v1_name() == name) {
            return Ok((p.clone(), caps));
        }
        if self.is_stopping() {
            return Err(Refusal::new(reason::STOPPING, "the service is stopping"));
        }
        if inline.len() >= MAX_INLINE_PRINTERS {
            return Err(bad(format!(
                "requests already described {MAX_INLINE_PRINTERS} printers; name the printer in the settings instead"
            )));
        }
        let target = Target::Tcp(d.address.clone());
        let key = key_of(&target, self.systems.platform);
        {
            // Version 2 may have made this printer already: its queue is taken over, and like
            // every version 1 printer it stays until the stop.
            let mut by_key = self.described.by_key.lock().expect("described printers");
            if let Some(p) = by_key.remove(&key) {
                let _ = p.inline_name.set(name);
                inline.push(p.clone());
                return Ok((p, caps));
            }
        }
        let ps = PrinterSettings {
            name,
            method: Method::EscposTcp,
            target,
            caps: caps.clone(),
            may_be_here: self.limits.allow_local_described_printers
                || self.own_keys.contains(&key),
        };
        let (p, handle) = spawn_printer(
            &ps,
            &self.limits,
            &self.stop_tx,
            &self.systems,
            self.queued.clone(),
            self.memory.clone(),
            None,
        );
        self.workers.lock().expect("workers").push(handle);
        inline.push(p.clone());
        Ok((p, caps))
    }

    /// An id for a job that came without one.
    pub fn next_job_id(&self) -> String {
        format!("ps-{}", self.job_seq.fetch_add(1, Ordering::Relaxed) + 1)
    }

    /// The stop begins: nothing new is accepted, the workers finish the job in hand and take no
    /// other.
    pub fn begin_stop(&self) {
        if !self.stopping.swap(true, Ordering::SeqCst) {
            *self.stop_started.lock().expect("stop") = Some(tokio::time::Instant::now());
            self.stop_tx.send_replace(true);
            tracing::info!("stopping: accepting nothing new; workers finish the job in hand");
        }
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Wait for the workers, at most until `stop_grace` after the stop began; the ones still
    /// busy then are left (their jobs are not reported printed).
    pub async fn join_workers(&self) {
        let started = self
            .stop_started
            .lock()
            .expect("stop")
            .unwrap_or_else(tokio::time::Instant::now);
        let deadline = started + self.limits.stop_grace;
        let handles = std::mem::take(&mut *self.workers.lock().expect("workers"));
        let mut unfinished = 0usize;
        for mut h in handles {
            if tokio::time::timeout_at(deadline, &mut h).await.is_err() {
                h.abort();
                unfinished += 1;
            }
        }
        if unfinished > 0 {
            tracing::warn!(
                unfinished,
                grace_ms = self.limits.stop_grace.as_millis() as u64,
                "stop: workers still busy when the grace ran out; their jobs were left"
            );
        }
    }
}

/// The device of a printer by its target ([`Systems::devices`] of every build).
pub fn device_of(
    ps: &PrinterSettings,
    systems: &Systems,
    write_timeout: Duration,
) -> Arc<dyn Device> {
    match &ps.target {
        Target::Tcp(address) => {
            let printer = EscposTcp::new(address.clone(), write_timeout);
            Arc::new(if ps.may_be_here {
                printer
            } else {
                printer.elsewhere()
            })
        }
        Target::Dir(dir) => Arc::new(FileDir::new(dir.clone(), write_timeout)),
        Target::Serial(port) => match &systems.serial {
            Some(s) => Arc::new(SerialPrinter::new(port.clone(), s.clone(), write_timeout)),
            None => Arc::new(Unavailable::new(format!(
                "this build has no serial ports: it cannot reach the printer on {port}"
            ))),
        },
        Target::Usb(wanted) => match &systems.usb {
            Some(s) => Arc::new(SerialPrinter::usb(wanted.clone(), s.clone(), write_timeout)),
            None => Arc::new(Unavailable::new(format!(
                "this build does not print to USB printers: it cannot reach the {wanted}"
            ))),
        },
        Target::WindowsPrinter(name) => match &systems.spooler {
            Some(s) => Arc::new(WindowsRaw::new(name.clone(), s.clone(), write_timeout)),
            None => Arc::new(Unavailable::new(format!(
                "method \"windows_raw\" works only on Windows: this build cannot reach the \
                 Windows printer {name:?}"
            ))),
        },
        Target::WindowsDriver(d) => match (&systems.spooler, &systems.drawer) {
            (Some(s), Some(dr)) => Arc::new(WindowsDriver::new(
                d.clone(),
                &ps.caps,
                s.clone(),
                dr.clone(),
                write_timeout,
            )),
            _ => Arc::new(Unavailable::new(format!(
                "method \"windows_driver\" works only on Windows: this build cannot reach the \
                 Windows printer {:?}",
                d.printer
            ))),
        },
    }
}

fn spawn_printer(
    ps: &PrinterSettings,
    limits: &Limits,
    stop_tx: &watch::Sender<bool>,
    systems: &Systems,
    queued: Arc<QueuedBytes>,
    memory: Arc<Memory>,
    described: Option<Arc<DescribedPrinters>>,
) -> (Arc<Printer>, JoinHandle<()>) {
    let device = (systems.devices)(ps, systems, limits.write_timeout);
    let (tx, rx) = mpsc::channel(limits.queue_len);
    let p = Arc::new(Printer {
        name: ps.name.clone(),
        method: ps.method,
        caps: ps.caps.clone(),
        target: ps.target.clone(),
        key: key_of(&ps.target, systems.platform),
        inline_name: OnceLock::new(),
        replaced: Notify::new(),
        device,
        queue: tx,
        queued,
        pending: AtomicUsize::new(0),
        users: AtomicUsize::new(0),
        memory,
        inner: Mutex::new(Inner {
            state: State::Unknown,
            last_error: None,
            last_error_at: None,
            last_printed_at: None,
            last_used: tokio::time::Instant::now(),
        }),
    });
    let handle = tokio::spawn(worker(p.clone(), rx, stop_tx.subscribe(), described));
    (p, handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::described;
    use serde_json::json;

    fn tcp(address: &str) -> Described {
        let printer = json!({
            "connection": {"kind": "tcp", "address": address},
            "profile": {"base": "58mm"}
        });
        let host = Host {
            platform: Platform::THIS,
            windows_service: false,
        };
        let printer = described::read(Some(&printer)).unwrap();
        let checked = described::describe(&printer, host, &Fonts::default()).unwrap();
        described::supported(checked, &["tcp"]).unwrap()
    }

    fn registry(max: usize, keep: Duration) -> Arc<Registry> {
        Registry::start(&Settings {
            max_described_printers: max,
            idle_printer: keep,
            ..Settings::default()
        })
    }

    fn keys(reg: &Registry) -> Vec<String> {
        reg.described
            .by_key
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    /// Wait until `n` workers are running.
    async fn until_workers(reg: &Registry, n: usize) {
        for _ in 0..500 {
            let running = {
                let workers = reg.workers.lock().unwrap();
                workers.iter().filter(|w| !w.is_finished()).count()
            };
            if running == n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the workers did not end");
    }

    #[tokio::test]
    async fn the_worker_of_a_printer_that_gave_its_place_ends() {
        let reg = registry(1, Duration::from_secs(600));
        for port in 9101..9105 {
            let d = tcp(&format!("192.0.2.10:{port}"));
            drop(reg.described(&d).unwrap());
            assert_eq!(keys(&reg), [d.key]);
            until_workers(&reg, 1).await;
        }
        // Held by a request, it keeps its place.
        let held = reg.described(&tcp("192.0.2.10:9104")).unwrap();
        let e = reg.described(&tcp("192.0.2.10:9101")).err().unwrap();
        assert_eq!(e.code, v2::reason::TOO_MANY_PRINTERS);
        drop(held);
        reg.described(&tcp("192.0.2.10:9101")).unwrap();
        until_workers(&reg, 1).await;
    }

    #[tokio::test]
    async fn the_oldest_job_id_goes_when_the_services_memory_is_full() {
        let reg = Registry::start(&Settings {
            queue_len: 2 * REMEMBERED_JOBS,
            ..Settings::default()
        });
        let (one, two) = (tcp("192.0.2.10:9101"), tcp("192.0.2.10:9102"));
        let repeated = |d: &Described, id: &str, given: bool| {
            let p = reg.described(d).unwrap();
            let rule = if given {
                Repeats::ByIdAndPayload
            } else {
                Repeats::Never
            };
            p.submit(id, rule, 0, Payload::Bytes(Vec::new()), Notes::default())
                .unwrap()
                .duplicate
        };
        assert!(!repeated(&one, "first", true));
        assert!(!repeated(&one, "second", true));
        for n in 2..REMEMBERED_JOBS {
            assert!(!repeated(&two, &n.to_string(), true));
        }
        // A job without an id takes no place.
        assert!(!repeated(&two, "ps-1", false));
        assert!(repeated(&one, "first", true));
        assert!(!repeated(&two, "one more", true));
        assert!(repeated(&one, "second", true));
        assert!(!repeated(&one, "first", true));
    }

    /// The moment between: a printer gave its place away, another one on the same key took a place,
    /// and the first one's worker looks whether it may be dropped.
    #[tokio::test]
    async fn a_printer_that_lost_its_place_does_not_drop_the_next_one_on_its_key() {
        let reg = registry(1, Duration::from_secs(600));
        let d = tcp("192.0.2.10:9101");
        let old = reg.described(&d).unwrap().0.clone();
        drop(reg.described(&tcp("192.0.2.10:9102")).unwrap());
        let new = reg.described(&d).unwrap().0.clone();
        assert!(!Arc::ptr_eq(&old, &new));
        let table = DescribedPrinters {
            by_key: Mutex::new(HashMap::from([(d.key, new.clone())])),
            keep: Duration::ZERO,
        };
        let left = || table.by_key.lock().unwrap().len();
        assert_eq!(table.drop_if_idle(&old).await, None);
        assert_eq!(left(), 1);
        assert_eq!(table.drop_if_idle(&new).await, None);
        assert_eq!(left(), 0);
    }

    #[tokio::test]
    async fn a_busy_printer_is_not_dropped_even_when_an_idle_one_is_not_kept_at_all() {
        let reg = registry(1, Duration::ZERO);
        let held = reg.described(&tcp("192.0.2.10:9100")).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(keys(&reg).len(), 1);
        until_workers(&reg, 1).await;
        drop(held);
        until_workers(&reg, 0).await;
        assert_eq!(keys(&reg).len(), 0);
    }
}
