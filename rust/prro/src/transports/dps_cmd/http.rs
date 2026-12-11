//! The command API over HTTP: sign, POST, classify the answer.

use std::io::Read;
use std::time::Duration;

use async_trait::async_trait;

use super::{CmdOutcome, CommandApiAccess, DpsCommand, DpsCommandClient};
use crate::crypto::session::SigningSession;
use crate::runtime::key_loader::build_fn_sign;

/// Where the production command API answers. The tax service's own client uses
/// `https://fs.tax.gov.ua:8643/fs/cmd`; this address answers identically (live, 2026-12-09/10)
/// and is the one `doctor --registers` has used since 2026-12-06.
pub const DEFAULT_COMMAND_URL: &str = "http://fs.tax.gov.ua:8609/fs/cmd";

/// The most of an answer read by default. A register list is a few kilobytes; the cap only
/// keeps a misbehaving server from filling memory.
pub const DEFAULT_MAX_ANSWER_BYTES: u64 = 4 * 1024 * 1024;

/// How a command is put.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandClientSettings {
    /// The command API's address.
    pub url: String,
    /// The longest wait for the connection.
    pub connect_timeout: Duration,
    /// The longest wait for the whole exchange, the answer read included.
    pub timeout: Duration,
    /// The most of an answer that is read. A larger 200 answer is a [`CmdOutcome::Decode`],
    /// never a truncated one.
    pub max_answer_bytes: u64,
    /// Compress the body (`Content-Encoding: gzip`), as the tax service's own client does.
    /// The tax service accepts the body either way.
    pub gzip: bool,
}

impl CommandClientSettings {
    /// The settings for the command API at `url`, every other setting its default. There is
    /// deliberately no `Default`: the address is always the caller's choice, so no code path
    /// (nor a mutant of one) can fall back to the production address unseen.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            connect_timeout: Duration::from_secs(10),
            timeout: Duration::from_secs(30),
            max_answer_bytes: DEFAULT_MAX_ANSWER_BYTES,
            gzip: false,
        }
    }
}

/// An answer as it came off the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawAnswer {
    pub status: u16,
    /// At most `max_answer_bytes` of the body.
    pub body: Vec<u8>,
    /// The body was longer than `max_answer_bytes`.
    pub truncated: bool,
}

/// POST `body` to `settings.url` and read the answer, whatever its status. `Err` — no answer:
/// the connection failed, the time ran out, the read failed.
///
/// Redirects are not followed (a redirected POST would lose its body). The request names the
/// gateway (`User-Agent`), not the HTTP library.
pub async fn post_bytes(
    settings: &CommandClientSettings,
    body: Vec<u8>,
) -> Result<RawAnswer, String> {
    let settings = settings.clone();
    tokio::task::spawn_blocking(move || {
        let agent = ureq::AgentBuilder::new()
            .user_agent(prro_crypto::cms::HTTP_USER_AGENT)
            .timeout_connect(settings.connect_timeout)
            .timeout(settings.timeout)
            .redirects(0)
            .build();
        let mut request = agent
            .post(&settings.url)
            .set("Content-Type", "application/octet-stream");
        let body = if settings.gzip {
            request = request.set("Content-Encoding", "gzip");
            gzip_stored(&body)
        } else {
            body
        };
        let response = match request.send_bytes(&body) {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(e)) => return Err(e.to_string()),
        };
        let status = response.status();
        let cap = settings.max_answer_bytes;
        let mut answer = Vec::new();
        response
            .into_reader()
            .take(cap.saturating_add(1))
            .read_to_end(&mut answer)
            .map_err(|e| format!("reading the answer failed: {e}"))?;
        let truncated = answer.len() as u64 > cap;
        answer.truncate(usize::try_from(cap).unwrap_or(usize::MAX));
        Ok(RawAnswer {
            status,
            body: answer,
            truncated,
        })
    })
    .await
    .map_err(|e| format!("the request task failed: {e}"))?
}

/// What an answer means: 200 → the body, 204 → not found, 404 → not registered, any other
/// status → an HTTP error; a 200 body over the cap → a decode error.
pub fn classify(answer: Result<RawAnswer, String>, max_answer_bytes: u64) -> CmdOutcome<Vec<u8>> {
    let answer = match answer {
        Ok(answer) => answer,
        Err(e) => return CmdOutcome::Transport(e),
    };
    let text = || {
        let text = String::from_utf8_lossy(&answer.body);
        text.trim().chars().take(2000).collect::<String>()
    };
    match answer.status {
        200 if answer.truncated => CmdOutcome::Decode(format!(
            "the answer is larger than {max_answer_bytes} bytes — not read"
        )),
        200 => CmdOutcome::Ok(answer.body),
        204 => CmdOutcome::NotFound,
        404 => CmdOutcome::NotRegistered(text()),
        status => CmdOutcome::Http {
            status,
            text: text(),
        },
    }
}

