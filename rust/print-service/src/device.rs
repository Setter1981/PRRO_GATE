//! The output seam: one trait for a device — print these bytes (or draw this layout); look
//! whether it can be reached.
//!
//! The service's core (queues, modes, routes) talks to a [`Device`] only and does not know which
//! one it is. Here: [`EscposTcp`] (a network printer, ESC/POS bytes over TCP), [`FileDir`] (one
//! file per job in a folder) and [`Unavailable`] (a method this build does not have). The
//! Windows print queue (`windows_raw`) is [`crate::spooler::WindowsRaw`]; a Windows printer whose
//! driver draws the page (`windows_driver`) is [`crate::driver::WindowsDriver`] — the one device
//! that takes a job's [`Layout`] instead of its bytes; a serial port is
//! [`crate::serial::SerialPrinter`] — the one whose job says how the port is set up.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use print_contract::v2::{Ready, Status, StatusQuery, StatusReason, StuckJob};
use print_contract::{reason, DriverPage, Outcome};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

use crate::driver::Pen;
use crate::render::{Layout, Refusal};
use crate::serial::Line;
use crate::status::{by_the_connection, unknown, Asked, Dialogue, Doubt, Quiet, ANSWER};
use crate::windows_queue::{Fate, QueueView, Watched};

/// A boxed future, so that [`Device`] can be used as `dyn Device`.
pub type DeviceFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Why a device did not take a job (or could not be looked at).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceError {
    /// [`reason::DEVICE_CONNECT`], [`reason::DEVICE_WRITE`], [`reason::DEVICE_TIMEOUT`],
    /// [`reason::ADDRESS_NOT_ALLOWED`] or — a serial port only —
    /// [`print_contract::v2::reason::DEVICE_BUSY`].
    pub code: &'static str,
    pub text: String,
    /// For an `@default` printer: the Windows printer it was when this failed, if Windows had
    /// said so.
    pub system_printer: Option<String>,
}

impl DeviceError {
    pub fn new(code: &'static str, text: impl Into<String>) -> DeviceError {
        DeviceError {
            code,
            text: text.into(),
            system_printer: None,
        }
    }

    /// This failure, of the Windows printer `@default` was.
    pub fn of(self, system_printer: Option<String>) -> DeviceError {
        DeviceError {
            system_printer,
            ..self
        }
    }
}

impl std::fmt::Display for DeviceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.text)
    }
}

/// What a device did with a job's bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handover {
    /// The device took them (a network printer: every byte written; a folder: the file is there).
    Taken,
    /// A print queue of the system took the whole job, for [`Device::follow`].
    Queued(QueueJob),
    /// A print queue of the system took the whole drawn document (`windows_driver`), for
    /// [`Device::follow`]; and the pages the drawing took.
    Drawn { job: QueueJob, pages: u32 },
    /// The job was to be sent only to a printer that is ready ([`crate::status::Ask::before_job`]),
    /// and this one is not. It got nothing of the job.
    NotReady {
        status: Status,
        /// In words.
        text: String,
    },
}

/// What a look at a printer that can be asked for its state found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortLook {
    pub status: Status,
    /// In words, when there is something to say.
    pub text: Option<String>,
}

/// A job in a print queue of the system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueJob {
    /// The queue's own job number.
    pub number: u32,
    /// The name it has there: with the number it tells our job from another program's.
    pub document: String,
    /// For an `@default` printer: the Windows printer this job went to.
    /// The job is followed there, whatever the default printer is by then.
    pub system_printer: Option<String>,
    /// Whether the service deleted it there.
    pub fate: Fate,
}

/// A look at a printer with what its Windows queue showed; `None`: it has none, or it was not read.
pub type LookedAtQueue = (Option<QueueView>, Result<Option<DriverPage>, DeviceError>);

impl Handover {
    /// The job to follow in `wait` mode, if it went into a print queue.
    pub fn queue_job(&self) -> Option<&QueueJob> {
        match self {
            Handover::Taken | Handover::NotReady { .. } => None,
            Handover::Queued(job) | Handover::Drawn { job, .. } => Some(job),
        }
    }

