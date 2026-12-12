#![cfg(feature = "live-dps")]
//! **Live protocol experiments against the tax service's TEST server** (plan
//! "offline behaviour like the protocol", section 4: E5, E0, E2b, E2).
//!
//! Every experiment opens a shift on a TEST register, sends a few hand-built,
//! natively signed documents straight through `GrpcDpsChannel` (no gateway database,
//! no write path), records every step to a log file, and always tries to close the
//! shift with a correctly chained Z report.  Nothing here is retried.
//!
//! ## Four gates — nothing fires by accident
//!
//! 1. Cargo feature `live-dps` (this whole file is `#![cfg(feature = "live-dps")]`).
//! 2. `#[ignore]` on every live test (needs `--ignored` / `--run-ignored`).
//! 3. `PRRO_LIVE_DPS=1` — the harness kill-switch (`live_dps_extended_smoke.rs`).
//! 4. `PRRO_LIVE_EXPERIMENT=<the test's own function name>` — so running the whole
//!    file with the kill-switch on still fires nothing but the one named test.
//!
//! Then, before any message: the endpoint must be exactly [`TEST_ENDPOINT`] (the
//! harness's `DEFAULT_HOST`; `PRRO_LIVE_DPS_HOST`, when set, must equal it — the
//! experiments never connect anywhere else), the register must be given twice
//! (`PRRO_LIVE_EXPERIMENT_FN` and `PRRO_LIVE_DPS_FN`, equal, no default), and the
//! server must report a closed shift, online mode and a readable last document of
//! THIS register and taxpayer.
//!
//! ## Environment
//!
//! | var | required | meaning |
//! |---|---|---|
//! | `PRRO_LIVE_DPS` | yes | must be `1` |
//! | `PRRO_LIVE_EXPERIMENT` | yes | the test function's name |
//! | `PRRO_LIVE_EXPERIMENT_FN` | yes | register (10 digits); no default |
//! | `PRRO_LIVE_DPS_FN` | yes | same register again (harness variable) |
//! | `PRRO_LIVE_EXPERIMENT_TN` | yes | taxpayer code as in `<DAT TN>` (digits) |
//! | `PRRO_LIVE_EXPERIMENT_LOG` | yes | log file, appended, one line per step |
//! | `PRRO_LIVE_DPS_JKS_PATH` | yes | key file (JKS / PFX / Key-6; a key without a certificate needs `<name>.cer` beside it) |
//! | `PRRO_LIVE_DPS_JKS_PASS` | yes | key password (never logged) |
//! | `PRRO_LIVE_DPS_HOST` | no | if set, must equal `https://cabinet.tax.gov.ua:9443` |
//! | `PRRO_LIVE_EXPERIMENT_Z_NO` | no* | Z number; *required when the server's last document is not a Z report |
//! | `PRRO_LIVE_EXPERIMENT_E5_SALES` | no | E5 only: sales to send, 1..=10, default 5 |
//! | `PRRO_LIVE_EXPERIMENT_OFFLINE_CODE` | E2, one of the two | an UNUSED offline code the register already holds |
//! | `PRRO_LIVE_EXPERIMENT_ALLOW_CODE_REQUEST` | E2, one of the two | `1` = no code given: E2 first requests ONE code (T=112, `SIZE='1'`) |
//! | `PRRO_LIVE_EXPERIMENT_Z_SUM_KOP` / `_Z_SELL_COUNT` | cleanup only | totals of the shift being closed |
//!
//! ## Numbering, chain, time (all documents)
//!
//! * Local numbers follow the protocol's per-shift rule (`251051_(1).md` :101, :348):
//!   shift open = 0, then 1, 2, … for every ACCEPTED document; the closing Z takes the
//!   server's last document's `DI` + 1.  (Production uses one per-register counter;
//!   the server has accepted both forms live.)
//! * `<MAC>` = lower-hex SHA-256 of the previous document's unsigned XML: the server's
//!   tip before the shift opens (from `lastChk`), then the last ACCEPTED document.
//!   The closing Z (and END) chain from the tip `lastChk` reports at that moment.
//! * `<TS>` and the envelope `date_time` are the same Kyiv-local `YYYYMMDDHHMMSS`
//!   (production `stage_send::kyiv_comp_date`); `<DAT ZN>` = 0 except on the Z.
//! * XML is the production builder's (`prro::xml`), signed by the production
//!   in-process signer (`InProcessProvider`, `Dstu4145WithGost34311Pb`).
//!
//! The per-experiment message lists and caps are on each test function.

use futures::FutureExt;
use prro::crypto::in_process::InProcessProvider;
use prro::crypto::key_file::{self, CertificateSource};
use prro::crypto::provider::{CryptoProvider, SignCmsRequest};
use prro::crypto::session::SigningSession;
use prro::runtime::key_loader::build_fn_sign;
use prro::services::write_path::mac_recovery::regex_extract_store_hash;
use prro::services::write_path::stage_sign::{
    check_payload_from_json_for_testing, z_report_xml_from_json_for_testing,
};
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, DpsCheckType, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::transports::dps::grpc::GrpcDpsChannel;
use prro::xml::{
    build_canonical_xml, CanonicalDoc, DocumentHeader, OfflineSessionBoundaryPayload,
    ShiftOpenPayload,
};
use prro_crypto::cms::profile::CmsProfile;
use prro_crypto::cms::signed_data::extract_econtent;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Write as _;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::time::Duration;

// ─── Constants ──────────────────────────────────────────────────────────────

const ENV_GATE: &str = "PRRO_LIVE_DPS";
const ENV_EXPERIMENT: &str = "PRRO_LIVE_EXPERIMENT";
const ENV_EXPERIMENT_FN: &str = "PRRO_LIVE_EXPERIMENT_FN";
const ENV_HARNESS_FN: &str = "PRRO_LIVE_DPS_FN";
const ENV_HOST: &str = "PRRO_LIVE_DPS_HOST";
const ENV_TN: &str = "PRRO_LIVE_EXPERIMENT_TN";
const ENV_LOG: &str = "PRRO_LIVE_EXPERIMENT_LOG";
const ENV_KEY_PATH: &str = "PRRO_LIVE_DPS_JKS_PATH";
const ENV_KEY_PASS: &str = "PRRO_LIVE_DPS_JKS_PASS";
const ENV_Z_NO: &str = "PRRO_LIVE_EXPERIMENT_Z_NO";
const ENV_E5_SALES: &str = "PRRO_LIVE_EXPERIMENT_E5_SALES";
const ENV_OFFLINE_CODE: &str = "PRRO_LIVE_EXPERIMENT_OFFLINE_CODE";
const ENV_ALLOW_CODE_REQUEST: &str = "PRRO_LIVE_EXPERIMENT_ALLOW_CODE_REQUEST";
const ENV_Z_SUM_KOP: &str = "PRRO_LIVE_EXPERIMENT_Z_SUM_KOP";
const ENV_Z_SELL_COUNT: &str = "PRRO_LIVE_EXPERIMENT_Z_SELL_COUNT";

/// The ONLY endpoint these experiments connect to: the harness's `DEFAULT_HOST`
/// (`live_dps_extended_smoke.rs`), the tax service's TEST cabinet.
const TEST_ENDPOINT: &str = "https://cabinet.tax.gov.ua:9443";
/// The harness's `TEST_HOST_MARKER`; asserted against the parsed host of [`TEST_ENDPOINT`].
const TEST_HOST: &str = "cabinet.tax.gov.ua";
/// Per-call deadline (the harness's `SMOKE_TIMEOUT_SECS`).
const CALL_TIMEOUT_SECS: u64 = 15;
/// Seconds between two `lastChk` reads while settling the tip before the closing Z.
const SETTLE_PAUSE_SECS: u64 = 5;
/// At most this many `lastChk` reads while settling the tip before the closing Z.
const SETTLE_READS: u32 = 3;

/// One test sale: 1.00 UAH, one cash line, no tax group (the smoke-9 shape, scaled).
const SALE_SUM_KOP: i64 = 100;
const SALE_BODY_JSON: &str = r#"{"items":[{"code":"exp-1","name":"Test item","price_kop":100,"quantity_thousandths":1000,"sum_kop":100}],"payments":[{"name":"CASH","sum_kop":100,"type_code":"0"}]}"#;

// ─── Message caps (every RPC counts: reads and documents) ─────────────────────

/// Preflight: `statusRro` + `lastChk`.
const PREFLIGHT_RPCS: u32 = 2;
/// Closing, worst case: `statusRro`, up to [`SETTLE_READS`] `lastChk`, Z, final
/// `statusRro`, final `lastChk`.
const CLOSING_RPCS: u32 = 1 + SETTLE_READS + 1 + 2;
/// Closing may also send `lastChk` + END — only E2 (after a BEGIN that may have been
/// accepted) and the cleanup test budget for it.
const END_RPCS: u32 = 2;

fn e5_cap(sales: u32) -> u32 {
    // preflight + shift open + (sale + lastChk) per sale + closing
    PREFLIGHT_RPCS + 1 + 2 * sales + CLOSING_RPCS
}
const E0_CAP: u32 = PREFLIGHT_RPCS + 1 + 1 + 1 + 1 + CLOSING_RPCS;
const E2B_CAP: u32 = PREFLIGHT_RPCS + 1 + 1 + 1 + CLOSING_RPCS;
/// E2 also reads `infoRro` in its preflight.
const E2_CAP: u32 = PREFLIGHT_RPCS + 1 + 1 + 1 + 1 + 1 + CLOSING_RPCS + END_RPCS;
/// E2 when it first requests one offline code: + T=112 + the `lastChk` after it.
const E2_CAP_WITH_CODE_REQUEST: u32 = E2_CAP + 2;
const CLEANUP_CAP: u32 = PREFLIGHT_RPCS + CLOSING_RPCS + END_RPCS;

// ─── Pure helpers (offline unit tests at the bottom) ──────────────────────────

/// Why a test does not run: the kill-switch or the experiment switch is not set to it.
fn gate(kill_switch: Option<&str>, experiment: Option<&str>, name: &str) -> Result<(), String> {
    if kill_switch != Some("1") {
        return Err(format!("{ENV_GATE} is not \"1\""));
    }
    match experiment {
        Some(v) if v == name => Ok(()),
        Some(v) => Err(format!("{ENV_EXPERIMENT}={v:?} names another experiment")),
        None => Err(format!("{ENV_EXPERIMENT} is not set")),
    }
}

