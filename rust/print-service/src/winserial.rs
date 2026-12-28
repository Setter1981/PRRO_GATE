//! Serial ports on Windows: `unsafe` code behind the safe [`SerialSystem`] and [`SerialPort`]
//! traits. Compiled on Windows only.
//!
//! * The port is an [`OwnedHandle`], closed on every path. An open port is exclusive by itself: a
//!   second open is refused "access denied", which is what "another program holds it" looks like.
//! * A write is bounded by the port's own write timeout (`SetCommTimeouts`), set to what is left of
//!   the job's time before every piece: Windows then answers with fewer bytes than were given. A read
//!   of one byte is bounded the same way.
//! * Leaving the port is waited for by looking at the output queue (`ClearCommError`) until the
//!   deadline. `FlushFileBuffers` is not called: it knows no deadline, and a driver that does not
//!   have it would fail a job that was taken whole. A driver that does not tell its queue is not
//!   asked again: every byte was taken.
//! * Opening a Bluetooth port connects, and `CreateFileW` can be neither bounded nor cancelled from
//!   here: the caller stops waiting for it (`serial`), and the port it may still give is closed.
//! * The last-error value is read right after the call that failed.

use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::time::{Duration, Instant};

use print_contract::v2::{Parity, SerialPortInfo};
use windows_sys::Win32::Devices::Communication::{
    ClearCommError, GetCommModemStatus, GetCommProperties, GetCommState, PurgeComm, SetCommState,
    SetCommTimeouts, COMMPROP, COMMTIMEOUTS, COMSTAT, DCB, EVENPARITY, MS_CTS_ON, MS_DSR_ON,
    NOPARITY, ODDPARITY, ONESTOPBIT, PURGE_RXABORT, PURGE_RXCLEAR, PURGE_TXABORT, PURGE_TXCLEAR,
    TWOSTOPBITS,
};
use windows_sys::Win32::Foundation::{
    BOOL, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_FUNCTION, ERROR_MORE_DATA,
    ERROR_NOT_SUPPORTED, ERROR_NO_MORE_ITEMS, ERROR_SEM_TIMEOUT, ERROR_SHARING_VIOLATION,
    ERROR_SUCCESS, ERROR_TIMEOUT, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, ReadFile, WriteFile, OPEN_EXISTING};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ,
};

use crate::serial::{
    dcb, queue_limit, wait_until_sent, windows_port, write_pieces, Fault, Lines, SerialError,
    SerialPort, SerialSettings, SerialSystem, Step, SystemClock,
};

const XON: i8 = 0x11;
const XOFF: i8 = 0x13;

/// The serial ports of this system.
pub(crate) struct WinSerial;

struct Port {
    handle: OwnedHandle,
    /// Bytes were written and are not known to have left.
    unsent: bool,
}

pub(crate) fn failed(step: Step, e: &io::Error) -> SerialError {
    let busy = [ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION];
    let code = e.raw_os_error().map_or(0, |c| c as u32);
    let fault = if step == Step::Open && busy.contains(&code) {
        Fault::Busy
    } else if [ERROR_SEM_TIMEOUT, ERROR_TIMEOUT].contains(&code) && step != Step::Open {
        Fault::TimedOut
    } else {
        Fault::Failed
    };
    SerialError::new(step, fault, e.to_string())
}

/// The result of a Windows call that answers 0 for an error.
pub(crate) fn checked(result: BOOL) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// A Rust text as Windows wants it. (A port's name was checked: it has no NUL; a USB printer's path
/// comes from Windows itself.)
pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

impl SerialSystem for WinSerial {
    fn open(
        &self,
        port: &str,
        settings: &SerialSettings,
        _exclusive: bool,
    ) -> Result<Box<dyn SerialPort>, SerialError> {
        // This form is for every number: a bare `COM10` would not be found.
        let path = wide(&format!(r"\\.\{port}"));
        // SAFETY: `path` is NUL-terminated and outlives the call; no security attributes and no
        // template (null) are allowed.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(failed(Step::Open, &io::Error::last_os_error()));
        }
        // SAFETY: the handle came from a successful CreateFileW and has no other owner.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        let port = Port {
            handle,
            unsent: false,
        };
        port.configure(settings)
            .map_err(|e| failed(Step::Configure, &e))?;
        Ok(Box::new(port))
    }

    fn list(&self) -> Result<Vec<SerialPortInfo>, String> {
        list().map_err(|e| format!("HKLM\\{PORTS_KEY}: {e}"))
    }
}

