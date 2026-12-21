//! The printers: one bounded queue and one worker task per printer.
//!
//! A job is accepted with its bytes already laid out. The worker sends one job at a time to its
//! device; a failed job is not retried and does not stop the worker. A printer that hangs holds
//! only its own worker: every printer has its own. The queues, and the memory of recent job ids,
//! live in memory only — a restart drops them.
//!
//! The core knows a printer's device only as a [`Device`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use print_contract::{
    reason, InlinePrinter, Method, Outcome, PrinterStatus, State, SystemPrinter, SCHEMA_VERSION,
};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::caps::{Capabilities, Overrides};
use crate::config::{valid_address, PrinterSettings, Settings, Target};
use crate::device::{Device, DeviceError, EscposTcp, FileDir, Handover, Unavailable};
use crate::render::Refusal;
use crate::spooler::{InFlight, Spooler, WindowsRaw, READS_IN_FLIGHT};
use crate::time::rfc3339;

/// How many of a printer's last accepted jobs a repeated `job_id` is looked for in.
pub const RECENT_JOBS: usize = 200;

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
}

impl JobStatus {
    pub fn is_final(&self) -> bool {
        !matches!(self, JobStatus::Pending)
    }
}

struct Job {
    id: String,
    bytes: Vec<u8>,
    status: watch::Sender<JobStatus>,
}

struct Recent {
    /// The caller's id; `None` for a job without one (it still takes a place in the window).
    job_id: Option<String>,
    status: watch::Receiver<JobStatus>,
}

struct Inner {
    recent: VecDeque<Recent>,
    state: State,
    last_error: Option<String>,
    last_error_at: Option<SystemTime>,
    last_printed_at: Option<SystemTime>,
}

/// An accepted job: follow `status` for its outcome.
pub struct Accepted {
    pub status: watch::Receiver<JobStatus>,
    /// `true` when the `job_id` repeated an accepted job: nothing new was queued.
    pub duplicate: bool,
}

/// Why a job was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotAccepted {
    QueueFull,
    Stopping,
}

/// One printer: its device, its capabilities, its queue.
pub struct Printer {
    pub name: String,
    pub method: Method,
    pub caps: Capabilities,
    device: Arc<dyn Device>,
    queue: mpsc::Sender<Job>,
    /// Jobs accepted and not finished (the one in hand included).
    pending: AtomicUsize,
    inner: Mutex<Inner>,
}

