//! # The print-service contract
//!
//! `print-service` is a small local program that puts print jobs on paper. A caller (any
//! program, in any language) sends it a job made of neutral print elements — lines of text,
//! left/right pairs, rules, QR codes, paper feed, cut, cash drawer — and names the printer. The
//! service lays the job out for that printer (its width in characters, its code page, what it
//! can do), refuses at once what the printer cannot print, queues the ready bytes and sends them
//! to the device. This crate is the whole wire contract: JSON over local HTTP. You do not need
//! Rust to use it; the types below only describe the JSON.
//!
//! These docs are version 1. Version 2, in which a request describes its printer instead of naming
//! one, is the module [`v2`], on routes of its own.
//!
//! ## Versioning
//!
//! Every request and every answer carries `"schema_version": 1` ([`SCHEMA_VERSION`]). A request
//! with any other value (or none) is refused with reason [`reason::BAD_SCHEMA_VERSION`]. Unknown
//! fields are refused too (never ignored), so a field you send is either understood or reported.
//!
//! ## Printers
//!
//! The service serves many printers. Each printer is a named entry of the service's settings
//! (for example `"front"`, `"kitchen"`); a request names the printer **by name**. Every printer
//! has its own queue and its own worker: a printer that hangs never delays another one.
//!
//! A printer is a set of **capabilities** over a common **base** (`"58mm"` or `"80mm"` paper):
//! width in characters, code page (its name and its number for the printer), cut, QR natively or
//! not, cash drawer. See [`Capabilities`] and the status answer.
//!
//! How the service reaches a printer is its **method** ([`Method`]): `escpos_tcp` (a network
//! printer), `file` (a folder, for tests), `windows_raw` (a printer of the Windows print system,
//! by its Windows name: the same ESC/POS bytes go through its print queue as they are),
//! `windows_driver` (a printer of the Windows print system whose Windows driver draws the page:
//! the service draws the job's text and QR codes on the driver's page — any printer with a
//! Windows driver, whatever its command language). The caller never sees the difference: the
//! same job, the same answers. A method the service's build does not have is refused when the
//! service starts (`windows_raw` and `windows_driver` work only on Windows).
//!
//! ## `windows_driver`: the driver draws the page
//!
//! The job is laid out on the same character grid as for the other methods (same wrapping,
//! same pairs, same rules); the service asks the driver for its printable width and resolution
//! and chooses the character cell so that exactly the printer's `chars_per_line` fit it (a cell
//! twice as high as it is wide), draws each line in a monospace font with every character in its
//! own cell, bold and double sizes included, rules as lines across the grid, and QR codes as
//! whole-pixel squares (its own encoding, error correction M, the text's UTF-8 bytes). It asks
//! the driver for a page as long as the job; a driver that keeps its own page length gets the
//! job on as many pages as it takes — never a line cut through, none lost or printed twice — and
//! the answer says how many (`pages`). No dialog is ever shown, the system's default printer is
//! never changed (and used only by an entry that says `@default`, below), and a printer whose port
//! would ask for a file name is refused.
//!
//! Differences from the methods that send printer commands: text is not limited to a code page
//! (control characters and characters beyond U+FFFF are still refused, `char_not_in_code_page`);
//! `qr` is always available; `cut` and `drawer` are the driver's business (its own "cut at the
//! end of the document" setting) and are reported in `skipped`; the capabilities show
//! `"code_page": "unicode"`, `"code_page_number": 0`. The printer's state carries what the
//! driver said of its page and the font Windows gave ([`DriverPage`]). A QR code that turns out
//! too big for the driver's page at print time (the page was narrower than at acceptance) fails
//! the job with `bad_item`.
//!
//! ## `@default`: the default printer of the account
//!
//! A `windows_raw` or `windows_driver` entry of the settings may say `printer = "@default"`
//! instead of a Windows printer's name: the default printer of the Windows account the program
//! runs under, asked of Windows afresh for every job and every look (on a terminal server a
//! redirected printer's name changes with every logon). The caller names the entry as usual. The
//! answers about such a printer — [`JobAnswer`], [`PrinterStatus`] — name the Windows printer in
//! `system_printer`. No default printer at that moment: the job is `failed` / `device_connect`,
//! the state is `unreachable`, and there is no `system_printer`.
//!
//! **A caller built before `system_printer` cannot read the answers of an `@default` printer**
//! (nor a [`PrinterList`] with one in it): the types of this crate refuse unknown fields, and
//! `schema_version` stays 1. The answers of every other printer are byte for byte what they were.
//! So the print service and its callers on one machine must come from one kit.
//!
//! ## A printer described in the request
//!
//! A printer may also be described right in the request ([`PrinterRef::Inline`]) — only when the
//! service's settings allow it (`allow_inline_printer = true`, off by default); otherwise such a
//! request is refused with [`reason::INLINE_PRINTER_OFF`]. Only an `escpos_tcp` printer can be
//! described that way.
//!
//! ## Routes
//!
//! | route | what |
//! |---|---|
//! | `POST /v1/print` | a print job: body [`PrintRequest`], answer [`JobAnswer`] |
//! | `GET /v1/printers` | every printer's last known state, and the names of the label printers: [`PrinterList`] |
//! | `GET /v1/printers/{name}/status?wait_ms=N` | a fresh look at one printer: [`PrinterStatus`] |
//! | `POST /v1/printers/{name}/test?wait_ms=N` | prints the test sheet: [`JobAnswer`] |
//! | `GET /v1/system/printers?wait_ms=N` | the printers the operating system knows: [`SystemPrinterList`] |
//!
//! An error that is not about a job (unknown printer on the status route, a malformed query, a
//! system printer list that could not be read) is answered with [`ErrorAnswer`]. The HTTP status
//! is only a coarse mirror of the answer; always read the JSON body.
//!
//! Send the body with `Content-Type: application/json`. A `POST` whose type is
//! `application/x-www-form-urlencoded`, `multipart/form-data` or `text/plain` is refused
//! `browser_request`, with a body or without one: a form on any web page can send those. (Some
//! programs put the first of them by themselves: `curl -d`, PowerShell's `Invoke-RestMethod
//! -Method Post`.) Any other type, or none, is taken.
//!
//! | answer | HTTP |
//! |---|---|
//! | `printed`, `queued` | 200 |
//! | `accepted_not_finished` | 202 |
//! | `failed` | 502 |
//! | `refused`: `unknown_printer` | 404 |
//! | `refused`: `inline_printer_off`, `browser_request` | 403 |
//! | `refused`: `queue_full`, `stopping` | 503 |
//! | `refused`: any other reason | 400 |
//! | [`ErrorAnswer`]: `unknown_printer` / `bad_request` / `browser_request` | 404 / 400 / 403 |
//! | [`ErrorAnswer`] of the system printer list: `device_connect` / `device_timeout` | 502 / 504 |
//!
//! ## The system's printers — for a setup page
//!
//! `GET /v1/system/printers` lists the printers the operating system knows (on Windows: its local
//! printers and the printer connections of the user the service runs as), so that a setup page
//! can offer "choose the printer" for a `windows_raw` or `windows_driver` entry: each with its
//! `name` (what goes into the settings' `printer = "…"`), its `driver`, its `port` and whether it
//! is the system's `default`. On a build without such a list the answer is `{"supported": false, "printers": []}`.
//! The wait is bounded like every route (`?wait_ms=`, clamped to the service's maximum); a list
//! that did not come in time is an [`ErrorAnswer`] `device_timeout`, a print system that did not
//! answer one `device_connect`.
//!
//! ## Waiting: the kind of the request decides it
//!
//! * `"mode": "queue"` — "print and forget". The answer comes at once: `queued` (the job is in
//!   the printer's queue) or `refused`.
//! * `"mode": "wait"` — "print and tell me". The answer comes when the device took the bytes
//!   (`printed`) or failed (`failed`), or when `wait_ms` ran out (`accepted_not_finished`: the
//!   job stays in the queue and will still be printed). `wait_ms` is clamped to the service's
//!   maximum (`max_wait_ms`, 10 000 by default); without `wait_ms` the maximum is used.
//! * The status route and the test sheet take `?wait_ms=` the same way. Every wait is bounded.
//!
//! `printed` means the device **took the bytes**. It does not mean the paper came out: the
//! service does not query paper-out or cover-open of the printer itself. By method:
//!
//! * `escpos_tcp` — the connection was made and every byte was written;
//! * `file` — the job's file was written whole;
//! * `windows_raw` — the Windows print queue took the whole job (the spooler accepted the end of
//!   the document: `EndDocPrinter` succeeded). The Windows queue says little about a printer's
//!   failure, so this is what is known when the job is handed over; the printer itself may not
//!   have it yet. In `wait` mode the service then **watches the job in the Windows queue** until
//!   the wait runs out: the job left the queue (or the queue marks it printed / sent to the
//!   printer) → `printed`; it is still there at the end → `accepted_not_finished`, with the
//!   queue's own words in `reason_text` when it shows any (for example `error`, `offline`,
//!   `paper out`, `user intervention`, and the driver's status text). What the queue says never
//!   makes a job `failed` (drivers report such flags unreliably), and the service **never removes
//!   or cancels a job in the Windows queue**: one that is `accepted_not_finished` stays there and
//!   Windows prints it when it can. A job the queue was deleting when it left (someone cancelled
//!   it) is `accepted_not_finished` too, with that said in `reason_text`. In `queue` mode, and for
//!   a repeated `job_id` in `queue` mode, `printed` is the hand-over itself. The document name the
//!   Windows queue shows is the job's `job_id` (never its text), so a person looking at the queue
//!   can tell jobs apart.
//! * `windows_driver` — the same as `windows_raw`: the Windows print queue took the whole drawn
//!   document (`EndDoc` succeeded), and in `wait` mode the job is then watched in the queue the
//!   same way. The answer also says how many pages the drawing took (`pages`).
//!
//! A `failed` job is **not** retried by the service. To print again, send a new request. For
//! `windows_raw` and `windows_driver`, a `device_timeout` means the service stopped waiting for
//! the Windows queue; if the queue had already begun taking the job, it may still take and print
//! it later — look at the Windows queue before sending the job again. A document the service had
//! begun is always ended, never cancelled: what was drawn or written of it may still print.
//!
//! ## Job ids — against a network retry only
//!
//! `job_id` is optional (1 to 128 characters). When the same `job_id` for the same printer comes
//! again while the service remembers it, the job is **not** printed again. A repeat is judged by the
//! id alone, whatever the job carries; a deliberate reprint needs a new id. A printer of the
//! settings has its last 200 accepted jobs remembered; the printers that requests describe share the
//! service's last 2000 job ids. The answer is the first job's outcome as known now (`duplicate: true`). In `wait` mode
//! the repeat waits for the first job like the first request would. This memory is **in the
//! service's memory only**: a restart forgets it. Only accepted jobs are remembered — a refused
//! request (for example `queue_full`) can be sent again with the same id. Without a `job_id` the
//! service makes one up for the answer.
//!
//! The queues are in memory too: a restart of the service drops the jobs that were queued and
//! not yet printed.
//!
//! ## Items
//!
//! A job is a list of items; each has a `kind`. An unknown `kind` is refused
//! ([`reason::UNKNOWN_ITEM`], naming the kind and the item's index) — never skipped.
//!
//! | kind | fields | what it prints |
//! |---|---|---|
//! | `text` | `text`, `align` (`left`/`center`/`right`, default `left`), `bold` (default `false`), `size` (`normal`/`double_height`/`double_width`/`double`, default `normal`) | the text, word-wrapped to the printer's width (halved for double width); `"\n"` starts a new line |
//! | `pair` | `left`, `right`, `bold` | one line: `left` at the left edge, `right` at the right edge (at least one space between). A `left` that does not fit wraps; `right` stays on the last line. Only when `right` is so long that not even one character of `left` and a space fit beside it, `right` goes right-aligned on its own line(s) |
//! | `rule` | `ch` (one character, default `"-"`) | a full-width line of that character |
//! | `qr` | `data` (1 to 2331 bytes as UTF-8), `size` (module size 1 to 16, optional) | a QR code (model 2, error correction M), centred |
//! | `feed` | `lines` (0 to 255) | paper feed |
//! | `cut` | — | a paper cut (the printer feeds the paper to its cutter first) |
//! | `drawer` | — | a cash drawer pulse |
//!
//! Width is counted in characters: every letter, Cyrillic included, is one character. Text is
//! wrapped at spaces; a word longer than the line is cut into pieces.
//!
//! ## What the printer cannot do — refused at once, in every mode
//!
//! The job is laid out when the service **accepts** it, against the named printer's
//! capabilities, so a job that cannot be printed is refused before it is queued:
//!
//! * a character the printer's code page does not have (or a control character other than
//!   `"\n"` in `text`) → [`reason::CHAR_NOT_IN_CODE_PAGE`] with `item_index` and `character` —
//!   never a silent `?`. For example `cp866` has no Ukrainian `і` `І` `ґ` `Ґ`; `cp1125` and
//!   `cp1251` have them;
//! * a `qr` on a printer without QR → [`reason::QR_NOT_SUPPORTED`].
//!
//! `cut` and `drawer` on a printer without a cutter / drawer are **skipped** (they are device
//! niceties): the job prints, and the answer lists them in `skipped`.
//!
//! ## Reason codes
//!
//! Stable strings; new ones may be added, the meaning of these does not change. All of them are
//! in [`reason::ALL`].
//!
//! | code | outcome | meaning |
//! |---|---|---|
//! | `bad_request` | refused | the body is not the JSON described here (not JSON, a missing or unknown field, a wrong type, an empty job, a bad `job_id` or `wait_ms`) |
//! | `bad_schema_version` | refused | `schema_version` is missing or not 1 |
//! | `unknown_printer` | refused | no printer of that name |
//! | `inline_printer_off` | refused | a printer described in the request, while the settings do not allow it |
//! | `bad_printer` | refused | a printer described in the request is not valid (method, address, capabilities) |
//! | `unknown_item` | refused | an item `kind` this version does not know |
//! | `bad_item` | refused | an item's fields are not valid (for example `rule.ch` of two characters, an empty `qr.data`; for `windows_driver`, a QR code too big for the page even with the smallest modules — `failed` when that is found only at print time) |
//! | `char_not_in_code_page` | refused | a character the printer's code page does not have (for `windows_driver`: a control character or one beyond U+FFFF) |
//! | `qr_not_supported` | refused | a `qr` item on a printer without QR |
//! | `queue_full` | refused | the printer's queue is full; try again later |
//! | `stopping` | refused | the service is stopping and accepts nothing new |
//! | `browser_request` | refused | the request comes from a web page (by its `Origin` or `Sec-Fetch-Site` header, or it is an `OPTIONS`) whose origin the settings do not allow (`allowed_origins`, none by default; the rules: [`v2`], "Who may call"), or its `Content-Type` is one a form sends. On every route, before anything else of the request is read |
//! | `device_connect` | failed | could not reach the device (connection refused, folder missing; no Windows printer of that name, no default printer for `@default`, the Windows print spooler does not answer, a Windows queue that would not start the document; for `windows_driver` also: its driver gave no page or font, its page is too narrow for the grid, its port would ask for a file name) |
//! | `device_write` | failed | the device took part of the job and then failed (for `windows_raw`: writing into the queue or ending the document failed; for `windows_driver`: drawing, a page's end or the document's end failed — the part already given may still print) |
//! | `device_timeout` | failed | the device did not take the whole job within the device timeout |
//!
//! For `windows_raw` and `windows_driver` the `reason_text` of a failure (and the printer's
//! `last_error`) names the Windows call that failed and carries the Windows error number and its
//! text.
//!
//! ## Example
//!
//! ```json
//! POST /v1/print
//! {
//!   "schema_version": 1,
//!   "printer": "front",
//!   "mode": "wait",
//!   "wait_ms": 3000,
//!   "job_id": "order-1042",
//!   "items": [
//!     {"kind": "text", "text": "SHOP", "align": "center", "bold": true, "size": "double"},
//!     {"kind": "rule", "ch": "="},
//!     {"kind": "pair", "left": "Bread", "right": "25.00"},
//!     {"kind": "qr", "data": "https://example.com/r/1042"},
//!     {"kind": "feed", "lines": 3},
//!     {"kind": "cut"}
//!   ]
//! }
//!
//! 200 {"schema_version": 1, "outcome": "printed", "job_id": "order-1042"}
//! ```

