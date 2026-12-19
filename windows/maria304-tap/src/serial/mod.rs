//! The serial mode: the tap between the vendor's library and a register on a COM port.
//!
//! The library is pointed at one end of a pair of virtual COM ports (com0com, say `COM10`); the
//! tap opens the other end (`--listen-serial COM11`, the "client" side) and the real port the
//! register is on (`--device-serial COM1`, the "device" side) and relays between them: every
//! byte as it is read, the control lines as they change (see [`Outputs::relaying`]), nothing on
//! its own initiative. The relay itself is [`relay`]; it sees a port only through [`Port`], so
//! it is tested against the in-memory port of [`mem`] on every system. The real port is
//! `windows` (Windows only: the Win32 comm API through `windows-sys`).
//!
//! The pair is cross-wired by com0com (its defaults): what the library sets on its end shows
//! at the tap's end as DTR -> DSR and DCD, RTS -> CTS. A real cable to a register is wired the
//! same way. So one rule serves both directions: a port's DTR follows the other port's DSR, its
//! RTS the other port's CTS.

use std::io;
use std::sync::Arc;

pub mod mem;
pub(crate) mod relay;
#[cfg(windows)]
pub mod windows;

/// The serial mode's rollback rule: the README's rollback section opens with it, `status`
/// prints it for a serial tap whose service is installed.
pub const ROLLBACK_ORDER: &str = "In the serial mode the service keeps the register's port open: \
     uninstall the service FIRST, then point the library back at that port.";

/// The line rate unless told otherwise (the vendor library's).
pub const DEFAULT_RATE: u32 = 115_200;
/// The lowest and highest line rate accepted on the command line.
pub const RATES: std::ops::RangeInclusive<u32> = 50..=4_000_000;
/// The Windows port waits at most this long for a first byte before a read returns empty (it
/// returns at once when a byte arrives; this only bounds how long an idle read blocks).
pub const READ_WAIT_MS: u32 = 200;
/// The Windows port's write timeout: this constant, plus [`write_ms_per_byte`] per byte.
pub const WRITE_WAIT_MS: u32 = 2_000;

/// Parity, as the command line names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Parity {
    None,
    Odd,
    Even,
    Mark,
    Space,
}

impl Parity {
    pub fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "none" | "n" => Some(Parity::None),
            "odd" | "o" => Some(Parity::Odd),
            "even" | "e" => Some(Parity::Even),
            "mark" | "m" => Some(Parity::Mark),
            "space" | "s" => Some(Parity::Space),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Parity::None => "none",
            Parity::Odd => "odd",
            Parity::Even => "even",
            Parity::Mark => "mark",
            Parity::Space => "space",
        }
    }

    fn letter(self) -> char {
        match self {
            Parity::None => 'N',
            Parity::Odd => 'O',
            Parity::Even => 'E',
            Parity::Mark => 'M',
            Parity::Space => 'S',
        }
    }
}

/// Stop bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopBits {
    One,
    OnePointFive,
    Two,
}

impl StopBits {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "1" => Some(StopBits::One),
            "1.5" => Some(StopBits::OnePointFive),
            "2" => Some(StopBits::Two),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            StopBits::One => "1",
            StopBits::OnePointFive => "1.5",
            StopBits::Two => "2",
        }
    }
}

/// The line format: both ports are opened with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineSettings {
    pub rate: u32,
    pub data_bits: u8,
    pub parity: Parity,
    pub stop_bits: StopBits,
}

impl Default for LineSettings {
    /// 115200 baud, 8 data bits, EVEN parity, 2 stop bits.
    fn default() -> Self {
        Self {
            rate: DEFAULT_RATE,
            data_bits: 8,
            parity: Parity::Even,
            stop_bits: StopBits::Two,
        }
    }
}

impl LineSettings {
    /// `115200 8E2`.
    pub fn describe(&self) -> String {
        format!(
            "{} {}{}{}",
            self.rate,
            self.data_bits,
            self.parity.letter(),
            self.stop_bits.as_str()
        )
    }