    /// The pages a drawn job took.
    pub fn pages(&self) -> Option<u32> {
        match self {
            Handover::Drawn { pages, .. } => Some(*pages),
            Handover::Taken | Handover::NotReady { .. } | Handover::Queued(_) => None,
        }
    }

    /// The Windows printer a job of an `@default` printer went to.
    pub fn system_printer(&self) -> Option<&str> {
        self.queue_job()?.system_printer.as_deref()
    }
}

/// A printer as the core sees it.
pub trait Device: Send + Sync + 'static {
    /// Send one job's bytes. Returns when the device took all of them, or failed. Bounded by
    /// the device's own write timeout. `job_id` names the job where the device shows names (the
    /// document name in a print queue); it is never printed.
    fn print<'a>(
        &'a self,
        job_id: &'a str,
        bytes: &'a [u8],
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>>;

    /// A fresh look: can the device be reached now? The caller bounds the wait; a look that does
    /// not finish in time means "unknown". A device whose driver draws the page answers with that
    /// page and the grid of `pen` on it (`None`: the printer's own pen); every other one with
    /// `None`.
    fn look<'a>(
        &'a self,
        pen: Option<&'a Pen>,
    ) -> DeviceFuture<'a, Result<Option<DriverPage>, DeviceError>>;

    /// [`Device::look`] with what the printer's Windows queue shows. A device without one keeps this
    /// default.
    fn look_at_queue<'a>(&'a self, pen: Option<&'a Pen>) -> DeviceFuture<'a, LookedAtQueue> {
        Box::pin(async move { (None, self.look(pen).await) })
    }

    /// Why nothing would be printed now, by the printer's Windows queue: before a job that is sent only
    /// to a printer that is ready. `None`: it shows no trouble, it did not answer, or there is none.
    fn queue_trouble(&self) -> DeviceFuture<'_, Option<(Status, String)>> {
        Box::pin(async { None })
    }

    /// [`Device::print`] of a job that is sent only to a printer that is ready: it is connected to,
    /// and asked by `query`, first. A device that cannot be asked prints, which is this default.
    fn print_if_ready<'a>(
        &'a self,
        job_id: &'a str,
        bytes: &'a [u8],
        query: StatusQuery,
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        let _ = query;
        self.print(job_id, bytes)
    }

    /// [`Device::look`] that asks the printer itself whether it is ready ([`StatusQuery::DleEot`]). A
    /// device that cannot be asked keeps this default: nothing is known.
    fn look_asking(&self) -> DeviceFuture<'_, Result<PortLook, DeviceError>> {
        Box::pin(async {
            self.look(None).await?;
            Ok(PortLook {
                status: unknown(),
                text: None,
            })
        })
    }

    /// `wait` mode, after [`Handover::Queued`]: follow the job in the print queue for at most
    /// `wait` and say what the caller is answered — `printed` or `accepted_not_finished`, with
    /// the reason text. Only a device that answers [`Handover::Queued`] is asked; the others keep
    /// this default.
    fn follow<'a>(
        &'a self,
        job: &'a QueueJob,
        wait: Duration,
    ) -> DeviceFuture<'a, (Outcome, Option<String>)> {
        let _ = (job, wait);
        Box::pin(async { (Outcome::Printed, None) })
    }

    /// [`Device::follow`] for version 2: what is seen of the job in the queue; one that stays there is
    /// left or deleted, by `stuck`. The answer to a deletion may take a little longer than `wait`.
    fn watch<'a>(
        &'a self,
        job: &'a QueueJob,
        wait: Duration,
        stuck: StuckJob,
    ) -> DeviceFuture<'a, Watched> {
        let _ = (job, wait, stuck);
        Box::pin(async { Watched::delivered() })
    }

    /// Draw one job's layout with `pen` (`None`: the printer's own), for a device whose driver
    /// draws the page (`windows_driver`). Bounded like [`Device::print`]. The other devices take
    /// bytes and keep this default, which fails.
    fn draw<'a>(
        &'a self,
        job_id: &'a str,
        layout: &'a Layout,
        pen: Option<&'a Pen>,
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        let _ = (job_id, layout, pen);
        Box::pin(async {
            Err(DeviceError::new(
                reason::DEVICE_CONNECT,
                "this printer takes printer commands, not a drawn page",
            ))
        })
    }

    /// [`Device::print`] over a serial port set up as this job says, its printer asked first if the
    /// job says so ([`Line::ask`]). The other devices keep this default, which fails.
    fn print_on<'a>(
        &'a self,
        job_id: &'a str,
        bytes: &'a [u8],
        line: &'a Line,
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        let _ = (job_id, bytes, line);
        Box::pin(async { Err(not_serial()) })
    }

    /// [`Device::print`] — over a `line`, [`Device::print_on`] — of a job that has a time of its own:
    /// `within`, instead of the device's write timeout. Only for the sending: a printer that does not
    /// answer, or that another program holds, is waited for no longer than for any job. A device that
    /// has no bound of its own to replace keeps this default.
    fn print_within<'a>(
        &'a self,
        job_id: &'a str,
        bytes: &'a [u8],
        line: Option<&'a Line>,
        within: Duration,
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        let _ = within;
        match line {
            Some(line) => self.print_on(job_id, bytes, line),
            None => self.print(job_id, bytes),
        }
    }

    /// [`Device::look`] at a serial port set up as this look says: what the port shows. The other
    /// devices keep this default, which fails.
    fn look_on<'a>(&'a self, line: &'a Line) -> DeviceFuture<'a, Result<PortLook, DeviceError>> {
        let _ = line;
        Box::pin(async { Err(not_serial()) })
    }

    /// Give back what the device holds between jobs (a port kept open): it has no more jobs for
    /// now. The next job takes it again.
    fn release(&self) -> DeviceFuture<'_, ()> {
        Box::pin(async {})
    }

    /// At acceptance, for a device that draws: can `layout` be drawn with `pen` on the page it
    /// knows? A refusal here refuses the job before it is queued. The others accept every layout.
    fn check(&self, layout: &Layout, pen: Option<&Pen>) -> Result<(), Refusal> {
        let _ = (layout, pen);
        Ok(())
    }

    /// A call the service may have stopped waiting for is still in the system's hands (one into a
    /// hung print spooler cannot be cancelled): such a printer is not idle.
    fn busy(&self) -> bool {
        false
    }

    /// What the driver said of its page at the last look or job (`windows_driver`); `None` for
    /// every other device.
    fn page(&self) -> Option<DriverPage> {
        None
    }

    /// For an `@default` printer: the Windows printer it was at the last look or job Windows
    /// answered (`None`: there was no default printer, or nothing was asked
    /// yet). `None` for every other printer.
    fn system_printer(&self) -> Option<String> {
        None
    }
}

