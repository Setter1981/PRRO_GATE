//! Method `usb`: which of the connected USB printers a description means, and what can be said of each
//! of them. Once open, a USB printer goes the way of a serial port ([`crate::serial`]).
//!
//! No driver is installed and no library is used: both systems have a driver of their own for the
//! USB printer class that lets a program write to the printer. The calls are behind [`UsbSystem`]:
//! `usbprint` on Windows, `usblp` on Linux, a fake in the tests.
//!
//! A printer is known by its description alone. The system's name for it (`/dev/usb/lp0`, a path of
//! Windows) is asked anew at every open: it is another one after the printer was plugged in again. And
//! as it may become another printer's between the list and the open, the list is read once more after
//! it.
//!
//! Two descriptions of one printer are two queues, and only one of them can have it open. What this
//! service has open is kept in a table, so that the other one is not told of "another program".

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use print_contract::v2::{self, reason, UsbPrinterInfo};

use crate::device::DeviceError;
use crate::serial::{ask_for_list, Fault, Lines, SerialError, SerialPort, Step};
use crate::spooler::InFlight;

/// A connected device of the USB printer class, as the system tells of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDevice {
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial: Option<String>,
    /// The socket it is in, as the system names it.
    pub port_path: Option<String>,
    /// Its IEEE 1284 device id, when the system tells it without an open.
    pub id: Option<String>,
    /// What it is opened by; `None`: the system's printer driver does not have it.
    pub path: Option<String>,
}

impl UsbDevice {
    /// Its socket in words.
    fn place(&self) -> &str {
        let unknown = "a socket the system does not name";
        self.port_path.as_deref().unwrap_or(unknown)
    }

    /// Whether it is this printer, in this socket, by this path. The device id is no part of it: a
    /// system may come to know it later.
    fn is(&self, other: &UsbDevice) -> bool {
        let known = |d: &UsbDevice| UsbDevice {
            id: None,
            ..d.clone()
        };
        known(self) == known(other)
    }
}

/// The USB printers of the system. Every call may block.
pub trait UsbSystem: Send + Sync + 'static {
    /// The printers connected now, in an order that does not change by itself: of a printer's two
    /// interfaces the first that can be opened is.
    fn list(&self) -> Result<Vec<UsbDevice>, String>;

    /// Open the printer of this [`UsbDevice::path`].
    fn open(&self, path: &str) -> Result<Box<dyn SerialPort>, SerialError>;

    /// Why a connected printer has no [`UsbDevice::path`], as far as the system tells.
    fn not_given(&self) -> String {
        "another driver or program has it".into()
    }
}

/// This build's USB printers.
pub fn system() -> Option<Arc<dyn UsbSystem>> {
    #[cfg(windows)]
    let system: Option<Arc<dyn UsbSystem>> = Some(Arc::new(crate::usbprint::UsbPrint));
    #[cfg(target_os = "linux")]
    let system: Option<Arc<dyn UsbSystem>> = Some(Arc::new(crate::usblp::UsbLp));
    #[cfg(not(any(windows, target_os = "linux")))]
    let system: Option<Arc<dyn UsbSystem>> = None;
    system
}

/// Which printer a request describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial: Option<String>,
    pub port_path: Option<String>,
}

impl From<&v2::Usb> for Wanted {
    fn from(u: &v2::Usb) -> Wanted {
        Wanted {
            vendor_id: u.vendor_id,
            product_id: u.product_id,
            serial: u.serial.clone(),
            port_path: u.port_path.clone(),
        }
    }
}

/// `USB printer 04b8:0202 (serial number J2, socket 1-1.2)`.
impl std::fmt::Display for Wanted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "USB printer {:04x}:{:04x}",
            self.vendor_id, self.product_id
        )?;
        let serial = self.serial.as_ref().map(|s| format!("serial number {s}"));
        let socket = self.port_path.as_ref().map(|p| format!("socket {p}"));
        let more: Vec<String> = serial.into_iter().chain(socket).collect();
        if more.is_empty() {
            Ok(())
        } else {
            write!(f, " ({})", more.join(", "))
        }
    }
}