/// The bare host of an endpoint URL (scheme, userinfo, port and path stripped) — the
/// harness's `host_of`, same order of stripping.
fn host_of(endpoint: &str) -> &str {
    let after_scheme = endpoint.split("://").nth(1).unwrap_or(endpoint);
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    hostport.split(':').next().unwrap_or(hostport)
}

/// The endpoint to connect to: always [`TEST_ENDPOINT`]; a configured
/// `PRRO_LIVE_DPS_HOST` that differs from it in any byte refuses the run.
fn endpoint_checked(configured: Option<&str>) -> Result<&'static str, String> {
    if host_of(TEST_ENDPOINT) != TEST_HOST {
        return Err(format!("internal: {TEST_ENDPOINT} is not the test host"));
    }
    match configured {
        None => Ok(TEST_ENDPOINT),
        Some(v) if v == TEST_ENDPOINT => Ok(TEST_ENDPOINT),
        Some(v) => Err(format!(
            "{ENV_HOST}={v:?} is not exactly {TEST_ENDPOINT}; the experiments run only \
             against the tax service's TEST server"
        )),
    }
}

/// The register: given twice, equal, ten digits, no default.
fn register_checked(
    experiment_fn: Option<&str>,
    harness_fn: Option<&str>,
) -> Result<String, String> {
    let Some(fn_a) = experiment_fn else {
        return Err(format!(
            "{ENV_EXPERIMENT_FN} is required (no default register)"
        ));
    };
    let Some(fn_b) = harness_fn else {
        return Err(format!(
            "{ENV_HARNESS_FN} is required and must equal {ENV_EXPERIMENT_FN}"
        ));
    };
    if fn_a != fn_b {
        return Err(format!(
            "{ENV_EXPERIMENT_FN}={fn_a:?} differs from {ENV_HARNESS_FN}={fn_b:?}"
        ));
    }
    if fn_a.len() != 10 || !fn_a.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("register {fn_a:?} is not ten digits"));
    }
    Ok(fn_a.to_string())
}

fn tn_checked(tn: Option<&str>) -> Result<String, String> {
    match tn {
        Some(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => Ok(v.to_string()),
        Some(v) => Err(format!("{ENV_TN}={v:?} must be digits only")),
        None => Err(format!("{ENV_TN} is required (the register's <DAT TN>)")),
    }
}

fn e5_sales_checked(v: Option<&str>) -> Result<u32, String> {
    match v {
        None => Ok(5),
        Some(s) => match s.trim().parse::<u32>() {
            Ok(n) if (1..=10).contains(&n) => Ok(n),
            _ => Err(format!("{ENV_E5_SALES}={s:?} must be 1..=10")),
        },
    }
}

/// Where E2's offline code comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CodeSource {
    /// An unused code the register already holds (`PRRO_LIVE_EXPERIMENT_OFFLINE_CODE`).
    Given(String),
    /// None given and `PRRO_LIVE_EXPERIMENT_ALLOW_CODE_REQUEST=1`: request ONE (T=112).
    Request,
}

fn code_source_checked(
    code: Option<&str>,
    allow_request: Option<&str>,
) -> Result<CodeSource, String> {
    match (code, allow_request) {
        (Some(c), _) => offline_code_checked(Some(c)).map(CodeSource::Given),
        (None, Some("1")) => Ok(CodeSource::Request),
        (None, _) => Err(format!(
            "E2 needs an offline code: give an UNUSED one the register holds in \
             {ENV_OFFLINE_CODE}, or set {ENV_ALLOW_CODE_REQUEST}=1 to request one (T=112, \
             SIZE 1) as E2's first step"
        )),
    }
}

/// An offline code as the tax service issues it: an opaque base64url-shaped token.
fn offline_code_checked(v: Option<&str>) -> Result<String, String> {
    let Some(code) = v else {
        return Err(format!("{ENV_OFFLINE_CODE} is not set"));
    };
    let ok = !code.is_empty()
        && code.len() <= 32
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(code.to_string())
    } else {
        Err(format!(
            "{ENV_OFFLINE_CODE}={code:?} is not a code-shaped token"
        ))
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Kyiv-local `YYYYMMDDHHMMSS` for `<TS>` and the same digits as the envelope
/// `date_time` (production `stage_send::kyiv_comp_date`).
fn kyiv_ts(now: chrono::DateTime<chrono::Utc>) -> (String, i64) {
    let s = now
        .with_timezone(&chrono_tz::Europe::Kiev)
        .format("%Y%m%d%H%M%S")
        .to_string();
    let n = s.parse::<i64>().unwrap_or(0);
    (s, n)
}

/// What the experiments read out of a document the server returns (`lastChk`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DocSummary {
    fiscal_number: Option<String>,
    tn_digits: Option<String>,
    di: Option<u32>,
    zn: Option<String>,
    c_type: Option<String>,
    z_no: Option<u32>,
    mac_id: Option<String>,
    ts: Option<String>,
}

impl DocSummary {
    fn kind(&self) -> String {
        if let Some(no) = self.z_no {
            return format!("Z(NO={no})");
        }
        match self.c_type.as_deref() {
            Some("108") => "SHIFT_OPEN".into(),
            Some("109") => "OFFLINE_BEGIN".into(),
            Some("110") => "OFFLINE_END".into(),
            Some("0") => "SALE".into(),
            Some("1") => "RETURN".into(),
            Some(t) => format!("C(T={t})"),
            None => "UNKNOWN".into(),
        }
    }
}

/// Attributes of `<name ...>` as (name, value) pairs; both quote styles, blanks
/// around `=` allowed (WebCheck writes `<RQ V ='1'>`, `<DAT  FN='..'>`).
fn element_attrs(text: &str, name: &str) -> Option<Vec<(String, String)>> {
    let open = format!("<{name}");
    let mut from = 0;
    while let Some(pos) = text[from..].find(&open) {
        let start = from + pos + open.len();
        let next = text[start..].chars().next()?;
        if next == '>' || next == '/' || next.is_whitespace() {
            let end = start + text[start..].find('>')?;
            return Some(parse_attrs(&text[start..end]));
        }
        from = start;
    }
    None
}

fn parse_attrs(s: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == '/') {
            i += 1;
        }
        let name_start = i;
        while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '=' {
            i += 1;
        }
        let name: String = chars[name_start..i].iter().collect();
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '=' {
            break;
        }
        i += 1;
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || (chars[i] != '\'' && chars[i] != '"') {
            break;
        }
        let quote = chars[i];
        i += 1;
        let value_start = i;
        while i < chars.len() && chars[i] != quote {
            i += 1;
        }
        let value: String = chars[value_start..i.min(chars.len())].iter().collect();
        i += 1;
        if !name.is_empty() {
            out.push((name, value));
        }
    }
    out
}

fn attr(attrs: &[(String, String)], name: &str) -> Option<String> {
    attrs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
}

/// Read the fields the experiments need out of a document's XML (cp1251 bytes; the
/// fields read are ASCII, a Cyrillic `ПН ` TN prefix is dropped by keeping digits).
fn parse_doc_summary(xml: &[u8]) -> DocSummary {
    let text = String::from_utf8_lossy(xml);
    let mut s = DocSummary::default();
    if let Some(a) = element_attrs(&text, "DAT") {
        s.fiscal_number = attr(&a, "FN");
        s.tn_digits = attr(&a, "TN")
            .map(|v| v.chars().filter(char::is_ascii_digit).collect::<String>())
            .filter(|d| !d.is_empty());
        s.di = attr(&a, "DI").and_then(|v| v.trim().parse().ok());
        s.zn = attr(&a, "ZN");
    }
    s.c_type = element_attrs(&text, "C").and_then(|a| attr(&a, "T"));
    s.z_no = element_attrs(&text, "Z")
        .and_then(|a| attr(&a, "NO"))
        .and_then(|v| v.trim().parse().ok());
    s.mac_id = element_attrs(&text, "MAC").and_then(|a| attr(&a, "ID"));
    s.ts = text.find("<TS>").and_then(|i| {
        let rest = &text[i + 4..];
        rest.find("</TS>").map(|j| rest[..j].to_string())
    });
    s
}

/// Where the server's tip stands relative to a document we just sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TipVerdict {
    /// The tip IS the document just sent (content hash equal).
    SentDoc,
    /// The tip is the document's chain predecessor.
    Predecessor,
    /// Anything else.
    Other,
}

fn classify_tip(tip: &[u8; 32], sent: &[u8; 32], sent_prev: Option<&[u8; 32]>) -> TipVerdict {
    if tip == sent {
        TipVerdict::SentDoc
    } else if sent_prev == Some(tip) {
        TipVerdict::Predecessor
    } else {
        TipVerdict::Other
    }
}

/// The Z number: the env override, else the server's last Z report's number + 1.
fn next_z_number(last: &DocSummary, env_override: Option<&str>) -> Result<(u32, String), String> {
    if let Some(v) = env_override {
        return match v.trim().parse::<u32>() {
            Ok(n) if n >= 1 => Ok((n, format!("{ENV_Z_NO}={n}"))),
            _ => Err(format!("{ENV_Z_NO}={v:?} must be a positive number")),
        };
    }
    match last.z_no {
        Some(n) => Ok((
            n.saturating_add(1),
            format!("server's last document is Z NO={n}"),
        )),
        None => Err(format!(
            "the server's last document is {} (not a Z report), so the next Z number cannot \
             be derived; set {ENV_Z_NO}",
            last.kind()
        )),
    }
}