use serde::{Deserialize, Serialize};

pub mod v2;

/// The schema version of version 1 (version 2 is [`v2`]). Every request and answer carries it.
pub const SCHEMA_VERSION: u32 = 1;

/// The longest `job_id`, in characters.
pub const MAX_JOB_ID_CHARS: usize = 128;

/// The longest `qr.data`, in bytes (UTF-8): QR model 2, byte mode, error correction M.
pub const MAX_QR_DATA_BYTES: usize = 2331;

/// The stable reason codes of [`JobAnswer::reason_code`] and [`ErrorAnswer::reason_code`].
pub mod reason {
    /// The body is not the JSON of this contract.
    pub const BAD_REQUEST: &str = "bad_request";
    /// `schema_version` is missing or not [`crate::SCHEMA_VERSION`].
    pub const BAD_SCHEMA_VERSION: &str = "bad_schema_version";
    /// No printer of that name.
    pub const UNKNOWN_PRINTER: &str = "unknown_printer";
    /// A printer described in the request while the settings do not allow it.
    pub const INLINE_PRINTER_OFF: &str = "inline_printer_off";
    /// A printer described in the request is not valid.
    pub const BAD_PRINTER: &str = "bad_printer";
    /// An item `kind` this version does not know.
    pub const UNKNOWN_ITEM: &str = "unknown_item";
    /// An item's fields are not valid.
    pub const BAD_ITEM: &str = "bad_item";
    /// A character the printer's code page does not have.
    pub const CHAR_NOT_IN_CODE_PAGE: &str = "char_not_in_code_page";
    /// A `qr` item on a printer without QR.
    pub const QR_NOT_SUPPORTED: &str = "qr_not_supported";
    /// The printer's queue is full.
    pub const QUEUE_FULL: &str = "queue_full";
    /// The service is stopping.
    pub const STOPPING: &str = "stopping";
    /// The request comes from a web page that may not call.
    pub const BROWSER_REQUEST: &str = "browser_request";
    /// Could not reach the device.
    pub const DEVICE_CONNECT: &str = "device_connect";
    /// The device failed while taking the job.
    pub const DEVICE_WRITE: &str = "device_write";
    /// The device did not take the whole job within the device timeout.
    pub const DEVICE_TIMEOUT: &str = "device_timeout";