impl Wanted {
    /// The key of its queue. The two texts are a caller's, with any character in them: they are in
    /// quotes, so that no two descriptions have one key.
    pub fn key(&self) -> String {
        // As they are compared: without regard to capitals.
        let quoted = |mark: char, text: &Option<String>| {
            let text = text.as_ref()?.to_ascii_uppercase();
            Some(format!("{mark}{text:?}"))
        };
        format!(
            "usb:{:04x}:{:04x}{}{}",
            self.vendor_id,
            self.product_id,
            quoted(':', &self.serial).unwrap_or_default(),
            quoted('@', &self.port_path).unwrap_or_default()
        )
    }
}

fn not_open(text: String) -> SerialError {
    SerialError::new(Step::Open, Fault::Failed, text)
}

/// The one of the `connected` printers that is `wanted`. The serial number decides; the socket, when
/// no serial number was given or several printers have the same one.
pub fn choose<'a>(
    wanted: &Wanted,
    connected: &'a [UsbDevice],
) -> Result<&'a UsbDevice, SerialError> {
    let same = |given: &Option<String>, has: &Option<String>| {
        let has = has.as_deref().unwrap_or_default();
        given.as_ref().is_none_or(|g| g.eq_ignore_ascii_case(has))
    };
    let of_the_model = connected
        .iter()
        .filter(|d| (d.vendor_id, d.product_id) == (wanted.vendor_id, wanted.product_id));
    let of_the_model: Vec<&UsbDevice> = of_the_model.collect();
    let mut found = of_the_model.clone();
    found.retain(|d| same(&wanted.serial, &d.serial));
    if wanted.serial.is_none() || found.len() > 1 {
        found.retain(|d| same(&wanted.port_path, &d.port_path));
    }
    match (&found[..], &of_the_model[..]) {
        ([one], _) => Ok(*one),
        ([], []) => Err(not_open(
            "no such printer is connected (or the system has it under another driver than its own \
             one for USB printers)"
                .into(),
        )),
        ([], others) => {
            let others: Vec<String> = others
                .iter()
                .map(|d| match &d.serial {
                    Some(s) => format!("{} with serial number {s}", d.place()),
                    None => format!("{} without a serial number", d.place()),
                })
                .collect();
            Err(not_open(format!(
                "it is not connected; printers of this model are in {}",
                others.join(", ")
            )))
        }
        (several, _) => {
            let places: Vec<&str> = several.iter().map(|d| d.place()).collect();
            Err(not_open(format!(
                "{} connected printers fit this description: in {}; say which one by its serial or \
                 port_path",
                several.len(),
                places.join(", ")
            ))
            .called(reason::USB_AMBIGUOUS))
        }
    }
}

/// The printers connected now, each once: one with two interfaces for a printer is one printer.
fn connected(system: &dyn UsbSystem) -> Result<Vec<UsbDevice>, String> {
    let mut printers: Vec<UsbDevice> = Vec::new();
    for device in system.list()? {
        let its = |d: &UsbDevice| {
            let place = |d: &UsbDevice| (d.vendor_id, d.product_id, d.port_path.clone());
            d.port_path.is_some() && place(d) == place(&device)
        };
        match printers.iter_mut().find(|d| its(d)) {
            // The one that can be opened.
            Some(known) if known.path.is_none() => *known = device,
            Some(_) => {}
            None => printers.push(device),
        }
    }
    Ok(printers)
}

fn open_device(
    system: &dyn UsbSystem,
    device: &UsbDevice,
) -> Result<Box<dyn SerialPort>, SerialError> {
    let Some(path) = &device.path else {
        let text = format!(
            "it is connected, but the system has not given it to its driver for USB printers ({})",
            system.not_given()
        );
        return Err(not_open(text).called(reason::USB_INTERFACE_TAKEN));
    };
    system.open(path).map_err(|e| match e.fault {
        Fault::Busy => e,
        Fault::TimedOut | Fault::Failed => e.called(reason::USB_OPEN_FAILED),
    })
}

