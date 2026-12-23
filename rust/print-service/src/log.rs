//! Where the log goes: the console (the standard error output), or a file (`log_file`; a Windows
//! service has no console and always logs to a file).
//!
//! A file is bounded by its size: a line that would take it past [`MAX_BYTES`] first moves it to
//! `<name>.1` (replacing the one before), so the log is at most two such files.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Mutex;

use tracing_subscriber::fmt::writer::BoxMakeWriter;

/// The most one log file grows to.
pub const MAX_BYTES: u64 = 10 * 1024 * 1024;

/// A log file, moved aside when it is full.
pub struct LogFile {
    path: PathBuf,
    max: u64,
    /// The file and its size; `None` between moving a full one aside and opening the next.
    open: Option<(File, u64)>,
}

impl LogFile {
    /// Open `path` for appending, making its folder if it is not there.
    pub fn open(path: PathBuf) -> io::Result<LogFile> {
        LogFile::with_max(path, MAX_BYTES)
    }

    /// [`LogFile::open`] with another bound.
    pub fn with_max(path: PathBuf, max: u64) -> io::Result<LogFile> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut log = LogFile {
            path,
            max,
            open: None,
        };
        log.opened()?;
        Ok(log)
    }

    /// Where a full file goes.
    fn previous(&self) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(".1");
        name.into()
    }

    fn opened(&mut self) -> io::Result<&mut (File, u64)> {
        let open = match self.open.take() {
            Some(open) => open,
            None => {
                let file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)?;
                let size = file.metadata()?.len();
                (file, size)
            }
        };
        Ok(self.open.insert(open))
    }
}

impl Write for LogFile {
    /// One call is one whole line (the log's formatter writes an event at once).
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        let len = line.len() as u64;
        if matches!(self.open, Some((_, size)) if size > 0 && size + len > self.max) {
            // Closed first: Windows may refuse to rename an open file. A file that cannot be
            // moved (another program holds it) is written on and tried again at the next line:
            // no line is lost to it.
            self.open = None;
            let _ = std::fs::rename(&self.path, self.previous());
        }
        let (file, size) = self.opened()?;
        file.write_all(line)?;
        *size += len;
        Ok(line.len())
    }

    /// Nothing is held back: every line goes straight to the file.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Start logging: into `file`, or to the standard error output without one. The first call in a
/// process counts.
pub fn init(level: tracing::Level, file: Option<LogFile>) {
    let writer = match file {
        Some(file) => BoxMakeWriter::new(Mutex::new(file)),
        None => BoxMakeWriter::new(io::stderr),
    };
    let _ = tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(false)
        .with_writer(writer)
        .try_init();
}
