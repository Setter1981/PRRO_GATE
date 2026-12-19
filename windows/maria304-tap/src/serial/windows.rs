//! The real COM port (Windows only): the Win32 comm API through `windows-sys`, nothing newer
//! than Windows Vista (`CancelIoEx` is the newest call).
//!
//! The handle is opened OVERLAPPED. On a handle opened without it Windows runs the calls on it
//! one after another: a read waiting for a byte would hold up the other direction's write, and a
//! wait for a line change would hold up both. Overlapped, a read, a write and a wait can be in
//! progress at once (one thread each, as the relay has).
//!
//! * read — `ReadFile` with `ReadIntervalTimeout = ReadTotalTimeoutMultiplier = MAXDWORD` and a
//!   constant of [`super::READ_WAIT_MS`]: Windows returns at once with what is there, or with
//!   the first byte that arrives, or with nothing after the constant ([`super::timeouts`]).
//! * line changes — `SetCommMask(EV_CTS | EV_DSR | EV_RLSD | EV_RING | EV_BREAK | EV_ERR)` and an
//!   overlapped `WaitCommEvent` kept pending across [`Port::wait_change`] calls, so a change
//!   between two calls is not lost.
//! * lines — `GetCommModemStatus`; outputs — `EscapeCommFunction(SETDTR/CLRDTR/SETRTS/CLRRTS)`;
//!   errors — `ClearCommError` (`CE_BREAK`, `CE_RXPARITY`, `CE_FRAME`, `CE_OVERRUN`,
//!   `CE_RXOVER`).
//! * the line — `SetCommState` with [`super::dcb_flags`]: no flow control of any kind, NUL bytes
//!   kept, `fAbortOnError` off.
//! * cancel — `CancelIoEx(handle, NULL)`: every call in progress on the handle ends.
//!
//! NOT RUN against a real port (or com0com) yet: it compiles and links for Windows; what it does
//! on a real port is unverified (README, "Serial mode").

