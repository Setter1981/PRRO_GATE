//! One pass over an exchange file on disk: the file's own hash, the gzip stream, the format
//! (`prro_archive_contract::Reader`) and each record's checks ([`super::verify`]) — streamed,
//! a record at a time, so a file of any size is read in bounded memory.
//!
//! Every failure is a [`Refusal`] with a stable code: `NOT_GZIP`, `GZIP_CORRUPT`, `TRUNCATED`,
//! `FILE_UNREADABLE`, the format's codes (`prro_archive_contract::Code`) and the record checks'.
//! Nothing here writes anything.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use prro_archive_contract::{Code, FormatError, Header, Reader, Summary};
use sha2::{Digest, Sha256};

use super::gzip::GzipReader;
use super::verify::{verify_record, Verified};
use super::Refusal;

/// The raw file, hashed as it is read.
struct Hashing<R> {
    inner: R,
    hasher: Sha256,
    bytes: u64,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
}

type Stream = BufReader<GzipReader<Hashing<File>>>;

/// The file as a whole, once read to its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFacts {
    pub sha256: [u8; 32],
    pub bytes: u64,
    pub summary: Summary,
}

fn refusal(e: FormatError) -> Refusal {
    let code = match (e.code, e.io_kind) {
        (Code::Truncated | Code::ReadFailed, Some(std::io::ErrorKind::InvalidData)) => {
            "GZIP_CORRUPT"
        }
        (Code::Truncated, _) => "TRUNCATED",
        (Code::ReadFailed, _) => "FILE_UNREADABLE",
        (code, _) => code.as_str(),
    };
    Refusal {
        code,
        line: e.line,
        detail: e.detail,
    }
}

/// One pass over a file.
pub struct FilePass {
    reader: Reader<Stream>,
}

impl FilePass {
    /// Open `path` and read its header.
    pub fn open(path: &Path) -> Result<FilePass, Refusal> {
        let unreadable = |e: std::io::Error| {
            Refusal::new(
                "FILE_UNREADABLE",
                format!("{}: {e}", path.display()),
            )
        };
        let mut magic = [0u8; 2];
        let mut peek = File::open(path).map_err(unreadable)?;
        let got = peek.read(&mut magic).map_err(unreadable)?;
        if got < 2 || magic != [0x1f, 0x8b] {
            return Err(Refusal::new(
                "NOT_GZIP",
                "the file is not gzip-compressed (an exchange file is gzip of JSON Lines)",
            ));
        }
        drop(peek);
        let file = File::open(path).map_err(unreadable)?;
        let hashing = Hashing {
            inner: file,
            hasher: Sha256::new(),
            bytes: 0,
        };
        let stream = BufReader::with_capacity(256 * 1024, GzipReader::new(hashing));
        let reader = Reader::open(stream).map_err(refusal)?;
        Ok(FilePass { reader })
    }

    pub fn header(&self) -> &Header {
        self.reader.header()
    }

    /// The next record, checked; `None` after the trailer.
    pub fn next_record(&mut self) -> Result<Option<Verified>, Refusal> {
        let Some(read) = self.reader.next_record().map_err(refusal)? else {
            return Ok(None);
        };
        let register = self.reader.header().register_fn.clone();
        verify_record(&register, read).map(Some)
    }

    /// The file's hash and size, after [`FilePass::next_record`] returned `None`.
    pub fn finish(self) -> Result<FileFacts, Refusal> {
        let summary = self
            .reader
            .summary()
            .cloned()
            .ok_or_else(|| Refusal::new("TRUNCATED", "the file was not read to its trailer"))?;
        let mut hashing = self.reader.into_inner().into_inner().into_inner();
        // The gzip reader has seen the end of the file; read whatever it did not, so the
        // hash is the whole file's.
        std::io::copy(&mut hashing, &mut std::io::sink()).map_err(|e| {
            Refusal::new("FILE_UNREADABLE", format!("reading to the end: {e}"))
        })?;
        Ok(FileFacts {
            sha256: hashing.hasher.finalize().into(),
            bytes: hashing.bytes,
            summary,
        })
    }
}
