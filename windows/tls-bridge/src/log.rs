//! The bridge's log: one line per start, per connection (when it ends) and per stop — to stderr
//! and, when given, appended to a file. A UTC time with milliseconds starts every line. No
//! payload byte is ever written here: a connection's line holds what the ClientHello said in
//! the clear (versions, name, application protocols) and byte COUNTS.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use crate::clock;

pub struct Log {
    stderr: bool,
    /// Also the lock that keeps stderr and the file in the same line order.
    file: Mutex<Option<File>>,
    /// The in-process tests read the lines from here.
    #[cfg(test)]
    capture: Option<tokio::sync::mpsc::UnboundedSender<String>>,
}

impl Log {
    /// `file`: appended to (created if missing). `stderr`: the program, yes.
    pub fn open(file: Option<&Path>, stderr: bool) -> io::Result<Self> {
        let file = match file {
            Some(path) => match OpenOptions::new().create(true).append(true).open(path) {
                Ok(file) => Some(file),
                Err(e) => {
                    let text = format!("--log {}: {e}", path.display());
                    return Err(io::Error::new(e.kind(), text));
                }
            },
            None => None,
        };
        Ok(Self {
            stderr,
            file: Mutex::new(file),
            #[cfg(test)]
            capture: None,
        })
    }

    /// A log that hands every line to the test (and writes nowhere else).
    #[cfg(test)]
    pub(crate) fn capturing() -> (Self, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let log = Self {
            stderr: false,
            file: Mutex::new(None),
            capture: Some(tx),
        };
        (log, rx)
    }

    /// `<UTC time> <text>`. Write failures are ignored: the log never stops the bridge.
    pub fn line(&self, text: &str) {
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let line = format!("{} {text}\n", clock::utc_now());
        if self.stderr {
            let _ = io::stderr().lock().write_all(line.as_bytes());
        }
        if let Some(file) = file.as_mut() {
            let _ = file.write_all(line.as_bytes());
        }
        #[cfg(test)]
        if let Some(capture) = &self.capture {
            let _ = capture.send(line.trim_end().to_owned());
        }
    }
}