fn not_serial() -> DeviceError {
    DeviceError::new(
        reason::DEVICE_CONNECT,
        "this printer is not on a serial port",
    )
}

/// A printer whose method this build does not have. The settings refuse such a printer at start;
/// this is only what a printer built some other way gets: every job and look fails, saying why.
pub struct Unavailable {
    why: String,
}

impl Unavailable {
    pub fn new(why: impl Into<String>) -> Unavailable {
        Unavailable { why: why.into() }
    }
}

impl Device for Unavailable {
    fn print<'a>(
        &'a self,
        _job_id: &'a str,
        _bytes: &'a [u8],
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        Box::pin(async move { Err(DeviceError::new(reason::DEVICE_CONNECT, self.why.clone())) })
    }

    fn look<'a>(
        &'a self,
        _pen: Option<&'a Pen>,
    ) -> DeviceFuture<'a, Result<Option<DriverPage>, DeviceError>> {
        Box::pin(async move { Err(DeviceError::new(reason::DEVICE_CONNECT, self.why.clone())) })
    }

    fn draw<'a>(
        &'a self,
        _job_id: &'a str,
        _layout: &'a Layout,
        _pen: Option<&'a Pen>,
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        Box::pin(async move { Err(DeviceError::new(reason::DEVICE_CONNECT, self.why.clone())) })
    }
}

