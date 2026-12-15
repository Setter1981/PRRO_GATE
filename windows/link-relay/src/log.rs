//! The relay's log: one line per event — start, mode change, connection open and close,
//! stop — to stdout and, when given, appended to a file. A UTC time with milliseconds and the
//! mode in force start every line. No payload byte is ever written here.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use crate::clock;
use crate::mode::Mode;

pub struct Log {
    stdout: bool,
    /// Also the lock that keeps stdout and the file in the same line order.
    file: Mutex<Option<File>>,
}

impl Log {
    /// `file`: appended to (created if missing). `stdout`: off in the in-process tests.
    pub fn open(file: Option<&Path>, stdout: bool) -> io::Result<Self> {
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
            stdout,
            file: Mutex::new(file),
        })
    }

    /// `<UTC time> [<mode>] <text>`. Write failures are ignored: the log never stops the relay.
    pub fn line(&self, mode: Mode, text: &str) {
        let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let line = format!("{} [{mode}] {text}\n", clock::utc_now());
        if self.stdout {
            // Not `println!`: it panics when stdout is a closed pipe.
            let _ = io::stdout().lock().write_all(line.as_bytes());
        }
        if let Some(file) = file.as_mut() {
            let _ = file.write_all(line.as_bytes());
        }
    }
}
