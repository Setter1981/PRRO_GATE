//! The tap's spool (`windows/maria304-tap`, `frames-YYYYMMDD.jsonl`), read back into its
//! connections.
//!
//! One JSON object per line (`v` = 1): a read of one direction of one connection
//! (`{"v":1,"ts":…,"conn":5,"n":17,"dir":"c2d","hex":"fd55…"}`) or an event
//! (`{"v":1,"ts":…,"conn":5,"ev":"open","detail":{"peer":…,"device":"HOST:PORT"}}`). `n` orders
//! the reads of a connection, both directions together; lines of one connection may stand a few
//! places out of `n` order in the file. The tap's writer merges consecutive small reads of one
//! direction into one line: `n` is then its first read, `"reads":K` says it holds reads `n` ..
//! `n + K - 1`, `"ts_last"` is the last one's time, `hex` all their bytes. A connection may run
//! past midnight into the next day's file, so files are read in the order given and a
//! connection is kept under the file its first line is in.
//!
//! A register on a COM port (`windows/maria304-tap/README.md`, "What is recorded") is recorded
//! as one connection — the LINK, both ports open — for days on end. Its events are numbered
//! together with its reads, and `open` / `close` are the cash-register program opening and
//! closing its end: the link goes on. It ends with `ports_closed`, with the tap's own `stop`, or
//! with the tap's next `start` (a power cut leaves neither of the first two). Which kind a
//! connection is the spool says itself: a numbered event, `ports_open`, or the tap's `start` in
//! the serial mode / `port_open` before it.
//!
//! Only complete lines are read: a last line without its line end is the tap in the middle of a
//! write and waits for the next pass. A complete line that is not a spool line is counted as
//! unreadable and skipped; a line of a NEWER format stops the reader (nothing after it is
//! understood).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The spool format this reader understands.
pub const LINE_VERSION: u64 = 1;
/// Spool files are `<FILE_PREFIX>YYYYMMDD<FILE_SUFFIX>`.
pub const FILE_PREFIX: &str = "frames-";
pub const FILE_SUFFIX: &str = ".jsonl";

/// Which way the bytes went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    /// From 1C to the device.
    C2d,
    /// From the device to 1C.
    D2c,
}

/// One read of one direction — or, for a line the tap merged, several consecutive ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    pub n: u64,
    /// The last read the line holds: `n`, or more for a merged line.
    pub last_n: u64,
    pub dir: Dir,
    pub ts: String,
    /// The last read's time (`ts`, or a merged line's `ts_last`).
    pub last_ts: String,
    pub bytes: Vec<u8>,
}

/// An event with a number of its own among the connection's reads (a serial link's).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub n: u64,
    pub ev: String,
}

/// What the spool holds of one connection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Connection {
    /// The tap's number of the connection (never reused in a spool folder).
    pub conn: u64,
    /// The spool file the connection's first line is in.
    pub file: String,
    /// The device, as the connection's `open` event names it; a serial link's port, as its
    /// `ports_open` or `open` does.
    pub device: Option<String>,
    /// The reads, in file order.
    pub reads: Vec<Read>,
    /// Nothing more will come for this connection: its `close` was read — for a serial link,
    /// its `ports_closed`, or the tap's `stop` or next `start`.
    pub closed: bool,
    /// A link of the tap's serial mode.
    pub serial: bool,
    /// Its numbered events, in file order (a serial link's only).
    pub events: Vec<Event>,
}

/// The spool's connections in the order they were made.
#[derive(Debug, Default)]
pub struct Spool {
    pub connections: Vec<Connection>,
    /// Complete lines that are not spool lines.
    pub unreadable: u64,
}

/// Why the spool could not be read.
#[derive(Debug, PartialEq, Eq)]
pub enum SpoolError {
    /// A line of a newer format: written by a newer tap.
    NewerFormat {
        file: String,
        line: u64,
        version: u64,
    },
    /// A file or folder could not be read.
    Io { path: PathBuf, reason: String },
}

impl std::fmt::Display for SpoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NewerFormat {
                file,
                line,
                version,
            } => write!(
                f,
                "{file}:{line}: a spool line of format {version}; this mirror reads format {LINE_VERSION}"
            ),
            Self::Io { path, reason } => write!(f, "{}: {reason}", path.display()),
        }
    }
}

