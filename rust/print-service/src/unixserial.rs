//! Serial ports on Unix (termios): `unsafe` code behind the safe [`SerialSystem`] and
//! [`SerialPort`] traits. Compiled on Unix only.
//!
//! * The port is opened without waiting (`O_NONBLOCK`) and stays so: a write gives what the system
//!   has room for, `poll` waits for more room until the deadline.
//! * Leaving the port is waited for by looking at the output queue (`TIOCOUTQ`) until the deadline,
//!   and then for the time the few bytes in the port's own chip need. `tcdrain`, which would wait
//!   for those too, is not called: it knows no deadline, and with a USB adapter whose printer is
//!   not ready it may not come back for long.
//! * Unix has no DTR/DSR flow control of its own. It is done here: a small piece at a time, each
//!   one let out (by the output queue and by its time on the wire) before the next, and none is
//!   begun while the printer holds DSR low. A piece ([`PIECE`]) is smaller than the room printers
//!   keep free when they lower the line.
//! * A Bluetooth port (`/dev/rfcomm0`) is opened WITH waiting: the system comes back when the link
//!   to the printer is made, or with the reason why it was not.
//! * An exclusive port is marked `TIOCEXCL`, which the system answers `EBUSY` for at the next open
//!   (but not to root). A program that opened the port before without that mark is not seen: Unix
//!   lets several programs have one port open.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use print_contract::v2::{Flow, Parity, SerialPortInfo};

use crate::serial::{
    pause, wait_until_sent, wire_time, write_whole, Fault, Lines, SerialError, SerialPort,
    SerialSettings, SerialSystem, Step, LOOK_EVERY,
};

/// The bytes that a port's own chip, or the one of a USB adapter, may still have when the system's
/// queue is empty.
const CHIP: usize = 64;

/// The bytes sent at a time under DTR/DSR flow control.
const PIECE: usize = 64;

/// Wait for one of poll's `events` on an open port. `Ok` is said only when it was seen; at the
/// `deadline` the time is out, which is a failure like a port that is gone.
pub(crate) fn wait_for(
    fd: RawFd,
    events: libc::c_short,
    deadline: Instant,
) -> Result<(), SerialError> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(SerialError::timed_out(Step::Write));
        }
        let mut p = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let ms = libc::c_int::try_from(left.as_millis() + 1).unwrap_or(libc::c_int::MAX);
        // SAFETY: `p` is one pollfd, valid during the call.
        match checked(unsafe { libc::poll(&mut p, 1, ms) }) {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            polled => polled.map_err(|e| failed(Step::Write, &e))?,
        }
        if p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            let text = "the port is gone";
            return Err(SerialError::new(Step::Write, Fault::Failed, text));
        }
        if p.revents & events != 0 {
            return Ok(());
        }
        // The time ran out and nothing was seen.
    }
}

/// The next byte that comes from an open port until `deadline`; `None`: none did.
pub(crate) fn next_byte(file: &File, deadline: Instant) -> Result<Option<u8>, SerialError> {
    let mut file = file;
    let mut byte = [0];
    loop {
        match file.read(&mut byte) {
            Ok(n) if n > 0 => return Ok(Some(byte[0])),
            // Nothing, whatever poll says of it: not asked again at once.
            Ok(_) => pause(LOOK_EVERY, deadline),
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
            Err(e) => return Err(failed(Step::Write, &e)),
        }
        match wait_for(file.as_raw_fd(), libc::POLLIN, deadline) {
            Err(e) if e.fault == Fault::TimedOut => return Ok(None),
            waited => waited?,
        }
    }
}

/// The serial ports of this system.
pub(crate) struct UnixSerial;

struct Port {
    file: File,
    exclusive: bool,
    baud: u32,
    /// DTR/DSR flow control, done here.
    paced: bool,
    /// Bytes were written and are not known to have left.
    unsent: bool,
}

pub(crate) fn failed(step: Step, e: &io::Error) -> SerialError {
    let fault = if e.raw_os_error() == Some(libc::EBUSY) {
        Fault::Busy
    } else {
        Fault::Failed
    };
    SerialError::new(step, fault, e.to_string())
}

