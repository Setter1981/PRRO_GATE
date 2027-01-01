//! The printer a version 2 request describes: reading the description ([`read`]), checking it
//! ([`describe`]) and what it comes to for the service ([`Described`]) — the key of its queue,
//! where its jobs go, and how THIS request's job is laid out.
//!
//! The values are checked by the functions the settings file is checked with ([`crate::config`],
//! [`crate::caps`]), so a description and a `[[printer]]` entry mean the same.

use std::net::IpAddr;
use std::ops::RangeInclusive;
use std::path::PathBuf;

use print_contract::v2::label::{LabelPrinter, LabelProfile, TextRender};
use print_contract::v2::{
    self, reason, Connection, Images, Profile, StuckJob, Tcp, Unencodable, TEXT_SCALES,
};
use print_contract::{Base, Method};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::caps::{Capabilities, Overrides, CHARS_PER_LINE, DOTS_PER_LINE};
use crate::config::{
    margin, valid_address, valid_font, valid_windows_printer, DriverSettings, Platform, Target,
    DEFAULT_PRINTER,
};
use crate::drawn::{Fonts, Which};
use crate::driver::Pen;
use crate::label;
use crate::picture::Way;
use crate::printers::Style;
use crate::render::{Frame, Refusal, QR_SIZES};
use crate::serial::Line;
use crate::status::Ask;

/// A described printer, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Described {
    /// Which physical printer it is: the identity of its connection, never of its profile. One
    /// key, one queue.
    pub key: String,
    /// The `kind` of its connection.
    pub kind: &'static str,
    pub method: Method,
    pub target: Target,
    /// How this request's job is laid out.
    pub style: Style,
}

/// How `serde` begins the text about a field it does not know.
const UNKNOWN_FIELD: &str = "unknown field `";

/// Whether `error` is about a field that is not in the contract: `bad_request` in version 2,
/// wherever it is.
fn is_unknown_field(error: &str) -> bool {
    error.starts_with(UNKNOWN_FIELD)
}

/// Read a `T` out of the object `value` found at `path` in the request. What is wrong is refused
/// with `code` (an unknown field: always `bad_request`) and a text that names the field.
///
/// `tag` is the field that says which variant of `T` it is, if `T` has variants.
pub fn read_object<T: DeserializeOwned>(
    value: &Value,
    path: &str,
    tag: Option<&str>,
    code: &'static str,
) -> Result<T, Refusal> {
    let at = |field: Option<&str>| match (path, field) {
        ("", None) => String::new(),
        ("", Some(f)) => format!("{f}: "),
        (p, None) => format!("{p}: "),
        (p, Some(f)) => format!("{p}.{f}: "),
    };
    let Some(object) = value.as_object() else {
        return Err(Refusal::new(
            code,
            format!("{}it must be a JSON object", at(None)),
        ));
    };
    let error = match serde_json::from_value::<T>(value.clone()) {
        Ok(t) => return Ok(t),
        Err(e) => e.to_string(),
    };
    if is_unknown_field(&error) {
        return Err(Refusal::new(
            reason::BAD_REQUEST,
            format!("{}{error}", at(None)),
        ));
    }
    let field = if error.starts_with("missing field `") {
        None
    } else {
        culprit::<T>(object, tag, &error)
    };
    Err(Refusal::new(code, format!("{}{error}", at(field))))
}

/// The field a reading `error` is about, when its text does not say: `serde` tells what is wrong
/// ("invalid type: string, expected u32"), not where. Each field is read alone (with the tag, so
/// that it is the same variant): the first one that gives the same error is the one.
fn culprit<'a, T: DeserializeOwned>(
    object: &'a Map<String, Value>,
    tag: Option<&'a str>,
    error: &str,
) -> Option<&'a str> {
    let tagged: Map<String, Value> = tag
        .and_then(|t| object.get_key_value(t))
        .map(|(k, v)| (k.clone(), v.clone()))
        .into_iter()
        .collect();
    let fails_so = |fields: Map<String, Value>| {
        serde_json::from_value::<T>(Value::Object(fields)).is_err_and(|e| e.to_string() == error)
    };
    if tag.is_some() && fails_so(tagged.clone()) {
        return tag.filter(|t| object.contains_key(*t));
    }
    object.iter().find_map(|(k, v)| {
        let mut fields = tagged.clone();
        fields.insert(k.clone(), v.clone());
        fails_so(fields).then_some(k.as_str())
    })
}

