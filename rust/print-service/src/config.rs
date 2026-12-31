//! The service's settings: a TOML file (path by `--config`), checked whole at start — or none:
//! the defaults ([`Settings::default`]) and no named printer, for callers that describe the
//! printer in the request (version 2 of the contract).
//!
//! Anything wrong — two printers with one name, an unknown method, a value out of range, a listen
//! address that is no IP address with a port, a method this build does not have — refuses the
//! start with a text that names the entry. Nothing is guessed. Only a KEY this version does not
//! know is passed over, with a warning ([`Settings::ignored`]): a file written for a newer version
//! must not stop the older one it is replaced by. A key that is one letter away from a known one is
//! taken for that one written wrong, and refused.
//!
//! The `[[label_printer]]` entries are read in [`crate::label_printers`].
//!
//! An entry is checked whole first (its keys, its capabilities), then whether this build has its
//! method ([`method_available`]): so the same refusals are seen, and tested, on every platform.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use print_contract::{Base, Cut, Method, Qr};
use serde::de::Visitor;
use serde::{Deserialize, Deserializer};

use crate::caps::{Capabilities, Overrides};
use crate::label_printers::{self, LabelPrinterSettings};
use crate::origins::Origins;
use crate::usb::Wanted;

/// The default listen address: the local computer only, port 9120.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:9120";

/// `printer = "@default"` of a Windows method: the default printer of the Windows account the
/// program runs under, asked of Windows at every job and every look, never remembered. In a
/// person's session on a terminal server it is the printer redirected into that session, whose
/// name changes at every logon.
pub const DEFAULT_PRINTER: &str = "@default";

/// Where a printer's bytes go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `host:port` of a network ESC/POS printer.
    Tcp(String),
    /// A folder (method `file`).
    Dir(PathBuf),
    /// The name of a Windows printer, or [`DEFAULT_PRINTER`] (method `windows_raw`).
    WindowsPrinter(String),
    /// A Windows printer whose driver draws the page (method `windows_driver`).
    WindowsDriver(DriverSettings),
    /// A serial port, by the system's name for it. Only a version 2 request describes one: the
    /// settings have no such method.
    Serial(String),
    /// A USB printer, by what tells it from the others. The settings have no such method either.
    Usb(Wanted),
}

impl Target {
    /// Whether it is [`DEFAULT_PRINTER`], the default printer of a person's session: a Windows
    /// service has none.
    pub fn is_the_default_printer(&self) -> bool {
        match self {
            Target::WindowsPrinter(name) => name == DEFAULT_PRINTER,
            Target::WindowsDriver(d) => d.printer == DEFAULT_PRINTER,
            Target::Tcp(_) | Target::Dir(_) | Target::Serial(_) | Target::Usb(_) => false,
        }
    }

    /// Whether it is a Windows printer by another computer's name, `\\server\printer`.
    pub fn is_on_another_computer(&self) -> bool {
        match self {
            Target::WindowsPrinter(name) => is_remote_name(name),
            Target::WindowsDriver(d) => is_remote_name(&d.printer),
            Target::Tcp(_) | Target::Dir(_) | Target::Serial(_) | Target::Usb(_) => false,
        }
    }
}

fn is_remote_name(printer: &str) -> bool {
    let mut first = printer.trim_start().chars();
    let mut slash = || matches!(first.next(), Some('\\' | '/'));
    slash() && slash()
}

/// A `windows_driver` printer's own settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverSettings {
    /// The Windows printer's name, or [`DEFAULT_PRINTER`].
    pub printer: String,
    /// The font face to draw with; `None`: the first of [`crate::driver::FACES`] that exists.
    pub font: Option<String>,
    /// Margins inside the printable area the driver reports, in tenths of a millimetre (0 to
    /// 100), for a driver that reports more paper than the printer really prints on.
    pub margin_left: u16,
    pub margin_right: u16,
}

/// The operating system a build is for, as far as the output methods care.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    /// Any other, by Rust's name for it (`linux`, `macos`, …).
    Other(&'static str),
}

impl Platform {
    /// The platform this build is for.
    pub const THIS: Platform = if cfg!(windows) {
        Platform::Windows
    } else {
        Platform::Other(std::env::consts::OS)
    };
}