/// The result of a C call that answers -1 for an error.
fn checked(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// The port's driver does not know the question it was asked.
fn is_unknown(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOTTY | libc::EINVAL))
}

/// An `ioctl` that reads one number.
macro_rules! read_number {
    ($fd:expr, $request:expr) => {{
        let mut n: libc::c_int = 0;
        // SAFETY: the requests this is used with write one `int` at the given place, which is
        // valid during the call; the descriptor is the open port's.
        checked(unsafe { libc::ioctl($fd, $request as _, &mut n as *mut libc::c_int) }).map(|()| n)
    }};
}

impl SerialSystem for UnixSerial {
    fn open(
        &self,
        port: &str,
        settings: &SerialSettings,
        exclusive: bool,
    ) -> Result<Box<dyn SerialPort>, SerialError> {
        let radio = is_bluetooth(Path::new(port));
        let at_once = if radio { 0 } else { libc::O_NONBLOCK };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | at_once)
            .open(port)
            .map_err(|e| failed(Step::Open, &e))?;
        let fd = file.as_raw_fd();
        if radio {
            // SAFETY: F_SETFL takes one number; the descriptor is the open port's. The access mode
            // it was opened with stays whatever is given here.
            checked(unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) })
                .map_err(|e| failed(Step::Open, &e))?;
        }
        configure(fd, settings, radio).map_err(|e| failed(Step::Configure, &e))?;
        if exclusive {
            // SAFETY: TIOCEXCL takes no argument; the descriptor is the open port's.
            checked(unsafe { libc::ioctl(fd, libc::TIOCEXCL as _) })
                .map_err(|e| failed(Step::Configure, &e))?;
        }
        Ok(Box::new(Port {
            file,
            exclusive,
            baud: settings.baud,
            paced: settings.flow == Flow::DtrDsr,
            unsent: false,
        }))
    }

    fn list(&self) -> Result<Vec<SerialPortInfo>, String> {
        list(Path::new("/dev")).map_err(|e| format!("/dev: {e}"))
    }
}

fn speed(baud: u32) -> Option<libc::speed_t> {
    Some(match baud {
        1200 => libc::B1200,
        2400 => libc::B2400,
        4800 => libc::B4800,
        9600 => libc::B9600,
        19200 => libc::B19200,
        38400 => libc::B38400,
        57600 => libc::B57600,
        115_200 => libc::B115200,
        _ => return None,
    })
}

fn attributes(fd: RawFd) -> io::Result<libc::termios> {
    let mut t = MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `t` is a valid place for one termios during the call.
    checked(unsafe { libc::tcgetattr(fd, t.as_mut_ptr()) })?;
    // SAFETY: tcgetattr succeeded, so it filled `t` in.
    Ok(unsafe { t.assume_init() })
}

/// The names of the Bluetooth ports (`rfcomm bind` makes them).
const BLUETOOTH: &str = "rfcomm";

/// Whether `port`, itself or as a link, is a Bluetooth port.
fn is_bluetooth(port: &Path) -> bool {
    let real = std::fs::canonicalize(port);
    let name = real.as_deref().unwrap_or(port).file_name();
    name.is_some_and(|n| n.to_string_lossy().starts_with(BLUETOOTH))
}