/// The spool files of a folder, oldest day first (`frames-YYYYMMDD.jsonl` sorts by date).
pub fn spool_files(dir: &Path) -> Result<Vec<PathBuf>, SpoolError> {
    let entries = std::fs::read_dir(dir).map_err(|e| SpoolError::Io {
        path: dir.to_path_buf(),
        reason: e.to_string(),
    })?;
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(FILE_PREFIX) && name.ends_with(FILE_SUFFIX))
        })
        .collect();
    files.sort();
    Ok(files)
}

/// The name a file is known by in keys and in the state file: its file name.
pub fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

enum Item {
    Read(Read),
    Event {
        ev: String,
        /// Its number among the connection's reads, if it has one.
        n: Option<u64>,
        detail: Value,
    },
}

/// The tap's own events (connection 0) say which mode the connections after them are in, and
/// that every link before a `start` or a `stop` has ended.
fn tap_event(
    ev: &str,
    detail: &Value,
    serial_mode: &mut bool,
    connections: &mut BTreeMap<u64, Connection>,
) {
    match ev {
        "start" => *serial_mode = detail["mode"] == "serial",
        "port_open" => *serial_mode = true,
        _ => {}
    }
    if matches!(ev, "start" | "stop") {
        for connection in connections.values_mut().filter(|c| c.serial) {
            connection.closed = true;
        }
    }
}

impl Connection {
    fn event(&mut self, ev: String, n: Option<u64>, detail: &Value) {
        self.serial |= n.is_some() || ev == "ports_open";
        let named = |field: &str| detail.get(field).and_then(Value::as_str).map(str::to_owned);
        match (ev.as_str(), self.serial) {
            ("open", false) => self.device = named("device"),
            ("close", false) | ("ports_closed", true) => self.closed = true,
            ("open", true) => self.device = named("device").or(self.device.take()),
            ("ports_open", true) => self.device = named("device_port").or(self.device.take()),
            _ => {}
        }
        if let Some(n) = n {
            self.events.push(Event { n, ev });
        }
    }
}

/// Read `files`, in the order given.
pub fn read(files: &[PathBuf]) -> Result<Spool, SpoolError> {
    let mut connections: BTreeMap<u64, Connection> = BTreeMap::new();
    let mut unreadable = 0;
    let mut serial_mode = false;
    for path in files {
        let name = file_name(path);
        let bytes = std::fs::read(path).map_err(|e| SpoolError::Io {
            path: path.clone(),
            reason: e.to_string(),
        })?;
        for (line_number, raw) in (1u64..).zip(bytes.split_inclusive(|&b| b == b'\n')) {
            if raw.last() != Some(&b'\n') {
                // The tap is writing this line right now.
                break;
            }
            let Ok(text) = std::str::from_utf8(raw) else {
                unreadable += 1;
                continue;
            };
            if text.trim().is_empty() {
                continue;
            }
            match parse_line(text) {
                // The tap's own: there is nothing of connection 0 to mirror.
                Parsed::Line(0, Item::Event { ev, detail, .. }) => {
                    tap_event(&ev, &detail, &mut serial_mode, &mut connections);
                }
                Parsed::Line(conn, item) => {
                    let connection = connections.entry(conn).or_insert_with(|| Connection {
                        conn,
                        file: name.clone(),
                        serial: serial_mode,
                        ..Connection::default()
                    });
                    match item {
                        Item::Read(read) => connection.reads.push(read),
                        Item::Event { ev, n, detail } => connection.event(ev, n, &detail),
                    }
                }
                Parsed::Newer(version) => {
                    return Err(SpoolError::NewerFormat {
                        file: name,
                        line: line_number,
                        version,
                    })
                }
                Parsed::Unreadable => unreadable += 1,
            }
        }
    }
    Ok(Spool {
        // Connection 0 is the tap's own (`start` / `stop`); a connection with no reads (refused,
        // device unreachable) holds nothing to mirror.
        connections: connections
            .into_values()
            .filter(|connection| connection.conn != 0 && !connection.reads.is_empty())
            .collect(),
        unreadable,
    })
}