impl Port {
    fn raw(&self) -> HANDLE {
        self.handle.as_raw_handle()
    }

    fn configure(&self, s: &SerialSettings) -> io::Result<()> {
        // SAFETY: a DCB is plain numbers; all zeros is a valid one.
        let mut state: DCB = unsafe { zeroed() };
        state.DCBlength = size_of::<DCB>() as u32;
        // SAFETY: `state` is a DCB with its length, valid during the call.
        checked(unsafe { GetCommState(self.raw(), &mut state) })?;
        state.BaudRate = s.baud;
        state._bitfield = dcb::bits(s);
        state.ByteSize = s.data_bits;
        state.Parity = match s.parity {
            Parity::None => NOPARITY,
            Parity::Even => EVENPARITY,
            Parity::Odd => ODDPARITY,
        };
        state.StopBits = if s.stop_bits == 2 {
            TWOSTOPBITS
        } else {
            ONESTOPBIT
        };
        state.XonChar = XON;
        state.XoffChar = XOFF;
        state.XonLim = queue_limit(self.input_queue());
        state.XoffLim = state.XonLim;
        // SAFETY: `state` was filled in by GetCommState and is valid during the call.
        checked(unsafe { SetCommState(self.raw(), &state) })
    }

    /// The size of the input queue; 0: the driver does not tell.
    fn input_queue(&self) -> u32 {
        // SAFETY: a COMMPROP is plain numbers; all zeros is a valid one.
        let mut now: COMMPROP = unsafe { zeroed() };
        // SAFETY: `now` is valid during the call.
        let asked = checked(unsafe { GetCommProperties(self.raw(), &mut now) });
        asked.map_or(0, |()| now.dwCurrentRxQueue)
    }

    /// Reads and writes from here on may take until `deadline`.
    fn bound(&self, deadline: Instant) -> io::Result<()> {
        let left = deadline.saturating_duration_since(Instant::now());
        // 0 would mean "for ever".
        let ms = u32::try_from(left.as_millis())
            .unwrap_or(u32::MAX - 1)
            .max(1);
        let timeouts = COMMTIMEOUTS {
            // These three together: a read answers at once with what is there, and when there is
            // nothing, with the first byte that comes in this time.
            ReadIntervalTimeout: u32::MAX,
            ReadTotalTimeoutMultiplier: u32::MAX,
            ReadTotalTimeoutConstant: ms,
            WriteTotalTimeoutMultiplier: 0,
            WriteTotalTimeoutConstant: ms,
        };
        // SAFETY: `timeouts` is valid during the call.
        checked(unsafe { SetCommTimeouts(self.raw(), &timeouts) })
    }

    /// The bytes still in the output queue.
    fn queued(&self) -> io::Result<u32> {
        // SAFETY: a COMSTAT is plain numbers; all zeros is a valid one.
        let mut state: COMSTAT = unsafe { zeroed() };
        let mut errors = 0u32;
        // SAFETY: both places are valid during the call.
        checked(unsafe { ClearCommError(self.raw(), &mut errors, &mut state) })?;
        Ok(state.cbOutQue)
    }
}