/// Every reason the server's state rules a run out (empty = go).
fn preflight_problems(
    expect_open_shift: bool,
    open_shift: bool,
    online: bool,
    last: Option<&DocSummary>,
    register: &str,
    tn: &str,
) -> Vec<String> {
    let mut p = Vec::new();
    if expect_open_shift && !open_shift {
        p.push("the server reports NO open shift; there is nothing to close".to_string());
    }
    if !expect_open_shift && open_shift {
        p.push("the server reports a shift already OPEN".to_string());
    }
    if !expect_open_shift && !online {
        p.push("the server reports the register OFFLINE (an offline session is open)".to_string());
    }
    match last {
        None => p.push(
            "the server returned no readable last document (genesis register or unreadable \
             answer); the experiments need a register with an accepted chain"
                .to_string(),
        ),
        Some(s) => {
            if s.fiscal_number.as_deref() != Some(register) {
                p.push(format!(
                    "the last document's FN is {:?}, not {register}",
                    s.fiscal_number
                ));
            }
            if s.tn_digits.as_deref() != Some(tn) {
                p.push(format!(
                    "the last document's TN digits are {:?}, not {tn} ({ENV_TN})",
                    s.tn_digits
                ));
            }
            if s.di.is_none() {
                p.push("the last document carries no readable DI".to_string());
            }
            if !expect_open_shift && s.c_type.as_deref() == Some("109") {
                p.push("the last document is an offline BEGIN (session open)".to_string());
            }
        }
    }
    p
}

/// `key=value` for the log; a value with blanks, quotes or `=` is double-quoted.
fn kv(key: &str, value: &str) -> String {
    let v = value.replace(['\n', '\r'], " ");
    if v.is_empty() {
        return format!("{key}=-");
    }
    if v.chars().any(|c| c.is_whitespace() || c == '"' || c == '=') {
        format!("{key}=\"{}\"", v.replace('"', "'"))
    } else {
        format!("{key}={v}")
    }
}

fn log_line(
    utc: &str,
    exp: &str,
    step: u32,
    rpc: u32,
    cap: u32,
    fields: &[(&str, String)],
) -> String {
    let mut line = format!("{utc} exp={exp} step={step} rpc={rpc}/{cap}");
    for (k, v) in fields {
        line.push(' ');
        line.push_str(&kv(k, v));
    }
    line
}

fn z_payload_json(sum_kop: i64, sell_count: u32) -> String {
    if sell_count == 0 {
        return r#"{"payments":[],"sell_count":0,"return_count":0}"#.to_string();
    }
    format!(
        r#"{{"payments":[{{"name":"CASH","sum_in_kop":{sum_kop},"sum_out_kop":0,"type_code":"0"}}],"sell_count":{sell_count},"return_count":0}}"#
    )
}

fn header(
    fiscal_number: &str,
    tn: &str,
    z: u32,
    ts: &str,
    prev: Option<&[u8; 32]>,
) -> DocumentHeader {
    DocumentHeader::with_defaults(
        fiscal_number,
        tn,
        z,
        ts,
        prev.map(|p| hex_lower(p)).unwrap_or_default(),
    )
}

fn shift_open_xml(
    fiscal_number: &str,
    tn: &str,
    ts: &str,
    prev: Option<&[u8; 32]>,
) -> Result<Vec<u8>, String> {
    build_canonical_xml(&CanonicalDoc::ShiftOpen(ShiftOpenPayload {
        header: header(fiscal_number, tn, 0, ts, prev),
        opening_sum: 0,
    }))
    .map_err(|e| e.to_string())
}