enum Parsed {
    Line(u64, Item),
    Newer(u64),
    Unreadable,
}

fn parse_line(text: &str) -> Parsed {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Parsed::Unreadable;
    };
    match value.get("v").and_then(Value::as_u64) {
        Some(LINE_VERSION) => {}
        Some(version) if version > LINE_VERSION => return Parsed::Newer(version),
        _ => return Parsed::Unreadable,
    }
    let (Some(ts), Some(conn)) = (
        value.get("ts").and_then(Value::as_str),
        value.get("conn").and_then(Value::as_u64),
    ) else {
        return Parsed::Unreadable;
    };
    if let Some(ev) = value.get("ev").and_then(Value::as_str) {
        let detail = value.get("detail").cloned().unwrap_or(Value::Null);
        return Parsed::Line(
            conn,
            Item::Event {
                ev: ev.to_owned(),
                n: value.get("n").and_then(Value::as_u64),
                detail,
            },
        );
    }
    let dir = match value.get("dir").and_then(Value::as_str) {
        Some("c2d") => Dir::C2d,
        Some("d2c") => Dir::D2c,
        _ => return Parsed::Unreadable,
    };
    let (Some(n), Some(bytes)) = (
        value.get("n").and_then(Value::as_u64),
        value.get("hex").and_then(Value::as_str).and_then(unhex),
    ) else {
        return Parsed::Unreadable;
    };
    // A merged line holds reads `n` .. `n + reads - 1`, the last one read at `ts_last`.
    let reads = value
        .get("reads")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1);
    let last_ts = value.get("ts_last").and_then(Value::as_str).unwrap_or(ts);
    Parsed::Line(
        conn,
        Item::Read(Read {
            n,
            last_n: n.saturating_add(reads - 1),
            dir,
            ts: ts.to_owned(),
            last_ts: last_ts.to_owned(),
            bytes,
        }),
    )
}

/// Lower- or upper-case hex, two digits a byte.
fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    text.as_bytes()
        .chunks(2)
        .map(|pair| {
            let digit = |b: u8| char::from(b).to_digit(16);
            u8::try_from(digit(pair[0])? * 16 + digit(pair[1])?).ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_reads_both_cases_and_refuses_odd_lengths_and_non_digits() {
        assert_eq!(unhex("fd0aFE"), Some(vec![0xFD, 0x0A, 0xFE]));
        assert_eq!(unhex(""), Some(Vec::new()));
        assert_eq!(unhex("f"), None);
        assert_eq!(unhex("zz"), None);
    }

    #[test]
    fn a_newer_line_is_named_an_unknown_one_is_unreadable() {
        assert!(matches!(
            parse_line(r#"{"v":2,"ts":"t","conn":1,"n":0,"dir":"c2d","hex":""}"#),
            Parsed::Newer(2)
        ));
        assert!(matches!(
            parse_line(r#"{"v":1,"ts":"t","conn":1,"n":0,"dir":"up","hex":""}"#),
            Parsed::Unreadable
        ));
        assert!(matches!(parse_line("{not json"), Parsed::Unreadable));
    }

    #[test]
    fn a_merged_line_holds_its_reads_numbers_and_its_last_time() {
        let Parsed::Line(5, Item::Read(merged)) = parse_line(
            r#"{"v":1,"ts":"t1","conn":5,"n":17,"dir":"d2c","hex":"fd4f4b","reads":3,"ts_last":"t3"}"#,
        ) else {
            panic!("a merged line is a read");
        };
        assert_eq!((merged.n, merged.last_n), (17, 19));
        assert_eq!((merged.ts.as_str(), merged.last_ts.as_str()), ("t1", "t3"));
        assert_eq!(merged.bytes, [0xFD, b'O', b'K']);
        let Parsed::Line(5, Item::Read(single)) =
            parse_line(r#"{"v":1,"ts":"t1","conn":5,"n":17,"dir":"d2c","hex":"fd"}"#)
        else {
            panic!("a line of one read is a read");
        };
        assert_eq!((single.n, single.last_n), (17, 17));
        assert_eq!(single.last_ts, "t1");
    }
}