/// The send buffer of a connection to a printer. Small on purpose: `printed` means the printer's
/// side took the bytes, not that they sit in this computer's own buffer — with the system's
/// default (which grows to megabytes), a printer that stopped reading would have a big job
/// reported printed; with this, the job runs into the write timeout instead. A receipt is a few
/// kilobytes and a printer reads far slower than this buffer drains, so nothing is lost.
pub const TCP_SEND_BUFFER: u32 = 16 * 1024;

/// A network ESC/POS printer: one TCP connection per job, the bytes written, the connection
/// closed for writing.
pub struct EscposTcp {
    address: String,
    /// A request described it, not the settings: this computer itself is no printer then
    /// ([`EscposTcp::elsewhere`]).
    elsewhere: bool,
    write_timeout: Duration,
    /// Held while the printer gets a job, and while it is asked something: a look's question must not
    /// reach it in the middle of a job, on whatever connection.
    talking: tokio::sync::Mutex<Doubt>,
}

impl EscposTcp {
    pub fn new(address: impl Into<String>, write_timeout: Duration) -> EscposTcp {
        EscposTcp {
            address: address.into(),
            elsewhere: false,
            write_timeout,
            talking: tokio::sync::Mutex::new(None),
        }
    }

    /// The same, never on this computer ([`is_here`]): whoever may ask for a print would else have
    /// the service send bytes of his own to any program that listens here for this computer only.
    pub fn elsewhere(self) -> EscposTcp {
        EscposTcp {
            elsewhere: true,
            ..self
        }
    }

    /// Resolve the address and connect. The addresses that are looked at are the ones connected to:
    /// the name is not resolved again.
    async fn connect(&self) -> Result<TcpStream, DeviceError> {
        let mut addresses: Vec<SocketAddr> = tokio::net::lookup_host(&self.address)
            .await
            .map_err(|e| {
                DeviceError::new(
                    reason::DEVICE_CONNECT,
                    format!("cannot resolve {}: {e}", self.address),
                )
            })?
            .collect();
        if self.elsewhere {
            let found = addresses.len();
            addresses.retain(|a| !is_here(a.ip()));
            if addresses.is_empty() && found > 0 {
                return Err(DeviceError::new(
                    reason::ADDRESS_NOT_ALLOWED,
                    format!(
                        "{} is this computer itself (or a link-local address): a request may not \
                         describe such a printer; name it in the service's settings",
                        self.address
                    ),
                ));
            }
        }
        connect_any(&self.address, &addresses, self.write_timeout).await
    }

    fn write_err(&self, e: &std::io::Error) -> DeviceError {
        DeviceError::new(
            reason::DEVICE_WRITE,
            format!("writing to {} failed: {e}", self.address),
        )
    }

    /// The time `within` is out.
    fn late(&self, what: &str, within: Duration) -> DeviceError {
        DeviceError::new(
            reason::DEVICE_TIMEOUT,
            format!(
                "{} did not {what} within {} ms",
                self.address,
                within.as_millis()
            ),
        )
    }