// FFI: every call into the Win32 API is unsafe. Nothing else in this module is.
#![allow(unsafe_code)]

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use windows_sys::Win32::Devices::Communication::{
    ClearCommError, EscapeCommFunction, GetCommModemStatus, GetCommState, PurgeComm, SetCommMask,
    SetCommState, SetCommTimeouts, SetupComm, WaitCommEvent, CE_BREAK, CE_FRAME, CE_OVERRUN,
    CE_RXOVER, CE_RXPARITY, CLRDTR, CLRRTS, COMMTIMEOUTS, COMSTAT, DCB, EVENPARITY, EV_BREAK,
    EV_CTS, EV_DSR, EV_ERR, EV_RING, EV_RLSD, MARKPARITY, MS_CTS_ON, MS_DSR_ON, MS_RING_ON,
    MS_RLSD_ON, NOPARITY, ODDPARITY, ONE5STOPBITS, ONESTOPBIT, PURGE_RXCLEAR, SETDTR, SETRTS,
    SPACEPARITY, TWOSTOPBITS,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, ResetEvent, WaitForSingleObject, INFINITE,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use super::{
    dcb_flags, device_path, timeouts, LineErrors, LineSettings, Lines, Opener, Outputs, Parity,
    Port, StopBits,
};

/// The driver's input and output queues asked for (`SetupComm`; a driver may keep its own).
const QUEUE_BYTES: u32 = 4096;
/// At a port's close, how long a cancelled wait for a line change may take to end.
const CLOSE_WAIT_MS: u32 = 2_000;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

/// `Ok` if a BOOL-returning call succeeded, the thread's last error if not.
fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// A handle closed when dropped.
struct Owned(HANDLE);

// A HANDLE is a kernel object's number: any thread may use it.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// A manual-reset event, not signalled.
fn event() -> io::Result<Owned> {
    let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if handle.is_null() {
        Err(last_error())
    } else {
        Ok(Owned(handle))
    }
}

/// The pending `WaitCommEvent`: the OVERLAPPED and the mask Windows writes into, at a fixed
/// address (boxed) for as long as it is pending.
#[repr(C)]
struct WaitOp {
    overlapped: OVERLAPPED,
    mask: u32,
}

struct WaitSlot {
    event: Owned,
    op: Box<WaitOp>,
    pending: bool,
}

// The OVERLAPPED's raw pointers are only touched under the slot's lock.
unsafe impl Send for WaitSlot {}

/// The system's COM ports.
#[derive(Debug)]
pub struct WinOpener;

impl Opener for WinOpener {
    fn open(
        &self,
        name: &str,
        settings: &LineSettings,
        outputs: Outputs,
    ) -> io::Result<Arc<dyn Port>> {
        Ok(Arc::new(WinPort::open(name, settings, outputs)?))
    }
}

/// One open COM port.
pub struct WinPort {
    // Dropped first (fields drop in order), after `Drop::drop` let a pending wait end.
    handle: Owned,
    cancelled: AtomicBool,
    read_event: Mutex<Owned>,
    write_event: Mutex<Owned>,
    wait: Mutex<WaitSlot>,
}

/// Why an open failed, in words an operator can act on.
fn explain_open(e: io::Error) -> io::Error {
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_ACCESS_DENIED: i32 = 5;
    let hint = match e.raw_os_error() {
        Some(ERROR_FILE_NOT_FOUND) => " - no such port (an adapter unplugged? a wrong name?)",
        Some(ERROR_ACCESS_DENIED) => " - in use by another program (or no right to open it)",
        _ => "",
    };
    io::Error::new(e.kind(), format!("{e}{hint}"))
}

impl WinPort {
    pub fn open(name: &str, settings: &LineSettings, outputs: Outputs) -> io::Result<Self> {
        let path: Vec<u16> = device_path(name)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let raw = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(explain_open(last_error()));
        }
        let handle = Owned(raw);
        let h = handle.0;
        // A driver may refuse to size its queues; it keeps its own then.
        let _ = unsafe { SetupComm(h, QUEUE_BYTES, QUEUE_BYTES) };
        let mut dcb = DCB {
            DCBlength: std::mem::size_of::<DCB>() as u32,
            ..DCB::default()
        };
        check(unsafe { GetCommState(h, &mut dcb) })?;
        dcb.BaudRate = settings.rate;
        dcb.ByteSize = settings.data_bits;
        dcb.Parity = match settings.parity {
            Parity::None => NOPARITY,
            Parity::Odd => ODDPARITY,
            Parity::Even => EVENPARITY,
            Parity::Mark => MARKPARITY,
            Parity::Space => SPACEPARITY,
        };
        dcb.StopBits = match settings.stop_bits {
            StopBits::One => ONESTOPBIT,
            StopBits::OnePointFive => ONE5STOPBITS,
            StopBits::Two => TWOSTOPBITS,
        };
        dcb._bitfield = dcb_flags(settings, outputs);
        check(unsafe { SetCommState(h, &dcb) }).map_err(|e| {
            io::Error::new(e.kind(), format!("setting {}: {e}", settings.describe()))
        })?;
        let t = timeouts(settings);
        let commtimeouts = COMMTIMEOUTS {
            ReadIntervalTimeout: t.read_interval,
            ReadTotalTimeoutMultiplier: t.read_multiplier,
            ReadTotalTimeoutConstant: t.read_constant,
            WriteTotalTimeoutMultiplier: t.write_multiplier,
            WriteTotalTimeoutConstant: t.write_constant,
        };
        check(unsafe { SetCommTimeouts(h, &commtimeouts) })?;
        check(unsafe { SetCommMask(h, EV_CTS | EV_DSR | EV_RLSD | EV_RING | EV_BREAK | EV_ERR) })?;
        let port = Self {
            handle,
            cancelled: AtomicBool::new(false),
            read_event: Mutex::new(event()?),
            write_event: Mutex::new(event()?),
            wait: Mutex::new(WaitSlot {
                event: event()?,
                op: Box::new(WaitOp {
                    overlapped: OVERLAPPED::default(),
                    mask: 0,
                }),
                pending: false,
            }),
        };
        // The DCB set them already; once more, explicitly.
        port.escape(outputs)?;
        Ok(port)
    }

    fn h(&self) -> HANDLE {
        self.handle.0
    }

    fn usable(&self) -> io::Result<()> {
        if self.cancelled.load(Ordering::SeqCst) {
            Err(io::Error::other("closed by the tap"))
        } else {
            Ok(())
        }
    }

    fn escape(&self, outputs: Outputs) -> io::Result<()> {
        check(unsafe { EscapeCommFunction(self.h(), if outputs.dtr { SETDTR } else { CLRDTR }) })?;
        check(unsafe { EscapeCommFunction(self.h(), if outputs.rts { SETRTS } else { CLRRTS }) })
    }

    /// An overlapped read or write started with `ok` (its BOOL): wait for its end (the comm
    /// timeouts end it, or a cancel), then its byte count.
    fn finish(&self, ok: i32, overlapped: &OVERLAPPED, event: HANDLE) -> io::Result<u32> {
        if ok == 0 {
            let code = unsafe { GetLastError() };
            if code != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(code as i32));
            }
        }
        // `overlapped` and the buffer must outlive the operation: wait for it, however long.
        unsafe { WaitForSingleObject(event, INFINITE) };
        let mut count: u32 = 0;
        check(unsafe { GetOverlappedResult(self.h(), overlapped, &mut count, 0) })?;
        Ok(count)
    }

    /// `ClearCommError`: the error flags since the last call, and the bytes waiting.
    fn clear_errors(&self) -> io::Result<(u32, COMSTAT)> {
        let mut errors: u32 = 0;
        let mut status = COMSTAT::default();
        check(unsafe { ClearCommError(self.h(), &mut errors, &mut status) })?;
        Ok((errors, status))
    }
}