    /// Every reason code of this version.
    pub const ALL: &[&str] = &[
        BAD_REQUEST,
        BAD_SCHEMA_VERSION,
        UNKNOWN_PRINTER,
        INLINE_PRINTER_OFF,
        BAD_PRINTER,
        UNKNOWN_ITEM,
        BAD_ITEM,
        CHAR_NOT_IN_CODE_PAGE,
        QR_NOT_SUPPORTED,
        QUEUE_FULL,
        STOPPING,
        BROWSER_REQUEST,
        DEVICE_CONNECT,
        DEVICE_WRITE,
        DEVICE_TIMEOUT,
    ];
}

/// The item kinds this version knows (the `kind` field of an [`Item`]).
pub const ITEM_KINDS: &[&str] = &["text", "pair", "rule", "qr", "feed", "cut", "drawer"];

/// `POST /v1/print`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintRequest {
    pub schema_version: u32,
    pub printer: PrinterRef,
    pub mode: Mode,
    /// `wait` mode only: how long to wait, in milliseconds (clamped to the service's maximum).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
    /// Against a network retry (see the crate docs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    pub items: Vec<Item>,
}

/// Which printer: a name from the service's settings (`"front"`), or a description
/// (`{"method": "escpos_tcp", "address": "192.0.2.10:9100", "base": "80mm"}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PrinterRef {
    Name(String),
    Inline(InlinePrinter),
}