fn sale_xml(
    fiscal_number: &str,
    tn: &str,
    ts: &str,
    prev: Option<&[u8; 32]>,
    di: u32,
) -> Result<Vec<u8>, String> {
    let payload = check_payload_from_json_for_testing(
        header(fiscal_number, tn, 0, ts, prev),
        di,
        SALE_BODY_JSON,
        SALE_SUM_KOP,
        None,
    )
    .map_err(|e| e.to_string())?;
    build_canonical_xml(&CanonicalDoc::Sell(payload)).map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
fn z_xml(
    fiscal_number: &str,
    tn: &str,
    ts: &str,
    prev: Option<&[u8; 32]>,
    di: u32,
    z_no: u32,
    sum_kop: i64,
    sell_count: u32,
) -> Result<Vec<u8>, String> {
    z_report_xml_from_json_for_testing(
        header(fiscal_number, tn, z_no, ts, prev),
        di,
        &z_payload_json(sum_kop, sell_count),
    )
}

/// Offline-session BEGIN (`begin = true`, `<C T="109">`) or END (`<C T="110">`).
/// `mac_id = Some(code)` gives the offline `<MAC ID='code'>`; END is online-shaped (bare).
fn boundary_xml(
    begin: bool,
    fiscal_number: &str,
    tn: &str,
    ts: &str,
    prev: Option<&[u8; 32]>,
    di: u32,
    mac_id: Option<&str>,
) -> Result<Vec<u8>, String> {
    let mut h = header(fiscal_number, tn, 0, ts, prev);
    h.mac_id = mac_id.map(str::to_string);
    let p = OfflineSessionBoundaryPayload {
        header: h,
        local_number: di,
    };
    let doc = if begin {
        CanonicalDoc::OfflineSessionBegin(p)
    } else {
        CanonicalDoc::OfflineSessionEnd(p)
    };
    build_canonical_xml(&doc).map_err(|e| e.to_string())
}

// ─── Live runtime ───────────────────────────────────────────────────────────

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// A signed document ready to send, with everything the log records about it.
struct Built {
    kind: &'static str,
    di: u32,
    prev: Option<[u8; 32]>,
    unsigned_sha: [u8; 32],
    unsigned_len: usize,
    mac_id: Option<String>,
    envelope: CheckEnvelope,
}

#[derive(Debug)]
enum Answer {
    Ok(CheckAck),
    Refused { code: i32, message: String },
    Other(String),
}

struct SendOutcome {
    answer: Answer,
    store: Option<[u8; 32]>,
}

/// One-line answer for messages: never the answer's byte fields.
fn answer_summary(a: &Answer) -> String {
    match a {
        Answer::Ok(ack) => format!("OK(id={})", ack.id),
        Answer::Refused { code, message } => format!("REFUSED({code}: {message})"),
        Answer::Other(e) => format!("OTHER({e})"),
    }
}

struct LastDoc {
    id: String,
    tip: Option<[u8; 32]>,
    summary: Option<DocSummary>,
}

struct SaleRec {
    unsigned_sha: [u8; 32],
    sum_kop: i64,
    ids: BTreeSet<String>,
    unknown: bool,
}

struct Run {
    name: &'static str,
    fiscal_number: String,
    tn: String,
    endpoint: &'static str,
    session: SigningSession,
    provider: InProcessProvider,
    channel: Option<GrpcDpsChannel>,
    log: std::fs::File,
    step: u32,
    rpcs: u32,
    cap: u32,
    z_number: u32,
    z_totals_override: Option<(i64, u32)>,
    /// The tip our accepted answers imply (pre-run: the server's tip).
    expected_tip: Option<[u8; 32]>,
    /// DI of our last accepted document in this shift (shift open = 0).
    last_accepted_di: Option<u32>,
    /// DI of the server's last document at preflight.
    server_last_di: Option<u32>,
    shift_open_sent: bool,
    /// An END may be sent at closing: only after an accepted BEGIN, or in cleanup.
    may_need_end: bool,
    sales: Vec<SaleRec>,
}

impl Run {
    /// Gates, then every local check (env, key, log file).  `None` = not armed (SKIP).
    /// Panics on a misconfigured ARMED run — before any contact with the server.
    fn arm(name: &'static str) -> Option<Run> {
        if let Err(why) = gate(
            env(ENV_GATE).as_deref(),
            env(ENV_EXPERIMENT).as_deref(),
            name,
        ) {
            println!("=== {name} SKIP: {why} ===");
            return None;
        }
        let refuse = |why: String| -> ! { panic!("{name} REFUSED before any message: {why}") };
        let endpoint = endpoint_checked(env(ENV_HOST).as_deref()).unwrap_or_else(|e| refuse(e));
        let fiscal_number = register_checked(
            env(ENV_EXPERIMENT_FN).as_deref(),
            env(ENV_HARNESS_FN).as_deref(),
        )
        .unwrap_or_else(|e| refuse(e));
        let tn = tn_checked(env(ENV_TN).as_deref()).unwrap_or_else(|e| refuse(e));
        let log_path = env(ENV_LOG).unwrap_or_else(|| refuse(format!("{ENV_LOG} is required")));
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .unwrap_or_else(|e| refuse(format!("cannot open {ENV_LOG}={log_path}: {e}")));
        let (Some(key_path), Some(key_pass)) = (env(ENV_KEY_PATH), env(ENV_KEY_PASS)) else {
            refuse(format!("{ENV_KEY_PATH} and {ENV_KEY_PASS} are required"))
        };
        let key_bytes = std::fs::read(&key_path)
            .unwrap_or_else(|e| refuse(format!("cannot read the key file: {}", e.kind())));
        let opened = key_file::open(Path::new(&key_path), &key_bytes, &key_pass)
            .unwrap_or_else(|e| refuse(format!("cannot open the key: {e}")));
        if let CertificateSource::Missing { expected } = &opened.certificate {
            refuse(format!(
                "the key has no certificate and none is at {}",
                expected.display()
            ));
        }
        let session = SigningSession::from_extracted("live-experiment".to_string(), opened.key)
            .unwrap_or_else(|e| refuse(format!("signing session: {e:?}")));
        Some(Run {
            name,
            fiscal_number,
            tn,
            endpoint,
            session,
            provider: InProcessProvider::new(),
            channel: None,
            log,
            step: 0,
            rpcs: 0,
            cap: 0,
            z_number: 0,
            z_totals_override: None,
            expected_tip: None,
            last_accepted_di: None,
            server_last_di: None,
            shift_open_sent: false,
            may_need_end: false,
            sales: Vec::new(),
        })
    }

    fn note(&mut self, fields: &[(&str, String)]) {
        self.step += 1;
        let utc = chrono::Utc::now().to_rfc3339();
        let line = log_line(&utc, self.name, self.step, self.rpcs, self.cap, fields);
        println!("{line}");
        let _ = writeln!(self.log, "{line}");
        let _ = self.log.flush();
    }

    /// Count one RPC against the cap; refuse (nothing sent) past it.
    fn take_rpc(&mut self, what: &str) -> Result<(), String> {
        if self.rpcs >= self.cap {
            let why = format!("message cap {} reached; NOT sending {what}", self.cap);
            self.note(&[("event", "CAP_REACHED".into()), ("detail", why.clone())]);
            return Err(why);
        }
        self.rpcs += 1;
        Ok(())
    }

    fn channel(&self) -> Result<&GrpcDpsChannel, String> {
        self.channel
            .as_ref()
            .ok_or_else(|| "not connected".to_string())
    }

    fn fn_sign(&self) -> Result<CheckSignBlob, String> {
        build_fn_sign(&self.session, &self.fiscal_number).map_err(|e| format!("fn_sign: {e:?}"))
    }

    async fn connect(&mut self, cap: u32) {
        self.cap = cap;
        self.note(&[
            ("event", "START".into()),
            ("register", self.fiscal_number.clone()),
            ("tn", self.tn.clone()),
            ("endpoint", self.endpoint.into()),
            ("cap", cap.to_string()),
        ]);
        let ch = GrpcDpsChannel::connect(self.endpoint, Duration::from_secs(CALL_TIMEOUT_SECS))
            .await
            .unwrap_or_else(|e| panic!("{} REFUSED: connect failed: {e:?}", self.name));
        self.channel = Some(ch);
    }

    async fn status(&mut self, label: &str) -> Result<StatusSnapshot, String> {
        self.take_rpc("statusRro")?;
        let sign = self.fn_sign()?;
        let r = self.channel()?.status_rro(&sign).await;
        match &r {
            Ok(s) => self.note(&[
                ("event", "STATUS".into()),
                ("label", label.into()),
                ("open_shift", s.open_shift.to_string()),
                ("online", s.online.to_string()),
                ("last_signer", s.last_signer.clone()),
            ]),
            Err(e) => self.note(&[
                ("event", "STATUS".into()),
                ("label", label.into()),
                ("error", format!("{e:?}")),
            ]),
        }
        r.map_err(|e| format!("{e:?}"))
    }

    async fn info(&mut self) -> Result<RroInfo, String> {
        self.take_rpc("infoRro")?;
        let sign = self.fn_sign()?;
        let r = self.channel()?.info_rro(&sign).await;
        match &r {
            Ok(i) => self.note(&[
                ("event", "INFO".into()),
                ("status_rro", i.status_rro.to_string()),
                ("offline_allowed", i.offline_allowed.to_string()),
                ("open_shift", i.open_shift.to_string()),
                ("online", i.online.to_string()),
                ("lnum", i.lnum.to_string()),
            ]),
            Err(e) => self.note(&[("event", "INFO".into()), ("error", format!("{e:?}"))]),
        }
        r.map_err(|e| format!("{e:?}"))
    }

    /// One `lastChk`, logged: id, tip (SHA-256 of the returned document's content),
    /// and the fields read out of that document.
    async fn last(&mut self, label: &str) -> Result<LastDoc, String> {
        self.take_rpc("lastChk")?;
        let sign = self.fn_sign()?;
        let r = self.channel()?.last_chk(&sign).await;
        match r {
            Ok(ack) => {
                let content = if ack.data_sign.is_empty() {
                    None
                } else {
                    extract_econtent(&ack.data_sign).ok()
                };
                let tip = content.as_deref().map(sha256);
                let summary = content.as_deref().map(parse_doc_summary);
                let s = summary.clone().unwrap_or_default();
                self.note(&[
                    ("event", "LASTCHK".into()),
                    ("label", label.into()),
                    ("id", ack.id.clone()),
                    ("data_sign_len", ack.data_sign.len().to_string()),
                    ("tip", tip.map(|t| hex_lower(&t)).unwrap_or_default()),
                    ("readable", content.is_some().to_string()),
                    ("doc", s.kind()),
                    ("di", s.di.map(|d| d.to_string()).unwrap_or_default()),
                    ("fn", s.fiscal_number.clone().unwrap_or_default()),
                    ("tn", s.tn_digits.clone().unwrap_or_default()),
                    ("zn", s.zn.clone().unwrap_or_default()),
                    ("mac_id", s.mac_id.clone().unwrap_or_default()),
                    ("ts", s.ts.clone().unwrap_or_default()),
                ]);
                Ok(LastDoc {
                    id: ack.id,
                    tip,
                    summary,
                })
            }
            Err(e) => {
                self.note(&[
                    ("event", "LASTCHK".into()),
                    ("label", label.into()),
                    ("error", format!("{e:?}")),
                ]);
                Err(format!("{e:?}"))
            }
        }
    }

    /// Sign `xml` (production signer) and wrap it as the wire envelope.  Local only.
    #[allow(clippy::too_many_arguments)]
    async fn sign(
        &self,
        kind: &'static str,
        xml: Vec<u8>,
        di: u32,
        wire_local_number: i32,
        prev: Option<[u8; 32]>,
        check_type: DpsCheckType,
        id_offline: Option<String>,
        mac_id: Option<String>,
        date_time: i64,
    ) -> Result<Built, String> {
        let signed = self
            .provider
            .sign_cms_detached(SignCmsRequest {
                session: &self.session,
                canonical_xml: &xml,
                profile: CmsProfile::Dstu4145WithGost34311Pb,
            })
            .await
            .map_err(|e| format!("sign {kind}: {e:?}"))?;
        Ok(Built {
            kind,
            di,
            prev,
            unsigned_sha: sha256(&xml),
            unsigned_len: xml.len(),
            mac_id,
            envelope: CheckEnvelope {
                rro_fn: self.fiscal_number.clone(),
                date_time,
                check_sign: signed.0,
                local_number: wire_local_number,
                check_type,
                id_offline: id_offline.unwrap_or_default(),
                id_cancel: String::new(),
            },
        })
    }

    /// One `sendChkV2` (exactly one RPC, no retry), logged in full except the bytes.
    async fn send(&mut self, label: &str, b: &Built) -> Result<SendOutcome, String> {
        self.take_rpc(b.kind)?;
        let (result, observation) = self.channel()?.send_chk_observed(b.envelope.clone()).await;
        let diag = format!("{:?}", observation.diagnostics());
        let (answer, store) = match result {
            Ok(ack) => (Answer::Ok(ack), None),
            Err(e) => {
                let store = regex_extract_store_hash(&e.to_string());
                match e {
                    DpsError::Server { code, message } => {
                        (Answer::Refused { code, message }, store)
                    }
                    other => (Answer::Other(format!("{other:?}")), store),
                }
            }
        };
        let mut fields: Vec<(&str, String)> = vec![
            ("event", "SEND".into()),
            ("label", label.into()),
            ("type", b.kind.into()),
            ("di", b.di.to_string()),
            ("wire_local_number", b.envelope.local_number.to_string()),
            ("check_type", format!("{:?}", b.envelope.check_type)),
            ("date_time", b.envelope.date_time.to_string()),
            ("prev", b.prev.map(|p| hex_lower(&p)).unwrap_or_default()),
            ("mac_id", b.mac_id.clone().unwrap_or_default()),
            ("id_offline", b.envelope.id_offline.clone()),
            ("unsigned_sha256", hex_lower(&b.unsigned_sha)),
            ("unsigned_len", b.unsigned_len.to_string()),
            ("signed_len", b.envelope.check_sign.len().to_string()),
            ("envelope_sha256", hex_lower(&b.envelope.wire_hash())),
        ];
        match &answer {
            Answer::Ok(ack) => {
                fields.push(("answer", "OK".into()));
                fields.push(("id", ack.id.clone()));
                fields.push(("id_sign_len", ack.id_sign.len().to_string()));
                fields.push(("data_sign_len", ack.data_sign.len().to_string()));
            }
            Answer::Refused { code, message } => {
                fields.push(("answer", "REFUSED".into()));
                fields.push(("code", code.to_string()));
                fields.push(("message", message.clone()));
            }
            Answer::Other(e) => {
                fields.push(("answer", "OTHER".into()));
                fields.push(("error", e.clone()));
            }
        }
        fields.push(("store", store.map(|s| hex_lower(&s)).unwrap_or_default()));
        fields.push(("diag", diag));
        self.note(&fields);
        Ok(SendOutcome { answer, store })
    }

    /// Preflight reads (`statusRro`, `lastChk`, optionally `infoRro`); panics — before
    /// anything fiscal is sent — on anything unexpected, after logging what it saw.
    async fn preflight(&mut self, expect_open_shift: bool, need_info: bool) -> Option<RroInfo> {
        let refuse = |run: &mut Run, why: String| -> ! {
            run.note(&[("event", "REFUSED".into()), ("detail", why.clone())]);
            panic!("{} REFUSED (nothing fiscal sent): {why}", run.name)
        };
        let status = match self.status("preflight").await {
            Ok(s) => s,
            Err(e) => refuse(self, format!("statusRro failed: {e}")),
        };
        let last = match self.last("preflight").await {
            Ok(l) => l,
            Err(e) => refuse(self, format!("lastChk failed: {e}")),
        };
        let info = if need_info {
            match self.info().await {
                Ok(i) if i.offline_allowed => Some(i),
                Ok(_) => refuse(
                    self,
                    "infoRro: offline is not allowed for this register".into(),
                ),
                Err(e) => refuse(self, format!("infoRro failed: {e}")),
            }
        } else {
            None
        };
        let summary = if last.tip.is_some() {
            last.summary.clone()
        } else {
            None
        };
        let problems = preflight_problems(
            expect_open_shift,
            status.open_shift,
            status.online,
            summary.as_ref(),
            &self.fiscal_number,
            &self.tn,
        );
        if !problems.is_empty() {
            refuse(self, problems.join("; "));
        }
        self.expected_tip = last.tip;
        self.server_last_di = summary.as_ref().and_then(|s| s.di);
        if expect_open_shift {
            self.shift_open_sent = true;
            self.may_need_end = true;
            let z = env(ENV_Z_NO);
            let z = z.as_deref().unwrap_or("");
            self.z_number = match z.trim().parse::<u32>() {
                Ok(n) if n >= 1 => n,
                _ => refuse(self, format!("cleanup needs {ENV_Z_NO}")),
            };
        } else {
            let summary = summary.unwrap_or_default();
            match next_z_number(&summary, env(ENV_Z_NO).as_deref()) {
                Ok((z, why)) => {
                    self.z_number = z;
                    self.note(&[
                        ("event", "PREFLIGHT_OK".into()),
                        (
                            "tip",
                            self.expected_tip.map(|t| hex_lower(&t)).unwrap_or_default(),
                        ),
                        (
                            "server_last_di",
                            summary.di.map(|d| d.to_string()).unwrap_or_default(),
                        ),
                        ("next_di", "0 (shift open), then 1, 2, ...".into()),
                        ("z_number", z.to_string()),
                        ("z_number_from", why),
                    ]);
                }
                Err(e) => refuse(self, e),
            }
        }
        info
    }

    async fn open_shift(&mut self) -> Result<(), String> {
        let prev = self.expected_tip;
        let (ts, dt) = kyiv_ts(chrono::Utc::now());
        let xml = shift_open_xml(&self.fiscal_number, &self.tn, &ts, prev.as_ref())?;
        let b = self
            .sign(
                "SHIFT_OPEN",
                xml,
                0,
                0,
                prev,
                DpsCheckType::ServiceChk,
                None,
                None,
                dt,
            )
            .await?;
        self.shift_open_sent = true;
        let out = self.send("open shift", &b).await?;
        match out.answer {
            Answer::Ok(_) => {
                self.expected_tip = Some(b.unsigned_sha);
                self.last_accepted_di = Some(0);
                Ok(())
            }
            other => Err(format!(
                "SHIFT_OPEN not accepted: {}",
                answer_summary(&other)
            )),
        }
    }

    /// E2 only, behind `PRRO_LIVE_EXPERIMENT_ALLOW_CODE_REQUEST=1`: ONE T=112 request for
    /// ONE code (production `t112::build_t112_request`), then `lastChk` — the request moves
    /// the chain, so the tip is re-read from the server, never assumed.
    async fn request_one_code(&mut self) -> Result<String, String> {
        use prro::transports::dps::t112::{build_t112_request, kyiv_comp_date_now};
        let di = self
            .server_last_di
            .map(|d| d + 1)
            .ok_or("server's last DI unknown; no code request sent")?;
        let prev = self.expected_tip;
        let prev_hex = prev.map(|p| hex_lower(&p)).unwrap_or_default();
        let req = build_t112_request(
            &self.fiscal_number,
            &self.tn,
            di,
            1,
            kyiv_comp_date_now(),
            &prev_hex,
        )
        .map_err(|e| e.to_string())?;
        let b = self
            .sign(
                "T112_ASK_CODES",
                req.xml.into_bytes(),
                di,
                di as i32,
                prev,
                DpsCheckType::ServiceChk,
                None,
                None,
                req.comp_date,
            )
            .await?;
        self.take_rpc(b.kind)?;
        let r = self.channel()?.ask_offline_codes(b.envelope.clone()).await;
        let mut fields: Vec<(&str, String)> = vec![
            ("event", "SEND".into()),
            ("label", "E2 code request (SIZE 1)".into()),
            ("type", b.kind.into()),
            ("di", b.di.to_string()),
            ("check_type", format!("{:?}", b.envelope.check_type)),
            ("date_time", b.envelope.date_time.to_string()),
            ("prev", prev_hex),
            ("unsigned_sha256", hex_lower(&b.unsigned_sha)),
            ("unsigned_len", b.unsigned_len.to_string()),
            ("signed_len", b.envelope.check_sign.len().to_string()),
        ];
        let codes = match r {
            Ok(resp) => {
                fields.push(("answer", "OK".into()));
                fields.push(("codes", resp.codes.join(",")));
                resp.codes
            }
            Err(e) => {
                fields.push(("answer", "ERROR".into()));
                fields.push(("error", format!("{e:?}")));
                fields.push((
                    "store",
                    regex_extract_store_hash(&e.to_string())
                        .map(|s| hex_lower(&s))
                        .unwrap_or_default(),
                ));
                self.note(&fields);
                return Err(format!("code request not answered with codes: {e:?}"));
            }
        };
        self.note(&fields);
        let last = self.last("E2 after the code request").await?;
        let Some(tip) = last.tip else {
            return Err("tip unreadable after the code request; shift NOT opened".into());
        };
        self.note(&[
            ("event", "E2_TIP_AFTER_CODE_REQUEST".into()),
            ("tip_is_request", (tip == b.unsigned_sha).to_string()),
        ]);
        self.expected_tip = Some(tip);
        codes
            .into_iter()
            .next()
            .ok_or_else(|| "the code request returned no code; shift NOT opened".to_string())
    }

    fn next_di(&self) -> u32 {
        self.last_accepted_di.map(|d| d + 1).unwrap_or(1)
    }

    /// A sale chained from `prev` with the next local number.  Local only.
    async fn build_sale(&self, prev: Option<[u8; 32]>) -> Result<Built, String> {
        let di = self.next_di();
        let (ts, dt) = kyiv_ts(chrono::Utc::now());
        let xml = sale_xml(&self.fiscal_number, &self.tn, &ts, prev.as_ref(), di)?;
        self.sign(
            "SALE",
            xml,
            di,
            di as i32,
            prev,
            DpsCheckType::Chk,
            None,
            None,
            dt,
        )
        .await
    }

    /// Book a sale's answer: an accepted sale moves the chain and the totals.
    fn record_sale(&mut self, b: &Built, out: &SendOutcome) {
        let idx = match self
            .sales
            .iter()
            .position(|s| s.unsigned_sha == b.unsigned_sha)
        {
            Some(i) => i,
            None => {
                self.sales.push(SaleRec {
                    unsigned_sha: b.unsigned_sha,
                    sum_kop: SALE_SUM_KOP,
                    ids: BTreeSet::new(),
                    unknown: false,
                });
                self.sales.len() - 1
            }
        };
        match &out.answer {
            Answer::Ok(ack) => {
                self.sales[idx].ids.insert(ack.id.clone());
                self.expected_tip = Some(b.unsigned_sha);
                self.last_accepted_di = Some(b.di);
            }
            Answer::Refused { .. } => {}
            Answer::Other(_) => self.sales[idx].unknown = true,
        }
    }

    /// Z totals: every distinct fiscal id the server gave a sale counts once; a sale
    /// whose answer was lost counts only if it is the server's tip at closing.
    fn z_totals(&self, server_tip: Option<[u8; 32]>) -> (i64, u32) {
        if let Some(t) = self.z_totals_override {
            return t;
        }
        let mut sum = 0i64;
        let mut count = 0u32;
        for s in &self.sales {
            let n = if s.ids.is_empty() && s.unknown && server_tip == Some(s.unsigned_sha) {
                1
            } else {
                s.ids.len() as u32
            };
            sum += s.sum_kop * i64::from(n);
            count += n;
        }
        (sum, count)
    }

    /// Always runs.  Closes the shift with a Z chained from the tip the server reports
    /// (after an END, if an offline session is open and one is allowed), then logs how
    /// the register was left.  Returns `true` when the server reports the shift closed.
    async fn close(&mut self) -> bool {
        if !self.shift_open_sent {
            let last = self.last("final").await.ok();
            self.left(None, last.as_ref(), "shift open was never sent");
            return true;
        }
        let status = match self.status("close: shift state").await {
            Ok(s) => s,
            Err(e) => {
                self.left(None, None, &format!("statusRro failed at closing: {e}"));
                return false;
            }
        };
        if !status.open_shift {
            let last = self.last("final").await.ok();
            self.left(Some(false), last.as_ref(), "no open shift; no Z sent");
            return true;
        }
        if !status.online {
            if !self.may_need_end {
                let last = self.last("final").await.ok();
                self.left(
                    Some(true),
                    last.as_ref(),
                    "server reports OFFLINE unexpectedly; nothing sent",
                );
                return false;
            }
            if let Err(e) = self.send_end().await {
                let last = self.last("final").await.ok();
                self.left(
                    Some(true),
                    last.as_ref(),
                    &format!("END not sent/accepted: {e}"),
                );
                return false;
            }
        }
        // Settle: read the tip until it equals the one our accepted answers imply.
        let mut reads = 0;
        let last = loop {
            reads += 1;
            let l = self.last(&format!("close: settle read {reads}")).await;
            let agrees = matches!(&l, Ok(d) if d.tip.is_some() && d.tip == self.expected_tip);
            if agrees || reads >= SETTLE_READS || l.is_err() {
                break l;
            }
            tokio::time::sleep(Duration::from_secs(SETTLE_PAUSE_SECS)).await;
        };
        let last = match last {
            Ok(l) => l,
            Err(e) => {
                self.left(Some(true), None, &format!("lastChk failed at closing: {e}"));
                return false;
            }
        };
        let (Some(tip), Some(di)) = (last.tip, last.summary.as_ref().and_then(|s| s.di)) else {
            self.left(Some(true), Some(&last), "server tip unreadable; no Z sent");
            return false;
        };
        if Some(tip) != self.expected_tip {
            self.note(&[
                ("event", "TIP_DISAGREES".into()),
                ("server_tip", hex_lower(&tip)),
                (
                    "expected_tip",
                    self.expected_tip.map(|t| hex_lower(&t)).unwrap_or_default(),
                ),
                ("detail", "Z chained from the SERVER's tip".into()),
            ]);
        }
        let (sum, count) = self.z_totals(Some(tip));
        let z_di = di + 1;
        let (ts, dt) = kyiv_ts(chrono::Utc::now());
        let built = match z_xml(
            &self.fiscal_number,
            &self.tn,
            &ts,
            Some(&tip),
            z_di,
            self.z_number,
            sum,
            count,
        ) {
            Ok(xml) => {
                self.sign(
                    "Z_REPORT",
                    xml,
                    z_di,
                    z_di as i32,
                    Some(tip),
                    DpsCheckType::ZReport,
                    None,
                    None,
                    dt,
                )
                .await
            }
            Err(e) => Err(e),
        };
        self.note(&[
            ("event", "Z_TOTALS".into()),
            ("z_number", self.z_number.to_string()),
            ("sum_kop", sum.to_string()),
            ("sell_count", count.to_string()),
        ]);
        let z_answer = match built {
            Ok(b) => match self.send("close: Z report", &b).await {
                Ok(out) => answer_summary(&out.answer),
                Err(e) => e,
            },
            Err(e) => format!("Z not built: {e}"),
        };
        let open_after = self.status("final").await.ok().map(|s| s.open_shift);
        let last = self.last("final").await.ok();
        self.left(open_after, last.as_ref(), &format!("z_answer={z_answer}"));
        open_after == Some(false)
    }

    /// END of an offline session, online-shaped (bare `<MAC>`, empty `id_offline`),
    /// chained from the tip the server reports; DI = server's last DI + 1.
    async fn send_end(&mut self) -> Result<(), String> {
        let last = self.last("close: before END").await?;
        let (Some(tip), Some(di)) = (last.tip, last.summary.as_ref().and_then(|s| s.di)) else {
            return Err("server tip unreadable".into());
        };
        let end_di = di + 1;
        let (ts, dt) = kyiv_ts(chrono::Utc::now());
        let xml = boundary_xml(
            false,
            &self.fiscal_number,
            &self.tn,
            &ts,
            Some(&tip),
            end_di,
            None,
        )?;
        let b = self
            .sign(
                "OFFLINE_END",
                xml,
                end_di,
                end_di as i32,
                Some(tip),
                DpsCheckType::ServiceChk,
                None,
                None,
                dt,
            )
            .await?;
        let out = self.send("close: offline END", &b).await?;
        match out.answer {
            Answer::Ok(_) => {
                self.expected_tip = Some(b.unsigned_sha);
                self.last_accepted_di = Some(end_di);
                Ok(())
            }
            other => Err(answer_summary(&other)),
        }
    }

    /// The last log line: how the register was left.
    fn left(&mut self, open_shift: Option<bool>, last: Option<&LastDoc>, detail: &str) {
        let shift = match open_shift {
            Some(true) => "OPEN",
            Some(false) => "CLOSED",
            None => "UNKNOWN",
        };
        let s = last.and_then(|l| l.summary.clone()).unwrap_or_default();
        self.note(&[
            ("event", "LEFT".into()),
            ("shift", shift.into()),
            (
                "server_tip",
                last.and_then(|l| l.tip)
                    .map(|t| hex_lower(&t))
                    .unwrap_or_default(),
            ),
            (
                "server_last_id",
                last.map(|l| l.id.clone()).unwrap_or_default(),
            ),
            ("server_last_doc", s.kind()),
            (
                "server_last_di",
                s.di.map(|d| d.to_string()).unwrap_or_default(),
            ),
            ("messages_used", format!("{}/{}", self.rpcs, self.cap)),
            ("detail", detail.into()),
        ]);
    }

    /// Log the body's outcome, close, and fail the test loudly if anything went wrong.
    async fn close_and_finish(
        mut self,
        body: Result<Result<(), String>, Box<dyn std::any::Any + Send>>,
    ) {
        let body_outcome = match &body {
            Ok(Ok(())) => "completed".to_string(),
            Ok(Err(e)) => format!("stopped: {e}"),
            Err(p) => format!(
                "panicked: {}",
                p.downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default()
            ),
        };
        self.note(&[("event", "BODY".into()), ("outcome", body_outcome.clone())]);
        let closed = self.close().await;
        assert!(
            closed,
            "{}: the shift may be LEFT OPEN — see the LEFT line in the log; body {body_outcome}",
            self.name
        );
        assert!(
            matches!(body, Ok(Ok(()))),
            "{}: experiment body {body_outcome} (the shift was closed)",
            self.name
        );
    }
}

// ─── E5 — does "last document" lag? ──────────────────────────────────────────

/// **E5 — does `lastChk` lag behind an accepted sale?**
///
/// Messages, in order (cap = 10 + 2·N; N = `PRRO_LIVE_EXPERIMENT_E5_SALES`, default 5,
/// max 10 → cap 20 by default, 30 at most):
/// 1. `statusRro`, `lastChk` (preflight).
/// 2. SHIFT_OPEN (DI 0, `<MAC>` = server tip).
/// 3. For k = 1..N: SALE k (DI k, 1.00 UAH, `<MAC>` = previous accepted document) →
///    at once `lastChk`; logged verdict JUST_ACCEPTED / PREDECESSOR / OTHER plus whether
///    the returned id equals the sale's id.  A sale that is not accepted stops the loop.
/// 4. Closing: `statusRro`, ≤3 `lastChk` (5 s apart, until the tip equals the last
///    accepted sale), Z (N sales, N·1.00 UAH), `statusRro`, `lastChk`.
///
/// Nothing in any document differs from a normal one.  Confirms: every verdict is
/// JUST_ACCEPTED.  Refutes: any PREDECESSOR (the "absent" verdict needs a settle delay).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e5_last_document_lag() {
    let Some(mut run) = Run::arm("live_e5_last_document_lag") else {
        return;
    };
    let n = e5_sales_checked(env(ENV_E5_SALES).as_deref())
        .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    run.connect(e5_cap(n)).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e5_body(&mut run, n)).catch_unwind().await;
    run.close_and_finish(body).await;
}

