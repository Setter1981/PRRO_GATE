//! What is read of WebCheck — and nothing else.
//!
//! ONE file: `<WebCheck folder>\DB\<register>.db`, the name WebCheck gives a register's database
//! (`<My Documents>\WebCheck\DB\<fiscal number>.db`, the default of its per-register path). It is
//! opened read-only AND immutable (`?mode=ro&immutable=1`): no lock, no journal, nothing created
//! beside it — WebCheck may be running, even in the middle of a write. ONE statement runs on it,
//! [`OPERATORS_QUERY`]. Never another table (its `backuplog` repeats the passwords inside SQL
//! text), never another file: not WebCheck's settings, not the test-server database
//! `<register>_TS.db` (a register in TEST mode keeps its working data there — this tool does not
//! read it), not another register's database, not `Keys`, `Lic`, `Backup`. The folder is never
//! listed; a missing database is a refusal that names the register.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use zeroize::Zeroizing;

/// The one statement run on WebCheck's database.
pub const OPERATORS_QUERY: &str = "SELECT OPERATORNAME, KEYPATH, KEYPASS, INN FROM OPERATORS";

/// Where WebCheck keeps the database of register `register`.
pub fn database_path(webcheck_dir: &Path, register: &str) -> PathBuf {
    webcheck_dir.join("DB").join(format!("{register}.db"))
}

/// One row of WebCheck's `OPERATORS`. No `Debug`: it holds the stored password.
pub struct WebCheckRow {
    pub name: String,
    pub key_path: String,
    /// `KEYPASS` as stored (WebCheck's obfuscated form).
    pub password: Zeroizing<String>,
    pub inn: String,
}

/// Why the database gave no rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadRefusal {
    /// It has no `OPERATORS` table: not a WebCheck register database.
    NoOperatorsTable,
    /// It could not be read (the reason, as SQLite gives it).
    Unreadable(String),
}

/// Run [`OPERATORS_QUERY`] on the database at `db`, opened read-only and immutable.
pub fn read_operators(db: &Path) -> Result<Vec<WebCheckRow>, ReadRefusal> {
    let uri = immutable_uri(db)
        .ok_or_else(|| ReadRefusal::Unreadable("its path is not valid text".to_string()))?;
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| ReadRefusal::Unreadable(e.to_string()))?;
    let refusal = |e: rusqlite::Error| {
        let text = e.to_string();
        if text.contains("no such table") {
            ReadRefusal::NoOperatorsTable
        } else {
            ReadRefusal::Unreadable(text)
        }
    };
    let mut statement = conn.prepare(OPERATORS_QUERY).map_err(refusal)?;
    let text = |v: Option<String>| v.unwrap_or_default().trim().to_string();
    let rows = statement
        .query_map([], |row| {
            Ok(WebCheckRow {
                name: text(row.get(0)?),
                key_path: text(row.get(1)?),
                password: Zeroizing::new(row.get::<_, Option<String>>(2)?.unwrap_or_default()),
                inn: text(row.get(3)?),
            })
        })
        .map_err(refusal)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(refusal)?;
    drop(statement);
    let _ = conn.close();
    Ok(rows)
}

/// `file:` URI of `path`, read-only and immutable. `None` when the path is not valid text.
pub fn immutable_uri(path: &Path) -> Option<String> {
    let text = path.to_str()?.replace('\\', "/");
    let mut encoded = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/:".contains(&b) {
            encoded.push(char::from(b));
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    let bytes = encoded.as_bytes();
    let prefix = if encoded.starts_with('/') {
        // `/abs/path` -> file:///abs/path
        "file://"
    } else if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        // `C:/path` -> file:///C:/path
        "file:///"
    } else {
        "file:"
    };
    Some(format!("{prefix}{encoded}?mode=ro&immutable=1"))
}