/// Find the printer and open it.
pub fn open(
    system: &Arc<dyn UsbSystem>,
    wanted: &Wanted,
) -> Result<Box<dyn SerialPort>, SerialError> {
    let no_list = |e: String| {
        let text = format!("the system did not give its list of USB printers: {e}");
        not_open(text).called(reason::USB_OPEN_FAILED)
    };
    let connected = connected(&**system).map_err(no_list)?;
    let device = choose(wanted, &connected)?;
    let port = open_device(&**system, device).map_err(|e| {
        let sibling = (e.fault == Fault::Busy).then(|| open_as(system, device, wanted));
        match sibling.flatten() {
            Some(other) => SerialError {
                text: format!(
                    "the printer is described in two ways: this service has it open as {other} \
                     ({}); describe it in one way everywhere",
                    e.text
                ),
                ..e.called(reason::USB_DESCRIBED_TWICE)
            },
            None => e,
        }
    })?;
    // The path was of the printer that was chosen. Is it the one that was opened? As long as that is
    // open, no other printer is given the path.
    let now = system.list().map_err(no_list)?;
    if !now.iter().any(|d| d.is(device)) {
        let text =
            "the printer changed while it was opened: it was pulled out, or another one took \
                    its place; nothing was sent";
        return Err(not_open(text.into()).called(reason::USB_OPEN_FAILED));
    }
    Ok(Box::new(Open::new(port, system, device, wanted)))
}

/// An open port of the system's, shared with the table of what is open.
type Shared = Mutex<Box<dyn SerialPort>>;

/// A printer this service has open.
struct Entry {
    /// The system it is of ([`address`]).
    system: usize,
    device: UsbDevice,
    /// The description it was opened by.
    by: Wanted,
    port: Weak<Shared>,
}

/// What this service has open. Those that were closed go at the next open.
static OPEN: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

/// Nothing is left half done under these locks by a call that panicked.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One system, whichever of its handles is given. (Tests have several.)
fn address(system: &Arc<dyn UsbSystem>) -> usize {
    Arc::as_ptr(system).cast::<()>() as usize
}

/// The other description by which this service has `device` open now.
fn open_as(system: &Arc<dyn UsbSystem>, device: &UsbDevice, wanted: &Wanted) -> Option<Wanted> {
    let of = address(system);
    let others: Vec<(Wanted, Arc<Shared>)> = lock(&OPEN)
        .iter()
        .filter(|o| o.system == of && o.device.is(device) && o.by.key() != wanted.key())
        .filter_map(|o| Some((o.by.clone(), o.port.upgrade()?)))
        .collect();
    // A kept one that was pulled out and put back holds nothing any more; one in use does.
    let holds = |port: &Shared| port.try_lock().map_or(true, |p| p.still_there().is_ok());
    let held = others.into_iter().find(|(_, port)| holds(port));
    held.map(|(by, _)| by)
}

/// A printer that was found and opened.
struct Open {
    port: Arc<Shared>,
    system: Arc<dyn UsbSystem>,
    device: UsbDevice,
}

impl Open {
    fn new(
        port: Box<dyn SerialPort>,
        system: &Arc<dyn UsbSystem>,
        device: &UsbDevice,
        by: &Wanted,
    ) -> Open {
        let port = Arc::new(Mutex::new(port));
        let mut open = lock(&OPEN);
        open.retain(|o| o.port.strong_count() > 0);
        open.push(Entry {
            system: address(system),
            device: device.clone(),
            by: by.clone(),
            port: Arc::downgrade(&port),
        });
        Open {
            port,
            system: system.clone(),
            device: device.clone(),
        }
    }
}

impl SerialPort for Open {
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), SerialError> {
        let written = lock(&self.port).write(bytes, deadline);
        written.or_else(|e| {
            if e.fault == Fault::TimedOut && e.taken == 0 {
                // Some systems say this of a printer that is gone, too.
                self.still_there()?;
            }
            Err(e)
        })
    }

    fn drain(&mut self, deadline: Instant) -> Result<(), SerialError> {
        lock(&self.port).drain(deadline)
    }

    fn lines(&self) -> Result<Lines, SerialError> {
        lock(&self.port).lines()
    }

    fn forget_input(&mut self) -> Result<(), SerialError> {
        lock(&self.port).forget_input()
    }

    fn read(&mut self, deadline: Instant) -> Result<Option<u8>, SerialError> {
        lock(&self.port).read(deadline)
    }

    fn port_status(&self) -> Result<Option<u8>, SerialError> {
        lock(&self.port).port_status()
    }

    fn device_id(&self) -> Option<String> {
        lock(&self.port).device_id()
    }

    /// The system's list does not have the printer as it was opened any more: it was pulled out, or
    /// moved. The open port itself is asked too: put back into its socket, the printer may look the
    /// same in the list.
    fn still_there(&self) -> Result<(), SerialError> {
        let now = self.system.list();
        if now.is_ok_and(|now| !now.iter().any(|d| d.is(&self.device))) {
            let text = "the printer was pulled out, or is in another socket now";
            return Err(SerialError::new(Step::Before, Fault::Failed, text));
        }
        lock(&self.port).still_there()
    }
}