impl Printer {
    /// Queue a job. A `job_id` from the caller that is among the last [`RECENT_JOBS`] accepted
    /// jobs of this printer is not queued again: the first job is followed instead.
    pub fn submit(
        &self,
        job_id: &str,
        from_caller: bool,
        bytes: Vec<u8>,
    ) -> Result<Accepted, NotAccepted> {
        let mut inner = self.inner.lock().expect("printer state");
        if from_caller {
            if let Some(r) = inner
                .recent
                .iter()
                .find(|r| r.job_id.as_deref() == Some(job_id))
            {
                return Ok(Accepted {
                    status: r.status.clone(),
                    duplicate: true,
                });
            }
        }
        let (tx, rx) = watch::channel(JobStatus::Pending);
        self.pending.fetch_add(1, Ordering::SeqCst);
        let job = Job {
            id: job_id.to_string(),
            bytes,
            status: tx,
        };
        match self.queue.try_send(job) {
            Ok(()) => {
                if inner.recent.len() >= RECENT_JOBS {
                    inner.recent.pop_front();
                }
                inner.recent.push_back(Recent {
                    job_id: from_caller.then(|| job_id.to_string()),
                    status: rx.clone(),
                });
                Ok(Accepted {
                    status: rx,
                    duplicate: false,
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
        let inner = self.inner.lock().expect("printer state");
        PrinterStatus {
            schema_version: SCHEMA_VERSION,
            name: self.name.clone(),
            method: self.method,
            state: inner.state,
            queued: self.pending.load(Ordering::SeqCst),
            capabilities: self.caps.to_wire(),
            last_error: inner.last_error.clone(),
            last_error_at: inner.last_error_at.map(rfc3339),
            last_printed_at: inner.last_printed_at.map(rfc3339),
        }
    }

    /// A fresh look at the device within `wait`: `ready` when it can be reached, `unreachable`
    /// when it cannot, `unknown` when the look did not finish in time.
    pub async fn look(&self, wait: Duration) -> PrinterStatus {
        let result = tokio::time::timeout(wait, self.device.look()).await;
        {
            let mut inner = self.inner.lock().expect("printer state");
            match result {
                Ok(Ok(())) => inner.state = State::Ready,
                Ok(Err(e)) => {
                    // The device's own bound ran out (or an earlier look is still blocked):
                    // the look did not finish, which is "unknown", not "unreachable".
                    inner.state = if e.code == reason::DEVICE_TIMEOUT {
                        State::Unknown
                    } else {
                        State::Unreachable
                    };
                    inner.last_error = Some(e.to_string());
                    inner.last_error_at = Some(SystemTime::now());
                }
                Err(_) => inner.state = State::Unknown,
            }
        }
        self.status()
    }

    /// `wait` mode, after the job went into a print queue of the system: follow it there for at
    /// most `wait` (see [`Device::follow`]).
    pub async fn follow(&self, queue_job: u32, wait: Duration) -> (Outcome, Option<String>) {
        self.device.follow(queue_job, wait).await
    }

    fn finish(&self, job: Job, result: Result<Handover, DeviceError>, ms: u64) {
        let now = SystemTime::now();
        {
            let mut inner = self.inner.lock().expect("printer state");
            match &result {
                Ok(_) => {
                    inner.state = State::Ready;
                    inner.last_printed_at = Some(now);
                }
                Err(e) => {
                    inner.state = if e.code == reason::DEVICE_TIMEOUT {
                        State::Unknown
                    } else {
                        State::Unreachable
                    };
                    inner.last_error = Some(e.to_string());
                    inner.last_error_at = Some(now);
                }
            }
        }
        self.pending.fetch_sub(1, Ordering::SeqCst);
        let bytes = job.bytes.len();
        match result {
            Ok(Handover::Taken) => {
                tracing::info!(printer = %self.name, job_id = %job.id, outcome = "printed", bytes, ms, "job");
                job.status.send_replace(JobStatus::Printed(Handover::Taken));
            }
            Ok(Handover::Queued(queue_job)) => {
                tracing::info!(printer = %self.name, job_id = %job.id, outcome = "printed", queue_job, bytes, ms, "job");
                job.status
                    .send_replace(JobStatus::Printed(Handover::Queued(queue_job)));
            }
            Err(e) => {
                tracing::warn!(printer = %self.name, job_id = %job.id, outcome = "failed", reason = e.code, bytes, ms, "job");
                job.status.send_replace(JobStatus::Failed(e));
            }
        }
    }
}

/// The worker of one printer: one job at a time, until the stop. On the stop it finishes the job
/// in hand (the caller bounds how long that may take) and takes no other; what is still queued
/// is dropped.
async fn worker(p: Arc<Printer>, mut rx: mpsc::Receiver<Job>, mut stop: watch::Receiver<bool>) {
    loop {
        let job = tokio::select! {
            biased;
            _ = stop.wait_for(|s| *s) => break,
            job = rx.recv() => match job {
                Some(job) => job,
                None => break,
            },
        };
        let started = Instant::now();
        let result = p.device.print(&job.id, &job.bytes).await;
        p.finish(job, result, started.elapsed().as_millis() as u64);
    }
    rx.close();
    let mut dropped = 0usize;
    while let Ok(job) = rx.try_recv() {
        p.pending.fetch_sub(1, Ordering::SeqCst);
        tracing::info!(printer = %p.name, job_id = %job.id, outcome = "dropped_at_stop", bytes = job.bytes.len(), ms = 0u64, "job");
        dropped += 1;
    }
    if dropped > 0 {
        tracing::info!(printer = %p.name, dropped, "stop: queued jobs dropped (the queue is in memory)");
    }
}

/// The service's limits that requests are held to.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_wait: Duration,
    pub queue_len: usize,
    pub write_timeout: Duration,
    pub stop_grace: Duration,
    pub allow_inline_printer: bool,
}

/// Every printer of the service, and the stop.
pub struct Registry {
    pub limits: Limits,
    named: Vec<Arc<Printer>>,
    inline: Mutex<Vec<Arc<Printer>>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    stop_tx: watch::Sender<bool>,
    stopping: AtomicBool,
    stop_started: Mutex<Option<tokio::time::Instant>>,
    job_seq: AtomicU64,
    /// The print system of this build (`windows_raw` printers and the system printer list).
    spooler: Option<Arc<dyn Spooler>>,
    system_reads: Arc<InFlight>,
}

impl Registry {
    /// Build the printers of the settings and start their workers, with this build's print
    /// system ([`crate::spooler::system`]). Must run inside the Tokio runtime.
    pub fn start(settings: &Settings) -> Arc<Registry> {
        Registry::start_with(settings, crate::spooler::system())
    }

    /// [`Registry::start`] with the given print system (`None`: a build without one).
    pub fn start_with(settings: &Settings, spooler: Option<Arc<dyn Spooler>>) -> Arc<Registry> {
        let limits = Limits {
            max_wait: settings.max_wait,
            queue_len: settings.queue_len,
            write_timeout: settings.write_timeout,
            stop_grace: settings.stop_grace,
            allow_inline_printer: settings.allow_inline_printer,
        };
        let (stop_tx, _) = watch::channel(false);
        let mut workers = Vec::new();
        let named = settings
            .printers
            .iter()
            .map(|ps| {
                let (p, handle) = spawn_printer(ps, &limits, &stop_tx, spooler.as_ref());
                workers.push(handle);
                p
            })
            .collect();
        Arc::new(Registry {
            limits,
            named,
            inline: Mutex::new(Vec::new()),
            workers: Mutex::new(workers),
            stop_tx,
            stopping: AtomicBool::new(false),
            stop_started: Mutex::new(None),
            job_seq: AtomicU64::new(0),
            spooler,
            system_reads: InFlight::new(READS_IN_FLIGHT),
        })
    }

    /// The printers the operating system knows, within `wait`; `Ok(None)` on a build without a
    /// print system.
    pub async fn system_printers(
        &self,
        wait: Duration,
    ) -> Result<Option<Vec<SystemPrinter>>, DeviceError> {
        match &self.spooler {
            None => Ok(None),
            Some(s) => crate::spooler::system_printers(s, &self.system_reads, wait)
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
        inline.iter().find(|p| p.name == name).cloned()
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
        if let Some(p) = inline.iter().find(|p| p.name == name) {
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
        let ps = PrinterSettings {
            name,
            method: Method::EscposTcp,
            target: Target::Tcp(d.address.clone()),
            caps: caps.clone(),
        };
        let (p, handle) = spawn_printer(&ps, &self.limits, &self.stop_tx, None);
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

fn spawn_printer(
    ps: &PrinterSettings,
    limits: &Limits,
    stop_tx: &watch::Sender<bool>,
    spooler: Option<&Arc<dyn Spooler>>,
) -> (Arc<Printer>, JoinHandle<()>) {
    let device: Arc<dyn Device> = match &ps.target {
        Target::Tcp(address) => Arc::new(EscposTcp::new(address.clone(), limits.write_timeout)),
        Target::Dir(dir) => Arc::new(FileDir::new(dir.clone(), limits.write_timeout)),
        Target::WindowsPrinter(name) => match spooler {
            Some(s) => Arc::new(WindowsRaw::new(
                name.clone(),
                s.clone(),
                limits.write_timeout,
            )),
            None => Arc::new(Unavailable::new(format!(
                "method \"windows_raw\" works only on Windows: this build cannot reach the \
                 Windows printer {name:?}"
            ))),
        },
    };
    let (tx, rx) = mpsc::channel(limits.queue_len);
    let p = Arc::new(Printer {
        name: ps.name.clone(),
        method: ps.method,
        caps: ps.caps.clone(),
        device,
        queue: tx,
        pending: AtomicUsize::new(0),
        inner: Mutex::new(Inner {
            recent: VecDeque::new(),
            state: State::Unknown,
            last_error: None,
            last_error_at: None,
            last_printed_at: None,
        }),
    });
    let handle = tokio::spawn(worker(p.clone(), rx, stop_tx.subscribe()));
    (p, handle)
}