/// `radio`: a Bluetooth port. It is left without `CLOCAL`: the setting outlives the close, and with
/// it the next open would not wait for the link.
fn configure(fd: RawFd, s: &SerialSettings, radio: bool) -> io::Result<()> {
    let speed = speed(s.baud)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, format!("speed {}", s.baud)))?;
    let shape = libc::CSIZE | libc::PARENB | libc::PARODD | libc::CSTOPB | libc::CRTSCTS;
    let mut wanted = if s.data_bits == 7 {
        libc::CS7
    } else {
        libc::CS8
    };
    wanted |= match s.parity {
        Parity::None => 0,
        Parity::Even => libc::PARENB,
        Parity::Odd => libc::PARENB | libc::PARODD,
    };
    if s.stop_bits == 2 {
        wanted |= libc::CSTOPB;
    }
    if s.flow == Flow::RtsCts {
        wanted |= libc::CRTSCTS;
    }

    let mut t = attributes(fd)?;
    // SAFETY: `t` is a termios filled in by the system.
    unsafe { libc::cfmakeraw(&mut t) };
    let local = if radio { 0 } else { libc::CLOCAL };
    t.c_cflag = (t.c_cflag & !(shape | libc::CLOCAL)) | wanted | libc::CREAD | local;
    t.c_iflag &= !(libc::IXON | libc::IXOFF | libc::IXANY);
    if s.flow == Flow::XonXoff {
        t.c_iflag |= libc::IXON;
        t.c_cc[libc::VSTART] = 0x11;
        t.c_cc[libc::VSTOP] = 0x13;
    }
    // SAFETY: as above; `speed` is one of the system's own constants.
    checked(unsafe { libc::cfsetspeed(&mut t, speed) })?;
    // SAFETY: `t` is valid during the call.
    checked(unsafe { libc::tcsetattr(fd, libc::TCSANOW, &t) })?;

    // tcsetattr succeeds when it could do ANY of what was asked: see what the port has now.
    let now = attributes(fd)?;
    // SAFETY: `now` is a termios filled in by the system.
    let speed_now = unsafe { libc::cfgetospeed(&now) };
    if now.c_cflag & shape != wanted || speed_now != speed {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            format!("the port did not take {s}"),
        ));
    }
    Ok(())
}

impl Port {
    fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    /// Wait until the port has room for more, until `deadline`.
    fn wait_for_room(&self, deadline: Instant) -> Result<(), SerialError> {
        wait_for(self.fd(), libc::POLLOUT, deadline)
    }

    fn put(&self, bytes: &[u8], deadline: Instant) -> Result<(), SerialError> {
        write_whole(
            bytes,
            deadline,
            &self.file,
            |e| failed(Step::Write, e),
            || self.wait_for_room(deadline),
        )
    }

    /// Wait until the output queue is empty, and `chip` more.
    fn emptied(&self, deadline: Instant, chip: Duration) -> Result<(), SerialError> {
        wait_until_sent(deadline, chip, || {
            match read_number!(self.fd(), libc::TIOCOUTQ) {
                Ok(n) => Ok(Some(n.unsigned_abs())),
                Err(e) if is_unknown(&e) => Ok(None),
                // The port is gone, and what was in its queue with it.
                Err(e) => Err(failed(Step::Drain, &e)),
            }
        })
    }

    fn wait_for_dsr(&self, deadline: Instant) -> Result<(), SerialError> {
        while self.lines()?.dsr == Some(false) {
            if Instant::now() >= deadline {
                return Err(SerialError::timed_out(Step::Write));
            }
            std::thread::sleep(LOOK_EVERY);
        }
        Ok(())
    }
}

impl SerialPort for Port {
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), SerialError> {
        self.unsent = true;
        if !self.paced {
            return self.put(bytes, deadline);
        }
        let mut taken = 0;
        for piece in bytes.chunks(PIECE) {
            self.wait_for_dsr(deadline).map_err(|e| e.after(taken))?;
            let begun = Instant::now();
            self.put(piece, deadline).map_err(|e| {
                let more = e.taken;
                e.after(taken + more)
            })?;
            taken += piece.len();
            self.emptied(deadline, Duration::ZERO)
                .map_err(|e| e.after(taken))?;
            // An adapter's queue is empty before the wire is.
            let on_the_wire = wire_time(piece.len(), self.baud);
            pause(on_the_wire.saturating_sub(begun.elapsed()), deadline);
        }
        Ok(())
    }

    fn drain(&mut self, deadline: Instant) -> Result<(), SerialError> {
        self.emptied(deadline, wire_time(CHIP, self.baud))?;
        self.unsent = false;
        Ok(())
    }

    fn lines(&self) -> Result<Lines, SerialError> {
        match read_number!(self.fd(), libc::TIOCMGET) {
            Ok(bits) => Ok(Lines {
                cts: Some(bits & libc::TIOCM_CTS != 0),
                dsr: Some(bits & libc::TIOCM_DSR != 0),
            }),
            // A port without such lines.
            Err(e) if is_unknown(&e) => Ok(Lines::default()),
            Err(e) => Err(failed(Step::Write, &e)),
        }
    }

    fn forget_input(&mut self) -> Result<(), SerialError> {
        // SAFETY: only the open port's descriptor and a constant are given.
        checked(unsafe { libc::tcflush(self.fd(), libc::TCIFLUSH) })
            .map_err(|e| failed(Step::Write, &e))
    }

    fn read(&mut self, deadline: Instant) -> Result<Option<u8>, SerialError> {
        next_byte(&self.file, deadline)
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        // SAFETY: only the descriptor and a constant are given; the descriptor is open until the
        // file is dropped, after this. What these calls answer changes nothing: the port is closed.
        unsafe {
            if self.unsent {
                // Without this the close would wait for a printer that takes nothing.
                libc::tcflush(self.fd(), libc::TCOFLUSH);
            }
            if self.exclusive {
                // The mark outlives the close while another program has the port open.
                libc::ioctl(self.fd(), libc::TIOCNXCL as _);
            }
        }
    }
}