/// Who made a printer and what it is, by its IEEE 1284 device id: `MFG:EPSON;MDL:TM-T20;CLS:PRINTER;`.
pub fn made_by(id: &str) -> (Option<String>, Option<String>) {
    let of = |names: [&str; 2]| {
        let named = id.split(';').filter_map(|field| {
            let (name, value) = field.split_once(':')?;
            let is = |n: &str| name.trim().eq_ignore_ascii_case(n);
            names.into_iter().any(is).then_some(value)
        });
        let clean = |v: &str| v.replace(char::is_control, "").trim().to_string();
        named.map(clean).find(|v| !v.is_empty())
    };
    (of(["MFG", "MANUFACTURER"]), of(["MDL", "MODEL"]))
}

/// What the contract says of a connected printer. It is opened for this, and closed.
fn info(system: &dyn UsbSystem, device: UsbDevice) -> UsbPrinterInfo {
    let opened = open_device(system, &device);
    let id = device.id.clone().or_else(|| match &opened {
        Ok(port) => port.device_id(),
        Err(_) => None,
    });
    let (manufacturer, model) = made_by(&id.unwrap_or_default());
    UsbPrinterInfo {
        vendor_id: device.vendor_id,
        product_id: device.product_id,
        serial: device.serial,
        port_path: device.port_path,
        manufacturer,
        model,
        can_open: opened.is_ok(),
        why_not: opened.err().map(|e| match e.fault {
            Fault::Busy => format!(
                "a program has it open now, this service itself perhaps ({})",
                e.text
            ),
            Fault::TimedOut | Fault::Failed => e.text,
        }),
    }
}

/// The printers connected now, within `wait`.
pub async fn printers(
    system: &Arc<dyn UsbSystem>,
    reads: &Arc<InFlight>,
    wait: Duration,
) -> Result<Vec<UsbPrinterInfo>, DeviceError> {
    let s = system.clone();
    ask_for_list("list of USB printers", reads, wait, move || {
        let list = connected(&*s)?;
        Ok(list.into_iter().map(|d| info(&*s, d)).collect())
    })
    .await
}

/// What a name that Windows gives a USB device says of it. Used by `usbprint`; here, so that it is
/// tested on every platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsName {
    pub vendor_id: u16,
    pub product_id: u16,
    /// `None` when Windows made the last part of the name up itself: then it has a `&`.
    pub serial: Option<String>,
    /// It is one of the parts of a device that is more than a printer: the serial number is in the
    /// name of the whole device, its parent.
    pub is_a_part: bool,
}

/// Read a device interface's path, `\\?\usb#vid_04b8&pid_0202#J2#{28d78fad-…}`, or a device's
/// instance id, `USB\VID_04B8&PID_0202\J2`. `None`: it is no USB device's.
pub fn windows_name(name: &str) -> Option<WindowsName> {
    let mut parts = name.split(['#', '\\']);
    let ids = parts.find(|p| p.to_ascii_lowercase().starts_with("vid_"))?;
    let ids = ids.to_ascii_lowercase();
    let number = |key: &str| {
        let digits = ids.split('&').find_map(|p| p.strip_prefix(key))?;
        u16::from_str_radix(digits, 16).ok()
    };
    let is_a_part = ids.split('&').any(|p| p.starts_with("mi_"));
    let serial = parts
        .next()
        .filter(|s| !is_a_part && !s.is_empty() && !s.contains('&'));
    Some(WindowsName {
        vendor_id: number("vid_")?,
        product_id: number("pid_")?,
        serial: serial.map(String::from),
        is_a_part,
    })
}