async fn e5_body(run: &mut Run, n: u32) -> Result<(), String> {
    run.open_shift().await?;
    let (mut just, mut pred, mut other) = (0u32, 0u32, 0u32);
    for k in 1..=n {
        let prev = run.expected_tip;
        let sale = run.build_sale(prev).await?;
        let out = run.send(&format!("E5 sale {k}/{n}"), &sale).await?;
        run.record_sale(&sale, &out);
        let Answer::Ok(ack) = &out.answer else {
            return Err(format!("E5: sale {k} not accepted; no further sales sent"));
        };
        let accepted_id = ack.id.clone();
        let last = run.last(&format!("E5 right after sale {k}")).await;
        let (verdict, id_match) = match &last {
            Ok(l) => match l.tip {
                Some(tip) => {
                    let v = match classify_tip(&tip, &sale.unsigned_sha, sale.prev.as_ref()) {
                        TipVerdict::SentDoc => {
                            just += 1;
                            "JUST_ACCEPTED"
                        }
                        TipVerdict::Predecessor => {
                            pred += 1;
                            "PREDECESSOR"
                        }
                        TipVerdict::Other => {
                            other += 1;
                            "OTHER"
                        }
                    };
                    (v, (l.id == accepted_id).to_string())
                }
                None => {
                    other += 1;
                    ("UNREADABLE", (l.id == accepted_id).to_string())
                }
            },
            Err(_) => {
                other += 1;
                ("LASTCHK_ERROR", "-".to_string())
            }
        };
        run.note(&[
            ("event", "E5_VERDICT".into()),
            ("sale", k.to_string()),
            ("verdict", verdict.into()),
            ("id_match", id_match),
            ("accepted_id", accepted_id),
        ]);
    }
    run.note(&[
        ("event", "E5_SUMMARY".into()),
        ("sales", n.to_string()),
        ("just_accepted", just.to_string()),
        ("predecessor", pred.to_string()),
        ("other", other.to_string()),
    ]);
    Ok(())
}