/// A printer described in the request. Only `escpos_tcp` may be described this way. The
/// optional fields override the base like the same keys of the service's settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InlinePrinter {
    pub method: Method,
    /// `host:port` of a network ESC/POS printer (usually port 9100).
    pub address: String,
    pub base: Base,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chars_per_line: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_page: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_page_number: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut: Option<Cut>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qr: Option<Qr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drawer: Option<bool>,
}

/// How the request waits (see the crate docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Print and tell me.
    Wait,
    /// Print and forget.
    Queue,
}

/// How the service talks to a printer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    /// ESC/POS commands over a TCP connection (a network printer, usually port 9100).
    EscposTcp,
    /// The bytes are written as one file per job into a folder (for tests and diagnostics).
    File,
    /// A printer of the Windows print system, by its Windows name: the service's ESC/POS bytes
    /// go through its print queue as they are (data type `RAW`). Windows only.
    WindowsRaw,
    /// A printer of the Windows print system whose driver draws the page: the service draws the
    /// job's text and QR codes on the driver's page. Windows only.
    WindowsDriver,
    /// ESC/POS commands over a serial port. Version 2 only ([`v2::Serial`]): the settings have no
    /// such method, and no version 1 answer names it: the refusal of an unknown method lists the
    /// four above, as it always did, so this one is not read either.
    #[serde(skip_deserializing)]
    Serial,
    /// ESC/POS commands to a USB printer directly. Version 2 only ([`v2::Usb`]), as `Serial`.
    #[serde(skip_deserializing)]
    Usb,
}

