//! USB printers on Linux: the kernel's own driver for them, `usblp`, behind the safe [`UsbSystem`]
//! and [`SerialPort`] traits. Compiled on Linux only; one call of it is `unsafe`.
//!
//! * Which printers there are, `/sys/bus/usb/devices` says. Every interface of a device is a folder
//!   there, `1-1.2:1.0`: the device's folder, `1-1.2`, with the interface after it. The files read:
//!   - of the interface `bInterfaceClass`, `bInterfaceSubClass`, `bInterfaceProtocol`: `07`, `01` and
//!     `01` to `03` for a printer that takes bytes (`04` is a printer that speaks IPP over USB);
//!   - of the interface `usbmisc/lp0`: the name of its device file in `/dev/usb`. It is there only
//!     when `usblp` has the printer: another program (CUPS, `ipp-usb`) may have taken it. What
//!     `usblp` has is a printer whatever its class says: the driver knows some by their numbers;
//!   - of the interface `ieee1284_id`, which `usblp` reads from the printer;
//!   - of the device `idVendor`, `idProduct`, `serial`.
//! * The name of the device's folder, the way of sockets from the computer to the printer, is its
//!   `port_path`: it stays the same as long as the printer is in the same socket. The interfaces of
//!   one device are listed by their names, so the lower number comes first.
//! * One program at a time has the device file open; the next one is answered `EBUSY`.
//! * It is opened without waiting (`O_NONBLOCK`): a write gives one piece to the printer, `poll` waits
//!   until it has taken it. A close throws away the piece that it has not.
//! * A piece that `usblp` took may still fail on its way to the printer: the driver says so at the
//!   next write, and after the last piece there is none. So a job whose LAST piece is lost like that
//!   is `printed` all the same.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::serial::{write_whole, Fault, Lines, SerialError, SerialPort, Step};
use crate::unixserial::{failed, next_byte, wait_for};
use crate::usb::{UsbDevice, UsbSystem};

/// `LPGETSTATUS` of the kernel's `lp.h`: the printer's port status, into an `int`.
const GET_STATUS: u32 = 0x060B;

/// The most reads of what nobody has read ([`SerialPort::forget_input`]): a printer that says
/// something without end is not listened to for ever.
const READS: usize = 64;

/// How long an open printer is waited for that is asked whether it is there: one that is not says so
/// at once.
const MOMENT: Duration = Duration::from_millis(1);

/// The USB printers of this system.
pub(crate) struct UsbLp;

/// The folder the kernel has for its driver while it is there.
const DRIVER: &str = "/sys/bus/usb/drivers/usblp";

impl UsbSystem for UsbLp {
    fn list(&self) -> Result<Vec<UsbDevice>, String> {
        let devices = Path::new("/sys/bus/usb/devices");
        list(devices, Path::new("/dev/usb")).map_err(|e| format!("{}: {e}", devices.display()))
    }

    fn open(&self, path: &str) -> Result<Box<dyn SerialPort>, SerialError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| not_opened(path, &e))?;
        Ok(Box::new(Port(file)))
    }

    fn not_given(&self) -> String {
        not_given(Path::new(DRIVER))
    }
}

/// `driver`: [`DRIVER`].
fn not_given(driver: &Path) -> String {
    if driver.exists() {
        "another driver or program has it".into()
    } else {
        "the kernel's module usblp is not loaded: `modprobe usblp` loads it".into()
    }
}

fn not_opened(path: &str, e: &io::Error) -> SerialError {
    let mut error = failed(Step::Open, e);
    if e.kind() == ErrorKind::PermissionDenied {
        error.text += &format!(
            "; the account of the service must be in the group that {path} belongs to, usually `lp`"
        );
    }
    error
}

struct Port(File);

impl SerialPort for Port {
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), SerialError> {
        write_whole(
            bytes,
            deadline,
            &self.0,
            |e| failed(Step::Write, e),
            || wait_for(self.0.as_raw_fd(), libc::POLLOUT, deadline),
        )
    }

    fn drain(&mut self, deadline: Instant) -> Result<(), SerialError> {
        let taken = wait_for(self.0.as_raw_fd(), libc::POLLOUT, deadline);
        taken.map_err(|e| SerialError {
            step: Step::Drain,
            ..e
        })
    }

    fn lines(&self) -> Result<Lines, SerialError> {
        Ok(Lines::default())
    }

    fn forget_input(&mut self) -> Result<(), SerialError> {
        let mut unread = [0; 512];
        for _ in 0..READS {
            // Nothing there, or a printer that sends nothing at all.
            if !matches!((&self.0).read(&mut unread), Ok(n) if n > 0) {
                break;
            }
        }
        Ok(())
    }

    fn read(&mut self, deadline: Instant) -> Result<Option<u8>, SerialError> {
        // An error is an answer that cannot be had: a printer that is gone was found so by the write
        // of the question.
        Ok(next_byte(&self.0, deadline).unwrap_or(None))
    }

    fn port_status(&self) -> Result<Option<u8>, SerialError> {
        let mut status: libc::c_int = 0;
        // SAFETY: the request writes one `int` at the given place, which is valid during the call; the
        // descriptor is the open device's.
        let done = unsafe {
            libc::ioctl(
                self.0.as_raw_fd(),
                GET_STATUS as _,
                &mut status as *mut libc::c_int,
            )
        };
        if done == -1 {
            return Err(failed(Step::Write, &io::Error::last_os_error()));
        }
        // The class has one byte of it.
        Ok(Some(status.to_le_bytes()[0]))
    }

    /// `poll` says at once that a printer is gone. (Older kernels do not: then the list tells it, and
    /// the first write, which fails.)
    fn still_there(&self) -> Result<(), SerialError> {
        let there = wait_for(self.0.as_raw_fd(), libc::POLLOUT, Instant::now() + MOMENT);
        match there {
            Err(e) if e.fault == Fault::TimedOut => Ok(()),
            there => there,
        }
    }
}

