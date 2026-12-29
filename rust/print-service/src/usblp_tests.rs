//! What `usblp` does that a file does not, driven without a printer: a named pipe of one page stands
//! in for `/dev/usb/lp0`, a folder for `/sys`.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use print_contract::{reason, v2};

use super::tests::plug;
use super::{list, not_given, not_opened, Port, UsbLp};
use crate::device::{Device, Handover};
use crate::serial::{Fault, Line, SerialError, SerialPort, SerialPrinter};
use crate::usb::{UsbDevice, UsbSystem, Wanted};

const DEV: &str = "/dev/usb";

/// Like `usblp`, the pipe takes a piece at once, and `poll` says that there is room again only when
/// somebody has read it. What is given back holds its other end.
fn pipe(at: &Path) -> File {
    let name = std::ffi::CString::new(at.to_str().unwrap()).unwrap();
    // SAFETY: the name has its NUL and outlives the call.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let held = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(at)
        .unwrap();
    // SAFETY: the request takes one number; the descriptor is open.
    assert!(unsafe { libc::fcntl(held.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) } > 0);
    held
}

/// The one printer, whose device file is the pipe. It is opened by the code of the build.
struct OnePipe(String);

impl UsbSystem for OnePipe {
    fn list(&self) -> Result<Vec<UsbDevice>, String> {
        Ok(vec![UsbDevice {
            vendor_id: 1,
            product_id: 2,
            serial: None,
            port_path: Some("1-1".into()),
            id: None,
            path: Some(self.0.clone()),
        }])
    }

    fn open(&self, path: &str) -> Result<Box<dyn SerialPort>, SerialError> {
        UsbLp.open(path)
    }
}

#[tokio::test]
async fn a_job_the_printer_never_took_is_not_printed() {
    let dir = tempfile::tempdir().unwrap();
    let lp0 = dir.path().join("lp0");
    let held = pipe(&lp0);
    let usb = serde_json::json!({"vendor_id": 1, "product_id": 2});
    let usb: v2::Usb = serde_json::from_value(usb).unwrap();
    let system = Arc::new(OnePipe(lp0.display().to_string()));
    let time = Duration::from_millis(300);
    let printer = SerialPrinter::usb(Wanted::from(&usb), system, time);
    let line = Line::from(&usb);
    let begun = Instant::now();
    let done = printer.print_on("1", b"a receipt", &line).await;
    assert_eq!(done.map_err(|e| e.code), Err(reason::DEVICE_TIMEOUT));
    assert!(begun.elapsed() >= time, "{:?}", begun.elapsed());

    // One that takes its bytes late, and in time, has the job.
    let taker = std::thread::spawn(move || {
        use std::io::Read;
        let mut got = [0; 4096];
        // What is left of the job before.
        let _ = (&held).read(&mut got);
        std::thread::sleep(Duration::from_millis(500));
        let n = (&held).read(&mut got).unwrap();
        (held, got[..n].to_vec())
    });
    let system = Arc::new(OnePipe(lp0.display().to_string()));
    let printer = SerialPrinter::usb(Wanted::from(&usb), system, Duration::from_secs(20));
    std::thread::sleep(Duration::from_millis(100));
    let done = printer.print_on("2", b"another", &line).await;
    assert_eq!(done.map_err(|e| e.code), Ok(Handover::Taken));
    assert_eq!(taker.join().unwrap().1, b"another");
}

#[test]
fn nothing_is_written_after_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let lp0 = dir.path().join("lp0");
    let _held = pipe(&lp0);
    let mut port = UsbLp.open(lp0.to_str().unwrap()).unwrap();
    let e = port.write(b"a receipt", Instant::now()).unwrap_err();
    assert_eq!((e.fault, e.taken), (Fault::TimedOut, 0));
    port.write(b"a receipt", Instant::now() + Duration::from_secs(20))
        .unwrap();
}

#[test]
fn what_a_person_can_do_is_said() {
    let denied = std::io::Error::from_raw_os_error(libc::EACCES);
    let e = not_opened("/dev/usb/lp0", &denied);
    assert!(
        e.text
            .contains("the group that /dev/usb/lp0 belongs to, usually `lp`"),
        "{e:?}"
    );
    let e = not_opened(
        "/dev/usb/lp0",
        &std::io::Error::from_raw_os_error(libc::ENOENT),
    );
    assert!(!e.text.contains("group"), "{e:?}");

    let dir = tempfile::tempdir().unwrap();
    assert!(not_given(dir.path()).contains("another driver"));
    assert!(not_given(&dir.path().join("usblp")).contains("`modprobe usblp`"));
}

/// A printer that is gone is found so before anything is written to it: the pipe has lost its reader.
#[test]
fn a_printer_that_is_gone_is_said_to_be() {
    let dir = tempfile::tempdir().unwrap();
    let lp0 = dir.path().join("lp0");
    let held = pipe(&lp0);
    let gone = Port(OpenOptions::new().write(true).open(&lp0).unwrap());
    assert_eq!(gone.still_there(), Ok(()));
    // One that is only busy is there.
    let mut full = Port(gone.0.try_clone().unwrap());
    full.write(&[b'x'; 4096], Instant::now() + Duration::from_secs(20))
        .unwrap();
    assert_eq!(gone.still_there(), Ok(()));
    drop(held);
    assert_eq!(gone.still_there().unwrap_err().fault, Fault::Failed);
}

/// The driver itself names 04b8:0202, a receipt printer whose interface says the maker's own class.
#[test]
fn a_printer_that_usblp_has_is_listed_whatever_its_class() {
    let dir = tempfile::tempdir().unwrap();
    let ids = ["04b8", "0202", "J2"];
    plug(dir.path(), "1-1:1.0", "ff 00 02", ids, Some("lp0"));
    // Of a printer only when `usblp` has it.
    plug(dir.path(), "1-2:1.0", "ff 00 02", ids, None);
    let all = list(dir.path(), Path::new(DEV)).unwrap();
    let paths: Vec<_> = all.iter().map(|d| d.path.as_deref()).collect();
    assert_eq!(paths, [Some("/dev/usb/lp0")]);
}

/// Which of a printer's two interfaces is opened does not go by the order the folder happens to have.
#[test]
fn the_first_of_two_interfaces_comes_first() {
    let dir = tempfile::tempdir().unwrap();
    for socket in 1..=8 {
        let mut interfaces = [0, 1];
        if socket % 2 == 0 {
            interfaces.reverse();
        }
        for n in interfaces {
            let (name, lp) = (format!("1-{socket}:1.{n}"), format!("lp{socket}{n}"));
            plug(
                dir.path(),
                &name,
                "07 01 02",
                ["04b8", "0202", ""],
                Some(&lp),
            );
        }
    }
    let all = list(dir.path(), Path::new(DEV)).unwrap();
    let paths: Vec<_> = all.into_iter().map(|d| d.path.unwrap()).collect();
    let sockets = 1..=8;
    let want: Vec<_> = sockets
        .flat_map(|s| [0, 1].map(|n| format!("{DEV}/lp{s}{n}")))
        .collect();
    assert_eq!(paths, want);
}