/// The ports under `dev`: those with a name by their device (`serial/by-id`, USB adapters) with
/// that name, then the rest by the names Linux gives serial ports.
fn list(dev: &Path) -> io::Result<Vec<SerialPortInfo>> {
    let mut ports: Vec<SerialPortInfo> = Vec::new();
    // No such folder: no adapter is plugged in.
    for link in std::fs::read_dir(dev.join("serial/by-id"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if let Ok(target) = std::fs::canonicalize(link.path()) {
            ports.push(SerialPortInfo {
                port: target.display().to_string(),
                description: Some(link.file_name().to_string_lossy().into_owned()),
                bluetooth: false,
            });
        }
    }
    let mut others: Vec<(usize, u32, String)> = Vec::new();
    for entry in std::fs::read_dir(dev)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        let known = ["ttyUSB", "ttyACM", BLUETOOTH, "ttyS"].iter().enumerate();
        let numbered = known
            .filter_map(|(i, kind)| Some((i, name.strip_prefix(kind)?.parse::<u32>().ok()?)))
            .next();
        if let Some((kind, number)) = numbered {
            others.push((kind, number, dev.join(&name).display().to_string()));
        }
    }
    others.sort();
    ports.sort_by(|a, b| a.port.cmp(&b.port));
    ports.dedup_by(|a, b| a.port == b.port);
    for (_, _, port) in others {
        if !ports.iter().any(|p| p.port == port) {
            ports.push(SerialPortInfo {
                bluetooth: is_bluetooth(Path::new(&port)),
                port,
                description: None,
            });
        }
    }
    Ok(ports)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_has_every_port_once_and_the_name_of_its_adapter() {
        let dir = tempfile::tempdir().unwrap();
        let dev = dir.path().canonicalize().unwrap();
        for name in [
            "ttyS10", "ttyS2", "ttyUSB0", "ttyACM0", "rfcomm0", "tty1", "ttySx", "null",
        ] {
            std::fs::write(dev.join(name), "").unwrap();
        }
        let bare = |name: &str| SerialPortInfo {
            port: dev.join(name).display().to_string(),
            description: None,
            bluetooth: name == "rfcomm0",
        };
        // No adapter known by its name.
        let want = ["ttyUSB0", "ttyACM0", "rfcomm0", "ttyS2", "ttyS10"].map(bare);
        assert_eq!(list(&dev).unwrap(), want);

        let by_id = dev.join("serial/by-id");
        std::fs::create_dir_all(&by_id).unwrap();
        std::os::unix::fs::symlink("../../ttyUSB0", by_id.join("usb-Prolific-if00")).unwrap();
        std::os::unix::fs::symlink("../../ttyUSB7", by_id.join("usb-Gone-if00")).unwrap();
        let mut want = want.to_vec();
        want[0].description = Some("usb-Prolific-if00".into());
        assert_eq!(list(&dev).unwrap(), want);
    }
}