fn bad(text: impl Into<String>) -> Refusal {
    Refusal::new(reason::BAD_PRINTER, text)
}

/// Read the `printer` of a request.
pub fn read(printer: Option<&Value>) -> Result<v2::Printer, Refusal> {
    let Some(value @ Value::Object(object)) = printer else {
        return Err(Refusal::new(
            reason::BAD_REQUEST,
            "printer must be a printer's description: {\"connection\": …, \"profile\": …} \
             (version 2 has no printers by name)",
        ));
    };
    // Each part by itself first, so that the text says where in it the trouble is.
    if let Some(c) = object.get("connection") {
        read_object::<Connection>(c, "printer.connection", Some("kind"), reason::BAD_PRINTER)?;
    }
    if let Some(p) = object.get("profile") {
        read_object::<Profile>(p, "printer.profile", None, reason::BAD_PRINTER)?;
    }
    read_object(value, "printer", None, reason::BAD_PRINTER)
}

/// Where the program runs, as far as a printer's description is held to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Host {
    pub platform: Platform,
    /// It runs as a Windows service, under an account that has no default printer.
    pub windows_service: bool,
}

/// Check a description on this `host`. Nothing is asked of the printer, and whether this service
/// has such a connection is not looked at here ([`supported`]). `fonts`: those the service draws with.
pub fn describe(printer: &v2::Printer, host: Host, fonts: &Fonts) -> Result<Checked, Refusal> {
    check(printer, host, fonts, "printer.connection")
}

/// The printer of a raw job, by the `connection` of its request; it is checked as in a description.
pub fn of_a_raw_job(connection: Option<&Value>, host: Host) -> Result<Checked, Refusal> {
    let Some(connection @ Value::Object(_)) = connection else {
        return Err(Refusal::new(
            reason::BAD_REQUEST,
            "connection must say how to reach the printer: {\"kind\": …}",
        ));
    };
    let connection: Connection =
        read_object(connection, "connection", Some("kind"), reason::BAD_PRINTER)?;
    let profile = Profile::of(Base::Mm80);
    of_bytes(connection, profile, host, "connection", "a raw job")
}

/// The printer of a label and what it understands, by the `printer` of its request.
pub fn of_a_label(printer: Option<&Value>, host: Host) -> Result<(Checked, LabelProfile), Refusal> {
    let Some(value @ Value::Object(object)) = printer else {
        return Err(Refusal::new(
            reason::BAD_REQUEST,
            "printer must be a label printer's description: {\"connection\": …, \
             \"label_profile\": …}, or the name of one in the settings",
        ));
    };
    // As in [`read`].
    if let Some(c) = object.get("connection") {
        read_object::<Connection>(c, "printer.connection", Some("kind"), reason::BAD_PRINTER)?;
    }
    if let Some(p) = object.get("label_profile") {
        read_object::<LabelProfile>(p, "printer.label_profile", None, reason::BAD_PRINTER)?;
    }
    let printer: LabelPrinter = read_object(value, "printer", None, reason::BAD_PRINTER)?;
    let checked = check_label_printer(&printer, host, "printer.")?;
    Ok((checked, printer.label_profile))
}

/// The description of a label printer, checked; `at` is where its keys are.
pub fn check_label_printer(
    printer: &LabelPrinter,
    host: Host,
    at: &str,
) -> Result<Checked, Refusal> {
    label::check_profile(&printer.label_profile)
        .map_err(|e| bad(format!("{at}label_profile: {e}")))?;
    let place = format!("{at}connection");
    // Of a receipt printer's profile only what is not about laying out.
    let profile = Profile {
        check_before_print: printer.label_profile.check_before_print,
        queue_stuck_job: printer.label_profile.queue_stuck_job,
        ..Profile::of(Base::Mm80)
    };
    of_bytes(printer.connection.clone(), profile, host, &place, "a label")
}