/// Whether a build for `platform` has the output method; `Err` says why not, naming the method
/// and the platform.
pub fn method_available(method: Method, platform: Platform) -> Result<(), String> {
    match (method, platform) {
        (Method::WindowsRaw | Method::WindowsDriver, Platform::Other(os)) => Err(format!(
            "method \"{}\" works only on Windows (this build is for {os})",
            method.name()
        )),
        _ => Ok(()),
    }
}

/// One `[[printer]]` entry, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrinterSettings {
    pub name: String,
    pub method: Method,
    pub target: Target,
    pub caps: Capabilities,
    /// A network printer may be this computer itself: the settings name it, or allow it
    /// (`allow_local_described_printers`).
    pub may_be_here: bool,
}

/// The settings, checked.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// Where the program listens (a run in a person's session has a port of its own instead:
    /// [`crate::session`]).
    pub listen: SocketAddr,
    /// The longest a request may wait (`max_wait_ms`).
    pub max_wait: Duration,
    /// Jobs a printer's queue holds besides the one being printed (`queue_len`).
    pub queue_len: usize,
    /// The most bytes all the queued jobs may have together (`max_queued_bytes`).
    pub max_queued_bytes: usize,
    /// How long a device may take to take one job (`write_timeout_ms`).
    pub write_timeout: Duration,
    /// The same for a font that is loaded into a label printer (`font_write_timeout_ms`): one cut off
    /// in the middle may leave the printer taking the next label for the rest of it.
    pub font_write_timeout: Duration,
    /// What a batch of labels has beside `write_timeout` for each label of it (`label_time_ms`).
    pub label_time: Duration,
    /// How long a stop gives the workers to finish the job in hand (`stop_grace_ms`).
    pub stop_grace: Duration,
    /// May a version 1 request describe its printer (`allow_inline_printer`)?
    pub allow_inline_printer: bool,
    /// May a version 2 request describe its printer (`allow_described_printer`)? It always does:
    /// off, version 2 prints nothing, and only the named printers are left.
    pub allow_described_printer: bool,
    /// How long a printer described in a version 2 request is kept with nothing to do
    /// (`idle_printer_secs`).
    pub idle_printer: Duration,
    /// The most printers described in version 2 requests kept at once
    /// (`max_described_printers`).
    pub max_described_printers: usize,
    /// May a version 2 request describe a folder (connection `file`)? Off: a caller on the
    /// network must not be able to write files (`allow_file_connection`).
    pub allow_file_connection: bool,
    /// May a request describe a network printer that is this computer itself
    /// (`allow_local_described_printers`)? For tests.
    pub allow_local_described_printers: bool,
    /// Are raw jobs taken, the printer's bytes made by the caller (`allow_raw`, and the flag
    /// `--no-raw`)?
    pub allow_raw: bool,
    /// The web pages that may call (`allowed_origins`, and the flag `--allow-origin`).
    pub allowed_origins: Origins,
    /// The Windows session a run in a person's session is in ([`crate::session`]); not a key of
    /// the file.
    pub session: Option<u32>,
    /// The program runs as a Windows service ([`Settings::for_a_service`]); not a key of the file.
    pub windows_service: bool,
    pub log_level: tracing::Level,
    /// The log's file (`log_file`); `None`: the console, or a Windows service's usual place
    /// ([`crate::service`]).
    pub log_file: Option<PathBuf>,
    /// A folder of TrueType fonts for what the service draws (`fonts_dir`), texts of labels and lines of
    /// receipts, beside the built-in ones. It is looked into when it is asked about.
    pub fonts_dir: Option<PathBuf>,
    pub printers: Vec<PrinterSettings>,
    pub label_printers: Vec<LabelPrinterSettings>,
    /// The keys of the file this version does not know, each once: `colour`,
    /// `printer #2 ("kitchen"): colour`.
    pub ignored: Vec<String>,
}

/// The settings that may be given on the command line too, of a run in a console or in a person's
/// session.
#[derive(Debug, Clone, Default, PartialEq, Eq, clap::Args)]
pub struct Flags {
    /// Let the web pages of this origin call (a trading program that runs in a browser), beside
    /// those of the settings' `allowed_origins`; may be given several times. "*": any page.
    #[arg(long, value_name = "SCHEME://HOST[:PORT]")]
    pub allow_origin: Vec<String>,
    /// Take no raw jobs (`POST /v2/raw`: the printer's bytes made by the calling program).
    #[arg(long)]
    pub no_raw: bool,
}

