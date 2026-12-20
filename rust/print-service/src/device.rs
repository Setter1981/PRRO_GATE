//! The output seam: one trait for a device — print these bytes; look whether it can be reached.
//!
//! The service's core (queues, modes, routes) talks to a [`Device`] only and does not know which
//! one it is. Two are here: [`EscposTcp`] (a network printer, ESC/POS bytes over TCP) and
//! [`FileDir`] (one file per job in a folder). The Windows print system will be the third.

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use print_contract::reason;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpSocket;

/// A boxed future, so that [`Device`] can be used as `dyn Device`.
pub type DeviceFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Why a device did not take a job (or could not be looked at).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceError {
    /// [`reason::DEVICE_CONNECT`], [`reason::DEVICE_WRITE`] or [`reason::DEVICE_TIMEOUT`].
    pub code: &'static str,
    pub text: String,
}

impl DeviceError {
    pub fn new(code: &'static str, text: impl Into<String>) -> DeviceError {
        DeviceError {
            code,
            text: text.into(),
        }
    }
}

impl std::fmt::Display for DeviceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.text)
    }
}

/// A printer as the core sees it.
pub trait Device: Send + Sync + 'static {
    /// Send one job's bytes. Returns when the device took all of them, or failed. Bounded by
    /// the device's own write timeout.
    fn print<'a>(&'a self, bytes: &'a [u8]) -> DeviceFuture<'a, Result<(), DeviceError>>;

    /// A fresh look: can the device be reached now? The caller bounds the wait; a look that does
    /// not finish in time means "unknown".
    fn look(&self) -> DeviceFuture<'_, Result<(), DeviceError>>;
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
    write_timeout: Duration,
}

impl EscposTcp {
    pub fn new(address: impl Into<String>, write_timeout: Duration) -> EscposTcp {
        EscposTcp {
            address: address.into(),
            write_timeout,
        }
    }

    async fn resolve(&self) -> Result<SocketAddr, DeviceError> {
        let mut addrs = tokio::net::lookup_host(&self.address).await.map_err(|e| {
            DeviceError::new(
                reason::DEVICE_CONNECT,
                format!("cannot resolve {}: {e}", self.address),
            )
        })?;
        addrs.next().ok_or_else(|| {
            DeviceError::new(
                reason::DEVICE_CONNECT,
                format!("{} resolves to no address", self.address),
            )
        })
    }

    async fn send(&self, bytes: &[u8]) -> Result<(), DeviceError> {
        let addr = self.resolve().await?;
        let connect_err = |e: std::io::Error| {
            DeviceError::new(
                reason::DEVICE_CONNECT,
                format!("cannot connect to {}: {e}", self.address),
            )
        };
        let socket = if addr.is_ipv4() {
            TcpSocket::new_v4()
        } else {
            TcpSocket::new_v6()
        }
        .map_err(connect_err)?;
        // A system that refuses the size keeps its default; the job still prints.
        let _ = socket.set_send_buffer_size(TCP_SEND_BUFFER);
        let mut stream = socket.connect(addr).await.map_err(connect_err)?;
        let write_err = |e: std::io::Error| {
            DeviceError::new(
                reason::DEVICE_WRITE,
                format!("writing to {} failed: {e}", self.address),
            )
        };
        stream.write_all(bytes).await.map_err(write_err)?;
        stream.shutdown().await.map_err(write_err)?;
        Ok(())
    }
}

impl Device for EscposTcp {
    fn print<'a>(&'a self, bytes: &'a [u8]) -> DeviceFuture<'a, Result<(), DeviceError>> {
        Box::pin(async move {
            match tokio::time::timeout(self.write_timeout, self.send(bytes)).await {
                Ok(result) => result,
                Err(_) => Err(DeviceError::new(
                    reason::DEVICE_TIMEOUT,
                    format!(
                        "{} did not take the job within {} ms",
                        self.address,
                        self.write_timeout.as_millis()
                    ),
                )),
            }
        })
    }

    fn look(&self) -> DeviceFuture<'_, Result<(), DeviceError>> {
        Box::pin(async move {
            let addr = self.resolve().await?;
            tokio::net::TcpStream::connect(addr)
                .await
                .map(drop)
                .map_err(|e| {
                    DeviceError::new(
                        reason::DEVICE_CONNECT,
                        format!("cannot connect to {}: {e}", self.address),
                    )
                })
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
    fn print<'a>(&'a self, bytes: &'a [u8]) -> DeviceFuture<'a, Result<(), DeviceError>> {
        let dir = self.dir.clone();
        let name = self.next_name();
        let bytes = bytes.to_vec();
        let what = format!("writing a job into {}", self.dir.display());
        Box::pin(blocking(self.write_timeout, what, move || {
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
        }))
    }

    fn look(&self) -> DeviceFuture<'_, Result<(), DeviceError>> {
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
                .map_err(|e| file_error(&dir, &e))
        }))
    }
}