/// The command API over HTTP, signing with one register's cashier key.
#[derive(Clone)]
pub struct HttpDpsCommandClient {
    settings: CommandClientSettings,
    access: CommandApiAccess,
    signer: SigningSession,
}

impl HttpDpsCommandClient {
    /// `access` is the register's ([`super::command_api_access`]): with
    /// [`CommandApiAccess::Demo`] this client sends nothing.
    pub fn new(
        settings: CommandClientSettings,
        access: CommandApiAccess,
        signer: SigningSession,
    ) -> Self {
        Self {
            settings,
            access,
            signer,
        }
    }

    /// The body as it goes: the JSON, signed (attached) for a signed command.
    fn body(&self, command: &DpsCommand) -> Result<Vec<u8>, String> {
        let json = command.to_json();
        if !command.is_signed() {
            return Ok(json.into_bytes());
        }
        build_fn_sign(&self.signer, &json)
            .map(|signed| signed.0)
            .map_err(|e| format!("signing the {} command failed: {e:?}", command.name()))
    }
}

impl std::fmt::Debug for HttpDpsCommandClient {
    // The signing session's own Debug is redacted; the address and the access are what matter.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpDpsCommandClient")
            .field("settings", &self.settings)
            .field("access", &self.access)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl DpsCommandClient for HttpDpsCommandClient {
    async fn send(&self, command: &DpsCommand) -> CmdOutcome<Vec<u8>> {
        // The demo rule, before anything is built or sent.
        if self.access == CommandApiAccess::Demo {
            return CmdOutcome::NotSupportedInDemo;
        }
        let body = match self.body(command) {
            Ok(body) => body,
            Err(e) => return CmdOutcome::Transport(e),
        };
        let answer = post_bytes(&self.settings, body).await;
        classify(answer, self.settings.max_answer_bytes)
    }
}

/// The command API for the commands that go UNSIGNED (`ServerState`, `Check`) — no key is
/// needed, so none is held. A signed command is refused before anything is built or sent.
///
/// It has no demo rule of its own: whoever builds it has already decided that the production
/// command API is to be asked (the PC-clock check asks it only while the gateway has a
/// production register, `runtime::clock_check`).
#[derive(Debug, Clone)]
pub struct UnsignedCommandClient {
    settings: CommandClientSettings,
}

impl UnsignedCommandClient {
    pub fn new(settings: CommandClientSettings) -> Self {
        Self { settings }
    }
}

#[async_trait]
impl DpsCommandClient for UnsignedCommandClient {
    async fn send(&self, command: &DpsCommand) -> CmdOutcome<Vec<u8>> {
        if command.is_signed() {
            return CmdOutcome::Transport(format!(
                "the {} command must be signed by a cashier's key, and this client holds none",
                command.name()
            ));
        }
        let answer = post_bytes(&self.settings, command.to_json().into_bytes()).await;
        classify(answer, self.settings.max_answer_bytes)
    }
}

// ── gzip ─────────────────────────────────────────────────────────────────────────────────────

/// `data` as a gzip stream (RFC 1952) of STORED deflate blocks (RFC 1951 §3.2.4): a valid gzip
/// body any reader decompresses, without a compression library. The commands are small; what
/// matters is the form, not the saving.
pub fn gzip_stored(data: &[u8]) -> Vec<u8> {
    const MAX_STORED: usize = 0xFFFF;
    let mut out = Vec::with_capacity(data.len() + 5 * (data.len() / MAX_STORED + 1) + 18);
    // ID1 ID2, CM = deflate, FLG = none, MTIME = 0, XFL = 0, OS = unknown.
    out.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff]);
    let mut blocks = data.chunks(MAX_STORED).peekable();
    if blocks.peek().is_none() {
        // One empty final block.
        out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    while let Some(block) = blocks.next() {
        let last = blocks.peek().is_none();
        // BFINAL in bit 0, BTYPE = 00 (stored); the rest of the byte is padding.
        out.push(u8::from(last));
        let len = u16::try_from(block.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    out.extend_from_slice(&crc32(data).to_le_bytes());
    // ISIZE: the length modulo 2^32.
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

/// CRC-32 (IEEE 802.3, reflected, polynomial 0xEDB88320) — gzip's checksum.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_has_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn an_empty_body_is_one_empty_final_block() {
        assert_eq!(
            gzip_stored(b""),
            [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff, 1, 0, 0, 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }
}