/// A refused start, with the reason in words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsError(pub String);

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SettingsError {}

fn err(text: impl Into<String>) -> SettingsError {
    SettingsError(text.into())
}

/// Asks a struct's `Deserialize` which keys it reads.
struct Keys(&'static [&'static str]);

impl<'de> Deserializer<'de> for &mut Keys {
    type Error = serde::de::value::Error;

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.0 = fields;
        self.deserialize_any(visitor)
    }

    fn deserialize_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Self::Error> {
        Err(serde::de::Error::custom("only the keys were asked for"))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf option unit
        unit_struct newtype_struct seq tuple tuple_struct map enum identifier ignored_any
    }
}

/// The keys that `T` reads.
pub(crate) fn keys_of<'de, T: Deserialize<'de>>() -> &'static [&'static str] {
    let mut known = Keys(&[]);
    let _ = T::deserialize(&mut known);
    known.0
}

/// The keys of `table` that are not among the `known`. `Err`: one of them is a known key with one
/// letter wrong — passed over, it would leave that key's default in force without a word.
pub(crate) fn unknown_keys(table: &toml::Table, known: &[&str]) -> Result<Vec<String>, String> {
    let mut unknown = Vec::new();
    for key in table.keys().filter(|k| !known.contains(&k.as_str())) {
        if let Some(meant) = known.iter().find(|k| one_edit_away(key, k)) {
            return Err(format!("{key}: did you mean {meant}?"));
        }
        unknown.push(key.clone());
    }
    Ok(unknown)
}

/// One letter more, one less, another one, or two neighbours the other way round.
fn one_edit_away(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let same = |(x, y): &(&char, &char)| x == y;
    let start = a.iter().zip(&b).take_while(same).count();
    let (a, b) = (&a[start..], &b[start..]);
    let end = a.iter().rev().zip(b.iter().rev()).take_while(same).count();
    match (&a[..a.len() - end], &b[..b.len() - end]) {
        ([_], []) | ([], [_]) | ([_], [_]) => true,
        ([x, y], [z, w]) => (x, y) == (w, z),
        _ => false,
    }
}

#[derive(Deserialize)]
struct RawSettings {
    #[serde(default = "default_listen")]
    listen: String,
    #[serde(default = "default_max_wait_ms")]
    max_wait_ms: u64,
    #[serde(default = "default_queue_len")]
    queue_len: usize,
    #[serde(default = "default_max_queued_bytes")]
    max_queued_bytes: usize,
    #[serde(default = "default_write_timeout_ms")]
    write_timeout_ms: u64,
    #[serde(default = "default_font_write_timeout_ms")]
    font_write_timeout_ms: u64,
    #[serde(default = "default_label_time_ms")]
    label_time_ms: u64,
    #[serde(default = "default_stop_grace_ms")]
    stop_grace_ms: u64,
    #[serde(default)]
    allow_inline_printer: bool,
    #[serde(default = "allowed")]
    allow_described_printer: bool,
    #[serde(default = "default_idle_printer_secs")]
    idle_printer_secs: u64,
    #[serde(default = "default_max_described_printers")]
    max_described_printers: usize,
    #[serde(default)]
    allow_file_connection: bool,
    #[serde(default)]
    allow_local_described_printers: bool,
    #[serde(default = "allowed")]
    allow_raw: bool,
    #[serde(default)]
    allowed_origins: Vec<String>,
    #[serde(default = "default_log_level")]
    log_level: String,
    #[serde(default)]
    log_file: Option<PathBuf>,
    #[serde(default)]
    fonts_dir: Option<PathBuf>,
    #[serde(default)]
    printer: Vec<toml::Value>,
    #[serde(default)]
    label_printer: Vec<toml::Value>,
}

