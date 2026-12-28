//! USB printers on Windows: its own driver for them, `usbprint.sys`, behind the safe [`UsbSystem`] and
//! [`SerialPort`] traits. `unsafe` code, compiled on Windows only.
//!
//! * The driver gives every printer it has an interface of one class
//!   (`GUID_DEVINTERFACE_USBPRINT`); the Setup API lists them, each with a path that `CreateFileW`
//!   opens. No other driver has to be installed, and the printer needs no print queue. A printer that
//!   another driver has is not in the list.
//! * The printer's vendor, product and serial number are read from that path; of a printer that is a
//!   part of a larger device the serial number is the whole device's. Its socket is the way to it
//!   that Windows knows (its location path).
//!   The list is sorted by the paths: Windows promises no order.
//! * Every call on an open printer is an overlapped one: when its time is out it is cancelled
//!   (`CancelIoEx`), and Windows says how many bytes had gone. A driver that does not let go of a
//!   cancelled call holds the thread; the caller stops waiting for it (`serial`).
//! * The buffers and the `OVERLAPPED` of a call live until it has ended: `overlapped` does not come
//!   back before.
//!
//! How the driver behaves is written from memory; what is to be seen on a real one is on the list "To
//! check on paper" in docs/operations/print-service.md. The numbers are `windows-sys`'s.

use std::collections::VecDeque;
use std::io;
use std::mem::{size_of, size_of_val, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::time::{Duration, Instant};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_IDW, CM_Get_Parent, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW, SetupDiGetDeviceRegistryPropertyW,
    CR_SUCCESS, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, MAX_DEVICE_ID_LEN,
    SPDRP_LOCATION_INFORMATION, SPDRP_LOCATION_PATHS, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
};
use windows_sys::Win32::Foundation::{
    BOOL, ERROR_IO_PENDING, ERROR_NO_MORE_ITEMS, ERROR_OPERATION_ABORTED, FALSE, GENERIC_READ,
    GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, TRUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Graphics::Printing::{
    GUID_DEVINTERFACE_USBPRINT, IOCTL_USBPRINT_GET_1284_ID, IOCTL_USBPRINT_GET_LPT_STATUS,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows_sys::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};

use crate::serial::{
    pause, write_pieces, Fault, Lines, SerialError, SerialPort, Step, SystemClock, LOOK_EVERY,
};
use crate::status::ANSWER;
use crate::usb::{device_id_of, windows_name, windows_socket, UsbDevice, UsbSystem};
use crate::winserial::{checked, failed, text, wide};

/// How long is waited for what the printer said before nobody asked.
const UNREAD: Duration = Duration::from_millis(20);

/// The most reads of it: a printer that says something without end is not listened to for ever.
const READS: usize = 16;

/// The USB printers of this system.
pub(crate) struct UsbPrint;

impl UsbSystem for UsbPrint {
    fn list(&self) -> Result<Vec<UsbDevice>, String> {
        list().map_err(|e| e.to_string())
    }

    fn open(&self, path: &str) -> Result<Box<dyn SerialPort>, SerialError> {
        let path = wide(path);
        // SAFETY: `path` is NUL-terminated and outlives the call; no security attributes and no
        // template (null) are allowed.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(failed(Step::Open, &io::Error::last_os_error()));
        }
        // SAFETY: the handle came from a successful CreateFileW and has no other owner.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        // SAFETY: neither security attributes nor a name (null) are needed.
        let event = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ptr::null()) };
        if event.is_null() {
            return Err(failed(Step::Open, &io::Error::last_os_error()));
        }
        // SAFETY: the handle came from a successful CreateEventW and has no other owner.
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        Ok(Box::new(Port {
            handle,
            event,
            unread: VecDeque::new(),
        }))
    }
}

struct Port {
    handle: OwnedHandle,
    /// Set when a call has ended. One call at a time.
    event: OwnedHandle,
    /// What was read and nobody asked for yet.
    unread: VecDeque<u8>,
}

/// Whether `e` is the Windows error `code`.
fn is(e: &io::Error, code: u32) -> bool {
    e.raw_os_error() == Some(code as i32)
}

impl Port {
    fn raw(&self) -> HANDLE {
        self.handle.as_raw_handle()
    }

