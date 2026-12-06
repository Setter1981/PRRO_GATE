//! Reading the tee's spool: one JSON object per line, one recorded call each.
//!
//! The format is written by `windows/webcheck-tee` (`SpoolLine.cs`, format version 1).

use serde::Deserialize;

/// The only spool format this program understands.
pub const FORMAT_VERSION: u32 = 1;

/// One call the POS made into WebCheck.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SpoolCall {
    /// Format version of the line.
    pub v: u32,
    /// When the call started, as the tee wrote it (local time with offset).
    pub ts: String,
    /// The POS process that made the call.
    pub pid: u32,
    /// Call number within that process, increasing by one.
    pub n: u64,
    /// The WebCheck method called.
    pub verb: String,
    /// The call's arguments (the key password already replaced by `***`).
    pub args: Vec<Option<String>>,
    /// Only on calls made through the equipment-driver add-in (`AddIn.Call`): the parameters
    /// as the add-in left them after the call.
    #[serde(default)]
    pub out: Option<Vec<Option<String>>>,
    /// What WebCheck returned (`"true"` / `"false"` / a string), or `None` if it threw.
    pub ret: Option<String>,
    /// `Type: message` of the exception WebCheck threw, if it did.
    pub error: Option<String>,
    /// How long WebCheck took.
    pub elapsed_ms: u64,
}

impl SpoolCall {
    /// A stable identity of this recorded call: the same spool line always yields the same
    /// string, so replaying a spool repeats the same idempotency keys.
    pub fn identity(&self) -> String {
        format!("{}:{}:{}", self.ts, self.pid, self.n)
    }

    /// Did WebCheck accept the call? Only then is there something to mirror.
    pub fn accepted(&self) -> bool {
        self.error.is_none() && self.ret.as_deref() == Some("true")
    }
}

/// Why a spool line could not be read.
#[derive(Debug, PartialEq, Eq)]
pub enum SpoolError {
    /// Not a JSON object of the expected shape.
    Malformed(String),
    /// A format version this program was not written for.
    UnknownVersion(u32),
}

impl std::fmt::Display for SpoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(why) => write!(f, "malformed spool line: {why}"),
            Self::UnknownVersion(v) => write!(
                f,
                "spool format version {v} is not supported (this program reads version {FORMAT_VERSION})"
            ),
        }
    }
}

/// Parse one spool line.
///
/// The version is checked BEFORE the shape: a newer format is reported as such, not as a
/// malformed line.
pub fn parse_line(line: &str) -> Result<SpoolCall, SpoolError> {
    #[derive(Deserialize)]
    struct Version {
        v: u32,
    }
    let version: Version =
        serde_json::from_str(line).map_err(|e| SpoolError::Malformed(e.to_string()))?;
    if version.v != FORMAT_VERSION {
        return Err(SpoolError::UnknownVersion(version.v));
    }
    serde_json::from_str(line).map_err(|e| SpoolError::Malformed(e.to_string()))
}