/// The device id in what the USB printer class answers to `GET_DEVICE_ID`: its length comes first, two
/// bytes; some printers leave it out.
pub fn device_id_of(answer: &[u8]) -> String {
    let id = match answer {
        // No device id is so long that its length begins with a printed character.
        [high, _, id @ ..] if *high < b' ' => id,
        id => id,
    };
    String::from_utf8_lossy(id).into_owned()
}

/// The socket of a device by the way to it that Windows tells, `PCIROOT(0)#PCI(1400)#USBROOT(0)#USB(1)`:
/// without the part of the device, `#USBMI(0)`, at its end.
pub fn windows_socket(way: &str) -> String {
    let way = way.split("#USBMI(").next().unwrap_or(way);
    way.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(serial: Option<&str>, port_path: &str) -> UsbDevice {
        UsbDevice {
            vendor_id: 0x04B8,
            product_id: 0x0202,
            serial: serial.map(String::from),
            port_path: Some(port_path.into()),
            id: None,
            path: Some(format!("path of {port_path}")),
        }
    }

    fn wanted(serial: Option<&str>, port_path: Option<&str>) -> Wanted {
        Wanted {
            vendor_id: 0x04B8,
            product_id: 0x0202,
            serial: serial.map(String::from),
            port_path: port_path.map(String::from),
        }
    }

    #[test]
    fn a_printer_is_found_by_its_serial_number_then_by_its_socket() {
        let other = UsbDevice {
            product_id: 0x0203,
            ..device(Some("J1"), "1-9")
        };
        let all = [
            other,
            device(Some("J1"), "1-1"),
            device(Some("J2"), "1-2"),
            device(Some("0000"), "1-3"),
            device(Some("0000"), "1-4"),
            device(None, "1-5"),
        ];
        let found = |serial, port| {
            let one = choose(&wanted(serial, port), &all);
            one.map(|d| d.place()).map_err(|e| (e.reason, e.text))
        };
        assert_eq!(found(Some("J1"), None), Ok("1-1"));
        assert_eq!(found(Some("j2"), None), Ok("1-2"));
        assert_eq!(found(None, Some("1-5")), Ok("1-5"));
        assert_eq!(found(None, Some("1-1")), Ok("1-1"));
        // It was put into another socket.
        assert_eq!(found(Some("J1"), Some("1-7")), Ok("1-1"));
        assert_eq!(found(Some("0000"), Some("1-4")), Ok("1-4"));

        let (reason, text) = found(Some("0000"), None).unwrap_err();
        assert_eq!(reason, Some(reason::USB_AMBIGUOUS));
        assert!(text.contains("2 connected printers"), "{text}");
        assert!(text.contains("in 1-3, 1-4;"), "{text}");
        let (reason, text) = found(None, None).unwrap_err();
        assert_eq!(reason, Some(reason::USB_AMBIGUOUS));
        assert!(text.contains("in 1-1, 1-2, 1-3, 1-4, 1-5;"), "{text}");

        for (serial, port) in [
            (Some("J3"), None),
            (None, Some("1-9")),
            (Some("0000"), Some("1-5")),
        ] {
            let (reason, text) = found(serial, port).unwrap_err();
            assert_eq!(reason, None, "{text}");
            assert!(text.contains("1-1 with serial number J1"), "{text}");
            assert!(text.contains("1-5 without a serial number"), "{text}");
        }
        let one = choose(&wanted(None, None), &all[..2]);
        assert_eq!(one.unwrap().place(), "1-1");
        let e = choose(&wanted(None, None), &all[..1]).unwrap_err();
        assert!(e.text.contains("no such printer is connected"), "{e:?}");
    }

    /// The list a system gives, nothing of which can be opened.
    struct Listed(Vec<UsbDevice>);

    impl UsbSystem for Listed {
        fn list(&self) -> Result<Vec<UsbDevice>, String> {
            Ok(self.0.clone())
        }

        fn open(&self, path: &str) -> Result<Box<dyn SerialPort>, SerialError> {
            Err(not_open(path.to_string()))
        }
    }

    #[test]
    fn a_printer_with_two_interfaces_is_one_printer() {
        let closed = UsbDevice {
            path: None,
            ..device(None, "1-1")
        };
        let system = Listed(vec![closed, device(None, "1-1"), device(None, "1-2")]);
        let paths: Vec<_> = connected(&system)
            .unwrap()
            .into_iter()
            .map(|d| d.path.unwrap())
            .collect();
        assert_eq!(paths, ["path of 1-1", "path of 1-2"]);
        // Without their sockets nobody can tell, and none is left out.
        let nowhere = UsbDevice {
            port_path: None,
            ..device(None, "")
        };
        let system = Listed(vec![nowhere.clone(), nowhere]);
        assert_eq!(connected(&system).unwrap().len(), 2);
    }

    #[test]
    fn the_device_id_names_the_maker_and_the_model() {
        let some = |s: &str| Some(s.to_string());
        for (id, maker, model) in [
            (
                "MFG:EPSON;CMD:ESC/POS;MDL:TM-T20;CLS:PRINTER;",
                some("EPSON"),
                some("TM-T20"),
            ),
            (
                "manufacturer: ACME \u{0};model:58:B",
                some("ACME"),
                some("58:B"),
            ),
            ("MFG:;MDL:POS58", None, some("POS58")),
            ("CLS:PRINTER", None, None),
            ("", None, None),
        ] {
            assert_eq!(made_by(id), (maker, model), "{id:?}");
        }
        for answer in [&b"\x00\x0EMFG:X;MDL:58"[..], b"MFG:X;MDL:58"] {
            assert_eq!(device_id_of(answer), "MFG:X;MDL:58");
        }
        assert_eq!(device_id_of(b""), "");
    }

    #[test]
    fn windows_names_are_read() {
        let name = |serial: Option<&str>, is_a_part| {
            Some(WindowsName {
                vendor_id: 0x04B8,
                product_id: 0x0202,
                serial: serial.map(String::from),
                is_a_part,
            })
        };
        const GUID: &str = "{28d78fad-5a12-11d1-ae5b-0000f803a8c2}";
        for (given, want) in [
            (
                format!(r"\\?\usb#vid_04b8&pid_0202#J2#{GUID}"),
                name(Some("J2"), false),
            ),
            (r"USB\VID_04B8&PID_0202\J2".into(), name(Some("J2"), false)),
            // Made up by Windows, for a device that has none.
            (
                format!(r"\\?\usb#vid_04b8&pid_0202#6&2a6c&0&3#{GUID}"),
                name(None, false),
            ),
            (
                format!(r"\\?\usb#vid_04b8&pid_0202&mi_01#7&1b&0&0001#{GUID}"),
                name(None, true),
            ),
            (r"PCI\VEN_8086&DEV_A12F".into(), None),
            (r"USB\VID_04B8\J2".into(), None),
            (r"USB\ROOT_HUB30\4&1".into(), None),
        ] {
            assert_eq!(windows_name(&given), want, "{given}");
        }
        let way = "PCIROOT(0)#PCI(1400)#USBROOT(0)#USB(1)#USB(2)";
        assert_eq!(windows_socket(way), way);
        assert_eq!(windows_socket(&format!("{way}#USBMI(1)")), way);
    }

    #[test]
    fn two_printers_have_two_keys() {
        let key = |serial, port| wanted(serial, port).key();
        for (one, other) in [
            (key(Some("J2@1-1.2"), None), key(Some("J2"), Some("1-1.2"))),
            (key(Some("J2\"@\"1-1"), None), key(Some("J2"), Some("1-1"))),
            (key(Some("1-1"), None), key(None, Some("1-1"))),
        ] {
            assert_ne!(one, other);
        }
    }

    #[test]
    fn a_printers_key_and_name_have_what_was_given() {
        for (serial, port, key, name) in [
            (None, None, "usb:04b8:0202", "USB printer 04b8:0202"),
            (
                Some("j2"),
                None,
                r#"usb:04b8:0202:"J2""#,
                "USB printer 04b8:0202 (serial number j2)",
            ),
            (
                None,
                Some("1-1.2"),
                r#"usb:04b8:0202@"1-1.2""#,
                "USB printer 04b8:0202 (socket 1-1.2)",
            ),
            (
                Some("J2"),
                Some("1-1.2"),
                r#"usb:04b8:0202:"J2"@"1-1.2""#,
                "USB printer 04b8:0202 (serial number J2, socket 1-1.2)",
            ),
        ] {
            let wanted = wanted(serial, port);
            assert_eq!(wanted.key(), key);
            assert_eq!(wanted.to_string(), name);
        }
    }
}