    /// Run the call that `start` starts with the `OVERLAPPED` it is given, until `deadline`: then it is
    /// cancelled, which is no error. How many bytes went, and how it ended.
    fn overlapped(
        &self,
        deadline: Instant,
        start: impl FnOnce(*mut OVERLAPPED) -> BOOL,
    ) -> (usize, io::Result<()>) {
        // SAFETY: an OVERLAPPED is plain numbers; all zeros is a valid one.
        let mut call: OVERLAPPED = unsafe { zeroed() };
        call.hEvent = self.event.as_raw_handle();
        match checked(start(&mut call)) {
            Err(e) if !is(&e, ERROR_IO_PENDING) => return (0, Err(e)),
            _ => {}
        }
        let left = deadline.saturating_duration_since(Instant::now());
        // The largest number would mean "for ever".
        let ms = u32::try_from(left.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: the event is open as long as `self` is.
        if unsafe { WaitForSingleObject(call.hEvent, ms) } != WAIT_OBJECT_0 {
            // SAFETY: `call` is the call's own OVERLAPPED. One that has ended meanwhile is not found,
            // and nothing is lost by that.
            unsafe { CancelIoEx(self.raw(), &call) };
        }
        let mut went = 0u32;
        // SAFETY: both places are valid during the call, which waits until the call it asks about has
        // ended: from here on nobody writes to `call` or to that call's buffer.
        let ended =
            checked(unsafe { GetOverlappedResult(self.raw(), &call, &mut went, TRUE) });
        let ended = match ended {
            Err(e) if is(&e, ERROR_OPERATION_ABORTED) => Ok(()),
            ended => ended,
        };
        (went as usize, ended)
    }

    /// Read what there is, or comes until `deadline`; how many bytes.
    fn read_more(&mut self, deadline: Instant) -> io::Result<usize> {
        let mut bytes = [0u8; 512];
        let (n, done) = self.overlapped(deadline, |call| {
            // SAFETY: `bytes` is as long as said, and it and `call` are valid until the call has
            // ended, which `overlapped` waits for.
            unsafe {
                ReadFile(
                    self.raw(),
                    bytes.as_mut_ptr(),
                    bytes.len() as u32,
                    ptr::null_mut(),
                    call,
                )
            }
        });
        done?;
        self.unread.extend(&bytes[..n.min(bytes.len())]);
        Ok(n)
    }

    /// What the driver answers to one of its own questions that take nothing.
    fn asked<const N: usize>(&self, question: u32) -> io::Result<([u8; N], usize)> {
        let mut answer = [0u8; N];
        let (n, done) = self.overlapped(Instant::now() + ANSWER, |call| {
            // SAFETY: `answer` is as long as said, and it and `call` are valid until the call has
            // ended, which `overlapped` waits for; nothing is given in (null, 0).
            unsafe {
                DeviceIoControl(
                    self.raw(),
                    question,
                    ptr::null(),
                    0,
                    answer.as_mut_ptr().cast(),
                    N as u32,
                    ptr::null_mut(),
                    call,
                )
            }
        });
        done.map(|()| (answer, n.min(N)))
    }
}

impl SerialPort for Port {
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), SerialError> {
        write_pieces(bytes, deadline, &SystemClock, |piece| {
            let (went, done) = self.overlapped(deadline, |call| {
                // SAFETY: `piece` is as long as said, and it and `call` are valid until the call has
                // ended, which `overlapped` waits for.
                unsafe {
                    WriteFile(
                        self.raw(),
                        piece.as_ptr(),
                        piece.len() as u32,
                        ptr::null_mut(),
                        call,
                    )
                }
            });
            (went, done.map_err(|e| failed(Step::Write, &e)))
        })
    }

    /// A write ends when the printer has taken its bytes.
    fn drain(&mut self, _deadline: Instant) -> Result<(), SerialError> {
        Ok(())
    }

    fn lines(&self) -> Result<Lines, SerialError> {
        Ok(Lines::default())
    }

    fn forget_input(&mut self) -> Result<(), SerialError> {
        for _ in 0..READS {
            // Nothing there, or a printer that sends nothing at all.
            if !matches!(self.read_more(Instant::now() + UNREAD), Ok(n) if n > 0) {
                break;
            }
        }
        self.unread.clear();
        Ok(())
    }

    fn read(&mut self, deadline: Instant) -> Result<Option<u8>, SerialError> {
        while self.unread.is_empty() && Instant::now() < deadline {
            match self.read_more(deadline) {
                Ok(0) => pause(LOOK_EVERY, deadline),
                Ok(_) => {}
                // An answer that cannot be had: a printer that is gone was found so by the write of
                // the question.
                Err(_) => break,
            }
        }
        Ok(self.unread.pop_front())
    }

    fn port_status(&self) -> Result<Option<u8>, SerialError> {
        // The driver's answer may be longer than the class's one byte.
        let ([first, ..], n) = self
            .asked::<4>(IOCTL_USBPRINT_GET_LPT_STATUS)
            .map_err(|e| failed(Step::Write, &e))?;
        Ok((n > 0).then_some(first))
    }

    fn device_id(&self) -> Option<String> {
        let (answer, n) = self.asked::<1024>(IOCTL_USBPRINT_GET_1284_ID).ok()?;
        Some(device_id_of(&answer[..n]))
    }