// ─── E0 — are the same signed bytes accepted twice? ─────────────────────────

/// **E0 — does the server accept the identical signed envelope twice?**
///
/// Messages, in order (cap 13):
/// 1. `statusRro`, `lastChk` (preflight).
/// 2. SHIFT_OPEN (DI 0).
/// 3. SALE D (DI 1, 1.00 UAH, `<MAC>` = H(shift open)).  Must be accepted, else stop.
/// 4. **The identical envelope again** — the same `check_sign` bytes, `date_time`,
///    `local_number`, type (the log shows the same `envelope_sha256`).  Answer logged in
///    full: status, code, message, any id, the `store` hash in a refusal.
/// 5. `lastChk` (logged; whether its id is D's first id, the second id, or neither).
/// 6. Closing: `statusRro`, ≤3 `lastChk`, Z chained from the tip the server reports
///    (the duplicate has D's content, so the tip is H(D) either way), totals = one sale
///    per distinct fiscal id the server returned, `statusRro`, `lastChk`.
///
/// Confirms: the second send is refused (`-12` naming H(D)) or returns D's own id.
/// Refutes: a second, different fiscal id (no duplicate guard).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e0_same_bytes_twice() {
    let Some(mut run) = Run::arm("live_e0_same_bytes_twice") else {
        return;
    };
    run.connect(E0_CAP).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e0_body(&mut run)).catch_unwind().await;
    run.close_and_finish(body).await;
}

async fn e0_body(run: &mut Run) -> Result<(), String> {
    run.open_shift().await?;
    let prev = run.expected_tip;
    let d = run.build_sale(prev).await?;
    let first = run.send("E0 sale D (first send)", &d).await?;
    run.record_sale(&d, &first);
    let Answer::Ok(first_ack) = &first.answer else {
        return Err("E0: D was not accepted on the first send; the duplicate is NOT sent".into());
    };
    let first_id = first_ack.id.clone();
    let second = run.send("E0 sale D (identical bytes again)", &d).await?;
    run.record_sale(&d, &second);
    let verdict = match &second.answer {
        Answer::Ok(ack) if ack.id == first_id => "ACCEPTED_SAME_ID".to_string(),
        Answer::Ok(ack) => format!("ACCEPTED_NEW_ID({})", ack.id),
        Answer::Refused { code, .. } => format!("REFUSED({code})"),
        Answer::Other(_) => "NO_CLEAR_ANSWER".to_string(),
    };
    let store_is_d = second.store.map(|s| s == d.unsigned_sha);
    run.note(&[
        ("event", "E0_VERDICT".into()),
        ("second_send", verdict),
        ("first_id", first_id.clone()),
        (
            "store_names_D",
            store_is_d.map(|b| b.to_string()).unwrap_or_default(),
        ),
    ]);
    let last = run.last("E0 after the second send").await;
    if let Ok(l) = &last {
        run.note(&[
            ("event", "E0_LASTCHK".into()),
            ("tip_is_D", (l.tip == Some(d.unsigned_sha)).to_string()),
            ("id_is_first", (l.id == first_id).to_string()),
        ]);
    }
    Ok(())
}

// ─── E2b — a previous hash the server never saw ─────────────────────────────

/// **E2b — is a sale whose previous hash the server never saw refused?**
///
/// Messages, in order (cap 12):
/// 1. `statusRro`, `lastChk` (preflight).
/// 2. SHIFT_OPEN (DI 0).
/// 3. SALE S (DI 1, 1.00 UAH) whose `<MAC>` is **32 random bytes** (OS randomness,
///    logged as `prev`) instead of H(shift open).  Answer logged in full, with the
///    `store` hash and whether it equals H(shift open).
/// 4. `lastChk`.
/// 5. Closing: `statusRro`, ≤3 `lastChk`, Z chained from the server's tip (H(shift open)
///    if S was refused; totals 0 sales / 1 sale), `statusRro`, `lastChk`.
///
/// Confirms: `-12` naming the true tip.  Refutes: accepted (the chain check is weaker
/// than assumed everywhere — stop and reassess).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e2b_unknown_previous_hash() {
    let Some(mut run) = Run::arm("live_e2b_unknown_previous_hash") else {
        return;
    };
    run.connect(E2B_CAP).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e2b_body(&mut run)).catch_unwind().await;
    run.close_and_finish(body).await;
}

