//! The service's log: one file per day, the oldest ones dropped.
//!
//! A service has no console, so what `prro serve` prints has to go to a file — and a file
//! that is never cut would fill the register PC's disk. Lines go to
//! `<dir>/<prefix>-YYYY-MM-DD.log` (the day in UTC, as the timestamps inside are); when a
//! new day's file is opened, only the `keep` newest of OUR files stay. Files that do not
//! have exactly that name are never touched.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use chrono::NaiveDate;
use tracing_subscriber::fmt::MakeWriter;

type Today = Box<dyn Fn() -> NaiveDate + Send + Sync>;
type OpenFile = Option<(NaiveDate, File)>;

/// A day-per-file log writer.
pub struct DailyLog {
    dir: PathBuf,
    prefix: String,
    keep: usize,
    today: Today,
    open: Mutex<OpenFile>,
}

impl DailyLog {
    /// A log in `dir`, keeping the `keep` newest days.
    pub fn new(dir: impl Into<PathBuf>, prefix: impl Into<String>, keep: usize) -> Self {
        Self::with_clock(dir, prefix, keep, || chrono::Utc::now().date_naive())
    }

    /// As [`DailyLog::new`], with the day taken from `today`.
    pub fn with_clock(
        dir: impl Into<PathBuf>,
        prefix: impl Into<String>,
        keep: usize,
        today: impl Fn() -> NaiveDate + Send + Sync + 'static,
    ) -> Self {
        Self {
            dir: dir.into(),
            prefix: prefix.into(),
            keep,
            today: Box::new(today),
            open: Mutex::new(None),
        }
    }

    /// The file a day's lines go to.
    pub fn file_for(&self, day: NaiveDate) -> PathBuf {
        self.dir
            .join(format!("{}-{}.log", self.prefix, day.format("%Y-%m-%d")))
    }

    /// The day in the name of one of this log's files; `None` for any other name.
    fn day_of(&self, file_name: &str) -> Option<NaiveDate> {
        let day = file_name
            .strip_prefix(&self.prefix)?
            .strip_prefix('-')?
            .strip_suffix(".log")?;
        // The date parser alone would also take `2026-1-5`; our names are always 10 long.
        if day.len() != 10 {
            return None;
        }
        NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()
    }

    /// Drop this log's files beyond the `keep` newest days.
    fn prune(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut ours: Vec<(NaiveDate, PathBuf)> = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let day = self.day_of(&entry.file_name().to_string_lossy())?;
                Some((day, entry.path()))
            })
            .collect();
        ours.sort();
        ours.reverse();
        for (_, path) in ours.into_iter().skip(self.keep) {
            let _ = std::fs::remove_file(path);
        }
    }

    fn opened(&self) -> MutexGuard<'_, OpenFile> {
        self.open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn append(&self, bytes: &[u8]) -> io::Result<()> {
        let day = (self.today)();
        let mut open = self.opened();
        if open.as_ref().map(|(opened, _)| *opened) != Some(day) {
            *open = None;
            std::fs::create_dir_all(&self.dir)?;
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.file_for(day))?;
            *open = Some((day, file));
            self.prune();
        }
        match open.as_mut() {
            Some((_, file)) => file.write_all(bytes),
            None => Ok(()),
        }
    }
}

impl Write for &DailyLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.append(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.opened().as_mut() {
            Some((_, file)) => file.flush(),
            None => Ok(()),
        }
    }
}

impl<'a> MakeWriter<'a> for DailyLog {
    type Writer = &'a DailyLog;

    fn make_writer(&'a self) -> Self::Writer {
        self
    }
}
