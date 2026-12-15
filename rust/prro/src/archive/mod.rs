//! The gateway's long-term archive of signed documents.
//!
//! A SEPARATE SQLite file the gateway owns (`[archive] path`, by default beside the main
//! database), with its own migration set (`migrations_archive/`), filled through ONE generic
//! entrance — `prro admin archive-import` — from an exchange file in the source-neutral format
//! `prro-archive/1` (`prro_archive_contract`). Whatever program issued the documents, a
//! migration tool writes that file; the gateway knows only the format and the state's
//! document format inside it. The source program is an opaque string: stored and shown,
//! never interpreted.
//!
//! **Isolation.** Nothing on the write path, in recovery, reconciliation, the boot tip guard,
//! NC-03, the Z counter, `invariant_scan`, the status route or the service's start opens or
//! reads the archive (`tests/archive_store.rs` pins it structurally). The archive reads the
//! main database — the adoption record, the ledger's own hashes, one audit row per import —
//! never the other way round. A missing or unreadable archive file therefore never stops the
//! gateway from serving: only the archive commands fail, and `prro doctor` reports it.
//!
//! * [`gzip`] — a streaming, fail-closed gzip decoder (the workspace has none);
//! * [`content`] — what is read out of a document in the state's format;
//! * [`verify`] — each record against its document, and the chain across the file;
//! * [`file`] — one streamed pass over a file on disk;
//! * [`store`] — the archive database (`migrations_archive/`) and its statements;
//! * [`import`] — the one entrance: checks, anchor, idempotent batched write, audit row;
//! * [`backup`] — the snapshot after an import; the archive half of `restore-backup`;
//! * [`cli`] — the commands `archive-import`, `archive-find`, `archive-export`;
//! * [`own_history`] — the gateway's own ledger documents as exchange records (no command
//!   yet; the seed of the slice "the gateway's own history into the archive").

pub mod backup;
pub mod cli;
pub mod content;
pub mod file;
pub mod gzip;
pub mod import;
pub mod own_history;
pub mod store;
pub mod verify;

/// Why something is refused: a stable code (scripts and audit rows use it), the line of the
/// exchange file it is about, and words that never quote document content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub line: Option<u64>,
    pub detail: String,
}

impl Refusal {
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Refusal {
            code,
            line: None,
            detail: detail.into(),
        }
    }

    pub fn at(code: &'static str, line: u64, detail: impl Into<String>) -> Self {
        Refusal {
            code,
            line: Some(line),
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            Some(line) => write!(f, "{} at line {}: {}", self.code, line, self.detail),
            None => write!(f, "{}: {}", self.code, self.detail),
        }
    }
}

impl std::error::Error for Refusal {}

/// A value taken from an exchange file as it may be echoed: printable ASCII only, at most 32
/// characters.
pub fn bounded(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_graphic)
        .take(32)
        .collect()
}