/// The printer of `what`, which is bytes already: nothing is laid out with the `profile`. `at`: as of
/// [`check`].
fn of_bytes(
    connection: Connection,
    profile: Profile,
    host: Host,
    at: &str,
    what: &str,
) -> Result<Checked, Refusal> {
    if matches!(connection, Connection::WindowsDriver(_)) {
        return Err(Refusal::new(
            reason::RAW_NEEDS_A_BYTE_CONNECTION,
            format!(
                "{what} needs a connection that takes bytes: the driver of a windows_driver printer \
                 draws pages (windows_raw sends bytes to the same Windows printer)"
            ),
        ));
    }
    let printer = v2::Printer {
        connection,
        profile,
    };
    check(&printer, host, &Fonts::default(), at)
}

/// [`describe`]; `at` is where in the request the connection is.
fn check(printer: &v2::Printer, host: Host, fonts: &Fonts, at: &str) -> Result<Checked, Refusal> {
    let on_connection = |e: String| bad(format!("{at}: {e}"));
    let place = connection(&printer.connection, host).map_err(on_connection)?;
    let on_profile = |e: String| bad(format!("printer.profile: {e}"));
    let drawn = matches!(printer.connection, Connection::WindowsDriver(_));
    let mut caps = capabilities(&printer.profile, drawn, fonts).map_err(on_profile)?;
    if matches!(printer.connection, Connection::File(_)) {
        // A folder keeps no logos.
        caps.stored_logo = v2::StoredLogo::None;
    }
    let before_job = printer.profile.check_before_print.unwrap_or(false);
    let ask = match printer.connection {
        Connection::Tcp(_) | Connection::Serial(_) | Connection::Usb(_) => Ask {
            query: printer.profile.status.unwrap_or_default(),
            before_job,
        },
        // Not the printer is asked but its Windows queue.
        Connection::WindowsRaw(_) | Connection::WindowsDriver(_) => Ask {
            before_job,
            ..Ask::default()
        },
        Connection::File(_) => Ask::default(),
    };
    let line = match &printer.connection {
        Connection::Serial(s) => Some(Line::from(s)),
        Connection::Usb(u) => Some(Line::from(u)),
        _ => None,
    };
    Ok(Checked {
        by_the_settings: false,
        ask,
        stuck: printer.profile.queue_stuck_job.unwrap_or_default(),
        kind: printer.connection.kind(),
        frame: Frame {
            feed_before: printer.profile.feed_before.unwrap_or(0),
            feed_after: printer.profile.feed_after.unwrap_or(0),
            cut_after: printer.profile.cut_after.unwrap_or(false),
            // The request's, not the printer's.
            beep: false,
            code_pages_before: None,
        },
        line: line.map(|line| Line { ask, ..line }),
        unencodable: printer.profile.unencodable.unwrap_or_default(),
        place,
        caps,
    })
}

/// A valid description, whether or not this service can reach such a printer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub kind: &'static str,
    /// The settings describe it, not the caller: it may be a folder.
    pub(crate) by_the_settings: bool,
    ask: Ask,
    stuck: StuckJob,
    pub(crate) caps: Capabilities,
    pub(crate) frame: Frame,
    /// A serial or a USB printer's.
    line: Option<Line>,
    pub(crate) unencodable: v2::Unencodable,
    place: Place,
}

impl Checked {
    /// Whether the printer's Windows driver draws its jobs.
    pub(crate) fn is_drawn(&self) -> bool {
        self.kind == "windows_driver"
    }

    /// [`Described::key`] of it.
    pub(crate) fn key(&self) -> &str {
        &self.place.key
    }