async fn e2b_body(run: &mut Run) -> Result<(), String> {
    use rand_core::{OsRng, RngCore};
    run.open_shift().await?;
    let true_tip = run.expected_tip;
    let mut bogus = [0u8; 32];
    OsRng.fill_bytes(&mut bogus);
    if Some(bogus) == true_tip {
        return Err("random bytes equal the tip; not sending".into());
    }
    let s = run.build_sale(Some(bogus)).await?;
    let out = run
        .send("E2b sale with a never-seen previous hash", &s)
        .await?;
    run.record_sale(&s, &out);
    let verdict = match &out.answer {
        Answer::Ok(ack) => format!("ACCEPTED({})", ack.id),
        Answer::Refused { code, .. } => format!("REFUSED({code})"),
        Answer::Other(_) => "NO_CLEAR_ANSWER".to_string(),
    };
    run.note(&[
        ("event", "E2B_VERDICT".into()),
        ("answer", verdict),
        (
            "store_is_true_tip",
            out.store
                .map(|st| (Some(st) == true_tip).to_string())
                .unwrap_or_default(),
        ),
    ]);
    let _ = run.last("E2b after the send").await;
    Ok(())
}

// ─── E2 — is an offline BEGIN chain-checked against the server's tip? ────────

/// **E2 — is an offline BEGIN chained from the document BEFORE the server's tip refused?**
///
/// Needs an offline code: `PRRO_LIVE_EXPERIMENT_OFFLINE_CODE` (an unused code the
/// register already holds), or `PRRO_LIVE_EXPERIMENT_ALLOW_CODE_REQUEST=1` to request
/// one first.  Neither → refuses before any message.  The code is consumed at the
/// server if the BEGIN is accepted — retire it from any local pool afterwards.
///
/// Messages, in order (cap 16 with a given code, 18 with the code request):
/// 1. `statusRro`, `lastChk`, `infoRro` (preflight; refuses unless `offline_allowed`).
/// 1a. Only with the code request: T=112 (`<C T='112'><H SIZE='1'>`, the production
///     `t112::build_t112_request`; DI = server's last DI + 1, `<MAC>` = server tip, wire
///     ServiceChk, no `id_offline`) — the codes returned are logged; then `lastChk`: the
///     request becomes the chain tip, and the shift open chains from what the server
///     reports here (logged whether it equals SHA-256 of the request XML).
/// 2. SHIFT_OPEN (DI 0).
/// 3. SALE D (DI 1, `<MAC>` = H(shift open)).  Must be accepted, else stop.
/// 4. BEGIN B (`<C T="109">`, DI 2, `<MAC ID='{code}'>` = **H(shift open)** — the document
///    before D, not the server's tip H(D); wire `id_offline` = code, type ServiceChk).
///    Answer logged with the `store` hash and whether it equals H(D).
/// 5. `lastChk`.
/// 6. Closing: `statusRro`; if the server is offline (B accepted): `lastChk` + END
///    (`<C T="110">`, bare `<MAC>` = server tip, DI = server's DI + 1); then ≤3
///    `lastChk`, Z (1 sale), `statusRro`, `lastChk`.
///
/// Confirms: `-12` naming H(D) (re-anchor is required).  Refutes: accepted (the server
/// tolerates the fork).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e2_offline_begin_chain_check() {
    let Some(mut run) = Run::arm("live_e2_offline_begin_chain_check") else {
        return;
    };
    let source = code_source_checked(
        env(ENV_OFFLINE_CODE).as_deref(),
        env(ENV_ALLOW_CODE_REQUEST).as_deref(),
    )
    .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    let cap = match source {
        CodeSource::Given(_) => E2_CAP,
        CodeSource::Request => E2_CAP_WITH_CODE_REQUEST,
    };
    run.connect(cap).await;
    run.preflight(false, true).await;
    let body = AssertUnwindSafe(e2_body(&mut run, source))
        .catch_unwind()
        .await;
    run.close_and_finish(body).await;
}

async fn e2_body(run: &mut Run, source: CodeSource) -> Result<(), String> {
    let code = match source {
        CodeSource::Given(c) => c,
        CodeSource::Request => run.request_one_code().await?,
    };
    run.open_shift().await?;
    let h_open = run.expected_tip;
    let d = run.build_sale(h_open).await?;
    let out_d = run.send("E2 sale D", &d).await?;
    run.record_sale(&d, &out_d);
    if !matches!(out_d.answer, Answer::Ok(_)) {
        return Err("E2: D was not accepted; the BEGIN is NOT sent".into());
    }
    let di = run.next_di();
    let (ts, dt) = kyiv_ts(chrono::Utc::now());
    let xml = boundary_xml(
        true,
        &run.fiscal_number,
        &run.tn,
        &ts,
        h_open.as_ref(),
        di,
        Some(&code),
    )?;
    let b = run
        .sign(
            "OFFLINE_BEGIN",
            xml,
            di,
            di as i32,
            h_open,
            DpsCheckType::ServiceChk,
            Some(code.clone()),
            Some(code),
            dt,
        )
        .await?;
    let out_b = run
        .send("E2 BEGIN chained from the document before D", &b)
        .await?;
    let verdict = match &out_b.answer {
        Answer::Ok(ack) => {
            run.may_need_end = true;
            run.expected_tip = Some(b.unsigned_sha);
            run.last_accepted_di = Some(b.di);
            format!("ACCEPTED({})", ack.id)
        }
        Answer::Refused { code, .. } => format!("REFUSED({code})"),
        Answer::Other(_) => {
            run.may_need_end = true;
            "NO_CLEAR_ANSWER".to_string()
        }
    };
    run.note(&[
        ("event", "E2_VERDICT".into()),
        ("begin", verdict),
        (
            "store_names_D",
            out_b
                .store
                .map(|s| (s == d.unsigned_sha).to_string())
                .unwrap_or_default(),
        ),
    ]);
    let _ = run.last("E2 after the BEGIN").await;
    Ok(())
}

// ─── Cleanup — close a shift an experiment left open ────────────────────────

/// **Cleanup — close a shift left open by an experiment.**  Not an experiment.
///
/// Needs `PRRO_LIVE_EXPERIMENT_Z_NO`, `PRRO_LIVE_EXPERIMENT_Z_SUM_KOP`,
/// `PRRO_LIVE_EXPERIMENT_Z_SELL_COUNT` (the open shift's totals, from the experiment's
/// log).  Messages (cap 11): `statusRro`, `lastChk` (preflight: refuses unless a shift
/// IS open); then the common closing — `statusRro`; if offline: `lastChk` + END; ≤3
/// `lastChk`; Z chained from the server's tip; `statusRro`, `lastChk`.
#[tokio::test]
#[ignore = "LIVE tax-service cleanup: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_close_leftover_shift() {
    let Some(mut run) = Run::arm("live_close_leftover_shift") else {
        return;
    };
    let sum = env(ENV_Z_SUM_KOP).and_then(|v| v.trim().parse::<i64>().ok());
    let count = env(ENV_Z_SELL_COUNT).and_then(|v| v.trim().parse::<u32>().ok());
    let (Some(sum), Some(count)) = (sum, count) else {
        panic!("REFUSED before any message: {ENV_Z_SUM_KOP} and {ENV_Z_SELL_COUNT} are required");
    };
    run.z_totals_override = Some((sum, count));
    run.connect(CLEANUP_CAP).await;
    run.preflight(true, false).await;
    run.close_and_finish(Ok(Ok(()))).await;
}

// ─── Offline unit tests of the pure helpers (no network, no key) ────────────

#[test]
fn gate_needs_both_switches_and_the_exact_name() {
    let name = "live_e0_same_bytes_twice";
    assert!(gate(None, Some(name), name).is_err());
    assert!(gate(Some("true"), Some(name), name).is_err());
    assert!(gate(Some("1"), None, name).is_err());
    assert!(gate(Some("1"), Some("live_e5_last_document_lag"), name).is_err());
    assert!(gate(Some("1"), Some("live_e0_same_bytes_twic"), name).is_err());
    assert!(gate(Some("1"), Some(name), name).is_ok());
}

#[test]
fn only_the_test_endpoint_is_ever_used() {
    assert_eq!(host_of(TEST_ENDPOINT), TEST_HOST);
    assert_eq!(endpoint_checked(None), Ok(TEST_ENDPOINT));
    assert_eq!(endpoint_checked(Some(TEST_ENDPOINT)), Ok(TEST_ENDPOINT));
    for bad in [
        "https://prro.tax.gov.ua:9443",
        "https://fs.tax.gov.ua:8609",
        "https://cabinet.tax.gov.ua:8443",
        "https://cabinet.tax.gov.ua:9443/",
        "https://dev-cabinet.tax.gov.ua:9443",
        "https://cabinet.tax.gov.ua.evil.com:9443",
        "",
    ] {
        assert!(
            endpoint_checked(Some(bad)).is_err(),
            "{bad} must be refused"
        );
    }
}

#[test]
fn the_register_is_given_twice_and_has_no_default() {
    assert!(register_checked(None, None).is_err());
    assert!(register_checked(Some("4000162280"), None).is_err());
    assert!(register_checked(None, Some("4000162280")).is_err());
    assert!(register_checked(Some("4000162280"), Some("4001601370")).is_err());
    assert!(register_checked(Some("400016228"), Some("400016228")).is_err());
    assert!(register_checked(Some("40001622x0"), Some("40001622x0")).is_err());
    assert_eq!(
        register_checked(Some("4001601370"), Some("4001601370")),
        Ok("4001601370".to_string())
    );
    assert!(tn_checked(None).is_err());
    assert!(tn_checked(Some("ПН 123")).is_err());
    assert_eq!(tn_checked(Some("13667753")), Ok("13667753".to_string()));
}