fn default_listen() -> String {
    DEFAULT_LISTEN.to_string()
}
fn default_max_wait_ms() -> u64 {
    10_000
}
fn default_queue_len() -> usize {
    50
}
fn default_max_queued_bytes() -> usize {
    64 * 1024 * 1024
}
fn default_write_timeout_ms() -> u64 {
    5_000
}
fn default_font_write_timeout_ms() -> u64 {
    120_000
}
fn default_label_time_ms() -> u64 {
    1_500
}
fn default_stop_grace_ms() -> u64 {
    5_000
}
fn allowed() -> bool {
    true
}
fn default_idle_printer_secs() -> u64 {
    600
}
fn default_max_described_printers() -> usize {
    64
}
fn default_log_level() -> String {
    "info".to_string()
}

#[derive(Deserialize)]
struct RawPrinter {
    name: String,
    method: String,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    dir: Option<PathBuf>,
    #[serde(default)]
    printer: Option<String>,
    base: Base,
    #[serde(default)]
    chars_per_line: Option<u16>,
    #[serde(default)]
    code_page: Option<String>,
    #[serde(default)]
    code_page_number: Option<u8>,
    #[serde(default)]
    cut: Option<Cut>,
    #[serde(default)]
    qr: Option<Qr>,
    #[serde(default)]
    drawer: Option<bool>,
    #[serde(default)]
    font: Option<String>,
    #[serde(default)]
    margin_left_mm: Option<f64>,
    #[serde(default)]
    margin_right_mm: Option<f64>,
}

/// Bounds of the numeric settings.
const MS_RANGE: std::ops::RangeInclusive<u64> = 1..=600_000;
const LABEL_TIME_MAX: u64 = 60_000;
const QUEUE_RANGE: std::ops::RangeInclusive<usize> = 1..=10_000;
/// From 1 MiB, the biggest raw job, to 1 GiB.
const QUEUED_BYTES_RANGE: std::ops::RangeInclusive<usize> = 1_048_576..=1_073_741_824;
const IDLE_RANGE: std::ops::RangeInclusive<u64> = 10..=86_400;
const DESCRIBED_RANGE: std::ops::RangeInclusive<usize> = 1..=1024;
const NAME_MAX: usize = 64;

/// The settings of a start without a settings file: those of an empty one.
impl Default for Settings {
    fn default() -> Settings {
        Settings::from_toml("").expect("an empty settings file is valid")
    }
}

impl Settings {
    pub fn load(path: &Path) -> Result<Settings, SettingsError> {
        Settings::load_on(path, Platform::THIS)
    }