impl SerialPort for Port {
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), SerialError> {
        self.unsent = true;
        write_pieces(bytes, deadline, &SystemClock, |piece| {
            let mut written = 0u32;
            let done = self.bound(deadline).and_then(|()| {
                // SAFETY: `piece` and `written` are valid during the call, which is synchronous (the
                // port was opened without FILE_FLAG_OVERLAPPED, and no OVERLAPPED is given).
                checked(unsafe {
                    WriteFile(
                        self.raw(),
                        piece.as_ptr(),
                        piece.len() as u32,
                        &mut written,
                        ptr::null_mut(),
                    )
                })
            });
            (written as usize, done.map_err(|e| failed(Step::Write, &e)))
        })
    }

    fn drain(&mut self, deadline: Instant) -> Result<(), SerialError> {
        wait_until_sent(deadline, Duration::ZERO, || Ok(self.queued().ok()))?;
        self.unsent = false;
        Ok(())
    }

    fn lines(&self) -> Result<Lines, SerialError> {
        let mut bits = 0u32;
        // SAFETY: `bits` is valid during the call.
        match checked(unsafe { GetCommModemStatus(self.raw(), &mut bits) }) {
            Ok(()) => Ok(Lines {
                cts: Some(bits & MS_CTS_ON != 0),
                dsr: Some(bits & MS_DSR_ON != 0),
            }),
            // A port without such lines.
            Err(e)
                if [ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED]
                    .contains(&(e.raw_os_error().unwrap_or(0) as u32)) =>
            {
                Ok(Lines::default())
            }
            Err(e) => Err(failed(Step::Write, &e)),
        }
    }

    fn forget_input(&mut self) -> Result<(), SerialError> {
        // SAFETY: only the open port's handle and constants are given.
        checked(unsafe { PurgeComm(self.raw(), PURGE_RXABORT | PURGE_RXCLEAR) })
            .map_err(|e| failed(Step::Write, &e))
    }

    fn read(&mut self, deadline: Instant) -> Result<Option<u8>, SerialError> {
        let (mut byte, mut n) = (0u8, 0u32);
        let done = self.bound(deadline).and_then(|()| {
            // SAFETY: `byte` has room for the one byte asked for, and it and `n` are valid during the
            // call, which is synchronous (as in `write`).
            checked(unsafe { ReadFile(self.raw(), &mut byte, 1, &mut n, ptr::null_mut()) })
        });
        match done.map_err(|e| failed(Step::Write, &e)) {
            Ok(()) => Ok((n > 0).then_some(byte)),
            Err(e) if e.fault == Fault::TimedOut => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        if self.unsent {
            // SAFETY: only the handle and constants are given; the handle is closed after this.
            // What the call answers changes nothing. Without it the close could wait for a printer
            // that takes nothing.
            unsafe { PurgeComm(self.raw(), PURGE_TXABORT | PURGE_TXCLEAR) };
        }
    }
}

/// Where Windows keeps the ports there are now: one value per port, the device's name and `COM3`.
const PORTS_KEY: &str = r"HARDWARE\DEVICEMAP\SERIALCOMM";

/// An open registry key, closed when dropped.
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key came from a successful RegOpenKeyExW and is closed here only, once.
        unsafe { RegCloseKey(self.0) };
    }
}

/// The text of `units` up to its NUL.
pub(crate) fn text(units: &[u16]) -> String {
    let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

fn list() -> io::Result<Vec<SerialPortInfo>> {
    let error = |code: u32| Err(io::Error::from_raw_os_error(code as i32));
    let path = wide(PORTS_KEY);
    let mut key: HKEY = ptr::null_mut();
    // SAFETY: `path` is NUL-terminated and outlives the call; `key` is a valid place for the
    // result.
    match unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut key) } {
        ERROR_SUCCESS => {}
        // Windows makes the key with the first port: there is none.
        ERROR_FILE_NOT_FOUND => return Ok(Vec::new()),
        code => return error(code),
    }
    let key = Key(key);
    let mut ports = Vec::new();
    for index in 0.. {
        let (mut name, mut data) = ([0u16; 256], [0u16; 256]);
        let (mut name_len, mut data_len) = (name.len() as u32, size_of::<[u16; 256]>() as u32);
        let mut kind = 0u32;
        // SAFETY: the buffers and their lengths (the name's in units, the data's in bytes) are
        // valid during the call and tell each buffer's real size; the reserved argument is null.
        let code = unsafe {
            RegEnumValueW(
                key.0,
                index,
                name.as_mut_ptr(),
                &mut name_len,
                ptr::null(),
                &mut kind,
                data.as_mut_ptr().cast(),
                &mut data_len,
            )
        };
        match code {
            ERROR_SUCCESS if kind == REG_SZ => {
                let port = text(&data[..(data_len as usize / 2).min(data.len())]);
                ports.push(windows_port(text(&name), port));
            }
            // Not a port's value.
            ERROR_SUCCESS | ERROR_MORE_DATA => {}
            ERROR_NO_MORE_ITEMS => break,
            code => return error(code),
        }
    }
    // COM10 after COM9.
    ports.sort_by_key(|p| (p.port.len(), p.port.clone()));
    Ok(ports)
}