impl Port for WinPort {
    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.usable()?;
        let event = lock(&self.read_event);
        unsafe { ResetEvent(event.0) };
        let mut overlapped = OVERLAPPED {
            hEvent: event.0,
            ..OVERLAPPED::default()
        };
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let ok = unsafe {
            ReadFile(
                self.h(),
                buf.as_mut_ptr(),
                len,
                std::ptr::null_mut(),
                &mut overlapped,
            )
        };
        let count = self.finish(ok, &overlapped, event.0)?;
        Ok(count as usize)
    }

    fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        self.usable()?;
        let event = lock(&self.write_event);
        let mut at = 0;
        while at < bytes.len() {
            self.usable()?;
            unsafe { ResetEvent(event.0) };
            let mut overlapped = OVERLAPPED {
                hEvent: event.0,
                ..OVERLAPPED::default()
            };
            let rest = &bytes[at..];
            let len = u32::try_from(rest.len()).unwrap_or(u32::MAX);
            let ok = unsafe {
                WriteFile(
                    self.h(),
                    rest.as_ptr(),
                    len,
                    std::ptr::null_mut(),
                    &mut overlapped,
                )
            };
            let written = self.finish(ok, &overlapped, event.0)?;
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the port took no byte within its write timeout",
                ));
            }
            at += written as usize;
        }
        Ok(())
    }

    fn lines(&self) -> io::Result<Lines> {
        self.usable()?;
        let mut status: u32 = 0;
        check(unsafe { GetCommModemStatus(self.h(), &mut status) })?;
        Ok(Lines {
            cts: status & MS_CTS_ON != 0,
            dsr: status & MS_DSR_ON != 0,
            dcd: status & MS_RLSD_ON != 0,
            ring: status & MS_RING_ON != 0,
        })
    }

    fn set_outputs(&self, outputs: Outputs) -> io::Result<()> {
        self.usable()?;
        self.escape(outputs)
    }

    fn wait_change(&self, timeout: Duration) -> io::Result<()> {
        self.usable()?;
        let mut slot = lock(&self.wait);
        let event = slot.event.0;
        if !slot.pending {
            unsafe { ResetEvent(event) };
            *slot.op = WaitOp {
                overlapped: OVERLAPPED {
                    hEvent: event,
                    ..OVERLAPPED::default()
                },
                mask: 0,
            };
            let op: *mut WaitOp = &mut *slot.op;
            let ok = unsafe { WaitCommEvent(self.h(), &mut (*op).mask, &mut (*op).overlapped) };
            if ok != 0 {
                // Something happened already.
                return Ok(());
            }
            let code = unsafe { GetLastError() };
            if code != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(code as i32));
            }
            slot.pending = true;
        }
        let millis = u32::try_from(timeout.as_millis())
            .unwrap_or(INFINITE - 1)
            .min(INFINITE - 1);
        match unsafe { WaitForSingleObject(event, millis) } {
            WAIT_OBJECT_0 => {
                slot.pending = false;
                let mut ignored: u32 = 0;
                check(unsafe {
                    GetOverlappedResult(self.h(), &slot.op.overlapped, &mut ignored, 0)
                })
            }
            // Still pending: it stays so for the next call.
            WAIT_TIMEOUT => Ok(()),
            _ => Err(last_error()),
        }
    }

    fn take_errors(&self) -> io::Result<LineErrors> {
        self.usable()?;
        let (errors, _) = self.clear_errors()?;
        let seen = |flags: u32| u32::from(errors & flags != 0);
        Ok(LineErrors {
            breaks: seen(CE_BREAK),
            parity: seen(CE_RXPARITY),
            framing: seen(CE_FRAME),
            overrun: seen(CE_OVERRUN | CE_RXOVER),
        })
    }

    fn discard_input(&self) -> io::Result<u64> {
        self.usable()?;
        let (_, status) = self.clear_errors()?;
        check(unsafe { PurgeComm(self.h(), PURGE_RXCLEAR) })?;
        Ok(u64::from(status.cbInQue))
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        unsafe { CancelIoEx(self.h(), std::ptr::null()) };
    }

    fn lower(&self) {
        let _ = self.escape(Outputs::LOW);
    }
}

impl Drop for WinPort {
    fn drop(&mut self) {
        let slot = self.wait.get_mut().unwrap_or_else(PoisonError::into_inner);
        if slot.pending {
            unsafe { CancelIoEx(self.handle.0, &slot.op.overlapped) };
            if unsafe { WaitForSingleObject(slot.event.0, CLOSE_WAIT_MS) } != WAIT_OBJECT_0 {
                // The driver did not end the cancelled wait: Windows may still write into it —
                // never free it.
                let op = std::mem::replace(
                    &mut slot.op,
                    Box::new(WaitOp {
                        overlapped: OVERLAPPED::default(),
                        mask: 0,
                    }),
                );
                std::mem::forget(op);
            }
            slot.pending = false;
        }
        // Then the handle closes (DTR and RTS drop with it) and the events.
    }
}