/// The printers under `devices`, their device files in `dev`.
fn list(devices: &Path, dev: &Path) -> io::Result<Vec<UsbDevice>> {
    let folder = match std::fs::read_dir(devices) {
        // A computer, or a container, without USB.
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        folder => folder?,
    };
    let names = folder.map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()));
    let mut names = names.collect::<io::Result<Vec<String>>>()?;
    // The folder has them in no order.
    names.sort_unstable();
    let mut printers = Vec::new();
    for name in names {
        let Some((socket, _)) = name.split_once(':') else {
            continue;
        };
        let (interface, device) = (devices.join(&name), devices.join(socket));
        let is = |file: &str, one_of: &[&str]| {
            text(&interface.join(file)).is_some_and(|t| one_of.contains(&&*t))
        };
        let lp = device_file(&interface);
        let is_printer = lp.is_some()
            || is("bInterfaceClass", &["07"])
                && is("bInterfaceSubClass", &["01"])
                && is("bInterfaceProtocol", &["01", "02", "03"]);
        let id = |file: &str| u16::from_str_radix(&text(&device.join(file))?, 16).ok();
        // One that was pulled out this moment has no files any more.
        let ids = id("idVendor").zip(id("idProduct"));
        if let Some((vendor_id, product_id)) = ids.filter(|_| is_printer) {
            printers.push(UsbDevice {
                vendor_id,
                product_id,
                serial: text(&device.join("serial")),
                port_path: Some(socket.to_string()),
                id: text(&interface.join("ieee1284_id")),
                path: lp.map(|lp| dev.join(lp).display().to_string()),
            });
        }
    }
    printers.sort_by(|a, b| a.port_path.cmp(&b.port_path));
    Ok(printers)
}

/// The name `usblp` gave the printer of this interface.
fn device_file(interface: &Path) -> Option<String> {
    let names = std::fs::read_dir(interface.join("usbmisc")).ok()?.flatten();
    let mut names = names.map(|e| e.file_name().to_string_lossy().into_owned());
    names.find(|name| name.starts_with("lp"))
}

/// What a file of `/sys` says; `None`: it is not there, or says nothing.
fn text(file: &Path) -> Option<String> {
    let bytes = std::fs::read(file).ok()?;
    let text = String::from_utf8_lossy(&bytes).trim().to_string();
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
#[path = "usblp_tests.rs"]
mod without_a_printer;

#[cfg(test)]
mod tests {
    use super::*;

    /// `name`: the interface's folder; its class, subclass and protocol after it.
    pub(super) fn plug(devices: &Path, name: &str, class: &str, ids: [&str; 3], lp: Option<&str>) {
        let (socket, _) = name.split_once(':').unwrap();
        let (interface, device) = (devices.join(name), devices.join(socket));
        std::fs::create_dir_all(&interface).unwrap();
        std::fs::create_dir_all(&device).unwrap();
        let files = [
            "bInterfaceClass",
            "bInterfaceSubClass",
            "bInterfaceProtocol",
        ];
        for (file, value) in files.into_iter().zip(class.split(' ')) {
            std::fs::write(interface.join(file), format!("{value}\n")).unwrap();
        }
        for (file, value) in ["idVendor", "idProduct", "serial"].into_iter().zip(ids) {
            if !value.is_empty() {
                std::fs::write(device.join(file), format!("{value}\n")).unwrap();
            }
        }
        if let Some(lp) = lp {
            std::fs::create_dir_all(interface.join("usbmisc").join(lp)).unwrap();
            std::fs::write(interface.join("ieee1284_id"), "MFG:X;MDL:58;\n").unwrap();
        }
    }

    #[test]
    fn the_list_has_the_printers_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let devices = dir.path();
        let dev = Path::new("/dev/usb");
        assert_eq!(list(&devices.join("none"), dev).unwrap(), []);
        assert_eq!(list(devices, dev).unwrap(), []);

        plug(
            devices,
            "2-1:1.0",
            "07 01 02",
            ["04b8", "0202", "J2"],
            Some("lp3"),
        );
        // No serial number, and somebody else has it.
        plug(devices, "1-1.2:1.0", "07 01 01", ["0416", "5011", ""], None);
        // A printer that speaks IPP; a keyboard; a device whose files are gone.
        plug(devices, "1-3:1.1", "07 01 04", ["04b8", "0e28", "A"], None);
        plug(devices, "1-4:1.0", "03 01 01", ["04b8", "0001", "B"], None);
        plug(devices, "1-5:1.0", "07 01 02", ["", "", ""], None);
        let want = [
            UsbDevice {
                vendor_id: 0x0416,
                product_id: 0x5011,
                serial: None,
                port_path: Some("1-1.2".into()),
                id: None,
                path: None,
            },
            UsbDevice {
                vendor_id: 0x04B8,
                product_id: 0x0202,
                serial: Some("J2".into()),
                port_path: Some("2-1".into()),
                id: Some("MFG:X;MDL:58;".into()),
                path: Some("/dev/usb/lp3".into()),
            },
        ];
        assert_eq!(list(devices, dev).unwrap(), want);
    }
}