    /// Windows' own rules: 5..=8 data bits; 1.5 stop bits only with 5 data bits, 2 only with
    /// more.
    pub fn check(&self) -> Result<(), String> {
        if !(5..=8).contains(&self.data_bits) {
            return Err(format!("{} data bits: 5, 6, 7 or 8", self.data_bits));
        }
        if !RATES.contains(&self.rate) {
            return Err(format!(
                "a line rate of {}: {}..{} bits per second",
                self.rate,
                RATES.start(),
                RATES.end()
            ));
        }
        match (self.stop_bits, self.data_bits) {
            (StopBits::OnePointFive, bits) if bits != 5 => {
                Err("1.5 stop bits go with 5 data bits only".to_owned())
            }
            (StopBits::Two, 5) => Err("2 stop bits do not go with 5 data bits".to_owned()),
            _ => Ok(()),
        }
    }

    /// The bits one character takes on the wire: start, data, parity, stop (1.5 counted as 2).
    pub fn bits_per_char(&self) -> u32 {
        let parity = u32::from(self.parity != Parity::None);
        let stop = match self.stop_bits {
            StopBits::One => 1,
            StopBits::OnePointFive | StopBits::Two => 2,
        };
        1 + u32::from(self.data_bits) + parity + stop
    }
}

/// A port's input lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Lines {
    pub cts: bool,
    pub dsr: bool,
    pub dcd: bool,
    pub ring: bool,
}

/// A port's output lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Outputs {
    pub dtr: bool,
    pub rts: bool,
}

impl Outputs {
    /// Both low.
    pub const LOW: Outputs = Outputs {
        dtr: false,
        rts: false,
    };

    /// What one port's outputs are set to so that the far end of it sees `lines` — the other
    /// port's inputs — as its own: across the cross-wired pair and the register's cable, DTR
    /// arrives as DSR (and DCD) and RTS as CTS. So the library sees the register's own CTS,
    /// and the register the library's DTR and RTS. DCD and RING are recorded, not relayed
    /// (there is no output for them).
    pub fn relaying(lines: Lines) -> Self {
        Self {
            dtr: lines.dsr,
            rts: lines.cts,
        }
    }
}

/// Breaks and line errors a port saw since it was last asked (each counts the times it was
/// seen; the Windows port reports each kind at most once per check).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LineErrors {
    pub breaks: u32,
    pub parity: u32,
    pub framing: u32,
    pub overrun: u32,
}

impl LineErrors {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// One open port as the relay uses it. Every method may be called from any thread; a read, a
/// write and a wait for a line change may be in progress at the same time (one thread each).
pub trait Port: Send + Sync {
    /// What has arrived, up to `buf.len()` bytes. Returns AS SOON AS any byte is there — never
    /// waits to fill the buffer; `Ok(0)` when nothing arrived within the port's read wait.
    fn read(&self, buf: &mut [u8]) -> io::Result<usize>;
    /// Write all of `bytes`.
    fn write_all(&self, bytes: &[u8]) -> io::Result<()>;
    /// The input lines now.
    fn lines(&self) -> io::Result<Lines>;
    /// Set the output lines.
    fn set_outputs(&self, outputs: Outputs) -> io::Result<()>;
    /// Wait until an input line, a break or a line error may have changed since the last
    /// return — at most `timeout`. A change that happened while nobody waited makes it return
    /// at once.
    fn wait_change(&self, timeout: std::time::Duration) -> io::Result<()>;
    /// Breaks and line errors since the last call.
    fn take_errors(&self) -> io::Result<LineErrors>;
    /// Throw away what arrived and was not read; how many bytes that was.
    fn discard_input(&self) -> io::Result<u64>;
    /// Wake every blocked call; after it every call fails at once except [`Port::lower`].
    fn cancel(&self);
    /// DTR and RTS low — also after [`Port::cancel`]: the last thing done before the port is
    /// closed.
    fn lower(&self);
}

/// Opens ports by name. The program's is [`system_opener`]; tests give [`mem::MemOpener`].
pub trait Opener: Send + Sync + std::fmt::Debug {
    /// Open `name` with `settings`, its outputs set to `outputs` from the start.
    fn open(
        &self,
        name: &str,
        settings: &LineSettings,
        outputs: Outputs,
    ) -> io::Result<Arc<dyn Port>>;
}

/// The serial mode's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialConfig {
    /// The tap's end of the virtual pair (the library is pointed at the other end).
    pub listen_port: String,
    /// The real port the register is on.
    pub device_port: String,
    pub settings: LineSettings,
}