    /// [`Settings::load`] as a build for `platform` checks them.
    pub fn load_on(path: &Path, platform: Platform) -> Result<Settings, SettingsError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| err(format!("cannot read settings {}: {e}", path.display())))?;
        Settings::from_toml_on(&text, platform)
    }

    /// What the log says at the start when the settings name no printer: a person who forgot to
    /// fill the file in then sees why a request that names one is refused. `None`: they do.
    pub fn no_named_printer(&self) -> Option<String> {
        (self.printers.is_empty() && self.label_printers.is_empty()).then(|| {
            let which = match (self.allow_inline_printer, self.allow_described_printer) {
                (true, true) => "",
                (false, true) => " (version 2)",
                (true, false) => " (version 1)",
                (false, false) => {
                    return "no [[printer]] in the settings, and they allow no printer described \
                            in the request: nothing can be printed"
                        .to_string()
                }
            };
            format!(
                "no [[printer]] in the settings: only printers described in the request{which} \
                 can be printed to; a request that names a printer is refused unknown_printer"
            )
        })
    }

    /// These settings with what the command line adds to the file's.
    pub fn with_flags(self, flags: &Flags) -> Result<Settings, SettingsError> {
        let allow_raw = self.allow_raw && !flags.no_raw;
        Ok(Settings {
            allow_raw,
            ..self.with_origins(&flags.allow_origin)?
        })
    }

    /// These settings with the origins of the command line's `--allow-origin` added to the file's.
    pub fn with_origins(self, entries: &[String]) -> Result<Settings, SettingsError> {
        let both = self.allowed_origins.and(entries);
        Ok(Settings {
            allowed_origins: both.map_err(|e| err(format!("--allow-origin: {e}")))?,
            ..self
        })
    }

    /// These settings, for a Windows service, if one may run with them. It runs under its own
    /// account (LocalSystem), outside every person's session: it does not see their printers, so
    /// [`DEFAULT_PRINTER`] would be nobody's. A printer described in a request is held to the same
    /// ([`crate::described`]).
    pub fn for_a_service(self) -> Result<Settings, SettingsError> {
        let default = |p: &PrinterSettings| p.target.is_the_default_printer();
        let receipts = self.printers.iter().position(default);
        let receipts = receipts.map(|i| ("printer", i, &self.printers[i].name));
        let labels = self.label_printers.iter().position(|p| p.is_the_default());
        let labels = labels.map(|i| ("label_printer", i, &self.label_printers[i].name));
        match receipts.or(labels) {
            None => Ok(Settings {
                windows_service: true,
                ..self
            }),
            Some((kind, i, name)) => Err(err(format!(
                "{kind} #{} ({name:?}): printer = \"{DEFAULT_PRINTER}\" is the default printer of a \
                 person's own session, which a Windows service cannot see: give the Windows \
                 printer's name, or run the program in the session (print-service session)",
                i + 1
            ))),
        }
    }

    /// The settings for this build ([`Platform::THIS`]).
    pub fn from_toml(text: &str) -> Result<Settings, SettingsError> {
        Settings::from_toml_on(text, Platform::THIS)
    }

    /// The settings as a build for `platform` checks them.
    pub fn from_toml_on(text: &str, platform: Platform) -> Result<Settings, SettingsError> {
        let wrong = |e: toml::de::Error| err(format!("settings: {}", e.to_string().trim()));
        let raw: RawSettings = toml::from_str(text).map_err(wrong)?;
        let table: toml::Table = toml::from_str(text).map_err(wrong)?;
        let typo = |e: String| err(format!("settings: {e}"));
        let mut ignored = unknown_keys(&table, keys_of::<RawSettings>()).map_err(typo)?;

        let listen: SocketAddr = raw.listen.parse().map_err(|_| {
            err(format!(
                "listen = {:?} is not an IP address with a port (for example {DEFAULT_LISTEN})",
                raw.listen
            ))
        })?;
        for (key, v) in [
            ("max_wait_ms", raw.max_wait_ms),
            ("write_timeout_ms", raw.write_timeout_ms),
            ("font_write_timeout_ms", raw.font_write_timeout_ms),
        ] {
            if !MS_RANGE.contains(&v) {
                return Err(err(format!("{key} = {v} is outside 1..=600000")));
            }
        }
        if raw.stop_grace_ms > *MS_RANGE.end() {
            return Err(err(format!(
                "stop_grace_ms = {} is outside 0..=600000",
                raw.stop_grace_ms
            )));
        }
        if raw.label_time_ms > LABEL_TIME_MAX {
            return Err(err(format!(
                "label_time_ms = {} is outside 0..={LABEL_TIME_MAX}",
                raw.label_time_ms
            )));
        }
        if !QUEUE_RANGE.contains(&raw.queue_len) {
            return Err(err(format!(
                "queue_len = {} is outside 1..=10000",
                raw.queue_len
            )));
        }
        if !QUEUED_BYTES_RANGE.contains(&raw.max_queued_bytes) {
            return Err(err(format!(
                "max_queued_bytes = {} is outside 1048576..=1073741824",
                raw.max_queued_bytes
            )));
        }
        if !IDLE_RANGE.contains(&raw.idle_printer_secs) {
            return Err(err(format!(
                "idle_printer_secs = {} is outside 10..=86400",
                raw.idle_printer_secs
            )));
        }
        if !DESCRIBED_RANGE.contains(&raw.max_described_printers) {
            return Err(err(format!(
                "max_described_printers = {} is outside 1..=1024",
                raw.max_described_printers
            )));
        }
        let allowed_origins = Origins::default()
            .and(&raw.allowed_origins)
            .map_err(|e| err(format!("allowed_origins: {e}")))?;
        let log_level = tracing::Level::from_str(&raw.log_level).map_err(|_| {
            err(format!(
                "log_level = {:?} is not one of error, warn, info, debug, trace",
                raw.log_level
            ))
        })?;
        for (key, path, what) in [
            ("log_file", &raw.log_file, "file"),
            ("fonts_dir", &raw.fonts_dir, "folder"),
        ] {
            if path.as_ref().is_some_and(|p| p.as_os_str().is_empty()) {
                return Err(err(format!(
                    "{key} is empty: give a {what}'s path, or leave the key out"
                )));
            }
        }

        let mut printers: Vec<PrinterSettings> = Vec::new();
        for (i, value) in raw.printer.into_iter().enumerate() {
            let entry = entry_label("printer", i, &value);
            let known = keys_of::<RawPrinter>();
            let unknown = value.as_table().map(|table| unknown_keys(table, known));
            let unknown = unknown.unwrap_or_else(|| Ok(Vec::new()));
            let unknown = unknown.map_err(|e| err(format!("{entry}: {e}")))?;
            let p = printer(value, platform).map_err(|e| wrong_entry(&entry, &e, &unknown))?;
            ignored.extend(unknown.iter().map(|key| format!("{entry}: {key}")));
            if let Some(j) = printers
                .iter()
                .position(|q| q.name.eq_ignore_ascii_case(&p.name))
            {
                return Err(err(format!(
                    "{entry}: two printers named {:?} (entries #{} and #{})",
                    p.name,
                    j + 1,
                    i + 1
                )));
            }
            printers.push(p);
        }

        let mut label_printers: Vec<LabelPrinterSettings> = Vec::new();
        for (i, value) in raw.label_printer.into_iter().enumerate() {
            let entry = entry_label("label_printer", i, &value);
            let toml::Value::Table(mut table) = value else {
                return Err(err(format!("{entry}: it must be a table")));
            };
            let unknown = label_printers::take_unknown(&mut table);
            let unknown = unknown.map_err(|e| err(format!("{entry}: {e}")))?;
            let p = label_printers::read(table, platform);
            let p = p.map_err(|e| wrong_entry(&entry, &e, &unknown))?;
            ignored.extend(unknown.iter().map(|key| format!("{entry}: {key}")));
            let of_a_receipt = printers.iter().map(|q| ("printer", &q.name));
            let of_labels = label_printers.iter().map(|q| ("label_printer", &q.name));
            let mut taken = of_a_receipt.enumerate().chain(of_labels.enumerate());
            let same =
                |(_, (_, name)): &(usize, (&str, &String))| p.name.eq_ignore_ascii_case(name);
            if let Some((j, (kind, name))) = taken.find(same) {
                return Err(err(format!(
                    "{entry}: the name is taken by {kind} #{} ({name:?})",
                    j + 1
                )));
            }
            label_printers.push(p);
        }

        Ok(Settings {
            listen,
            max_wait: Duration::from_millis(raw.max_wait_ms),
            queue_len: raw.queue_len,
            max_queued_bytes: raw.max_queued_bytes,
            write_timeout: Duration::from_millis(raw.write_timeout_ms),
            font_write_timeout: Duration::from_millis(raw.font_write_timeout_ms),
            label_time: Duration::from_millis(raw.label_time_ms),
            stop_grace: Duration::from_millis(raw.stop_grace_ms),
            allow_inline_printer: raw.allow_inline_printer,
            allow_described_printer: raw.allow_described_printer,
            idle_printer: Duration::from_secs(raw.idle_printer_secs),
            max_described_printers: raw.max_described_printers,
            allow_file_connection: raw.allow_file_connection,
            allow_local_described_printers: raw.allow_local_described_printers,
            allow_raw: raw.allow_raw,
            allowed_origins,
            session: None,
            windows_service: false,
            log_level,
            log_file: raw.log_file,
            fonts_dir: raw.fonts_dir,
            printers,
            label_printers,
            ignored,
        })
    }
}