    /// The speed of a serial printer's port; `None` for every other printer.
    pub(crate) fn baud(&self) -> Option<u32> {
        Some(self.line?.settings?.baud)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    key: String,
    method: Method,
    target: Target,
}

/// The described printer, if this service prints through its connection (`have`:
/// [`crate::printers::Registry::connections`]).
pub fn supported(checked: Checked, have: &[&str]) -> Result<Described, Refusal> {
    let Checked {
        kind,
        by_the_settings,
        ask,
        stuck,
        caps,
        frame,
        line,
        unencodable,
        place,
    } = checked;
    let own_folder = by_the_settings && kind == "file";
    if !own_folder && !have.contains(&kind) {
        return Err(Refusal::new(
            reason::CONNECTION_NOT_SUPPORTED,
            match kind {
                "file" => "the file connection is off: the settings do not allow it \
                           (allow_file_connection = false)"
                    .to_string(),
                "windows_raw" | "windows_driver" => format!(
                    "this build of the print service has no {kind} connection: it works only on \
                     Windows"
                ),
                _ => format!("this build of the print service has no {kind} connection"),
            },
        ));
    }
    let Place {
        key,
        method,
        target,
    } = place;
    let pen = match &target {
        Target::WindowsDriver(d) => Some(Pen::new(d, &caps)),
        _ => None,
    };
    Ok(Described {
        key,
        kind,
        method,
        target,
        style: Style {
            caps,
            frame,
            pen,
            line,
            unencodable,
            ask,
            stuck: Some(stuck),
        },
    })
}

/// Which physical printer jobs for `target` go to: one key, one queue — of the settings' printers
/// and of the described ones alike.
pub fn key_of(target: &Target, platform: Platform) -> String {
    match target {
        // Windows does not tell `com3` from `COM3`; elsewhere a port is a path ([`real_port`]).
        Target::Serial(port) if platform == Platform::Windows => {
            format!("serial:{}", port.to_ascii_uppercase())
        }
        Target::Serial(port) => format!("serial:{port}"),
        Target::Usb(wanted) => wanted.key(),
        Target::Tcp(address) => tcp_key(address),
        Target::WindowsPrinter(name) => windows_key("windows_raw", name),
        Target::WindowsDriver(d) => windows_key("windows_driver", &d.printer),
        Target::Dir(dir) => {
            // Without a slash at the end, a doubled one or a `/./`.
            let dir: PathBuf = dir.components().collect();
            format!("file:{}", dir.display())
        }
    }
}

/// The key of a valid `host:port`: every way to write one address gives one. An IP address is
/// written as the standard library writes it, a host name in lower case without the dot of a full
/// name, the port as a number. A host name is not resolved: it and its IP address are two keys.
fn tcp_key(address: &str) -> String {
    let (host, port) = address.rsplit_once(':').unwrap_or((address, ""));
    let port = port
        .parse::<u16>()
        .map_or(port.to_string(), |p| p.to_string());
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    match bare.parse::<IpAddr>().map(|ip| ip.to_canonical()) {
        Ok(IpAddr::V4(ip)) => format!("tcp:{ip}:{port}"),
        Ok(IpAddr::V6(ip)) => format!("tcp:[{ip}]:{port}"),
        Err(_) => {
            let name = host.strip_suffix('.').unwrap_or(host).to_lowercase();
            format!("tcp:{name}:{port}")
        }
    }
}

/// A Windows printer's key: Windows does not tell capitals from small letters in a printer's name.
fn windows_key(kind: &str, printer: &str) -> String {
    if printer == DEFAULT_PRINTER {
        format!("{kind}:{DEFAULT_PRINTER}")
    } else {
        format!("{kind}:{}", printer.to_lowercase())
    }
}

/// The most characters of what a printer is called by: a key is kept and shown.
const HOST_MAX: usize = 253;
const WINDOWS_NAME_MAX: usize = 260;
const DIR_MAX: usize = 1024;
const PORT_MAX: usize = 255;

fn at_most(field: &str, value: &str, max: usize) -> Result<(), String> {
    if value.chars().count() > max {
        return Err(format!("{field} is longer than {max} characters"));
    }
    Ok(())
}

/// Not empty, no control characters.
fn plain(field: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{field} is empty"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{field} {value:?} has a control character"));
    }
    Ok(())
}