#[test]
fn e5_sales_and_offline_code_are_bounded() {
    assert_eq!(e5_sales_checked(None), Ok(5));
    assert_eq!(e5_sales_checked(Some("10")), Ok(10));
    assert!(e5_sales_checked(Some("0")).is_err());
    assert!(e5_sales_checked(Some("11")).is_err());
    assert!(e5_sales_checked(Some("x")).is_err());
    assert!(offline_code_checked(None).is_err());
    assert!(offline_code_checked(Some("")).is_err());
    assert!(offline_code_checked(Some("a b")).is_err());
    assert_eq!(
        offline_code_checked(Some("eYme-jhnkWQ")),
        Ok("eYme-jhnkWQ".to_string())
    );
    // E2's code: a given code wins; a request only on the explicit switch; else refuse.
    assert!(code_source_checked(None, None).is_err());
    assert!(code_source_checked(None, Some("yes")).is_err());
    assert_eq!(
        code_source_checked(None, Some("1")),
        Ok(CodeSource::Request)
    );
    assert_eq!(
        code_source_checked(Some("eYme-jhnkWQ"), Some("1")),
        Ok(CodeSource::Given("eYme-jhnkWQ".to_string()))
    );
    assert!(code_source_checked(Some("bad code"), Some("1")).is_err());
}

#[test]
fn caps_are_the_documented_numbers() {
    assert_eq!(CLOSING_RPCS, 7);
    assert_eq!(e5_cap(5), 20);
    assert_eq!(e5_cap(10), 30);
    assert_eq!(E0_CAP, 13);
    assert_eq!(E2B_CAP, 12);
    assert_eq!(E2_CAP, 16);
    assert_eq!(E2_CAP_WITH_CODE_REQUEST, 18);
    assert_eq!(CLEANUP_CAP, 11);
}

#[test]
fn kyiv_ts_is_wall_clock_digits() {
    use chrono::TimeZone;
    let summer = chrono::Utc.with_ymd_and_hms(2026, 7, 12, 12, 0, 5).unwrap();
    assert_eq!(
        kyiv_ts(summer),
        ("20260712150005".to_string(), 20_260_712_150_005)
    );
    let winter = chrono::Utc
        .with_ymd_and_hms(2026, 12, 12, 22, 30, 0)
        .unwrap();
    assert_eq!(kyiv_ts(winter).0, "20261213003000");
}

#[test]
fn production_documents_parse_back() {
    let prev = sha256(b"previous");
    let so = shift_open_xml("4000162280", "13667753", "20261212120000", Some(&prev)).unwrap();
    let s = parse_doc_summary(&so);
    assert_eq!(s.kind(), "SHIFT_OPEN");
    assert_eq!(s.di, Some(0));
    assert_eq!(s.fiscal_number.as_deref(), Some("4000162280"));
    assert_eq!(s.tn_digits.as_deref(), Some("13667753"));
    assert_eq!(s.mac_id, None);
    assert!(String::from_utf8_lossy(&so).contains(&format!("<MAC>{}</MAC>", hex_lower(&prev))));

    let sale = sale_xml("4000162280", "13667753", "20261212120001", Some(&prev), 3).unwrap();
    let s = parse_doc_summary(&sale);
    assert_eq!((s.kind().as_str(), s.di), ("SALE", Some(3)));
    assert_eq!(s.ts.as_deref(), Some("20261212120001"));

    let z = z_xml(
        "4000162280",
        "13667753",
        "20261212120002",
        Some(&prev),
        4,
        7,
        300,
        3,
    )
    .unwrap();
    let s = parse_doc_summary(&z);
    assert_eq!((s.z_no, s.di), (Some(7), Some(4)));
    assert!(String::from_utf8_lossy(&z).contains("SMI=\"300\""));
    let z0 = z_xml(
        "4000162280",
        "13667753",
        "20261212120002",
        Some(&prev),
        1,
        7,
        0,
        0,
    )
    .unwrap();
    assert_eq!(parse_doc_summary(&z0).z_no, Some(7));

    let begin = boundary_xml(
        true,
        "4000162280",
        "13667753",
        "20261212120003",
        Some(&prev),
        5,
        Some("eYme-jhnkWQ"),
    )
    .unwrap();
    let s = parse_doc_summary(&begin);
    assert_eq!((s.kind().as_str(), s.di), ("OFFLINE_BEGIN", Some(5)));
    assert_eq!(s.mac_id.as_deref(), Some("eYme-jhnkWQ"));
    let end = boundary_xml(
        false,
        "4000162280",
        "13667753",
        "20261212120004",
        Some(&prev),
        6,
        None,
    )
    .unwrap();
    let s = parse_doc_summary(&end);
    assert_eq!(
        (s.kind().as_str(), s.mac_id),
        ("OFFLINE_END".to_string().as_str(), None)
    );
}

#[test]
fn webcheck_shaped_documents_parse_back() {
    // `<RQ V ='1'>`, `<DAT  FN=..` double blank, single quotes, cp1251 "ПН " before TN.
    let mut z = b"<RQ V ='1'><DAT FN='4001601370' TN='".to_vec();
    z.extend_from_slice(&[0xCF, 0xCD, b' ']);
    z.extend_from_slice(
        b"3098304973' DI='12' ZN='0' V='1'><Z NO='4'><M T='0' NM='CASH' SMI='0' SMO='0'/></Z>\
          <TS>20261212120000</TS></DAT><MAC>ab</MAC></RQ>",
    );
    let s = parse_doc_summary(&z);
    assert_eq!(s.fiscal_number.as_deref(), Some("4001601370"));
    assert_eq!(s.tn_digits.as_deref(), Some("3098304973"));
    assert_eq!((s.di, s.z_no), (Some(12), Some(4)));
    let begin = b"<?xml version='1.0' encoding='windows-1251'?><RQ V ='1'><DAT  FN='4001601370' \
                  TN='3098304973' ZN='' DI='8' V='1'><C T='109'></C><TS>1</TS></DAT>\
                  <MAC ID='abc-1'>ff</MAC></RQ>";
    let s = parse_doc_summary(begin);
    assert_eq!(
        (s.kind().as_str(), s.di, s.mac_id.as_deref()),
        ("OFFLINE_BEGIN", Some(8), Some("abc-1"))
    );
    // `<CA ..>` (excise child) must not be read as `<C T=..>`.
    let s = parse_doc_summary(b"<DAT DI=\"1\"><CA CA=\"x\"></CA><C T=\"0\"></C></DAT>");
    assert_eq!(s.c_type.as_deref(), Some("0"));
    assert_eq!(parse_doc_summary(b"garbage"), DocSummary::default());
}

#[test]
fn tip_classification() {
    let (a, b, c) = (sha256(b"a"), sha256(b"b"), sha256(b"c"));
    assert_eq!(classify_tip(&a, &a, Some(&b)), TipVerdict::SentDoc);
    assert_eq!(classify_tip(&b, &a, Some(&b)), TipVerdict::Predecessor);
    assert_eq!(classify_tip(&c, &a, Some(&b)), TipVerdict::Other);
    assert_eq!(classify_tip(&b, &a, None), TipVerdict::Other);
}

#[test]
fn z_number_is_derived_or_given() {
    let z = DocSummary {
        z_no: Some(4),
        ..DocSummary::default()
    };
    assert_eq!(next_z_number(&z, None).unwrap().0, 5);
    assert_eq!(next_z_number(&z, Some("9")).unwrap().0, 9);
    assert!(next_z_number(&z, Some("0")).is_err());
    let sale = DocSummary {
        c_type: Some("0".into()),
        ..DocSummary::default()
    };
    assert!(next_z_number(&sale, None).is_err());
    assert_eq!(next_z_number(&sale, Some("2")).unwrap().0, 2);
}

#[test]
fn preflight_refuses_anything_unexpected() {
    let good = DocSummary {
        fiscal_number: Some("4000162280".into()),
        tn_digits: Some("13667753".into()),
        di: Some(2),
        z_no: Some(1),
        ..DocSummary::default()
    };
    let p = |open, online, last: Option<&DocSummary>| {
        preflight_problems(false, open, online, last, "4000162280", "13667753")
    };
    assert!(p(false, true, Some(&good)).is_empty());
    assert_eq!(p(true, true, Some(&good)).len(), 1);
    assert_eq!(p(false, false, Some(&good)).len(), 1);
    assert_eq!(p(false, true, None).len(), 1);
    let other_fn = DocSummary {
        fiscal_number: Some("4001601370".into()),
        ..good.clone()
    };
    assert_eq!(p(false, true, Some(&other_fn)).len(), 1);
    let other_tn = DocSummary {
        tn_digits: Some("1".into()),
        ..good.clone()
    };
    assert_eq!(p(false, true, Some(&other_tn)).len(), 1);
    let begin = DocSummary {
        c_type: Some("109".into()),
        ..good.clone()
    };
    assert_eq!(p(false, true, Some(&begin)).len(), 1);
    // Cleanup expects the shift OPEN, tolerates offline.
    assert!(
        preflight_problems(true, true, false, Some(&good), "4000162280", "13667753").is_empty()
    );
    assert_eq!(
        preflight_problems(true, false, true, Some(&good), "4000162280", "13667753").len(),
        1
    );
}

#[test]
fn log_lines_are_single_line_key_values() {
    assert_eq!(kv("a", ""), "a=-");
    assert_eq!(kv("a", "x"), "a=x");
    assert_eq!(kv("a", "x y"), "a=\"x y\"");
    assert_eq!(kv("a", "say \"hi\"\nnow"), "a=\"say 'hi' now\"");
    let line = log_line("t", "e", 1, 2, 3, &[("k", "v w".into())]);
    assert_eq!(line, "t exp=e step=1 rpc=2/3 k=\"v w\"");
    assert!(!line.contains('\n'));
    // An accepted answer is summarised by its id, never by its byte fields.
    let ok = Answer::Ok(CheckAck {
        id: "abc".into(),
        id_sign: vec![7; 64],
        data_sign: vec![9; 64],
    });
    assert_eq!(answer_summary(&ok), "OK(id=abc)");
}

#[test]
fn z_payload_json_shapes() {
    // 0 sales → empty payments, else one CASH line.
    assert_eq!(
        z_payload_json(0, 0),
        r#"{"payments":[],"sell_count":0,"return_count":0}"#
    );
    assert!(z_payload_json(200, 2).contains(r#""sum_in_kop":200"#));
    assert!(z_payload_json(200, 2).contains(r#""sell_count":2"#));
}