/// What the log says at the start when the service listens beyond this computer; `None` for a
/// loopback address. The service asks nobody who they are.
pub fn open_to_others(listen: SocketAddr) -> Option<String> {
    (!listen.ip().is_loopback()).then(|| {
        format!(
            "listening on {listen}, which is not only this computer: any program that can reach \
             this port can print"
        )
    })
}

/// `log_file` of settings that are refused for something else: a service says why in the file
/// the person will look at.
pub fn log_file_of(text: &str) -> Option<PathBuf> {
    let table: toml::Table = toml::from_str(text).ok()?;
    let path = table.get("log_file")?.as_str()?;
    (!path.is_empty()).then(|| path.into())
}

/// `printer #2 ("kitchen")` — how messages name an entry.
fn entry_label(kind: &str, i: usize, value: &toml::Value) -> String {
    match value.get("name").and_then(toml::Value::as_str) {
        Some(name) => format!("{kind} #{} ({name:?})", i + 1),
        None => format!("{kind} #{}", i + 1),
    }
}

/// `e` of an entry, with its keys that are not known: one written wrong is often the reason, the one
/// that is missing then.
fn wrong_entry(entry: &str, e: &str, unknown: &[String]) -> SettingsError {
    let also = if unknown.is_empty() {
        String::new()
    } else {
        format!(" (and keys not known here: {})", unknown.join(", "))
    };
    err(format!("{entry}: {e}{also}"))
}