impl Method {
    /// The method as it is written in JSON and in the service's settings.
    pub fn name(self) -> &'static str {
        match self {
            Method::EscposTcp => "escpos_tcp",
            Method::File => "file",
            Method::WindowsRaw => "windows_raw",
            Method::WindowsDriver => "windows_driver",
            Method::Serial => "serial",
            Method::Usb => "usb",
        }
    }
}

/// The paper the printer's base is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Base {
    #[serde(rename = "58mm")]
    Mm58,
    #[serde(rename = "80mm")]
    Mm80,
}

/// The printer's cutter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cut {
    None,
    Partial,
    Full,
}

/// Whether the printer draws QR codes itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Qr {
    Native,
    None,
}

/// One print element. The JSON form carries the kind in `kind`: `{"kind": "text", ...}`.
/// `cut` and `drawer` have no fields (`{"kind": "cut"}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Item {
    Text {
        text: String,
        #[serde(default)]
        align: Align,
        #[serde(default)]
        bold: bool,
        #[serde(default)]
        size: Size,
    },
    Pair {
        left: String,
        right: String,
        #[serde(default)]
        bold: bool,
    },
    Rule {
        #[serde(default = "default_rule_ch")]
        ch: String,
    },
    Qr {
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u8>,
    },
    Feed {
        lines: u8,
    },
    // Empty struct variants, not unit variants: serde ignores extra fields of a unit variant of
    // an internally tagged enum, and this contract refuses unknown fields everywhere.
    Cut {},
    Drawer {},
}