    /// Send a job in the time `within`; the connection is waited for no longer than for any job.
    /// `ask`: only when the printer, asked so first, is not known to be out of order.
    async fn send(
        &self,
        bytes: &[u8],
        ask: Option<StatusQuery>,
        within: Duration,
    ) -> Result<Handover, DeviceError> {
        // A look has it for no longer than its own bound, and the job's time begins after.
        let mut doubt = self.talking.lock().await;
        let deadline = tokio::time::Instant::now() + within;
        let connected = tokio::time::timeout(self.write_timeout, self.connect()).await;
        let late = |_| Err(self.late("take the job", self.write_timeout));
        let mut stream = match connected.unwrap_or_else(late) {
            Ok(stream) => stream,
            Err(e) if ask.is_some() && e.code != reason::ADDRESS_NOT_ALLOWED => {
                return Ok(Handover::NotReady {
                    status: by_the_connection(StatusReason::NotConnected),
                    text: e.text,
                })
            }
            Err(e) => return Err(e),
        };
        let sent = async {
            if ask == Some(StatusQuery::DleEot) {
                let asked = ask_on(&mut stream, &mut doubt, deadline.into_std()).await;
                let Asked { status, text } = asked.map_err(|e| self.write_err(&e))?;
                if status.ready == Ready::No {
                    return Ok(Handover::NotReady { status, text });
                }
            }
            let sent = send_whole(&mut stream, bytes).await;
            sent.map(|()| Handover::Taken)
                .map_err(|e| self.write_err(&e))
        };
        let sent = tokio::time::timeout_at(deadline, sent).await;
        sent.unwrap_or_else(|_| Err(self.late("take the job", within)))
    }

    /// Connect and ask the printer, when no job is being sent.
    async fn look_and_ask(&self) -> Result<PortLook, DeviceError> {
        let deadline = Instant::now() + self.write_timeout;
        // Taken before the connection is made: many printers serve one at a time, and a job's comes
        // first.
        let Ok(mut doubt) = tokio::time::timeout(ANSWER, self.talking.lock()).await else {
            self.connect().await?;
            return Ok(PortLook {
                status: unknown(),
                text: Some(
                    "a job is being sent, or another look is asking; the printer was not asked"
                        .into(),
                ),
            });
        };
        let mut stream = self.connect().await?;
        let asked = ask_on(&mut stream, &mut doubt, deadline).await;
        let asked = asked.map_err(|e| self.write_err(&e))?;
        Ok(PortLook {
            status: asked.status,
            text: Some(asked.text),
        })
    }
}

/// Whether `ip` is this computer — loopback, "any address", one of its own — or link-local, where no
/// printer is and the services of a cloud's computer are. Its own is the one a socket can be bound to.
pub fn is_here(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    let (link_local, socket) = match ip {
        IpAddr::V4(ip) => (ip.is_link_local(), TcpSocket::new_v4()),
        IpAddr::V6(ip) => (ip.segments()[0] & 0xffc0 == 0xfe80, TcpSocket::new_v6()),
    };
    let own = || socket.is_ok_and(|s| s.bind(SocketAddr::new(ip, 0)).is_ok());
    ip.is_loopback() || ip.is_unspecified() || link_local || own()
}

/// Ask the printer on its connection `DLE EOT` 1 to 4, as [`crate::serial`] does on a port. It is a new
/// connection each time, but a box that puts a serial printer on the network passes a late answer to
/// whoever is connected then.
///
/// Whoever waits for this may stop to: then `doubt` has the last question.
async fn ask_on(
    stream: &mut TcpStream,
    doubt: &mut Doubt,
    deadline: Instant,
) -> std::io::Result<Asked> {
    let mut dialogue = Dialogue::default();
    if let Some(asked) = *doubt {
        forget_input(stream)?;
        let quiet = Quiet::after(asked, deadline);
        loop {
            let Some(until) = quiet.until() else {
                dialogue.stop("it did not become quiet");
                break;
            };
            if next_byte(stream, until).await?.is_none() {
                break;
            }
        }
    }
    while let Some(question) = dialogue.question() {
        let now = Instant::now();
        if now >= deadline {
            dialogue.stop("there was no time left");
            break;
        }
        let until = deadline.min(now + ANSWER);
        forget_input(stream)?;
        *doubt = Some(Instant::now());
        let asked = tokio::time::timeout_at(until.into(), stream.write_all(&question)).await;
        dialogue.heard(match asked {
            Ok(asked) => {
                asked?;
                next_byte(stream, until).await?
            }
            Err(_) => None,
        });
    }
    if dialogue.is_whole() {
        *doubt = None;
    }
    Ok(dialogue.end())
}