/// The ports of this system: on Windows the COM ports; elsewhere none (an open fails).
pub fn system_opener() -> Arc<dyn Opener> {
    #[cfg(windows)]
    {
        Arc::new(windows::WinOpener)
    }
    #[cfg(not(windows))]
    {
        Arc::new(NoPorts)
    }
}

#[cfg(not(windows))]
#[derive(Debug)]
struct NoPorts;

#[cfg(not(windows))]
impl Opener for NoPorts {
    fn open(&self, name: &str, _: &LineSettings, _: Outputs) -> io::Result<Arc<dyn Port>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("{name}: this build opens COM ports on Windows only"),
        ))
    }
}

/// The path Windows opens a port by: `\\.\COM10`. Names above `COM9` work ONLY in this form;
/// it works for every port, so it is always used. A name already in it is kept.
pub fn device_path(name: &str) -> String {
    if name.starts_with(r"\\.\") {
        name.to_owned()
    } else {
        format!(r"\\.\{name}")
    }
}

/// A port name the command line takes: `COM1` .. `COM255` (any case), or a device path
/// `\\.\NAME`.
pub fn check_port_name(flag: &str, name: &str) -> Result<(), String> {
    if let Some(rest) = name.strip_prefix(r"\\.\") {
        if !rest.is_empty() && !rest.contains(['\\', '/', ' ', '"']) {
            return Ok(());
        }
    } else if let (Some(prefix), Some(number)) = (name.get(..3), name.get(3..)) {
        if prefix.eq_ignore_ascii_case("COM")
            && !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit())
            && !number.starts_with('0')
            && number.parse::<u16>().is_ok_and(|n| (1..=255).contains(&n))
        {
            return Ok(());
        }
    }
    Err(format!(
        "{flag} {name}: expected a COM port, COM1 .. COM255 (or a device path \\\\.\\NAME)"
    ))
}

/// The same port, whichever way it is written (`com10`, `COM10`, `\\.\COM10`).
pub fn same_port(a: &str, b: &str) -> bool {
    device_path(a).eq_ignore_ascii_case(&device_path(b))
}

/// The Windows port's COMMTIMEOUTS, as plain numbers (so they are checked on every system).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    pub read_interval: u32,
    pub read_multiplier: u32,
    pub read_constant: u32,
    pub write_multiplier: u32,
    pub write_constant: u32,
}

/// `ReadIntervalTimeout = ReadTotalTimeoutMultiplier = MAXDWORD` with a constant between 0 and
/// MAXDWORD is the combination Windows documents for "return at once with what is there; if
/// nothing is, return as soon as one byte arrives; give up after the constant". A write may
/// take twice its time on the wire, plus [`WRITE_WAIT_MS`].
pub fn timeouts(settings: &LineSettings) -> Timeouts {
    Timeouts {
        read_interval: u32::MAX,
        read_multiplier: u32::MAX,
        read_constant: READ_WAIT_MS,
        write_multiplier: write_ms_per_byte(settings),
        write_constant: WRITE_WAIT_MS,
    }
}

/// Twice a character's time on the wire, in whole milliseconds, at least 1.
pub fn write_ms_per_byte(settings: &LineSettings) -> u32 {
    let micros = 2 * 1_000_000 * u64::from(settings.bits_per_char()) / u64::from(settings.rate);
    u32::try_from(micros.div_ceil(1000))
        .unwrap_or(u32::MAX)
        .max(1)
}