fn default_rule_ch() -> String {
    "-".to_string()
}

impl Item {
    /// The item's `kind` as it is written in JSON.
    pub fn kind(&self) -> &'static str {
        match self {
            Item::Text { .. } => "text",
            Item::Pair { .. } => "pair",
            Item::Rule { .. } => "rule",
            Item::Qr { .. } => "qr",
            Item::Feed { .. } => "feed",
            Item::Cut {} => "cut",
            Item::Drawer {} => "drawer",
        }
    }
}

/// Horizontal placement of a `text` item.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
}

/// Character size of a `text` item. Double width halves the characters per line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Size {
    #[default]
    Normal,
    DoubleHeight,
    DoubleWidth,
    Double,
}

/// The outcome of a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The device took the bytes.
    Printed,
    /// `queue` mode: the job is in the printer's queue.
    Queued,
    /// `wait` mode: the wait ran out; the job stays in the queue and will be printed.
    AcceptedNotFinished,
    /// Not accepted; see `reason_code`. Nothing was queued.
    Refused,
    /// The device failed; see `reason_code`. The service does not retry it.
    Failed,
}

/// The answer about a job (`POST /v1/print`, `POST /v1/printers/{name}/test`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobAnswer {
    pub schema_version: u32,
    pub outcome: Outcome,
    /// One of [`reason`] for `refused` and `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    /// Human-readable detail (English). Not for parsing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_text: Option<String>,
    /// The caller's `job_id`, or one the service made up.
    pub job_id: String,
    /// The index (from 0) of the item a refusal is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_index: Option<usize>,
    /// The character a `char_not_in_code_page` refusal is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character: Option<String>,
    /// Items that were skipped because the printer cannot do them (`cut`, `drawer`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedItem>,
    /// `true` when this request repeated an accepted `job_id`: nothing new was printed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub duplicate: bool,
    /// `windows_driver` only, once the job was handed to the Windows queue: the pages its drawing
    /// took (1 when the driver gave a page as long as the job).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<u32>,
    /// Only for a printer whose settings say `printer = "@default"`: the Windows printer this job
    /// went to (or was refused by) — what `@default` was when the job was sent. Absent for every
    /// other printer, and when there was no default printer. See the crate docs: a caller built
    /// before this field cannot read an answer that has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_printer: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// An item that was skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkippedItem {
    pub index: usize,
    pub kind: String,
}