fn connection(c: &Connection, host: Host) -> Result<Place, String> {
    let (method, target) = match c {
        Connection::Tcp(Tcp { address }) => {
            let host = address
                .rsplit_once(':')
                .map_or(&**address, |(host, _)| host);
            at_most("the host of address", host, HOST_MAX)?;
            if !valid_address(address) || address.chars().any(char::is_control) {
                return Err(format!(
                    "address {address:?} is not host:port (for example \"192.0.2.10:9100\")"
                ));
            }
            (Method::EscposTcp, Target::Tcp(address.clone()))
        }
        Connection::WindowsRaw(w) => {
            at_most("printer", &w.printer, WINDOWS_NAME_MAX)?;
            valid_windows_printer(&w.printer)?;
            (
                Method::WindowsRaw,
                Target::WindowsPrinter(w.printer.clone()),
            )
        }
        Connection::WindowsDriver(w) => {
            at_most("printer", &w.printer, WINDOWS_NAME_MAX)?;
            valid_windows_printer(&w.printer)?;
            if let Some(font) = &w.font {
                valid_font(font)?;
            }
            let settings = DriverSettings {
                printer: w.printer.clone(),
                font: w.font.clone(),
                margin_left: margin("margin_left_mm", w.margin_left_mm)?,
                margin_right: margin("margin_right_mm", w.margin_right_mm)?,
            };
            (Method::WindowsDriver, Target::WindowsDriver(settings))
        }
        Connection::File(f) => {
            at_most("dir", &f.dir, DIR_MAX)?;
            plain("dir", &f.dir)?;
            (Method::File, Target::Dir(f.dir.clone().into()))
        }
        Connection::Serial(s) => {
            serial(s, host.platform)?;
            let port = match host.platform {
                Platform::Windows => s.port.clone(),
                Platform::Other(_) => real_port(&s.port),
            };
            (Method::Serial, Target::Serial(port))
        }
        Connection::Usb(u) => {
            for (field, value) in [("serial", &u.serial), ("port_path", &u.port_path)] {
                if let Some(value) = value {
                    at_most(field, value, PORT_MAX)?;
                    plain(field, value)?;
                }
            }
            (Method::Usb, Target::Usb(u.into()))
        }
    };
    if host.windows_service && target.is_the_default_printer() {
        return Err(format!(
            "printer = \"{DEFAULT_PRINTER}\": this service runs as a Windows service, under the \
             system account, which has no default printer: use the session mode (print-service \
             session) or give the Windows printer's name"
        ));
    }
    Ok(Place {
        key: key_of(&target, host.platform),
        method,
        target,
    })
}

/// The port that `port` leads to now: a lasting name (`/dev/serial/by-id/…`) is a link to it, and one
/// port is one printer whatever it is called by. Both the key and what is opened come from it, so
/// that the printer of `/dev/ttyUSB0` never prints to where a link leads by then. A port that is not
/// there now is known by the name it was given.
fn real_port(port: &str) -> String {
    let real = std::fs::canonicalize(port).ok();
    let real = real.and_then(|p| p.into_os_string().into_string().ok());
    real.unwrap_or_else(|| port.to_string())
}

fn serial(s: &v2::Serial, platform: Platform) -> Result<(), String> {
    let com = |p: &str| {
        let digits = p.get(3..).unwrap_or_default();
        p.get(..3).is_some_and(|c| c.eq_ignore_ascii_case("COM"))
            && !digits.is_empty()
            && digits.chars().all(|c| c.is_ascii_digit())
    };
    let device = |p: &str| p.strip_prefix("/dev/").is_some_and(|rest| !rest.is_empty());
    at_most("port", &s.port, PORT_MAX)?;
    plain("port", &s.port)?;
    if !com(&s.port) && !device(&s.port) {
        return Err(format!(
            "port {:?} is not a serial port (for example \"COM3\" or \"/dev/ttyS0\")",
            s.port
        ));
    }
    // A right name of the other system's.
    let (here, form) = match platform {
        Platform::Windows => (com(&s.port), "on Windows it is COM and a number, \"COM3\""),
        Platform::Other(_) => (
            device(&s.port),
            "on this system it is a path, \"/dev/ttyS0\"",
        ),
    };
    if !here {
        return Err(format!(
            "port {:?} is not a serial port of the computer this service runs on: {form}",
            s.port
        ));
    }
    if !v2::BAUD_RATES.contains(&s.baud) {
        let known: Vec<String> = v2::BAUD_RATES.iter().map(u32::to_string).collect();
        return Err(format!(
            "baud {} is not one of {}",
            s.baud,
            known.join(", ")
        ));
    }
    if let Some(n) = s.data_bits.filter(|n| !(7..=8).contains(n)) {
        return Err(format!("data_bits {n} is not 7 or 8"));
    }
    if let Some(n) = s.stop_bits.filter(|n| !(1..=2).contains(n)) {
        return Err(format!("stop_bits {n} is not 1 or 2"));
    }
    let allowed = v2::OPEN_TIMEOUT_MS;
    if let Some(n) = s.open_timeout_ms.filter(|n| !allowed.contains(n)) {
        return Err(format!(
            "open_timeout_ms {n} is outside {}..={}",
            allowed.start(),
            allowed.end()
        ));
    }
    Ok(())
}