    /// The driver cannot ask a printer that is gone for its port status. One that is there and cannot
    /// tell may look the same: then it is opened anew for every job, which harms nothing.
    fn still_there(&self) -> Result<(), SerialError> {
        match self.port_status() {
            Err(e) if e.fault != Fault::TimedOut => Err(e),
            _ => Ok(()),
        }
    }
}

/// A list of the Setup API, destroyed when dropped.
struct Devices(HDEVINFO);

impl Drop for Devices {
    fn drop(&mut self) {
        // SAFETY: the list came from a successful SetupDiGetClassDevsW and is destroyed here only.
        unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

fn list() -> io::Result<Vec<UsbDevice>> {
    // SAFETY: the class's number is a constant; no enumerator and no window (null) are needed.
    let devices = unsafe {
        SetupDiGetClassDevsW(
            &GUID_DEVINTERFACE_USBPRINT,
            ptr::null(),
            ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    };
    if devices == INVALID_HANDLE_VALUE as HDEVINFO {
        return Err(io::Error::last_os_error());
    }
    let devices = Devices(devices);
    let mut printers = Vec::new();
    for index in 0.. {
        // SAFETY: plain numbers; all zeros is a valid one.
        let mut interface: SP_DEVICE_INTERFACE_DATA = unsafe { zeroed() };
        interface.cbSize = size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
        // SAFETY: the list is open; `interface` has its size and is valid during the call.
        let next = checked(unsafe {
            SetupDiEnumDeviceInterfaces(
                devices.0,
                ptr::null(),
                &GUID_DEVINTERFACE_USBPRINT,
                index,
                &mut interface,
            )
        });
        match next {
            Ok(()) => printers.extend(devices.printer(&interface)),
            Err(e) if is(&e, ERROR_NO_MORE_ITEMS) => break,
            Err(e) => return Err(e),
        }
    }
    // Of a printer's two interfaces the one with the lower number (`mi_00`) comes first.
    printers.sort_by(|a: &UsbDevice, b| a.path.cmp(&b.path));
    Ok(printers)
}

impl Devices {
    /// The printer of one interface; `None`: it is gone this moment, or it is not a USB device's.
    fn printer(&self, interface: &SP_DEVICE_INTERFACE_DATA) -> Option<UsbDevice> {
        // A SP_DEVICE_INTERFACE_DETAIL_DATA_W with room for a long path: its own size, a u32, and
        // from the next byte on the path.
        let mut detail = [0u32; 512];
        detail[0] = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        // SAFETY: plain numbers; all zeros is a valid one.
        let mut device: SP_DEVINFO_DATA = unsafe { zeroed() };
        device.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
        // SAFETY: the list is open; `interface` came from it; `detail` is aligned for its type and as
        // long as said; `device` has its size; the needed length (null) is not asked for.
        checked(unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                self.0,
                interface,
                detail.as_mut_ptr().cast(),
                size_of_val(&detail) as u32,
                ptr::null_mut(),
                &mut device,
            )
        })
        .ok()?;
        let units = detail[1..].iter();
        let units: Vec<u16> = units
            .flat_map(|two| [*two as u16, (*two >> 16) as u16])
            .collect();
        let path = text(&units);
        let name = windows_name(&path)?;
        let serial = if name.is_a_part {
            parent(device.DevInst).and_then(|p| windows_name(&p)?.serial)
        } else {
            name.serial
        };
        let way = self.property(&device, SPDRP_LOCATION_PATHS);
        let way = way.map(|way| windows_socket(&way));
        Some(UsbDevice {
            vendor_id: name.vendor_id,
            product_id: name.product_id,
            serial,
            port_path: way.or_else(|| self.property(&device, SPDRP_LOCATION_INFORMATION)),
            id: None,
            path: Some(path),
        })
    }

    /// A text Windows keeps about a device; of several, the first.
    fn property(&self, device: &SP_DEVINFO_DATA, which: u32) -> Option<String> {
        let mut value = [0u16; 512];
        // SAFETY: the list is open and `device` came from it; `value` is as long as said; the type and
        // the needed length (null) are not asked for.
        checked(unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                self.0,
                device,
                which,
                ptr::null_mut(),
                value.as_mut_ptr().cast(),
                size_of_val(&value) as u32,
                ptr::null_mut(),
            )
        })
        .ok()?;
        Some(text(&value)).filter(|t| !t.is_empty())
    }
}

/// The instance id of the device that `device` is a part of.
fn parent(device: u32) -> Option<String> {
    let mut whole = 0u32;
    // SAFETY: `whole` is valid during the call.
    if unsafe { CM_Get_Parent(&mut whole, device, 0) } != CR_SUCCESS {
        return None;
    }
    let mut id = [0u16; MAX_DEVICE_ID_LEN as usize + 1];
    // SAFETY: `id` is as long as said and valid during the call.
    let got = unsafe { CM_Get_Device_IDW(whole, id.as_mut_ptr(), id.len() as u32, 0) };
    (got == CR_SUCCESS).then(|| text(&id))
}