/// What the service knows about a printer's device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The last look or job reached the device.
    Ready,
    /// The last look or job could not reach the device.
    Unreachable,
    /// Not looked at yet, or the last look did not finish in time.
    Unknown,
}

/// A printer's capabilities, as the service lays jobs out for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    pub base: Base,
    pub chars_per_line: u16,
    /// `cp866`, `cp1125` or `cp1251`; `unicode` for `windows_driver` (the driver draws the
    /// letters).
    pub code_page: String,
    /// The number the printer knows that code page by (`ESC t n`); 0 for `windows_driver`.
    pub code_page_number: u8,
    pub cut: Cut,
    pub qr: Qr,
    pub drawer: bool,
}

/// One printer's state (`GET /v1/printers/{name}/status`, and each entry of [`PrinterList`]).
/// Times are UTC, RFC 3339 (`2026-12-20T10:15:30.123Z`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrinterStatus {
    pub schema_version: u32,
    pub name: String,
    pub method: Method,
    pub state: State,
    /// Jobs accepted and not finished yet (the one being printed included).
    pub queued: usize,
    pub capabilities: Capabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_printed_at: Option<String>,
    /// `windows_driver` only, once its driver has been asked (a look or a job): its page and
    /// the grid and font the service draws on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<DriverPage>,
    /// Only for a printer whose settings say `printer = "@default"`: the Windows printer that was
    /// the default one at the last look or job Windows answered; absent for every other printer,
    /// before the first look or job, and when there was no default printer. See the crate docs: a
    /// caller built before this field cannot read an answer that has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_printer: Option<String>,
}

/// What a `windows_driver` printer's driver said of its page at the last look or job, and the
/// character grid and font the service chose on it — the numbers the test sheet prints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverPage {
    /// The printable area the driver reports, in its pixels.
    pub printable_width_px: u32,
    pub printable_height_px: u32,
    /// The printable width in millimetres (one decimal).
    pub printable_width_mm: f64,
    /// The driver's resolution, dots per inch.
    pub dpi_x: u32,
    pub dpi_y: u32,
    /// One character's cell, in pixels: `chars_per_line` cells fill the grid.
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    /// The font face Windows gave (as Windows names it: what is drawn, not only what was asked).
    pub font: String,
    /// The font's height, in pixels (a little less than the cell's).
    pub font_height_px: u32,
}

/// `GET /v1/printers`: every printer's last known state, without a fresh look.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrinterList {
    pub schema_version: u32,
    pub printers: Vec<PrinterStatus>,
    /// The label printers of the settings; absent if there are none. They print by version 2 alone
    /// ([`v2::label`]). A caller built before this field cannot read a list that has it, as with
    /// [`PrinterStatus::system_printer`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub label_printers: Vec<LabelPrinterInfo>,
}

/// A label printer the settings name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabelPrinterInfo {
    pub name: String,
    pub language: v2::label::LabelLanguage,
    /// The `kind` of its connection: `tcp`, `usb`.
    pub connection: String,
    /// The size of the labels in it, if the settings say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height_mm: Option<f64>,
}

/// `GET /v1/system/printers`: the printers the operating system knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemPrinterList {
    pub schema_version: u32,
    /// `false` on a build that has no such list (then `printers` is empty).
    pub supported: bool,
    pub printers: Vec<SystemPrinter>,
}

/// One printer the operating system knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemPrinter {
    /// The printer's name, as the settings' `printer = "…"` of a `windows_raw` or
    /// `windows_driver` entry names it.
    pub name: String,
    /// Its driver's name.
    pub driver: String,
    /// Its port's name.
    pub port: String,
    /// Whether it is the system's default printer (for the user the service runs as).
    pub default: bool,
}

/// An error that is not about a job (for example an unknown printer on the status route).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorAnswer {
    pub schema_version: u32,
    pub reason_code: String,
    pub reason_text: String,
}