/// The name of a printer, if it may be one.
pub(crate) fn check_name(name: &str) -> Result<(), String> {
    if !valid_name(name) {
        return Err(format!(
            "name {name:?}: use 1 to {NAME_MAX} letters, digits, '-', '_' or '.'"
        ));
    }
    Ok(())
}

/// A printer's name is used in URLs: letters, digits, `-`, `_`, `.`; 1 to 64 characters.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `host:port` with a port from 1 to 65535.
pub fn valid_address(address: &str) -> bool {
    match address.rsplit_once(':') {
        Some((host, port)) => {
            !host.is_empty()
                && !host.chars().any(char::is_whitespace)
                && port.parse::<u16>().is_ok_and(|p| p != 0)
        }
        None => false,
    }
}

/// The method by its settings name; `Err` says why it is refused.
pub fn method(name: &str) -> Result<Method, String> {
    match name {
        "escpos_tcp" => Ok(Method::EscposTcp),
        "file" => Ok(Method::File),
        "windows_raw" => Ok(Method::WindowsRaw),
        "windows_driver" => Ok(Method::WindowsDriver),
        other => Err(format!(
            "unknown method {other:?} (known: escpos_tcp, file, windows_raw, windows_driver)"
        )),
    }
}

/// The longest font name Windows takes (`LF_FACESIZE` less its NUL), in UTF-16 units.
pub const FONT_NAME_MAX: usize = 31;

/// A `font = "…"` setting: a face name Windows can take.
pub fn valid_font(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err(format!(
            "font = {name:?} is empty: give a font's name (for example \"Consolas\"), or leave the \
             key out for the usual monospace face"
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(format!("font = {name:?} has a control character"));
    }
    if name.encode_utf16().count() > FONT_NAME_MAX {
        return Err(format!(
            "font = {name:?} is longer than {FONT_NAME_MAX} characters, the most Windows takes \
             for a font's name"
        ));
    }
    Ok(())
}

/// The largest margin of a `windows_driver` printer, in millimetres.
pub const MARGIN_MAX_MM: f64 = 10.0;

/// A `margin_left_mm` / `margin_right_mm` setting, in tenths of a millimetre.
pub fn margin(key: &str, mm: Option<f64>) -> Result<u16, String> {
    let Some(mm) = mm else { return Ok(0) };
    if !mm.is_finite() || !(0.0..=MARGIN_MAX_MM).contains(&mm) {
        return Err(format!("{key} = {mm} is outside 0..=10 (millimetres)"));
    }
    Ok((mm * 10.0).round() as u16)
}

/// The keys that belong to some methods only, with the methods they belong to.
const METHOD_KEYS: [(&str, &[Method]); 11] = [
    ("address", &[Method::EscposTcp]),
    ("dir", &[Method::File]),
    ("printer", &[Method::WindowsRaw, Method::WindowsDriver]),
    ("code_page", ESCPOS_METHODS),
    ("code_page_number", ESCPOS_METHODS),
    ("cut", ESCPOS_METHODS),
    ("qr", ESCPOS_METHODS),
    ("drawer", ESCPOS_METHODS),
    ("font", &[Method::WindowsDriver]),
    ("margin_left_mm", &[Method::WindowsDriver]),
    ("margin_right_mm", &[Method::WindowsDriver]),
];

/// The methods that send the printer its own commands (ESC/POS).
const ESCPOS_METHODS: &[Method] = &[Method::EscposTcp, Method::File, Method::WindowsRaw];

/// `"a"`, `"a" or "b"`, `"a", "b" or "c"`.
fn method_names(methods: &[Method]) -> String {
    let names: Vec<String> = methods
        .iter()
        .map(|m| format!("\"{}\"", m.name()))
        .collect();
    match names.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => names.concat(),
    }
}