/// Throw away what the printer sent and nobody has read.
fn forget_input(stream: &TcpStream) -> std::io::Result<()> {
    loop {
        match stream.try_read(&mut [0; 64]) {
            Ok(0) => break Ok(()),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break Ok(()),
            Err(e) => break Err(e),
        }
    }
}

/// The next byte the printer sent or sends until then; `None`: none came. One that closed its side
/// says nothing more, and that takes as long to find out.
async fn next_byte(stream: &mut TcpStream, until: Instant) -> std::io::Result<Option<u8>> {
    let mut byte = [0];
    let read = tokio::time::timeout_at(until.into(), stream.read(&mut byte)).await;
    let n = read.unwrap_or(Ok(0))?;
    if n == 0 {
        tokio::time::sleep_until(until.into()).await;
    }
    Ok((n > 0).then_some(byte[0]))
}

/// Write a job's bytes, whole, and close the connection for writing.
///
/// One write call is given at most the send buffer. Windows takes a single write whole, whatever
/// its size, while the buffer has room — a job written in one call would be "printed" there with
/// nobody reading it. Written in pieces, it waits for the printer on every system.
pub async fn send_whole(to: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> std::io::Result<()> {
    for piece in bytes.chunks(TCP_SEND_BUFFER as usize) {
        to.write_all(piece).await?;
    }
    to.shutdown().await
}

/// Connect to the first of the `addresses` that `name` (`host:port`) resolved to and that answers,
/// tried in their order. One that never answers must not take the whole time from the next: every
/// address but the last gets an equal share of what is left of `within`; the last one waits as long
/// as the caller does. When none answers, the error is the last one's.
pub async fn connect_any(
    name: &str,
    addresses: &[SocketAddr],
    within: Duration,
) -> Result<TcpStream, DeviceError> {
    let deadline = tokio::time::Instant::now() + within;
    let cannot = |why: String| DeviceError::new(reason::DEVICE_CONNECT, why);
    let mut last = cannot(format!("{name} resolves to no address"));
    for (i, addr) in addresses.iter().enumerate() {
        let shown = if addresses.len() == 1 {
            name.to_string()
        } else {
            format!("{name} ({addr})")
        };
        let left = addresses.len() - i;
        let share = deadline.saturating_duration_since(tokio::time::Instant::now()) / left as u32;
        let connect = connect_to(*addr);
        let tried = if left == 1 {
            connect.await
        } else {
            tokio::time::timeout(share, connect)
                .await
                .unwrap_or_else(|_| {
                    let text = format!("no answer within {} ms", share.as_millis());
                    Err(std::io::Error::new(std::io::ErrorKind::TimedOut, text))
                })
        };
        match tried {
            Ok(stream) => return Ok(stream),
            Err(e) => last = cannot(format!("cannot connect to {shown}: {e}")),
        }
    }
    Err(last)
}

async fn connect_to(addr: SocketAddr) -> std::io::Result<TcpStream> {
    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()
    } else {
        TcpSocket::new_v6()
    }?;
    // A system that refuses the size keeps its default; the job still prints.
    let _ = socket.set_send_buffer_size(TCP_SEND_BUFFER);
    socket.connect(addr).await
}

impl Device for EscposTcp {
    fn print<'a>(
        &'a self,
        _job_id: &'a str,
        bytes: &'a [u8],
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        Box::pin(self.send(bytes, None, self.write_timeout))
    }

    fn print_within<'a>(
        &'a self,
        _job_id: &'a str,
        bytes: &'a [u8],
        _line: Option<&'a Line>,
        within: Duration,
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        Box::pin(self.send(bytes, None, within))
    }

    fn print_if_ready<'a>(
        &'a self,
        _job_id: &'a str,
        bytes: &'a [u8],
        query: StatusQuery,
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        Box::pin(self.send(bytes, Some(query), self.write_timeout))
    }

    fn look<'a>(
        &'a self,
        _pen: Option<&'a Pen>,
    ) -> DeviceFuture<'a, Result<Option<DriverPage>, DeviceError>> {
        Box::pin(async move { self.connect().await.map(|_| None) })
    }

    fn look_asking(&self) -> DeviceFuture<'_, Result<PortLook, DeviceError>> {
        Box::pin(async {
            // The caller's wait may be longer; a job waits for this no longer than for its printer.
            let look = tokio::time::timeout(self.write_timeout, self.look_and_ask()).await;
            look.unwrap_or_else(|_| Err(self.late("answer", self.write_timeout)))
        })
    }
}