/// The profile over its base. `drawn`: the printer's Windows driver draws the page.
fn capabilities(p: &Profile, drawn: bool, fonts: &Fonts) -> Result<Capabilities, String> {
    let draws_what_lacks = p.unencodable == Some(Unencodable::Draw);
    if drawn {
        for (key, given) in [
            ("code_page", p.code_page.is_some()),
            ("code_page_number", p.code_page_number.is_some()),
            ("dots_per_line", p.dots_per_line.is_some()),
            ("print_area_dots", p.print_area_dots.is_some()),
            ("cut", p.cut.is_some()),
            ("qr", p.qr.is_some()),
            ("qr_size", p.qr_size.is_some()),
            ("barcode", p.barcode.is_some()),
            ("drawer", p.drawer.is_some()),
            ("beep", p.beep.is_some()),
            ("density_command", p.density_command.is_some()),
            ("density", p.density.is_some()),
            ("cut_after", p.cut_after.is_some()),
            ("text", p.text.is_some()),
            ("text_font", p.text_font.is_some()),
            ("text_font_bold", p.text_font_bold.is_some()),
            ("unencodable \"draw\"", draws_what_lacks),
        ] {
            if given {
                return Err(format!(
                    "{key} is not for a windows_driver connection (the printer's driver draws \
                     every letter, and cuts and opens a drawer by its own settings)"
                ));
            }
        }
        let mut caps = Capabilities::for_driver(p.base, p.chars_per_line)?;
        of_every_printer(p, &mut caps)?;
        return Ok(caps);
    }
    let qr = p.qr.map(|qr| match qr {
        v2::Qr::Native | v2::Qr::Raster | v2::Qr::BitImage => print_contract::Qr::Native,
        v2::Qr::None => print_contract::Qr::None,
    });
    let overrides = Overrides {
        chars_per_line: p.chars_per_line,
        code_page: p.code_page.clone(),
        code_page_number: p.code_page_number,
        cut: p.cut,
        qr,
        drawer: p.drawer,
    };
    let mut caps = Capabilities::build(p.base, &overrides)?;
    if let Some(size) = p.qr_size {
        if !QR_SIZES.contains(&size) {
            return Err(format!("qr_size {size} is outside 1..=16"));
        }
        caps.qr_size = size;
    }
    of_every_printer(p, &mut caps)?;
    caps.stored_logo = p.stored_logo.unwrap_or_default();
    if let Some(n) = p.dots_per_line {
        caps.dots_per_line = within("dots_per_line", n, &DOTS_PER_LINE)?;
    }
    caps.print_area_dots = print_area(p, caps.dots_per_line)?;
    caps.picture = match p.qr {
        Some(v2::Qr::Raster) => Some(Way::Raster),
        Some(v2::Qr::BitImage) => Some(Way::BitImage),
        Some(v2::Qr::Native | v2::Qr::None) | None => None,
    };
    caps.barcode = p.barcode.unwrap_or_default();
    caps.beep = p.beep.unwrap_or_default();
    caps.density = density(p)?;
    let (key, which) = match p.text.unwrap_or_default() {
        TextRender::Service => ("text \"service\"", Which::All),
        TextRender::Printer if draws_what_lacks => ("unencodable \"draw\"", Which::Lacking),
        TextRender::Printer => ("", Which::None),
    };
    if which != Which::None && caps.image == Images::None {
        return Err(format!(
            "{key} needs a printer that prints pictures, and this one has image \"none\""
        ));
    }
    caps.drawn = which;
    caps.mono = fonts.mono(p.text_font.as_deref(), p.text_font_bold.as_deref())?;
    Ok(caps)
}