/// A Windows printer's name as the settings give it: not empty, no control characters (a NUL
/// would cut the name short on its way to Windows); [`DEFAULT_PRINTER`] only as it is written
/// (another spelling would be looked for as a printer's name).
pub fn valid_windows_printer(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err(format!(
            "printer = {name:?} is empty: give the Windows printer's name (as the system's \
             printer list shows it, for example \"POS-80\")"
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(format!(
            "printer = {name:?} has a control character: give the Windows printer's name"
        ));
    }
    if name != DEFAULT_PRINTER && name.trim().eq_ignore_ascii_case(DEFAULT_PRINTER) {
        return Err(format!(
            "printer = {name:?}: the default printer is written exactly \"{DEFAULT_PRINTER}\""
        ));
    }
    Ok(())
}

fn printer(value: toml::Value, platform: Platform) -> Result<PrinterSettings, String> {
    let raw: RawPrinter = value
        .try_into()
        .map_err(|e: toml::de::Error| e.to_string().trim().to_string())?;
    check_name(&raw.name)?;
    let method = method(&raw.method)?;
    let given = [
        raw.address.is_some(),
        raw.dir.is_some(),
        raw.printer.is_some(),
        raw.code_page.is_some(),
        raw.code_page_number.is_some(),
        raw.cut.is_some(),
        raw.qr.is_some(),
        raw.drawer.is_some(),
        raw.font.is_some(),
        raw.margin_left_mm.is_some(),
        raw.margin_right_mm.is_some(),
    ];
    for ((key, owners), given) in METHOD_KEYS.into_iter().zip(given) {
        if given && !owners.contains(&method) {
            let why = if method == Method::WindowsDriver {
                " (a windows_driver printer's driver draws every letter, and cuts and opens a \
                 drawer by its own settings)"
            } else {
                ""
            };
            return Err(format!(
                "{key} is for method {}, not \"{}\"{why}",
                method_names(owners),
                method.name()
            ));
        }
    }
    let target = match method {
        Method::EscposTcp => {
            let address = raw
                .address
                .ok_or("method \"escpos_tcp\" needs address = \"host:port\"")?;
            if !valid_address(&address) {
                return Err(format!(
                    "address {address:?} is not host:port (for example \"192.0.2.10:9100\")"
                ));
            }
            Target::Tcp(address)
        }
        Method::File => Target::Dir(raw.dir.ok_or("method \"file\" needs dir = \"<folder>\"")?),
        Method::WindowsRaw => {
            let name = raw
                .printer
                .ok_or("method \"windows_raw\" needs printer = \"<the Windows printer's name>\"")?;
            valid_windows_printer(&name)?;
            Target::WindowsPrinter(name)
        }
        Method::WindowsDriver => {
            let name = raw.printer.ok_or(
                "method \"windows_driver\" needs printer = \"<the Windows printer's name>\"",
            )?;
            valid_windows_printer(&name)?;
            if let Some(font) = &raw.font {
                valid_font(font)?;
            }
            Target::WindowsDriver(DriverSettings {
                printer: name,
                font: raw.font,
                margin_left: margin("margin_left_mm", raw.margin_left_mm)?,
                margin_right: margin("margin_right_mm", raw.margin_right_mm)?,
            })
        }
        // `method` above knows no such name: a serial printer is only described in a request.
        Method::Serial => return Err("a serial printer cannot be named in the settings".into()),
        Method::Usb => return Err("a usb printer cannot be named in the settings".into()),
    };
    let caps = if method == Method::WindowsDriver {
        Capabilities::for_driver(raw.base, raw.chars_per_line)?
    } else {
        let overrides = Overrides {
            chars_per_line: raw.chars_per_line,
            code_page: raw.code_page,
            code_page_number: raw.code_page_number,
            cut: raw.cut,
            qr: raw.qr,
            drawer: raw.drawer,
        };
        Capabilities::build(raw.base, &overrides)?
    };
    // Last: the entry itself is right; does this build have its method?
    method_available(method, platform)?;
    Ok(PrinterSettings {
        name: raw.name,
        method,
        target,
        caps,
        may_be_here: true,
    })
}