/// A folder: each job becomes one file `<unix milliseconds>-<sequence>.prn` holding exactly the
/// bytes a printer would get. Written under a temporary name and renamed, so a reader never
/// sees half a job.
pub struct FileDir {
    dir: PathBuf,
    write_timeout: Duration,
    seq: AtomicU64,
}

impl FileDir {
    pub fn new(dir: impl Into<PathBuf>, write_timeout: Duration) -> FileDir {
        FileDir {
            dir: dir.into(),
            write_timeout,
            seq: AtomicU64::new(0),
        }
    }

    fn next_name(&self) -> String {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let n = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        format!("{ms:013}-{n:06}")
    }
}

fn file_error(dir: &std::path::Path, e: &std::io::Error) -> DeviceError {
    let code = match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
            reason::DEVICE_CONNECT
        }
        _ => reason::DEVICE_WRITE,
    };
    DeviceError::new(
        code,
        format!("folder {} cannot be written: {e}", dir.display()),
    )
}

async fn blocking<T: Send + 'static>(
    timeout: Duration,
    what: String,
    f: impl FnOnce() -> Result<T, DeviceError> + Send + 'static,
) -> Result<T, DeviceError> {
    match tokio::time::timeout(timeout, tokio::task::spawn_blocking(f)).await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => Err(DeviceError::new(
            reason::DEVICE_WRITE,
            format!("{what}: {e}"),
        )),
        Err(_) => Err(DeviceError::new(
            reason::DEVICE_TIMEOUT,
            format!("{what}: not done within {} ms", timeout.as_millis()),
        )),
    }
}

impl Device for FileDir {
    fn print<'a>(
        &'a self,
        job_id: &'a str,
        bytes: &'a [u8],
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        self.print_within(job_id, bytes, None, self.write_timeout)
    }

    fn print_within<'a>(
        &'a self,
        _job_id: &'a str,
        bytes: &'a [u8],
        _line: Option<&'a Line>,
        within: Duration,
    ) -> DeviceFuture<'a, Result<Handover, DeviceError>> {
        let dir = self.dir.clone();
        let name = self.next_name();
        let bytes = bytes.to_vec();
        let what = format!("writing a job into {}", self.dir.display());
        let write = blocking(within, what, move || {
            use std::io::Write;
            let part = dir.join(format!(".{name}.part"));
            let done = dir.join(format!("{name}.prn"));
            let write = || -> std::io::Result<()> {
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&part)?;
                f.write_all(&bytes)?;
                f.sync_all()?;
                drop(f);
                std::fs::rename(&part, &done)
            };
            write().map_err(|e| {
                let _ = std::fs::remove_file(&part);
                file_error(&dir, &e)
            })
        });
        Box::pin(async move { write.await.map(|()| Handover::Taken) })
    }

    fn look<'a>(
        &'a self,
        _pen: Option<&'a Pen>,
    ) -> DeviceFuture<'a, Result<Option<DriverPage>, DeviceError>> {
        let dir = self.dir.clone();
        let probe = dir.join(format!(".probe-{}", self.next_name()));
        let what = format!("looking at {}", self.dir.display());
        // The caller bounds the look; this bound only keeps a stuck folder from holding a
        // blocking thread's result forever.
        Box::pin(blocking(self.write_timeout, what, move || {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&probe)
                .and_then(|f| {
                    drop(f);
                    std::fs::remove_file(&probe)
                })
                .map(|()| None)
                .map_err(|e| file_error(&dir, &e))
        }))
    }
}