/// The width of the paper the printer is told. A tape of 58 mm may be in a printer of 80 mm, which
/// then centres by its own width: it is told the one the service draws in, `dots_per_line` (the
/// profile's or the base's). One of 80 mm is as wide as the printer.
fn print_area(p: &Profile, dots_per_line: u16) -> Result<Option<u16>, String> {
    let dots = p.print_area_dots.unwrap_or(match p.base {
        Base::Mm58 => dots_per_line,
        Base::Mm80 => 0,
    });
    if dots == 0 {
        return Ok(None);
    }
    let dots = within("print_area_dots", dots, &DOTS_PER_LINE);
    dots.map(Some)
        .map_err(|e| format!("{e} (0: the printer is not told it)"))
}

fn within(field: &str, n: u16, allowed: &RangeInclusive<u16>) -> Result<u16, String> {
    if !allowed.contains(&n) {
        return Err(format!(
            "{field} {n} is outside {}..={}",
            allowed.start(),
            allowed.end()
        ));
    }
    Ok(n)
}

/// What a printer has whose driver draws its jobs, too.
fn of_every_printer(p: &Profile, caps: &mut Capabilities) -> Result<(), String> {
    if let Some(n) = p.chars_per_line_condensed {
        caps.chars_per_line_condensed = within("chars_per_line_condensed", n, &CHARS_PER_LINE)?;
    }
    if let Some(n) = p.max_text_scale {
        let scales = u16::from(*TEXT_SCALES.start())..=u16::from(*TEXT_SCALES.end());
        within("max_text_scale", n.into(), &scales)?;
        caps.max_text_scale = n;
    }
    caps.image = p.image.unwrap_or_default();
    Ok(())
}