/// The DCB's flag word (`_bitfield`): `fBinary` (bit 0, Windows requires it), `fParity` (bit 1,
/// parity errors reported) unless the parity is none, DTR control (bits 4-5) and RTS control
/// (bits 12-13) ENABLE or DISABLE as `outputs` say — never a handshake mode, the tap sets the
/// lines itself. Everything else off: no CTS/DSR output flow control (`fOutxCtsFlow`,
/// `fOutxDsrFlow`), no DSR sensitivity, no XON/XOFF (`fOutX`, `fInX`), no error-character
/// replacement, NUL bytes kept (`fNull` off), and `fAbortOnError` OFF: a parity or framing
/// error does not stop reads and writes.
pub fn dcb_flags(settings: &LineSettings, outputs: Outputs) -> u32 {
    const F_BINARY: u32 = 1;
    const F_PARITY: u32 = 1 << 1;
    const DTR_CONTROL_ENABLE: u32 = 1 << 4;
    const RTS_CONTROL_ENABLE: u32 = 1 << 12;
    let mut flags = F_BINARY;
    if settings.parity != Parity::None {
        flags |= F_PARITY;
    }
    if outputs.dtr {
        flags |= DTR_CONTROL_ENABLE;
    }
    if outputs.rts {
        flags |= RTS_CONTROL_ENABLE;
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_above_com9_are_opened_by_their_device_path() {
        assert_eq!(device_path("COM10"), r"\\.\COM10");
        assert_eq!(device_path("COM255"), r"\\.\COM255");
        // Works for the low ones too, so it is used for every port.
        assert_eq!(device_path("COM1"), r"\\.\COM1");
        assert_eq!(device_path(r"\\.\COM12"), r"\\.\COM12");
        assert!(same_port("com10", r"\\.\COM10"));
        assert!(!same_port("COM1", "COM10"));
    }

    #[test]
    fn port_names_are_checked() {
        for good in ["COM1", "com9", "COM10", "COM255", r"\\.\CNCB0"] {
            assert_eq!(check_port_name("--x", good), Ok(()), "{good}");
        }
        for bad in [
            "COM",
            "COM0",
            "COM256",
            "COM01",
            "COM1a",
            "LPT1",
            "1",
            "",
            r"\\.\",
            "/dev/ttyS0",
        ] {
            assert!(check_port_name("--x", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_default_line_is_115200_8e2() {
        let settings = LineSettings::default();
        assert_eq!(settings.describe(), "115200 8E2");
        assert_eq!(settings.bits_per_char(), 12);
        assert_eq!(settings.check(), Ok(()));
        assert!(LineSettings {
            data_bits: 5,
            ..settings
        }
        .check()
        .is_err());
        assert!(LineSettings {
            stop_bits: StopBits::OnePointFive,
            ..settings
        }
        .check()
        .is_err());
        assert!(LineSettings {
            rate: 0,
            ..settings
        }
        .check()
        .is_err());
    }

    #[test]
    fn a_read_returns_as_soon_as_a_byte_arrives() {
        let t = timeouts(&LineSettings::default());
        // The documented "return with what is there, or with the first byte" combination.
        assert_eq!(t.read_interval, u32::MAX);
        assert_eq!(t.read_multiplier, u32::MAX);
        assert!(t.read_constant > 0 && t.read_constant < u32::MAX);
        assert_eq!(t.write_multiplier, 1);
        let slow = LineSettings {
            rate: 9600,
            ..LineSettings::default()
        };
        // 12 bits at 9600 baud: 1.25 ms a byte, twice that, rounded up.
        assert_eq!(write_ms_per_byte(&slow), 3);
    }

    #[test]
    fn the_dcb_turns_off_every_flow_control_and_abort_on_error() {
        let even = LineSettings::default();
        assert_eq!(dcb_flags(&even, Outputs::LOW), 0b11);
        let none = LineSettings {
            parity: Parity::None,
            ..even
        };
        assert_eq!(dcb_flags(&none, Outputs::LOW), 0b01);
        let both = Outputs {
            dtr: true,
            rts: true,
        };
        assert_eq!(dcb_flags(&even, both), 0b11 | 1 << 4 | 1 << 12);
        // fOutxCtsFlow, fOutxDsrFlow, fDsrSensitivity, fOutX, fInX, fErrorChar, fNull,
        // fAbortOnError: never set.
        let never = (1 << 2) | (1 << 3) | (1 << 6) | (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11);
        for outputs in [Outputs::LOW, both] {
            assert_eq!(dcb_flags(&even, outputs) & (never | 1 << 14), 0);
            // Never a handshake mode: the upper bit of each control field stays clear.
            assert_eq!(dcb_flags(&even, outputs) & (1 << 5 | 1 << 13), 0);
        }
    }

    #[test]
    fn a_port_shows_the_other_ports_inputs() {
        let lines = Lines {
            cts: true,
            dsr: false,
            dcd: true,
            ring: true,
        };
        assert_eq!(
            Outputs::relaying(lines),
            Outputs {
                dtr: false,
                rts: true
            }
        );
    }
}