fn density(p: &Profile) -> Result<Option<(v2::DensityCommand, i16)>, String> {
    let command = p.density_command.unwrap_or_default();
    match (command.range(), p.density) {
        (None, None) => Ok(None),
        (None, Some(n)) => Err(format!(
            "density {n} needs a density_command: how this printer is told it"
        )),
        (Some(_), None) => Err("density is missing: density_command needs one".into()),
        (Some(range), Some(n)) if !range.contains(&n) => Err(format!(
            "density {n} is outside {}..={}, what its density_command takes",
            range.start(),
            range.end()
        )),
        (Some(_), Some(n)) => Ok(Some((command, n))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key_on(platform: Platform, connection: Value) -> Result<String, String> {
        let printer = json!({"connection": connection, "profile": {"base": "80mm"}});
        let host = Host {
            platform,
            windows_service: false,
        };
        let printer = read(Some(&printer)).unwrap();
        let checked = describe(&printer, host, &Fonts::default()).map_err(|e| e.text)?;
        Ok(checked.place.key)
    }

    fn key(connection: Value) -> String {
        key_on(Platform::THIS, connection).unwrap()
    }

    #[test]
    fn a_serial_port_is_named_as_its_own_system_names_it() {
        const LINUX: Platform = Platform::Other("linux");
        let key = |platform, port: &str| {
            key_on(
                platform,
                json!({"kind": "serial", "port": port, "baud": 9600}),
            )
        };
        for port in ["COM3", "com3", "Com3"] {
            assert_eq!(key(Platform::Windows, port).unwrap(), "serial:COM3");
            let e = key(LINUX, port).unwrap_err();
            assert!(e.contains("on this system it is a path"), "{e}");
        }
        assert_eq!(key(LINUX, "/dev/ttyS0").unwrap(), "serial:/dev/ttyS0");
        assert_eq!(
            key(LINUX, "/dev/serial/by-id/usb-X").unwrap(),
            "serial:/dev/serial/by-id/usb-X"
        );
        let e = key(Platform::Windows, "/dev/ttyS0").unwrap_err();
        assert!(e.contains("printer.connection: port"), "{e}");
        assert!(e.contains("COM and a number"), "{e}");
    }

    #[test]
    fn the_key_is_the_connections_identity() {
        for (connection, want) in [
            (
                json!({"kind": "tcp", "address": "Printer.Shop:9100"}),
                "tcp:printer.shop:9100",
            ),
            (
                json!({"kind": "tcp", "address": "192.0.2.10:09100"}),
                "tcp:192.0.2.10:9100",
            ),
            (
                json!({"kind": "tcp", "address": "[2001:DB8::1]:9100"}),
                "tcp:[2001:db8::1]:9100",
            ),
            (
                json!({"kind": "tcp", "address": "[2001:0db8:0:0::0001]:9100"}),
                "tcp:[2001:db8::1]:9100",
            ),
            (
                json!({"kind": "tcp", "address": "::1:9100"}),
                "tcp:[::1]:9100",
            ),
            (
                json!({"kind": "tcp", "address": "[::ffff:192.0.2.10]:9100"}),
                "tcp:192.0.2.10:9100",
            ),
            (
                json!({"kind": "tcp", "address": "Printer.Shop.:9100"}),
                "tcp:printer.shop:9100",
            ),
            (
                json!({"kind": "windows_raw", "printer": "Каса POS-80"}),
                "windows_raw:каса pos-80",
            ),
            (
                json!({"kind": "windows_raw", "printer": "@default"}),
                "windows_raw:@default",
            ),
            (
                json!({"kind": "windows_driver", "printer": "POS-80", "font": "Consolas",
                       "margin_left_mm": 1}),
                "windows_driver:pos-80",
            ),
            (
                json!({"kind": "windows_driver", "printer": "@default"}),
                "windows_driver:@default",
            ),
            // The folder is written with the separator of the computer the service runs on.
            #[cfg(not(windows))]
            (json!({"kind": "file", "dir": "/tmp/Out"}), "file:/tmp/Out"),
            #[cfg(windows)]
            (
                json!({"kind": "file", "dir": "C:/tmp/Out"}),
                "file:C:\\tmp\\Out",
            ),
            (
                json!({"kind": "usb", "vendor_id": 1208, "product_id": 514, "serial": "j2",
                       "port_path": "1-1.2", "hold": "keep_open"}),
                r#"usb:04b8:0202:"J2"@"1-1.2""#,
            ),
        ] {
            assert_eq!(key(connection), want);
        }
        let folder = |dir: &str| key(json!({"kind": "file", "dir": dir}));
        let root = if cfg!(windows) { "C:/" } else { "/" };
        let under = |rest: &str| folder(&format!("{root}{rest}"));
        for same in ["tmp/Out/", "tmp//Out", "tmp/./Out/"] {
            assert_eq!(under(same), under("tmp/Out"), "{same}");
        }
        assert_ne!(under("tmp/out"), under("tmp/Out"));
        assert_ne!(under(""), under("tmp"));
    }

    #[test]
    fn a_wrong_field_is_named_and_a_missing_one_is_not_blamed_on_another() {
        let read = |v: Value| {
            read_object::<Connection>(&v, "c", Some("kind"), reason::BAD_PRINTER)
                .unwrap_err()
                .text
        };
        for (connection, want) in [
            (
                json!({"kind": "serial", "baud": "9600", "port": "COM1"}),
                "c.baud: invalid type",
            ),
            (
                json!({"kind": "serial", "baud": 9600, "port": "COM1", "parity": "mark"}),
                "c.parity: unknown variant `mark`",
            ),
            (
                json!({"address": "h:1", "kind": "bluetooth"}),
                "c.kind: unknown variant `bluetooth`",
            ),
            (
                json!({"kind": "serial", "baud": 9600}),
                "c: missing field `port`",
            ),
            (json!({"address": "h:1"}), "c: missing field `kind`"),
            (json!("tcp"), "c: it must be a JSON object"),
        ] {
            let text = read(connection);
            assert!(text.starts_with(want), "want {want:?} in {text:?}");
        }
    }

    #[test]
    fn two_fields_with_the_same_wrong_value_name_the_first() {
        let profile = json!({"base": "80mm", "feed_after": "x", "feed_before": "x"});
        let e = read_object::<Profile>(&profile, "p", None, reason::BAD_PRINTER).unwrap_err();
        assert_eq!(e.code, reason::BAD_PRINTER);
        assert!(e.text.starts_with("p.feed_after: invalid type"), "{e:?}");
    }
}
