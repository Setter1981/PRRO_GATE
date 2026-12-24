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
//! | the same | E52, E55, E56 | must be `1`: each sends ONE request (SIZE 3); codes given in the environment are not used |
//! | `PRRO_LIVE_EXPERIMENT_Z_SUM_KOP` / `_Z_SELL_COUNT` | cleanup only | totals of the shift being closed |
//! | `PRRO_LIVE_EXPERIMENT_KEY2_PATH` / `_KEY2_PASS` | E9, E9b, E11, E40, E50 | the second cashier's key (password never logged) |
//! | `PRRO_LIVE_EXPERIMENT_OFFLINE_CODES` | E3a/E3b/E4/E6, E50, E51 | unused offline codes, comma-separated (E3a/E4/E6/E51: or the code request; E50: nine, never the code request; E51: three) |
//! | `PRRO_LIVE_EXPERIMENT_CODE_COUNT` | no | codes per request, 1..=10, default 6 |
//! | `PRRO_LIVE_EXPERIMENT_BACKDATE_TS` | E3b only | Kyiv `YYYYMMDDHHMMSS`, after the server's last document, ≥60 s ago |
//! | `PRRO_LIVE_EXPERIMENT_SHIFT_SALES` | E3b only | 1.00 UAH sales already in the open shift (E3a's LEFT line) |
//! | `PRRO_LIVE_EXPERIMENT_E4_WAIT_S` | no | E4's pause, 1..=900 s, default 600 |
//! | `PRRO_LIVE_EXPERIMENT_E6_NUMBERING` | no | `protocol` (default) or `production` |
//! | `PRRO_LIVE_EXPERIMENT_E11_BEGIN_SIGNER` | no | E11: `key1` (default) or `key2` |
//! | `PRRO_LIVE_EXPERIMENT_E12_VARIANT` | E12 | `online_sale` / `second_begin` / `z_without_end` |
//! | `PRRO_LIVE_EXPERIMENT_E13_VARIANT` | E13 | `same_code_twice` / `out_of_order` / `old_batch_after_new` |
//! | `PRRO_LIVE_EXPERIMENT_TS_OFFSET_S` | E14 | seconds, -7200..=7200 |
//! | `PRRO_LIVE_EXPERIMENT_E15_VARIANT` | E15 | `wrong_totals` / `wrong_number` |
//! | `PRRO_LIVE_EXPERIMENT_E16_VARIANT` | E16 | `gap` / `repeat` / `continuous` / `backwards` |
//! | `PRRO_LIVE_EXPERIMENT_E17_VARIANT` | E17 | `sale_without_shift` / `second_open` / `z_without_shift` |
//!
//! Offline documents are built as production signs them (`stage_sign` B9): the code in
//! `<MAC ID='…'>` inside the signed bytes and as the wire `id_offline` (BEGIN, offline
//! shift open, offline sale, offline Z); the END is online-shaped (bare `<MAC>`, no code),
//! as the drain mints it.  The envelope `date_time` is always the document's own `<TS>`.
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
use std::sync::Arc;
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
const ENV_KEY2_PATH: &str = "PRRO_LIVE_EXPERIMENT_KEY2_PATH";
const ENV_KEY2_PASS: &str = "PRRO_LIVE_EXPERIMENT_KEY2_PASS";
const ENV_OFFLINE_CODES: &str = "PRRO_LIVE_EXPERIMENT_OFFLINE_CODES";
const ENV_CODE_COUNT: &str = "PRRO_LIVE_EXPERIMENT_CODE_COUNT";
const ENV_BACKDATE_TS: &str = "PRRO_LIVE_EXPERIMENT_BACKDATE_TS";
const ENV_SHIFT_SALES: &str = "PRRO_LIVE_EXPERIMENT_SHIFT_SALES";
const ENV_E4_WAIT_S: &str = "PRRO_LIVE_EXPERIMENT_E4_WAIT_S";
const ENV_E6_NUMBERING: &str = "PRRO_LIVE_EXPERIMENT_E6_NUMBERING";
const ENV_E11_BEGIN_SIGNER: &str = "PRRO_LIVE_EXPERIMENT_E11_BEGIN_SIGNER";
const ENV_E12_VARIANT: &str = "PRRO_LIVE_EXPERIMENT_E12_VARIANT";
const ENV_E13_VARIANT: &str = "PRRO_LIVE_EXPERIMENT_E13_VARIANT";
const ENV_E15_VARIANT: &str = "PRRO_LIVE_EXPERIMENT_E15_VARIANT";
const ENV_E16_VARIANT: &str = "PRRO_LIVE_EXPERIMENT_E16_VARIANT";
const ENV_E17_VARIANT: &str = "PRRO_LIVE_EXPERIMENT_E17_VARIANT";
const ENV_TS_OFFSET_S: &str = "PRRO_LIVE_EXPERIMENT_TS_OFFSET_S";
/// E33: what the cash row's `SMB` holds — `cash` (default, the cash part before rounding)
/// or `total` (the whole receipt before rounding).
const ENV_E33_SMB: &str = "PRRO_LIVE_EXPERIMENT_E33_SMB";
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
/// The same sum, different content (E16 `repeat`).
const SALE_ALT_BODY_JSON: &str = r#"{"items":[{"code":"exp-2","name":"Other item","price_kop":100,"quantity_thousandths":1000,"sum_kop":100}],"payments":[{"name":"CASH","sum_kop":100,"type_code":"0"}]}"#;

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
/// A code request: T=112 + the `lastChk` after it.
const CODE_REQUEST_RPCS: u32 = 2;
/// E9's closing may send a second Z (key 1) after a refused Z (key 2): `lastChk` + Z.
const Z_FALLBACK_RPCS: u32 = 2;
/// E9: preflight, shift open, S1, `lastChk`, S2, `statusRro`, closing (+ second Z).
const E9_CAP: u32 = PREFLIGHT_RPCS + 1 + 1 + 1 + 1 + 1 + CLOSING_RPCS + Z_FALLBACK_RPCS;
/// E9b: preflight, shift open, one sale, closing with a Z by key 2 first (+ a key-1 Z
/// after a clear refusal).
const E9B_CAP: u32 = PREFLIGHT_RPCS + 1 + 1 + CLOSING_RPCS + Z_FALLBACK_RPCS;
/// E3a: preflight, [code request], shift open, sale, final `statusRro` + `lastChk`.
const E3A_CAP: u32 = PREFLIGHT_RPCS + 1 + 1 + 2;
/// E3b: preflight, BEGIN, sale 1, sale 2, END, closing (+ END).
const E3B_CAP: u32 = PREFLIGHT_RPCS + 4 + CLOSING_RPCS + END_RPCS;
/// E4: preflight, [code request], shift open, online sale, BEGIN, sale 1, `lastChk`,
/// sale 2, END, closing (+ END).
const E4_CAP: u32 = PREFLIGHT_RPCS + 7 + CLOSING_RPCS + END_RPCS;
/// E6: preflight, [code request], BEGIN, shift open, sale, Z, END, closing (+ END).
const E6_CAP: u32 = PREFLIGHT_RPCS + 5 + CLOSING_RPCS + END_RPCS;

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

/// The documents the offline experiments build through [`Run::build_doc`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum DocKind {
    ShiftOpen,
    Sale,
    /// A sale with the same sum but different content (item name/code) — E16 `repeat`.
    SaleAlt,
    Begin,
    End,
    Z {
        z_no: u32,
        sum_kop: i64,
        sell_count: u32,
    },
    /// A service cash deposit (`<C T="2">…<I …>`, production `CanonicalDoc::ServiceIn`).
    ServiceIn {
        amount_kop: i64,
    },
    /// A cash return of the test sale (`<C T="1">`, production `CanonicalDoc::Return`); the
    /// envelope's `id_cancel` (the sale's fiscal number) is set by the caller.
    Return,
    /// A Z with cash in / out, a service deposit row and the return count (production Z
    /// JSON with `service_sums`).
    ZFull {
        z_no: u32,
        cash_in: i64,
        cash_out: i64,
        service_in: i64,
        sells: u32,
        returns: u32,
    },
}

/// The Z JSON of [`DocKind::ZFull`] (the production signer's `ZReportJson`).
fn z_full_json(cash_in: i64, cash_out: i64, service_in: i64, sells: u32, returns: u32) -> String {
    let payments = if cash_in == 0 && cash_out == 0 {
        String::new()
    } else {
        format!(
            r#"{{"name":"CASH","sum_in_kop":{cash_in},"sum_out_kop":{cash_out},"type_code":"0"}}"#
        )
    };
    let service = if service_in == 0 {
        String::new()
    } else {
        format!(r#"{{"name":"SERVICE_IN","sum_in_kop":{service_in},"sum_out_kop":0}}"#)
    };
    format!(
        r#"{{"payments":[{payments}],"service_sums":[{service}],"sell_count":{sells},"return_count":{returns}}}"#
    )
}

/// Unsigned XML of `kind` through the production builders; `code` = `<MAC ID>`.
fn doc_xml(
    kind: &DocKind,
    fiscal_number: &str,
    tn: &str,
    ts: &str,
    prev: Option<&[u8; 32]>,
    di: u32,
    code: Option<&str>,
) -> Result<Vec<u8>, String> {
    let z_no = match kind {
        DocKind::Z { z_no, .. } | DocKind::ZFull { z_no, .. } => *z_no,
        _ => 0,
    };
    let mut h = header(fiscal_number, tn, z_no, ts, prev);
    h.mac_id = code.map(str::to_string);
    match kind {
        DocKind::ShiftOpen => build_canonical_xml(&CanonicalDoc::ShiftOpen(ShiftOpenPayload {
            header: h,
            opening_sum: 0,
        }))
        .map_err(|e| e.to_string()),
        DocKind::Sale | DocKind::SaleAlt => {
            let body = if *kind == DocKind::Sale {
                SALE_BODY_JSON
            } else {
                SALE_ALT_BODY_JSON
            };
            let p = check_payload_from_json_for_testing(h, di, body, SALE_SUM_KOP, None)
                .map_err(|e| e.to_string())?;
            build_canonical_xml(&CanonicalDoc::Sell(p)).map_err(|e| e.to_string())
        }
        DocKind::Begin | DocKind::End => {
            let p = OfflineSessionBoundaryPayload {
                header: h,
                local_number: di,
            };
            let doc = if *kind == DocKind::Begin {
                CanonicalDoc::OfflineSessionBegin(p)
            } else {
                CanonicalDoc::OfflineSessionEnd(p)
            };
            build_canonical_xml(&doc).map_err(|e| e.to_string())
        }
        DocKind::Z {
            sum_kop,
            sell_count,
            ..
        } => z_report_xml_from_json_for_testing(h, di, &z_payload_json(*sum_kop, *sell_count)),
        DocKind::ServiceIn { amount_kop } => {
            build_canonical_xml(&CanonicalDoc::ServiceIn(prro::xml::ServiceCheckPayload {
                header: h,
                local_number: di,
                amount_kop: *amount_kop,
            }))
            .map_err(|e| e.to_string())
        }
        DocKind::Return => {
            let p = check_payload_from_json_for_testing(h, di, SALE_BODY_JSON, SALE_SUM_KOP, None)
                .map_err(|e| e.to_string())?;
            build_canonical_xml(&CanonicalDoc::Return(p)).map_err(|e| e.to_string())
        }
        DocKind::ZFull {
            cash_in,
            cash_out,
            service_in,
            sells,
            returns,
            ..
        } => z_report_xml_from_json_for_testing(
            h,
            di,
            &z_full_json(*cash_in, *cash_out, *service_in, *sells, *returns),
        ),
    }
}

/// Log label, wire `local_number` and wire type of `kind` — production
/// `stage_send::build_send_envelope` (shift open sends 0; BEGIN/END/shift open are
/// ServiceChk, a sale Chk, a Z ZReport).
fn wire_shape(kind: &DocKind, di: u32) -> (&'static str, i32, DpsCheckType) {
    match kind {
        DocKind::ShiftOpen => ("SHIFT_OPEN", 0, DpsCheckType::ServiceChk),
        DocKind::Sale | DocKind::SaleAlt => ("SALE", di as i32, DpsCheckType::Chk),
        DocKind::Begin => ("OFFLINE_BEGIN", di as i32, DpsCheckType::ServiceChk),
        DocKind::End => ("OFFLINE_END", di as i32, DpsCheckType::ServiceChk),
        DocKind::Z { .. } | DocKind::ZFull { .. } => ("Z_REPORT", di as i32, DpsCheckType::ZReport),
        DocKind::ServiceIn { .. } => ("SERVICE_IN", di as i32, DpsCheckType::ServiceChk),
        DocKind::Return => ("RETURN", di as i32, DpsCheckType::Chk),
    }
}

/// A certificate's subject key id as the tax service lists it (upper-case hex).
fn key_id(cert_der: &[u8]) -> Result<String, String> {
    prro_crypto::cms::envelope::cert_key_identifier(cert_der)
        .map(|k| hex_lower(&k).to_ascii_uppercase())
        .map_err(|e| format!("cannot compute the key's subject key id: {e:?}"))
}

/// Two key ids are the same key: hex digits only, any case, leading zeros ignored
/// (the tax service, openssl and WebCheck print one id differently).
fn same_key_id(a: &str, b: &str) -> bool {
    let norm = |s: &str| -> String {
        s.chars()
            .filter(char::is_ascii_hexdigit)
            .map(|c| c.to_ascii_uppercase())
            .collect::<String>()
            .trim_start_matches('0')
            .to_string()
    };
    let (a, b) = (norm(a), norm(b));
    !a.is_empty() && a == b
}

/// A comma-separated list of distinct offline codes, at least `min`.
fn codes_checked(v: Option<&str>, min: usize) -> Result<Vec<String>, String> {
    let Some(list) = v else {
        return Err(format!("{ENV_OFFLINE_CODES} is not set"));
    };
    let mut codes = Vec::new();
    for c in list.split(',').map(str::trim).filter(|c| !c.is_empty()) {
        let c = offline_code_checked(Some(c))?;
        if codes.contains(&c) {
            return Err(format!("{ENV_OFFLINE_CODES} lists {c} twice"));
        }
        codes.push(c);
    }
    if codes.len() < min {
        return Err(format!(
            "{ENV_OFFLINE_CODES} has {} code(s), at least {min} needed",
            codes.len()
        ));
    }
    Ok(codes)
}

fn code_count_checked(v: Option<&str>) -> Result<u32, String> {
    match v {
        None => Ok(6),
        Some(s) => match s.trim().parse::<u32>() {
            Ok(n) if (1..=10).contains(&n) => Ok(n),
            _ => Err(format!("{ENV_CODE_COUNT}={s:?} must be 1..=10")),
        },
    }
}

/// Where a several-code experiment's codes come from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CodesSource {
    Given(Vec<String>),
    /// Request this many (≥ the minimum) as the experiment's first step.
    Request(u32),
}

fn codes_source_checked(
    codes: Option<&str>,
    allow_request: Option<&str>,
    count: Option<&str>,
    min: usize,
) -> Result<CodesSource, String> {
    if codes.is_some() {
        return codes_checked(codes, min).map(CodesSource::Given);
    }
    if allow_request != Some("1") {
        return Err(format!(
            "{min} offline codes are needed: give them in {ENV_OFFLINE_CODES} (comma-separated) \
             or set {ENV_ALLOW_CODE_REQUEST}=1 to request them first"
        ));
    }
    let n = code_count_checked(count)?;
    if (n as usize) < min {
        return Err(format!(
            "{ENV_CODE_COUNT}={n} is below the {min} codes needed"
        ));
    }
    Ok(CodesSource::Request(n))
}

/// A Kyiv wall-clock `YYYYMMDDHHMMSS` as an instant.
fn parse_kyiv_ts(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::TimeZone;
    if s.len() != 14 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let naive = chrono::NaiveDateTime::parse_from_str(s, "%Y%m%d%H%M%S").ok()?;
    chrono_tz::Europe::Kiev
        .from_local_datetime(&naive)
        .single()
        .map(|t| t.with_timezone(&chrono::Utc))
}

/// E3b's backdate: a valid Kyiv instant, later than the server's last document and at
/// least 60 s before `now` (so sale 2 at +60 s is not in the future).
fn backdate_checked(
    v: Option<&str>,
    server_last_ts: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<chrono::DateTime<chrono::Utc>, String> {
    let Some(s) = v else {
        return Err(format!(
            "{ENV_BACKDATE_TS} is required (Kyiv YYYYMMDDHHMMSS)"
        ));
    };
    let at = parse_kyiv_ts(s)
        .ok_or_else(|| format!("{ENV_BACKDATE_TS}={s:?} is not a Kyiv YYYYMMDDHHMMSS"))?;
    let last = server_last_ts
        .and_then(parse_kyiv_ts)
        .ok_or("the server's last document has no readable <TS>")?;
    if at <= last {
        return Err(format!(
            "{ENV_BACKDATE_TS}={s} is not later than the server's last document ({})",
            server_last_ts.unwrap_or_default()
        ));
    }
    if at > now - chrono::Duration::seconds(60) {
        return Err(format!(
            "{ENV_BACKDATE_TS}={s} is not at least 60 s in the past"
        ));
    }
    Ok(at)
}

fn e4_wait_checked(v: Option<&str>) -> Result<u64, String> {
    match v {
        None => Ok(600),
        Some(s) => match s.trim().parse::<u64>() {
            Ok(n) if (1..=900).contains(&n) => Ok(n),
            _ => Err(format!("{ENV_E4_WAIT_S}={s:?} must be 1..=900")),
        },
    }
}

fn shift_sales_checked(v: Option<&str>) -> Result<u32, String> {
    match v.map(|s| s.trim().parse::<u32>()) {
        Some(Ok(n)) if n <= 1000 => Ok(n),
        _ => Err(format!(
            "{ENV_SHIFT_SALES} is required: the number of 1.00 UAH sales already in the open \
             shift (E3a's log: shift_sales)"
        )),
    }
}

/// E6 numbering: the protocol's (`251051_(1).md` :101, :348 — shift open 0, then 1, 2, …
/// after it) or production's (one counter per register; the shift open consumes a number
/// but sends 0).  Returns the DIs of [BEGIN, SHIFT_OPEN, SALE, Z, END].
fn e6_numbering(server_last_di: u32, production: bool) -> [u32; 5] {
    let begin = server_last_di + 1;
    if production {
        [begin, 0, begin + 2, begin + 3, begin + 4]
    } else {
        [begin, 0, 1, 2, 3]
    }
}

/// What became of one document sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sent {
    Accepted,
    /// A clear refusal (a status code): nothing moved at the server.
    Refused,
    /// No clear answer (transport, decode): outcome unknown — stop sending.
    Unknown,
}

/// A step that must be accepted for the run to go on.
fn expect(sent: Sent, what: &str) -> Result<(), String> {
    match sent {
        Sent::Accepted => Ok(()),
        other => Err(format!(
            "{what} not accepted ({other:?}); nothing further sent"
        )),
    }
}

/// The value of a variant variable, one of `allowed` (no default: chosen explicitly).
fn variant_checked(
    var: &str,
    v: Option<&str>,
    allowed: &[&'static str],
) -> Result<&'static str, String> {
    match v {
        Some(s) => allowed
            .iter()
            .copied()
            .find(|a| *a == s)
            .ok_or_else(|| format!("{var}={s:?} must be one of {allowed:?}")),
        None => Err(format!("{var} is required, one of {allowed:?}")),
    }
}

/// E14's offset: a signed number of seconds, |x| ≤ 7200, required.
fn ts_offset_checked(v: Option<&str>) -> Result<i64, String> {
    match v.map(|s| s.trim().parse::<i64>()) {
        Some(Ok(n)) if n.abs() <= 7200 => Ok(n),
        _ => Err(format!(
            "{ENV_TS_OFFSET_S} is required: seconds, -7200..=7200"
        )),
    }
}

const E12_VARIANTS: &[&str] = &["online_sale", "second_begin", "z_without_end"];
const E13_VARIANTS: &[&str] = &["same_code_twice", "out_of_order", "old_batch_after_new"];
const E15_VARIANTS: &[&str] = &["wrong_totals", "wrong_number"];
const E16_VARIANTS: &[&str] = &["gap", "repeat", "continuous", "backwards"];
const E17_VARIANTS: &[&str] = &["sale_without_shift", "second_open", "z_without_shift"];
const E11_BEGIN_SIGNERS: &[&str] = &["key1", "key2"];

/// Codes each variant needs.
fn e12_codes(variant: &str) -> usize {
    if variant == "second_begin" {
        3
    } else {
        2
    }
}
fn e13_codes(variant: &str) -> usize {
    match variant {
        "out_of_order" => 3,
        _ => 2,
    }
}

// Caps (every RPC; + CODE_REQUEST_RPCS when codes are requested, except E13
// `old_batch_after_new`, whose two requests are in its cap).
const OFFLINE_CLOSING: u32 = CLOSING_RPCS + END_RPCS;
/// E10: shift open, online sale, BEGIN, O1, O1 again, `lastChk`, END.
const E10_CAP: u32 = PREFLIGHT_RPCS + 7 + OFFLINE_CLOSING;
/// E11: shift open, BEGIN, sale, [Z by key 2, Z by key 1 | Z], [END, END | END], status.
fn e11_cap(begin_by_key2: bool) -> u32 {
    if begin_by_key2 {
        PREFLIGHT_RPCS + 6 + OFFLINE_CLOSING
    } else {
        PREFLIGHT_RPCS + 8 + OFFLINE_CLOSING
    }
}
/// E12: shift open, online sale, BEGIN, O1, the variant's document, END.
const E12_CAP: u32 = PREFLIGHT_RPCS + 6 + OFFLINE_CLOSING;
fn e13_cap(variant: &str) -> u32 {
    match variant {
        // shift open, BEGIN, sale, sale (same code), END
        "same_code_twice" => PREFLIGHT_RPCS + 5 + OFFLINE_CLOSING,
        // shift open, BEGIN (code 3), sale (code 1), END
        "out_of_order" => PREFLIGHT_RPCS + 4 + OFFLINE_CLOSING,
        // 2 requests (+ lastChk each), shift open, BEGIN A, [BEGIN B], sale, END
        _ => PREFLIGHT_RPCS + 2 * CODE_REQUEST_RPCS + 5 + OFFLINE_CLOSING,
    }
}
/// E14: shift open, the offset sale, a normal sale; online closing.
const E14_CAP: u32 = PREFLIGHT_RPCS + 3 + CLOSING_RPCS;
/// E15: shift open, sale, the wrong Z; online closing (the correct Z).
const E15_CAP: u32 = PREFLIGHT_RPCS + 3 + CLOSING_RPCS;
/// E16: shift open, two planned sales, one corrected sale; online closing.
const E16_CAP: u32 = PREFLIGHT_RPCS + 4 + CLOSING_RPCS;
/// E17: at most two documents; online closing.
const E17_CAP: u32 = PREFLIGHT_RPCS + 2 + CLOSING_RPCS;
/// E18: shift open, online sale, BEGIN, O1, code request + `lastChk`, END.
const E18_CAP: u32 = PREFLIGHT_RPCS + 7 + OFFLINE_CLOSING;
/// E19a: shift open, online sale, BEGIN, O1, final `statusRro` + `lastChk`.
const E19A_CAP: u32 = PREFLIGHT_RPCS + 4 + 2;
/// E19b: O2, O3, END, closing (+ END).
const E19B_CAP: u32 = PREFLIGHT_RPCS + 3 + OFFLINE_CLOSING;
/// E28: preflight, the shift open with the empty `<MAC>`, `statusRro` + `lastChk` after
/// it, online closing (its Z only if the server then reports a shift open; never an END).
const E28_CAP: u32 = PREFLIGHT_RPCS + 1 + 2 + CLOSING_RPCS;
/// E28: at most this many `sendChkV2` in the whole run — the experiment's document and
/// one closing Z.
const E28_DOC_CAP: u32 = 2;

fn req_extra(source: &CodesSource) -> u32 {
    match source {
        CodesSource::Given(_) => 0,
        CodesSource::Request(_) => CODE_REQUEST_RPCS,
    }
}

/// The codes source from the environment, or a refusal before any message.
fn codes_source_env(min: usize) -> CodesSource {
    codes_source_checked(
        env(ENV_OFFLINE_CODES).as_deref(),
        env(ENV_ALLOW_CODE_REQUEST).as_deref(),
        env(ENV_CODE_COUNT).as_deref(),
        min,
    )
    .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"))
}

fn variant_env(var: &str, allowed: &[&'static str]) -> &'static str {
    variant_checked(var, env(var).as_deref(), allowed)
        .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"))
}

// ─── E26 pure helpers ───────────────────────────────────────────────────────

const ENV_ROUNDS: &str = "PRRO_LIVE_EXPERIMENT_ROUNDS";
/// Rounds 1–5: two copies together; 6–7: the second copy 20 ms / 100 ms after the
/// first; 8: four copies together.
const E26_DEFAULT_ROUNDS: &str = "2,2,2,2,2,2+20,2+100,4";
const E26_PAUSE_SECS: u64 = 2;

/// One round: how many copies, and how many ms copy i waits after the barrier (i × offset).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RoundPlan {
    copies: usize,
    offset_ms: u64,
}

/// `PRRO_LIVE_EXPERIMENT_ROUNDS`: comma-separated rounds, each `N` (N copies together) or
/// `N+MS` (copy i sent i × MS ms after the barrier); N 2..=8, MS 0..=1000, 1..=20 rounds.
fn rounds_checked(v: Option<&str>) -> Result<Vec<RoundPlan>, String> {
    let text = v.unwrap_or(E26_DEFAULT_ROUNDS);
    let bad = |why: &str| format!("{ENV_ROUNDS}={text:?}: {why}");
    let mut out = Vec::new();
    for item in text.split(',').map(str::trim) {
        let (c, o) = match item.split_once('+') {
            Some((c, o)) => (c, Some(o)),
            None => (item, None),
        };
        let copies = match c.trim().parse::<usize>() {
            Ok(n) if (2..=8).contains(&n) => n,
            _ => return Err(bad("copies per round must be 2..=8")),
        };
        let offset_ms = match o.map(|o| o.trim().parse::<u64>()) {
            None => 0,
            Some(Ok(ms)) if ms <= 1000 => ms,
            Some(_) => return Err(bad("an offset must be 0..=1000 ms")),
        };
        out.push(RoundPlan { copies, offset_ms });
    }
    if out.len() > 20 {
        return Err(bad("at most 20 rounds"));
    }
    Ok(out)
}

/// The delay of copy `copy` after the barrier.
fn copy_delay_ms(plan: &RoundPlan, copy: usize) -> u64 {
    plan.offset_ms * copy as u64
}

/// E26: preflight, shift open, per round (one warm-up `statusRro` per connection + one
/// send per copy + `lastChk`), online closing.
fn e26_cap(plan: &[RoundPlan]) -> u32 {
    let rounds: u32 = plan.iter().map(|r| 2 * r.copies as u32 + 1).sum();
    PREFLIGHT_RPCS + 1 + rounds + CLOSING_RPCS
}

/// All copies carry the same envelope hash (every wire field, the signed bytes included).
fn all_same_hash(hashes: &[[u8; 32]]) -> bool {
    !hashes.is_empty() && hashes.iter().all(|h| *h == hashes[0])
}

/// The distinct non-empty fiscal ids among the answers.
fn distinct_ids(answers: &[&Answer]) -> Vec<String> {
    let set: BTreeSet<String> = answers
        .iter()
        .filter_map(|a| match a {
            Answer::Ok(ack) if !ack.id.is_empty() => Some(ack.id.clone()),
            _ => None,
        })
        .collect();
    set.into_iter().collect()
}

/// What a round leaves.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RoundDecision {
    /// The server holds the document: the next round chains from it.
    Accepted,
    /// The server's tip is still the predecessor and no copy got an id: same tip next.
    NotAccepted,
    /// Not interpretable: no more rounds.
    Stop(String),
}

/// `tip`: where the server's tip stands after the round (`None` = `lastChk` failed or
/// its answer is unreadable); `ids`: distinct ids the copies got.
fn decide_round(ids: usize, tip: Option<TipVerdict>) -> RoundDecision {
    match tip {
        None => RoundDecision::Stop("lastChk failed or its answer is unreadable".into()),
        Some(TipVerdict::SentDoc) => RoundDecision::Accepted,
        Some(TipVerdict::Predecessor) if ids == 0 => RoundDecision::NotAccepted,
        Some(TipVerdict::Predecessor) => RoundDecision::Stop(
            "a copy got an id but the server's tip is still the predecessor".into(),
        ),
        Some(TipVerdict::Other) => RoundDecision::Stop(
            "the server's tip is neither the document nor its predecessor".into(),
        ),
    }
}

/// One round, as the final table prints it.
#[derive(Debug, Clone)]
struct RoundRec {
    round: usize,
    copies: usize,
    offset_ms: u64,
    ids: Vec<String>,
    /// Per copy: `c<i>:<answer>@<send ms>-><answer ms>`.
    cells: Vec<String>,
    lastchk_ours: Option<bool>,
    /// Every copy answered clearly and the round was interpretable.
    clean: bool,
}

fn e26_verdict(rounds: &[RoundRec], planned: usize, stop: Option<&str>) -> String {
    let two: Vec<usize> = rounds
        .iter()
        .filter(|r| r.ids.len() >= 2)
        .map(|r| r.round)
        .collect();
    if !two.is_empty() {
        return format!("TWO NUMBERS in rounds {two:?}");
    }
    let clean = rounds.iter().filter(|r| r.clean).count();
    if clean == 0 {
        return format!(
            "inconclusive: no clean round ({})",
            stop.unwrap_or("no round was run")
        );
    }
    if clean < planned || stop.is_some() {
        return format!(
            "inconclusive: never two numbers in {clean} clean round(s) of {planned} planned; {}",
            stop.unwrap_or("some rounds were not clean")
        );
    }
    format!("never two numbers in {clean} rounds")
}

// ─── E28 pure helpers ───────────────────────────────────────────────────────

/// A run's document cap (`None` = none) is reached after `sent` documents.
fn doc_cap_reached(cap: Option<u32>, sent: u32) -> bool {
    cap.is_some_and(|c| sent >= c)
}

/// The 64-hex hash right after `tag` in an answer's text, the tag starting a word — the
/// `chk <hash>` of a `-12` answer (`… store <hash> chk <hash>`).  `None` when the tag is
/// absent or not followed by 64 hex digits (an empty `chk`).
fn tagged_hash(text: &str, tag: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(pos) = text[from..].find(tag) {
        let at = from + pos;
        let starts_word = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        let start = at + tag.len();
        if starts_word
            && start + 64 <= bytes.len()
            && bytes[start..start + 64].iter().all(u8::is_ascii_hexdigit)
        {
            let mut out = [0u8; 32];
            for (i, pair) in bytes[start..start + 64].chunks(2).enumerate() {
                let hex = std::str::from_utf8(pair).ok()?;
                out[i] = u8::from_str_radix(hex, 16).ok()?;
            }
            return Some(out);
        }
        from = start;
    }
    None
}

/// What E28's one document did, judged from its answer AND the server's state after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum E28Verdict {
    /// Nothing reached the wire (a local failure or a cap before the send).
    NotSent,
    /// A clear refusal; the server's shift is closed and its tip unchanged.
    RefusedWithoutEffect,
    /// No clear answer (transport / decode); the server's shift is closed and its tip
    /// unchanged.
    NoAnswerWithoutEffect,
    /// The server took it (a shift opened, or its tip is our document — whatever the
    /// answer said) and the closing left the register closed.
    AcceptedAndClosed,
    /// The server took it and the register is NOT confirmed closed: close it by hand.
    AcceptedNotClosed,
    /// The reads after the send are partial, contradictory, or contradict the answer.
    Unknown,
}

/// `sent`: the answer (`None` = nothing sent); `open_after` / `tip_after`: the `statusRro`
/// and `lastChk` read right after the send (`tip_after` classified against our document
/// and the tip before it; `None` = that read failed or was unreadable); `closed_at_end`:
/// the closing's final `statusRro` reported no open shift.  Effect needs BOTH reads to
/// show "nothing moved"; either one showing our shift open / our document is enough for
/// "taken".  Only with both reads lost does an OK answer stand for "taken".
fn e28_verdict(
    sent: Option<Sent>,
    open_after: Option<bool>,
    tip_after: Option<TipVerdict>,
    closed_at_end: bool,
) -> E28Verdict {
    let Some(sent) = sent else {
        return E28Verdict::NotSent;
    };
    let took_effect = match (open_after, tip_after) {
        (Some(true), _) | (_, Some(TipVerdict::SentDoc)) => Some(true),
        (Some(false), Some(TipVerdict::Predecessor)) => Some(false),
        (None, None) => None,
        _ => return E28Verdict::Unknown,
    };
    match (took_effect, sent) {
        (Some(true), _) | (None, Sent::Accepted) if closed_at_end => E28Verdict::AcceptedAndClosed,
        (Some(true), _) | (None, Sent::Accepted) => E28Verdict::AcceptedNotClosed,
        (Some(false), Sent::Refused) => E28Verdict::RefusedWithoutEffect,
        (Some(false), Sent::Unknown) => E28Verdict::NoAnswerWithoutEffect,
        // An OK answer while nothing moved, or no reads after a refusal / a lost answer.
        (Some(false), Sent::Accepted) | (None, _) => E28Verdict::Unknown,
    }
}

// ─── E31–E38 pure helpers: cash rounding, documents built by hand ───────────
//
// The gateway's builder cannot write `SMB` / `SMM` (nor the Z's `SMIP` / `SMIM` / `SMOP` /
// `SMOM`), so these documents are written here, in the production builder's exact shape —
// `<RQ NDv PrV V>`, `<DAT DI FN TN V ZN>`, attributes in byte order, `<X …></X>`, no prolog,
// cp1251 — with only the attributes under test added.  Two unit tests pin that a hand-built
// document WITHOUT them is byte-identical to the production builder's (sale and Z).
// Like every experiment sale in this file, the lines carry no tax group (`TX`), so a
// receipt has no `<TX>` and a Z no `<TXS>`: the only amounts in a Z are its payment rows.

/// cp1251 for the hand-built documents: ASCII and the Cyrillic letters (А–я, Ґґ Єє Іі Її Ёё).
fn cp1251_hand(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(s.len());
    for c in s.chars() {
        let b = match c {
            c if c.is_ascii() => c as u8,
            'А'..='я' => (c as u32 - 0x0410 + 0xC0) as u8,
            'Ґ' => 0xA5,
            'ґ' => 0xB4,
            'Є' => 0xAA,
            'є' => 0xBA,
            'І' => 0xB2,
            'і' => 0xB3,
            'Ї' => 0xAF,
            'ї' => 0xBF,
            'Ё' => 0xA8,
            'ё' => 0xB8,
            other => return Err(format!("cp1251: no byte for {other:?}")),
        };
        out.push(b);
    }
    Ok(out)
}

/// `<name a="…" b="…">` with the attributes sorted by name, as the production builder does.
fn hand_tag(out: &mut String, name: &str, attrs: &[(&str, String)]) {
    let mut sorted: Vec<&(&str, String)> = attrs.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    out.push('<');
    out.push_str(name);
    for (k, v) in sorted {
        out.push(' ');
        out.push_str(k);
        out.push_str("=\"");
        out.push_str(v);
        out.push('"');
    }
    out.push('>');
}

fn hand_open(out: &mut String, fiscal_number: &str, tn: &str, di: u32, zn: u32) {
    hand_tag(
        out,
        "RQ",
        &[
            ("NDv", "ПРО_каса".into()),
            ("PrV", "1.1".into()),
            ("V", "1".into()),
        ],
    );
    hand_tag(
        out,
        "DAT",
        &[
            ("DI", di.to_string()),
            ("FN", fiscal_number.into()),
            ("TN", tn.into()),
            ("V", "1".into()),
            ("ZN", zn.to_string()),
        ],
    );
}

fn hand_close(out: &mut String, ts: &str, prev: Option<&[u8; 32]>) {
    out.push_str("<TS>");
    out.push_str(ts);
    out.push_str("</TS></DAT><MAC>");
    out.push_str(&prev.map(|p| hex_lower(p)).unwrap_or_default());
    out.push_str("</MAC></RQ>");
}

/// One goods line: quantity 1 (`Q="1000"`), price = sum.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HandLine {
    code: &'static str,
    name: &'static str,
    sum: i64,
}

/// One payment row of a receipt.  `t`: "0" cash, "1" another form (the card of E29).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct HandPay {
    name: &'static str,
    t: &'static str,
    sm: i64,
    smb: Option<i64>,
    smm: Option<i64>,
    smp: Option<i64>,
    rm: Option<i64>,
}

/// A sale (`ret: false`, `<C T="0">`) or a return (`<C T="1">`); `total` = `<E SM>`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HandCheck {
    ret: bool,
    lines: Vec<HandLine>,
    pays: Vec<HandPay>,
    total: i64,
}

fn hand_check_xml(
    fiscal_number: &str,
    tn: &str,
    ts: &str,
    prev: Option<&[u8; 32]>,
    di: u32,
    c: &HandCheck,
) -> Result<Vec<u8>, String> {
    let mut out = String::new();
    hand_open(&mut out, fiscal_number, tn, di, 0);
    hand_tag(
        &mut out,
        "C",
        &[("T", if c.ret { "1" } else { "0" }.into())],
    );
    let mut n = 1u32;
    for l in &c.lines {
        hand_tag(
            &mut out,
            "P",
            &[
                ("C", l.code.into()),
                ("N", n.to_string()),
                ("NM", l.name.into()),
                ("PRC", l.sum.to_string()),
                ("Q", "1000".into()),
                ("SM", l.sum.to_string()),
            ],
        );
        out.push_str("</P>");
        n += 1;
    }
    for p in &c.pays {
        let mut attrs: Vec<(&str, String)> = vec![
            ("N", n.to_string()),
            ("NM", p.name.into()),
            ("SM", p.sm.to_string()),
            ("T", p.t.into()),
        ];
        for (k, v) in [("SMB", p.smb), ("SMM", p.smm), ("SMP", p.smp), ("RM", p.rm)] {
            if let Some(v) = v {
                attrs.push((k, v.to_string()));
            }
        }
        hand_tag(&mut out, "M", &attrs);
        out.push_str("</M>");
        n += 1;
    }
    hand_tag(
        &mut out,
        "E",
        &[
            ("FN", fiscal_number.into()),
            ("N", n.to_string()),
            ("NO", di.to_string()),
            ("SM", c.total.to_string()),
            ("TS", ts.into()),
        ],
    );
    out.push_str("</E></C>");
    hand_close(&mut out, ts, prev);
    cp1251_hand(&out)
}

/// One payment row of a Z.  The rounding totals are written only when `Some`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct HandZPay {
    name: &'static str,
    t: &'static str,
    smi: i64,
    smo: i64,
    smip: Option<i64>,
    smim: Option<i64>,
    smop: Option<i64>,
    smom: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HandZ {
    z_no: u32,
    pays: Vec<HandZPay>,
    sells: u32,
    returns: u32,
}

fn hand_z_xml(
    fiscal_number: &str,
    tn: &str,
    ts: &str,
    prev: Option<&[u8; 32]>,
    di: u32,
    z: &HandZ,
) -> Result<Vec<u8>, String> {
    let mut out = String::new();
    hand_open(&mut out, fiscal_number, tn, di, z.z_no);
    hand_tag(&mut out, "Z", &[("NO", z.z_no.to_string())]);
    let mut pays: Vec<&HandZPay> = z.pays.iter().collect();
    pays.sort_by(|a, b| a.name.cmp(b.name));
    for p in pays {
        let mut attrs: Vec<(&str, String)> = vec![
            ("NM", p.name.into()),
            ("SMI", p.smi.to_string()),
            ("SMO", p.smo.to_string()),
            ("T", p.t.into()),
        ];
        for (k, v) in [
            ("SMIP", p.smip),
            ("SMIM", p.smim),
            ("SMOP", p.smop),
            ("SMOM", p.smom),
        ] {
            if let Some(v) = v {
                attrs.push((k, v.to_string()));
            }
        }
        hand_tag(&mut out, "M", &attrs);
        out.push_str("</M>");
    }
    hand_tag(
        &mut out,
        "NC",
        &[("NI", z.sells.to_string()), ("NO", z.returns.to_string())],
    );
    out.push_str("</NC></Z>");
    hand_close(&mut out, ts, prev);
    cp1251_hand(&out)
}

/// What the ACCEPTED documents of a shift add up to.  Cash in = what the drawer got
/// (`SM` − `RM`); rounding of a sale goes to `SMIP`/`SMIM`, of a return to `SMOP`/`SMOM`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ShiftTally {
    cash_in: i64,
    cash_out: i64,
    card_in: i64,
    card_out: i64,
    smip: i64,
    smim: i64,
    smop: i64,
    smom: i64,
    sells: u32,
    returns: u32,
}

/// How a Z writes the rounding totals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZMode {
    /// As the format says: each nonzero total as a positive number of kopecks.
    Rounded,
    /// No rounding totals at all.
    Plain,
    /// `SMIM` written as a NEGATIVE number (E36).
    NegativeSmim,
}

impl ShiftTally {
    fn add(&mut self, c: &HandCheck) {
        for p in &c.pays {
            let net = p.sm - p.rm.unwrap_or(0);
            let (up, down) = (p.smp.unwrap_or(0), p.smm.unwrap_or(0));
            match (p.t == "0", c.ret) {
                (true, false) => {
                    self.cash_in += net;
                    self.smip += up;
                    self.smim += down;
                }
                (true, true) => {
                    self.cash_out += net;
                    self.smop += up;
                    self.smom += down;
                }
                (false, false) => self.card_in += p.sm,
                (false, true) => self.card_out += p.sm,
            }
        }
        if c.ret {
            self.returns += 1;
        } else {
            self.sells += 1;
        }
    }

    fn z(&self, z_no: u32, mode: ZMode) -> HandZ {
        let nz = |v: i64| (v != 0).then_some(v);
        let rounding = mode != ZMode::Plain;
        let mut pays = Vec::new();
        if self.card_in != 0 || self.card_out != 0 {
            pays.push(HandZPay {
                name: "CARD",
                t: "1",
                smi: self.card_in,
                smo: self.card_out,
                ..HandZPay::default()
            });
        }
        let any_cash = [
            self.cash_in,
            self.cash_out,
            self.smip,
            self.smim,
            self.smop,
            self.smom,
        ]
        .iter()
        .any(|v| *v != 0);
        if any_cash {
            pays.push(HandZPay {
                name: "CASH",
                t: "0",
                smi: self.cash_in,
                smo: self.cash_out,
                smip: if rounding { nz(self.smip) } else { None },
                smim: match mode {
                    ZMode::Rounded => nz(self.smim),
                    ZMode::NegativeSmim => nz(-self.smim),
                    ZMode::Plain => None,
                },
                smop: if rounding { nz(self.smop) } else { None },
                smom: if rounding { nz(self.smom) } else { None },
            });
        }
        HandZ {
            z_no,
            pays,
            sells: self.sells,
            returns: self.returns,
        }
    }
}

/// The eight rounding experiments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoundingExp {
    E31,
    E32,
    E33,
    E34,
    E35,
    E36,
    E37,
    E38,
}

/// One document of a rounding experiment; `refers_to_sale`: a return that names the sale
/// accepted just before it (envelope `id_cancel`, as production's RETURN) — skipped when
/// that sale was not accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RoundingStep {
    label: &'static str,
    check: HandCheck,
    refers_to_sale: bool,
}

const GOODS: &str = "Test item";

fn one_line(sum: i64) -> Vec<HandLine> {
    vec![HandLine {
        code: "exp-1",
        name: GOODS,
        sum,
    }]
}

fn cash(sm: i64) -> HandPay {
    HandPay {
        name: "CASH",
        t: "0",
        sm,
        ..HandPay::default()
    }
}

/// The format's own rounding example (`530962.md`, Додаток І): goods 50.51, cash row
/// `SMB="5051" SMM="1" SM="5050"`, `<E SM="5051">`.
fn rounded_down_sale() -> HandCheck {
    HandCheck {
        ret: false,
        lines: one_line(5051),
        pays: vec![HandPay {
            smb: Some(5051),
            smm: Some(1),
            ..cash(5050)
        }],
        total: 5051,
    }
}

/// E33's cash row: `SMB` = the CASH PART before rounding (default; 50.51 − 30.00 = 20.51),
/// or the whole receipt before rounding (`PRRO_LIVE_EXPERIMENT_E33_SMB=total`: 50.51).
fn e33_sale(smb_total: bool) -> HandCheck {
    HandCheck {
        ret: false,
        lines: one_line(5051),
        pays: vec![
            HandPay {
                name: "CARD",
                t: "1",
                sm: 3000,
                ..HandPay::default()
            },
            HandPay {
                smb: Some(if smb_total { 5051 } else { 2051 }),
                smm: Some(1),
                ..cash(2050)
            },
        ],
        total: 5051,
    }
}

fn rounding_plan(exp: RoundingExp, e33_smb_total: bool) -> Vec<RoundingStep> {
    let step = |label, check| RoundingStep {
        label,
        check,
        refers_to_sale: false,
    };
    match exp {
        RoundingExp::E31 => vec![
            step("E31a sale 50.51 rounded DOWN to 50.50", rounded_down_sale()),
            step(
                "E31b sale 50.57 rounded UP to 50.60",
                HandCheck {
                    ret: false,
                    lines: one_line(5057),
                    pays: vec![HandPay {
                        smb: Some(5057),
                        smp: Some(3),
                        ..cash(5060)
                    }],
                    total: 5057,
                },
            ),
        ],
        RoundingExp::E32 => vec![
            step(
                "E32a SMM=5 where SMB-SM=1",
                HandCheck {
                    pays: vec![HandPay {
                        smb: Some(5051),
                        smm: Some(5),
                        ..cash(5050)
                    }],
                    ..rounded_down_sale()
                },
            ),
            step(
                "E32b SM=5040 where SMB-SMM=5050",
                HandCheck {
                    pays: vec![HandPay {
                        smb: Some(5051),
                        smm: Some(1),
                        ..cash(5040)
                    }],
                    ..rounded_down_sale()
                },
            ),
        ],
        RoundingExp::E33 => vec![step(
            "E33 sale 50.51: card 30.00 + cash 20.51 rounded DOWN to 20.50",
            e33_sale(e33_smb_total),
        )],
        RoundingExp::E34 => vec![step(
            "E34 sale 565.55, 600.00 handed over, rounded UP to 565.60, change 34.40",
            HandCheck {
                ret: false,
                lines: one_line(56555),
                pays: vec![HandPay {
                    smb: Some(56555),
                    smp: Some(5),
                    rm: Some(3440),
                    ..cash(60000)
                }],
                total: 56555,
            },
        )],
        RoundingExp::E35 | RoundingExp::E36 => vec![step(
            "sale 50.51 rounded DOWN to 50.50",
            rounded_down_sale(),
        )],
        RoundingExp::E37 => vec![
            step("E37 sale 50.51 rounded DOWN to 50.50", rounded_down_sale()),
            RoundingStep {
                label: "E37 RETURN of that sale, 50.51 rounded DOWN to 50.50",
                check: HandCheck {
                    ret: true,
                    ..rounded_down_sale()
                },
                refers_to_sale: true,
            },
        ],
        RoundingExp::E38 => vec![
            step(
                "E38a one line 100.00, <E SM> 150.00, cash 150.00",
                HandCheck {
                    ret: false,
                    lines: one_line(10000),
                    pays: vec![cash(15000)],
                    total: 15000,
                },
            ),
            step(
                "E38b one line 100.00, <E SM> 50.00, cash 50.00",
                HandCheck {
                    ret: false,
                    lines: one_line(10000),
                    pays: vec![cash(5000)],
                    total: 5000,
                },
            ),
        ],
    }
}

/// The Z under test, and the Z sent after it if it is clearly refused.
fn rounding_z_modes(exp: RoundingExp) -> (ZMode, ZMode) {
    match exp {
        RoundingExp::E35 => (ZMode::Plain, ZMode::Rounded),
        RoundingExp::E36 => (ZMode::NegativeSmim, ZMode::Rounded),
        _ => (ZMode::Rounded, ZMode::Plain),
    }
}

/// (message cap, document cap): preflight, shift open, the plan, the Z under test, the Z
/// after a refusal; the closing (7 calls, and at most one more Z: a last-resort plain one
/// from the production builder, only if the server still reports the shift open).
fn rounding_caps(exp: RoundingExp) -> (u32, u32) {
    let docs = 1 + rounding_plan(exp, false).len() as u32 + 2;
    (PREFLIGHT_RPCS + docs + CLOSING_RPCS, docs + 1)
}

// ─── E40 pure helpers ───────────────────────────────────────────────────────

/// E40's planned messages (with the END retry): what, signed by, chained from.
fn e40_plan(code_request: bool) -> Vec<(&'static str, &'static str, &'static str)> {
    let mut plan = vec![
        ("statusRro", "key 1 (read)", "-"),
        ("lastChk", "key 1 (read)", "-"),
    ];
    if code_request {
        plan.push((
            "T=112 code request, SIZE 2",
            "key 1",
            "the server's tip; an EMPTY <MAC> on a register with no document",
        ));
        plan.push(("lastChk (the request is the tip now)", "key 1 (read)", "-"));
    }
    plan.extend([
        (
            "SHIFT_OPEN, DI 0",
            "key 1",
            "the server's tip (an EMPTY <MAC> if the register has no document)",
        ),
        ("SALE 1.00 cash, DI 1", "key 1", "H(shift open)"),
        ("offline BEGIN, DI 2, code 1", "key 1", "H(sale)"),
        ("offline SALE 1.00 cash, DI 3, code 2", "key 1", "H(BEGIN)"),
        ("END, DI 4, bare <MAC>", "KEY 2", "H(offline sale)"),
        (
            "END again, DI 4 — only if the first END was refused",
            "key 1",
            "H(offline sale)",
        ),
        ("SALE 1.00 cash, DI 5", "key 1", "H(END)"),
        ("Z, DI 6, 3 sales / 3.00 cash", "key 1", "H(sale)"),
    ]);
    plan
}

/// E40's message cap: the planned run (with the END retry) + 2 for a closing after an
/// unexpected answer (`lastChk` + a Z; an END instead of a document already counted).
fn e40_cap(code_request: bool) -> u32 {
    e40_plan(code_request).len() as u32 + 2
}
/// E40: the 8 planned `sendChkV2` (shift open … Z) + one closing Z.
const E40_DOC_CAP: u32 = 9;

/// What the preflight's `lastChk` says about the register's history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegisterHistory {
    /// No document at all: the first document carries an empty previous hash.
    NoDocument,
    /// A readable last document.
    Documents,
    /// Something came back that cannot be read: refuse.
    Unreadable,
}

/// `last`: `Ok((length of the returned signed bytes, content readable))` or the error.
fn register_history(last: Result<(usize, bool), &str>) -> RegisterHistory {
    match last {
        Ok((0, _)) => RegisterHistory::NoDocument,
        Ok((_, true)) => RegisterHistory::Documents,
        Ok((_, false)) => RegisterHistory::Unreadable,
        Err(e) if e.contains("NotFound") => RegisterHistory::NoDocument,
        Err(_) => RegisterHistory::Unreadable,
    }
}

/// What the server's last document says is open: `(shift, offline session)`; `None` when
/// it cannot be read.  A Z closes the shift; a code request is never inside a shift here
/// (E40 requests codes before opening); an END closes the session, the shift stays; a
/// BEGIN or any document carrying `<MAC ID>` means the session is open.
fn open_from_last(data_sign_len: usize, summary: Option<&DocSummary>) -> Option<(bool, bool)> {
    let Some(s) = summary else {
        return (data_sign_len == 0).then_some((false, false));
    };
    if s.z_no.is_some() || s.c_type.as_deref() == Some("112") {
        return Some((false, false));
    }
    match s.c_type.as_deref() {
        Some("110") => Some((true, false)),
        Some("109") => Some((true, true)),
        _ => Some((true, s.mac_id.is_some())),
    }
}

// ─── E41 / E42 pure helpers: the "remove the last check" RPCs, test-only ─────
//
// The protocol (`262576_(1).md` :111-112, :162-168, :255-256) has two RPCs the gateway's
// client does not: `delLastChk (CheckRequest)` and `delLastChkId (CheckRequestId)`, both
// returning `CheckResponse`.  They are called here only, as raw tonic unary calls on the
// official service path, with these message types written from the protocol's proto text
// (field numbers as there).  The gateway's own proto and client are untouched.

const DEL_LAST_CHK_PATH: &str = "/com.programika.rro.ws.chk.ChkIncomeService/delLastChk";
const DEL_LAST_CHK_ID_PATH: &str = "/com.programika.rro.ws.chk.ChkIncomeService/delLastChkId";

/// `message CheckRequest { bytes rro_fn_sign = 3; }`
#[derive(Clone, PartialEq, prost::Message)]
struct DelRequest {
    #[prost(bytes = "vec", tag = "3")]
    rro_fn_sign: Vec<u8>,
}

/// `message CheckRequestId { string id = 1; bytes rro_fn_sign = 2; }`
#[derive(Clone, PartialEq, prost::Message)]
struct DelRequestId {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(bytes = "vec", tag = "2")]
    rro_fn_sign: Vec<u8>,
}

/// `message CheckResponse { string id = 1; Status status = 2; bytes id_sign = 3;
/// bytes data_sign = 4; string error_message = 5; }` — the status read as its number.
#[derive(Clone, PartialEq, prost::Message)]
struct DelResponse {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(int32, tag = "2")]
    status: i32,
    #[prost(bytes = "vec", tag = "3")]
    id_sign: Vec<u8>,
    #[prost(bytes = "vec", tag = "4")]
    data_sign: Vec<u8>,
    #[prost(string, tag = "5")]
    error_message: String,
}

/// The `CheckResponse.Status` name of a status number (`262576_(1).md` :172-191).
fn check_status_name(status: i32) -> &'static str {
    match status {
        1 => "OK",
        0 => "UNKNOWN",
        -1 => "ERROR_VEREFY",
        -2 => "ERROR_CHECK",
        -3 => "ERROR_SAVE",
        -4 => "ERROR_UNKNOWN",
        -5 => "ERROR_TYPE",
        -6 => "ERROR_NOT_PREV_ZREPORT",
        -7 => "ERROR_XML",
        -8 => "ERROR_XML_DATE",
        -9 => "ERROR_XML_CHK",
        -10 => "ERROR_XML_ZREPORT",
        -11 => "ERROR_OFFLINE_168",
        -12 => "ERROR_BAD_HASH_PREV",
        -13 => "ERROR_NOT_REGISTERED_RRO",
        -14 => "ERROR_NOT_REGISTERED_SIGNER",
        -15 => "ERROR_NOT_OPEN_SHIFT",
        -16 => "ERROR_OFFLINE_ID",
        _ => "not in the protocol",
    }
}

/// E41's planned messages: what, signed by, chained from.  The last two only if the
/// first Z is refused.
fn e41_plan() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        ("statusRro", "key 1 (read)", "-"),
        ("lastChk", "key 1 (read)", "-"),
        ("SHIFT_OPEN, DI 0", "key 1", "the server's tip"),
        ("SALE S1 1.00 cash, DI 1", "key 1", "H(shift open)"),
        (
            "delLastChk",
            "key 1 (signed register number, as lastChk)",
            "-",
        ),
        ("lastChk: the tip after the delete", "key 1 (read)", "-"),
        (
            "SALE S2 1.00 cash, DI 2",
            "key 1",
            "H(shift open) — as if S1 never existed",
        ),
        (
            "SALE S2' 1.00 cash, DI 2 — only if S2 was refused",
            "key 1",
            "H(S1)",
        ),
        (
            "delLastChk again (the protocol: once only)",
            "key 1 (signed register number)",
            "-",
        ),
        (
            "delLastChkId with the id of the accepted S2 / S2'",
            "key 1 (signed register number)",
            "-",
        ),
        ("lastChk", "key 1 (read)", "-"),
        (
            "Z: the sales the server still holds (deleted ones left out)",
            "key 1",
            "the server's tip",
        ),
        ("lastChk — only if that Z was refused", "key 1 (read)", "-"),
        (
            "Z: every accepted sale (cleanup) — only if the first Z was refused",
            "key 1",
            "the server's tip",
        ),
    ]
}

/// E42's planned messages (the closing's three only after an unexpected answer).
fn e42_plan(code_request: bool) -> Vec<(&'static str, &'static str, &'static str)> {
    let mut plan = vec![
        ("statusRro", "key 1 (read)", "-"),
        ("lastChk", "key 1 (read)", "-"),
    ];
    if code_request {
        plan.push(("T=112 code request, SIZE 3", "key 1", "the server's tip"));
        plan.push(("lastChk (the request is the tip now)", "key 1 (read)", "-"));
    }
    plan.extend([
        ("SHIFT_OPEN, DI 0", "key 1", "the server's tip"),
        (
            "SALE S1 1.00 cash, DI 1 — its answer is then IGNORED (the lost answer)",
            "key 1",
            "H(shift open)",
        ),
        (
            "offline BEGIN A, DI 2, code 1",
            "key 1",
            "H(shift open) — the last document we know",
        ),
        (
            "delLastChk — only if BEGIN A was refused",
            "key 1 (signed register number)",
            "-",
        ),
        (
            "offline BEGIN B, DI 2, code 2 — only if A was refused and the delete accepted",
            "key 1",
            "H(shift open)",
        ),
        (
            "offline SALE S1' 1.00 cash (S1's content), DI 3, code 3",
            "key 1",
            "H(the accepted BEGIN)",
        ),
        ("END, DI 4, bare <MAC>", "key 1", "H(S1')"),
        ("Z, DI 5: the sales the server holds", "key 1", "H(END)"),
        (
            "closing, only after an unexpected answer: lastChk",
            "key 1 (read)",
            "-",
        ),
        (
            "closing: END, only if the server reports an offline session",
            "key 1",
            "the server's tip",
        ),
        ("closing: Z", "key 1", "the server's tip"),
    ]);
    plan
}

/// E41: cap 14 messages (the plan), 6 documents.
const E41_DOC_CAP: u32 = 6;
/// E42: 9 documents (shift open, S1, two BEGINs, S1', END, Z, closing END and Z).
const E42_DOC_CAP: u32 = 9;

// ─── E43–E46 pure helpers ───────────────────────────────────────────────────

const ENV_E44_PHASE: &str = "PRRO_LIVE_EXPERIMENT_E44_PHASE";
const ENV_E44_TIP: &str = "PRRO_LIVE_EXPERIMENT_E44_TIP";
const E44_PHASES: &[&str] = &["open", "after_wait", "finish"];

/// `count=N first=…(5) last=…(2)` — a code list is never logged whole by E45.
fn code_sample(codes: &[String]) -> String {
    let first: Vec<&str> = codes.iter().take(5).map(String::as_str).collect();
    let last: Vec<&str> = codes
        .iter()
        .skip(codes.len().saturating_sub(2))
        .map(String::as_str)
        .collect();
    format!(
        "count={} first={} last={}",
        codes.len(),
        first.join(","),
        last.join(",")
    )
}

/// The codes only in `a`, and only in `b` (as sets).
fn code_diff<'a>(a: &'a [String], b: &'a [String]) -> (Vec<&'a str>, Vec<&'a str>) {
    let sa: BTreeSet<&str> = a.iter().map(String::as_str).collect();
    let sb: BTreeSet<&str> = b.iter().map(String::as_str).collect();
    (
        sa.difference(&sb).copied().collect(),
        sb.difference(&sa).copied().collect(),
    )
}

/// Counts and at most three samples of each side of a difference.
fn diff_summary(gone: &[&str], new: &[&str]) -> String {
    let sample = |v: &[&str]| v.iter().take(3).copied().collect::<Vec<_>>().join(",");
    format!(
        "gone={} gone_sample={} new={} new_sample={}",
        gone.len(),
        sample(gone),
        new.len(),
        sample(new)
    )
}

/// A document hash given as 64 hex digits.
fn hash_checked(v: Option<&str>) -> Result<[u8; 32], String> {
    let s = v.ok_or_else(|| format!("{ENV_E44_TIP} is required (64 hex digits)"))?;
    tagged_hash(&format!("h {}", s.trim()), "h ")
        .filter(|_| s.trim().len() == 64)
        .ok_or_else(|| format!("{ENV_E44_TIP}={s:?} is not 64 hex digits"))
}

/// Seconds from a document's Kyiv `<TS>` to `now`.
fn seconds_since(ts: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> Option<i64> {
    ts.and_then(parse_kyiv_ts).map(|t| (now - t).num_seconds())
}

/// A plain Z of `n` 1.00 cash sales, production-shaped.
fn sales_z(z_no: u32, n: u32) -> DocKind {
    DocKind::ZFull {
        z_no,
        cash_in: SALE_SUM_KOP * i64::from(n),
        cash_out: 0,
        service_in: 0,
        sells: n,
        returns: 0,
    }
}

/// What a document an experiment sent is, for the Z.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldKind {
    Sale,
    Return,
    Deposit,
    /// BEGIN / END: not in the Z.
    Boundary,
}

/// One accepted document: its id, hash and time, and whether an answer revoked it.
#[derive(Debug, Clone)]
struct HeldDoc {
    label: &'static str,
    kind: HeldKind,
    id: String,
    hash: [u8; 32],
    date_time: i64,
    revoked: bool,
}

/// What the server holds per the answers (E43, E45, E46).
#[derive(Debug, Default)]
struct Held {
    docs: Vec<HeldDoc>,
    steps: Vec<String>,
    z_id: Option<String>,
    session_maybe_open: bool,
}

impl Held {
    fn revoke_id(&mut self, id: &str) {
        if let Some(d) = self.docs.iter_mut().find(|d| d.id == id) {
            d.revoked = true;
        }
    }

    /// `delLastChk` removes the last document: the last one not yet revoked.
    fn revoke_last(&mut self) {
        if let Some(d) = self.docs.iter_mut().rev().find(|d| !d.revoked) {
            d.revoked = true;
        }
    }

    fn any_revoked(&self) -> bool {
        self.docs.iter().any(|d| d.revoked)
    }

    /// The Z of what is held; `leave_out_revoked = false` for the cleanup Z.
    fn z(&self, z_no: u32, leave_out_revoked: bool) -> DocKind {
        let count = |k: HeldKind| {
            self.docs
                .iter()
                .filter(|d| d.kind == k && !(leave_out_revoked && d.revoked))
                .count() as u32
        };
        let (sells, returns, deposits) = (
            count(HeldKind::Sale),
            count(HeldKind::Return),
            count(HeldKind::Deposit),
        );
        DocKind::ZFull {
            z_no,
            cash_in: SALE_SUM_KOP * i64::from(sells),
            cash_out: SALE_SUM_KOP * i64::from(returns),
            service_in: SALE_SUM_KOP * i64::from(deposits),
            sells,
            returns,
        }
    }

    /// Which document the server's tip is: one of ours, the shift open, or neither.
    fn tip_name(&self, tip: Option<[u8; 32]>, shift_open: [u8; 32]) -> String {
        match tip {
            None => "unreadable".into(),
            Some(t) if t == shift_open => "the shift open".into(),
            Some(t) => self
                .docs
                .iter()
                .rev()
                .find(|d| d.hash == t)
                .map(|d| d.label.to_string())
                .unwrap_or_else(|| "another document".into()),
        }
    }
}

/// E43's planned messages: what, signed by, chained from.
fn e43_plan() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        ("statusRro", "key 1 (read)", "-"),
        ("lastChk", "key 1 (read)", "-"),
        ("SHIFT_OPEN, DI 0", "key 1", "the server's tip"),
        ("SALE S1 1.00 cash, DI 1", "key 1", "H(shift open)"),
        ("delLastChkId(id of S1, the tip)", "key 1 (request)", "-"),
        ("lastChk: is the tip the shift open?", "key 1 (read)", "-"),
        (
            "SALE S2, DI 2",
            "key 1",
            "H(shift open) if the tip is the shift open, H(S1) if it is S1",
        ),
        ("SALE S3, DI 3", "key 1", "H(S2)"),
        (
            "delLastChkId(id of S2 — NOT the last)",
            "key 1 (request)",
            "-",
        ),
        ("lastChk", "key 1 (read)", "-"),
        ("delLastChkId(id of S3)", "key 1 (request)", "-"),
        ("lastChk", "key 1 (read)", "-"),
        ("lastChk", "key 1 (read)", "-"),
        (
            "Z: the sales the answers say remain",
            "key 1",
            "the server's tip",
        ),
        ("lastChk — only if that Z was refused", "key 1 (read)", "-"),
        (
            "Z: every accepted sale (cleanup) — only then",
            "key 1",
            "the server's tip",
        ),
    ]
}

/// E44's planned messages per phase (the closing ones only after a refusal, except in
/// `finish`).
fn e44_plan(phase: &str) -> Vec<(&'static str, &'static str, &'static str)> {
    let reads = [
        ("statusRro", "key 1 (read)", "-"),
        ("lastChk", "key 1 (read)", "-"),
    ];
    let closing = [
        (
            "lastChk — only to close after a refusal",
            "key 1 (read)",
            "-",
        ),
        ("Z — only then", "key 1", "the server's tip"),
        ("lastChk — only if that Z was refused", "key 1 (read)", "-"),
        ("cleanup Z — only then", "key 1", "the server's tip"),
    ];
    let mut plan: Vec<_> = reads.to_vec();
    match phase {
        "open" => {
            plan.push(("SHIFT_OPEN, DI 0", "key 1", "the server's tip"));
            plan.push((
                "SALE S1 1.00 cash, DI 1 — then the shift is LEFT OPEN",
                "key 1",
                "H(shift open)",
            ));
            plan.extend(closing);
        }
        "after_wait" => {
            plan.push(("delLastChk", "key 1 (request)", "-"));
            plan.push(("lastChk: has the tip moved back?", "key 1 (read)", "-"));
            plan.push((
                "SALE S2 1.00 cash, DI = the server's last + 1 — then LEFT OPEN",
                "key 1",
                "the server's tip after the delete",
            ));
            plan.extend(closing);
        }
        _ => {
            plan.push(("delLastChk", "key 1 (request)", "-"));
            plan.push(("lastChk: has the tip moved back?", "key 1 (read)", "-"));
            plan.push(("lastChk", "key 1 (read)", "-"));
            plan.push(("Z: the sales that remain", "key 1", "the server's tip"));
            plan.push(("lastChk — only if that Z was refused", "key 1 (read)", "-"));
            plan.push(("cleanup Z — only then", "key 1", "the server's tip"));
        }
    }
    plan
}

/// E45's planned messages (the closing three only after an unexpected answer).
fn e45_plan() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        ("statusRro", "key 1 (read)", "-"),
        ("lastChk", "key 1 (read)", "-"),
        (
            "code request 1, SIZE 3",
            "key 1 (code request)",
            "the server's tip",
        ),
        ("lastChk", "key 1 (read)", "-"),
        (
            "code request 2, SIZE 3",
            "key 1 (code request)",
            "the server's tip",
        ),
        ("lastChk", "key 1 (read)", "-"),
        ("SHIFT_OPEN, DI 0", "key 1", "the server's tip"),
        (
            "offline BEGIN, DI 1, the FIRST code of list 2",
            "key 1",
            "H(shift open)",
        ),
        (
            "offline SALE 1.00 cash, DI 2, the SECOND code",
            "key 1",
            "H(BEGIN)",
        ),
        ("END, DI 3", "key 1", "H(offline sale)"),
        ("code request 3, SIZE 3", "key 1 (code request)", "H(END)"),
        ("lastChk", "key 1 (read)", "-"),
        ("Z: 1 sale", "key 1", "the server's tip"),
        (
            "closing, only after an unexpected answer: lastChk",
            "key 1 (read)",
            "-",
        ),
        (
            "closing: END, only if an offline session is open",
            "key 1",
            "the server's tip",
        ),
        ("closing: Z", "key 1", "the server's tip"),
    ]
}

/// E46's planned messages.
fn e46_plan() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        ("statusRro", "key 1 (read)", "-"),
        ("lastChk", "key 1 (read)", "-"),
        ("SHIFT_OPEN, DI 0", "key 1", "the server's tip"),
        ("SERVICE deposit 1.00, DI 1", "key 1", "H(shift open)"),
        ("delLastChk", "key 1 (request)", "-"),
        (
            "lastChk: is the deposit still the tip?",
            "key 1 (read)",
            "-",
        ),
        ("SALE 1.00 cash, DI 2", "key 1", "the server's tip"),
        (
            "cash RETURN of that sale, DI 3, id_cancel = the sale's id",
            "key 1",
            "H(sale)",
        ),
        ("delLastChk", "key 1 (request)", "-"),
        ("lastChk: which document is the tip?", "key 1 (read)", "-"),
        ("lastChk", "key 1 (read)", "-"),
        (
            "Z: what the answers say remains",
            "key 1",
            "the server's tip",
        ),
        ("lastChk — only if that Z was refused", "key 1 (read)", "-"),
        (
            "cleanup Z (everything accepted) — only then",
            "key 1",
            "the server's tip",
        ),
    ]
}

/// Documents (`sendChkV2`) in a plan: the lines signed plainly by key 1.
fn plan_docs(plan: &[(&str, &str, &str)]) -> u32 {
    plan.iter().filter(|m| m.1 == "key 1").count() as u32
}

// ─── E48 pure helpers: an offline Z, then an offline shift open, in ONE session ──

/// E48's documents in chain order, each chained from the one before (a code request, when
/// there is one, sits between `Sale0` and `Begin`).  The discriminant is the position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum E48Doc {
    /// Shift 1, opened online.
    Open1,
    /// The online sale of shift 1.
    Sale0,
    Begin,
    /// The offline sale of shift 1.
    S1,
    /// The offline Z of shift 1.
    Z1,
    /// Shift 2, opened offline.
    Open2,
    /// The offline sale of shift 2.
    S2,
    End,
}

const E48_DOCS: [E48Doc; 8] = [
    E48Doc::Open1,
    E48Doc::Sale0,
    E48Doc::Begin,
    E48Doc::S1,
    E48Doc::Z1,
    E48Doc::Open2,
    E48Doc::S2,
    E48Doc::End,
];

/// The offline package, built and signed before any of it is sent; one code each, in order.
const E48_PACKAGE: [E48Doc; 5] = [
    E48Doc::Begin,
    E48Doc::S1,
    E48Doc::Z1,
    E48Doc::Open2,
    E48Doc::S2,
];

/// Offline codes the package needs (BEGIN, S1, the Z of shift 1, the shift open of shift 2,
/// S2); the END is online-shaped and takes none.
const E48_CODES: usize = 5;
/// Sales in shift 1 when its offline Z is built: S0 (online) and S1 (offline).
const E48_SHIFT1_SALES: u32 = 2;
/// The cleanup's share of the cap, reserved so the body can never use it: `statusRro`,
/// `lastChk`, END, Z, `lastChk`, fallback Z, final `statusRro`, final `lastChk`.
const E48_CLEANUP_RPCS: u32 = 8;
/// The cleanup's share of the document cap: END, Z, fallback Z.
const E48_CLEANUP_DOCS: u32 = 3;

impl E48Doc {
    fn label(self) -> &'static str {
        match self {
            E48Doc::Open1 => "SHIFT_OPEN of shift 1 (online)",
            E48Doc::Sale0 => "sale S0 (online, shift 1)",
            E48Doc::Begin => "offline BEGIN",
            E48Doc::S1 => "offline sale S1 (shift 1)",
            E48Doc::Z1 => "offline Z of shift 1",
            E48Doc::Open2 => "offline SHIFT_OPEN of shift 2",
            E48Doc::S2 => "offline sale S2 (shift 2)",
            E48Doc::End => "END",
        }
    }
}

/// One step of E48's body: a document, or the codes (given, or one request).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum E48Step {
    Doc(E48Doc),
    Codes,
}

const E48_STEPS: [E48Step; 9] = [
    E48Step::Doc(E48Doc::Open1),
    E48Step::Doc(E48Doc::Sale0),
    E48Step::Codes,
    E48Step::Doc(E48Doc::Begin),
    E48Step::Doc(E48Doc::S1),
    E48Step::Doc(E48Doc::Z1),
    E48Step::Doc(E48Doc::Open2),
    E48Step::Doc(E48Doc::S2),
    E48Step::Doc(E48Doc::End),
];

/// E48's planned messages (the cleanup's only as its conditions say): what, signed by,
/// chained from.  Local numbers: the protocol's per-shift rule (shift open 0, then 1, 2, …).
fn e48_plan(code_request: bool) -> Vec<(&'static str, &'static str, &'static str)> {
    let mut plan = vec![
        (
            "statusRro (preflight: no shift open, online)",
            "key 1 (read)",
            "-",
        ),
        ("lastChk (preflight: the server's tip)", "key 1 (read)", "-"),
        (
            "SHIFT_OPEN of shift 1, online, DI 0",
            "key 1",
            "the server's tip",
        ),
        (
            "SALE S0 1.00 cash, online, DI 1",
            "key 1",
            "H(shift open 1)",
        ),
    ];
    if code_request {
        plan.push((
            "code request, SIZE = the desired pool (PRRO_LIVE_EXPERIMENT_CODE_COUNT, default 6)",
            "key 1 (code request)",
            "H(S0)",
        ));
        plan.push(("lastChk (the request is the tip now)", "key 1 (read)", "-"));
    }
    let (begin, s1, z, begin_from) = if code_request {
        (
            "offline BEGIN, DI 3, code 1",
            "offline SALE S1 1.00 cash, DI 4, code 2",
            "offline Z of shift 1, DI 5, code 3: NO = the Z number, 2 sales / 2.00 cash (S0 + S1)",
            "the server's tip (the code request)",
        )
    } else {
        (
            "offline BEGIN, DI 2, code 1",
            "offline SALE S1 1.00 cash, DI 3, code 2",
            "offline Z of shift 1, DI 4, code 3: NO = the Z number, 2 sales / 2.00 cash (S0 + S1)",
            "H(S0)",
        )
    };
    plan.extend([
        (begin, "key 1", begin_from),
        (s1, "key 1", "H(BEGIN)"),
        (z, "key 1", "H(S1)"),
        (
            "offline SHIFT_OPEN of shift 2, DI 0, code 4",
            "key 1",
            "H(offline Z)",
        ),
        (
            "offline SALE S2 1.00 cash, DI 1, code 5",
            "key 1",
            "H(offline SHIFT_OPEN)",
        ),
        (
            "END, DI 2, bare <MAC> — only if S2 was accepted",
            "key 1",
            "H(S2)",
        ),
        (
            "statusRro: what the server holds (after the END, or after the first document not taken)",
            "key 1 (read)",
            "-",
        ),
        (
            "lastChk: which of our documents is the tip",
            "key 1 (read)",
            "-",
        ),
        (
            "cleanup END — only if statusRro reports an offline session",
            "key 1",
            "the server's tip",
        ),
        (
            "cleanup Z — only if statusRro reports a shift open: shift 2 (NO + 1, S2) once the \
             offline Z is held, else shift 1 (NO, S0 + S1)",
            "key 1",
            "the server's tip, or H(cleanup END)",
        ),
        (
            "lastChk — only if that Z was refused for its number or totals",
            "key 1 (read)",
            "-",
        ),
        (
            "fallback Z with the other Z number — only then",
            "key 1",
            "the server's tip",
        ),
        (
            "statusRro (final) — only if the cleanup sent a document",
            "key 1 (read)",
            "-",
        ),
        ("lastChk (final) — only then", "key 1 (read)", "-"),
    ]);
    plan
}

/// The plan line numbers (1-based, as `E48_PLAN` prints them) a step sends.
fn e48_step_lines(step: E48Step, code_request: bool) -> Vec<u32> {
    let shift = if code_request { 2 } else { 0 };
    match step {
        E48Step::Codes if code_request => vec![5, 6],
        E48Step::Codes => vec![],
        E48Step::Doc(d) if (d as u32) < (E48Doc::Begin as u32) => vec![d as u32 + 3],
        E48Step::Doc(d) => vec![d as u32 + 3 + shift],
    }
}

/// The plan line number of the cleanup's first message (its `statusRro`); the others follow
/// in the plan's order: `lastChk`, END, Z, `lastChk`, fallback Z, final `statusRro`, `lastChk`.
fn e48_cleanup_base(code_request: bool) -> u32 {
    if code_request {
        13
    } else {
        11
    }
}

/// What the server should report — (shift open, online) — when it holds the first `held`
/// of [`E48_DOCS`].
fn e48_expected_state(held: usize) -> (bool, bool) {
    match held {
        0 => (false, true),
        1 | 2 => (true, true),
        3 | 4 => (true, false),
        5 => (false, false),
        6 | 7 => (true, false),
        _ => (true, true),
    }
}

/// Sales the server holds in (shift 1, shift 2) when it holds the first `held` documents.
fn e48_sales(held: usize) -> (u32, u32) {
    let has = |d: E48Doc| u32::from(held > d as usize);
    (has(E48Doc::Sale0) + has(E48Doc::S1), has(E48Doc::S2))
}

/// The cleanup's Z: which shift, its number, its 1.00 cash sales, and the number a fallback
/// Z carries (sent only after that Z is refused for its content).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct E48Z {
    shift: u32,
    z_no: u32,
    sales: u32,
    fallback_z_no: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct E48Cleanup {
    end: bool,
    z: Option<E48Z>,
}

/// The cleanup from what `statusRro` reports and what the server holds of ours (`held`):
/// an END when an offline session is open (E12/E18: nothing online-shaped passes until it);
/// a Z when a shift is open — shift 2 (NO `z1` + 1, S2) once the offline Z is held, else
/// shift 1 (NO `z1`, S0 + S1); the fallback carries the other of the two numbers.
fn e48_cleanup_choice(held: usize, open_shift: bool, online: bool, z1: u32) -> E48Cleanup {
    let (sales1, sales2) = e48_sales(held);
    let z = open_shift.then(|| {
        if held > E48Doc::Z1 as usize {
            E48Z {
                shift: 2,
                z_no: z1 + 1,
                sales: sales2,
                fallback_z_no: z1,
            }
        } else {
            E48Z {
                shift: 1,
                z_no: z1,
                sales: sales1,
                fallback_z_no: z1 + 1,
            }
        }
    });
    E48Cleanup { end: !online, z }
}

impl E48Cleanup {
    fn describe(&self) -> String {
        let z = self.z.map(|z| {
            format!(
                "Z of shift {} NO={} ({} sale(s), {}.00 cash)",
                z.shift, z.z_no, z.sales, z.sales
            )
        });
        match (self.end, z) {
            (true, Some(z)) => format!("END, then {z}"),
            (true, None) => "END only (no shift open)".into(),
            (false, Some(z)) => z,
            (false, None) => "nothing to send (no shift open, online)".into(),
        }
    }
}

/// A refused cleanup Z is followed by the fallback Z only when the refusal is not about the
/// state or the chain (`-12` chain, `-15` no shift, `-16` offline session): another number
/// cannot help those.
fn e48_fallback_after(code: i32) -> bool {
    !matches!(code, -12 | -15 | -16)
}

/// The plan lines a run sends when `stop` is the first step not taken (`None`: every step
/// taken) and every answer is clear, and the cleanup it then sends (from the state the
/// server should report).  The fallback Z's two lines are left out: they follow only a
/// refused cleanup Z.  A refused code request sends no `lastChk` after it.
fn e48_branch(stop: Option<E48Step>, code_request: bool, z1: u32) -> (Vec<u32>, E48Cleanup) {
    let mut lines = vec![1, 2];
    let mut held = 0;
    for step in E48_STEPS {
        let mut l = e48_step_lines(step, code_request);
        if step == E48Step::Codes && stop == Some(E48Step::Codes) {
            l.truncate(1);
        }
        lines.extend(l);
        if stop == Some(step) {
            break;
        }
        if matches!(step, E48Step::Doc(_)) {
            held += 1;
        }
    }
    let (open_shift, online) = e48_expected_state(held);
    let c = e48_cleanup_choice(held, open_shift, online, z1);
    let base = e48_cleanup_base(code_request);
    lines.extend([base, base + 1]);
    if c.end {
        lines.push(base + 2);
    }
    if c.z.is_some() {
        lines.push(base + 3);
    }
    if c.end || c.z.is_some() {
        lines.extend([base + 6, base + 7]);
    }
    (lines, c)
}

/// The branches E48 logs before anything is sent: a name and the first step not taken.
fn e48_branches(code_request: bool) -> Vec<(&'static str, Option<E48Step>)> {
    let d = |doc| Some(E48Step::Doc(doc));
    let mut b = vec![
        ("all accepted", None),
        ("the online SHIFT_OPEN not taken", d(E48Doc::Open1)),
        ("the online sale not taken", d(E48Doc::Sale0)),
    ];
    if code_request {
        b.push(("the code request refused", Some(E48Step::Codes)));
    }
    b.extend([
        ("BEGIN refused", d(E48Doc::Begin)),
        ("S1 refused", d(E48Doc::S1)),
        ("the offline Z refused", d(E48Doc::Z1)),
        (
            "the offline SHIFT_OPEN after the Z refused",
            d(E48Doc::Open2),
        ),
        ("S2 refused", d(E48Doc::S2)),
        ("END refused", d(E48Doc::End)),
    ]);
    b
}

fn lines_text(lines: &[u32]) -> String {
    lines
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// One document of E48's offline package, built locally (unsigned).
#[derive(Debug, Clone)]
struct E48PkgDoc {
    doc: E48Doc,
    kind: DocKind,
    di: u32,
    code: String,
    prev: [u8; 32],
    xml: Vec<u8>,
    hash: [u8; 32],
}

/// E48's offline package through the production builders: BEGIN → S1 → the Z of shift 1
/// (NO `z1`, S0 + S1) → the SHIFT_OPEN of shift 2 → S2, each `<MAC ID='code'>` = H(the
/// previous unsigned XML), the first from `tip`; the first five `codes`, in order.  BEGIN,
/// S1 and the Z number on from `first_di`; the shift open is 0 and S2 is 1 (per shift).
#[allow(clippy::too_many_arguments)]
fn e48_package(
    fiscal_number: &str,
    tn: &str,
    ts: &str,
    tip: [u8; 32],
    first_di: u32,
    z1: u32,
    codes: &[String],
) -> Result<Vec<E48PkgDoc>, String> {
    if codes.len() < E48_CODES {
        return Err(format!(
            "{} offline code(s), {E48_CODES} needed",
            codes.len()
        ));
    }
    let docs = [
        (E48Doc::Begin, DocKind::Begin, first_di),
        (E48Doc::S1, DocKind::Sale, first_di + 1),
        (E48Doc::Z1, sales_z(z1, E48_SHIFT1_SALES), first_di + 2),
        (E48Doc::Open2, DocKind::ShiftOpen, 0),
        (E48Doc::S2, DocKind::Sale, 1),
    ];
    let mut prev = tip;
    let mut out = Vec::new();
    for ((doc, kind, di), code) in docs.into_iter().zip(codes) {
        let xml = doc_xml(
            &kind,
            fiscal_number,
            tn,
            ts,
            Some(&prev),
            di,
            Some(code.as_str()),
        )?;
        let hash = sha256(&xml);
        out.push(E48PkgDoc {
            doc,
            kind,
            di,
            code: code.clone(),
            prev,
            xml,
            hash,
        });
        prev = hash;
    }
    Ok(out)
}

/// One document E48's body sent, and what became of it.
#[derive(Debug, Clone)]
struct E48Sent {
    doc: E48Doc,
    hash: [u8; 32],
    sent: Sent,
    answer: String,
}

/// How many of [`E48_DOCS`] the server holds, read from its tip — the documents form one
/// chain, so the tip names the last one held — and what the tip is.  `None` when the tip
/// is unreadable or none of ours.
fn e48_held_from_tip(
    tip: Option<[u8; 32]>,
    preflight_tip: Option<[u8; 32]>,
    pre_package_tip: Option<[u8; 32]>,
    sent: &[E48Sent],
) -> Option<(usize, &'static str)> {
    let t = tip?;
    if let Some(s) = sent.iter().rev().find(|s| s.hash == t) {
        return Some((s.doc as usize + 1, s.doc.label()));
    }
    if pre_package_tip == Some(t) {
        return Some((E48Doc::Begin as usize, "the code request"));
    }
    if preflight_tip == Some(t) {
        return Some((0, "the server's tip before the run"));
    }
    None
}

/// How many of [`E48_DOCS`] the answers say the server holds (the body stops at the first
/// document not accepted, so the accepted ones are a prefix).
fn e48_held_by_answers(sent: &[E48Sent]) -> usize {
    sent.iter().take_while(|s| s.sent == Sent::Accepted).count()
}

// ─── E50 pure helpers: days apart, another cashier, three shifts, ONE offline session ──

/// What one of E50's documents is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum E50Kind {
    Begin,
    Open,
    Sale,
    Z,
    End,
}

/// One document of E50's plan (the brief's table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct E50Doc {
    /// Its number in the plan, 1..=10.
    n: u32,
    kind: E50Kind,
    /// The shift it belongs to (0: the session's BEGIN and END).
    shift: u32,
    /// Its `<TS>` in minutes after D1; `None` = the END, dated when it is built (now).
    at_min: Option<i64>,
    signer: Signer,
}

const fn e50_doc(n: u32, kind: E50Kind, shift: u32, at_min: Option<i64>, signer: Signer) -> E50Doc {
    E50Doc {
        n,
        kind,
        shift,
        at_min,
        signer,
    }
}

/// D1 = R − 50 h (R = the moment of the run).
const E50_HOURS_BACK: i64 = 50;

/// The plan: everything of days 1–3 offline, dated from D1, built and signed at the run.
const E50_DOCS: [E50Doc; 10] = [
    e50_doc(1, E50Kind::Begin, 0, Some(0), Signer::Key1),
    e50_doc(2, E50Kind::Open, 1, Some(1), Signer::Key1),
    e50_doc(3, E50Kind::Sale, 1, Some(2), Signer::Key1),
    e50_doc(4, E50Kind::Z, 1, Some(23 * 60 + 50), Signer::Key1),
    e50_doc(5, E50Kind::Open, 2, Some(24 * 60 + 10), Signer::Key2),
    e50_doc(6, E50Kind::Sale, 2, Some(24 * 60 + 11), Signer::Key2),
    e50_doc(7, E50Kind::Z, 2, Some(48 * 60), Signer::Key2),
    e50_doc(8, E50Kind::Open, 3, Some(48 * 60 + 10), Signer::Key1),
    e50_doc(9, E50Kind::Sale, 3, Some(48 * 60 + 11), Signer::Key1),
    e50_doc(10, E50Kind::End, 0, None, Signer::Key1),
];

/// Offline codes: one for every document but the END (online-shaped, as the drain mints it).
const E50_CODES: usize = 9;
/// After an unclear answer: one `lastChk` — is that document the server's tip?
const E50_UNCLEAR_RPCS: u32 = 1;
/// Preflight, the ten documents, the read after an unclear answer, and the closing helper's
/// worst case ([`Run::close`]: `statusRro`, `lastChk` + END, ≤3 `lastChk`, Z, `statusRro`,
/// `lastChk`).  No code request: see [`e50_codes_checked`].
const E50_CAP: u32 = PREFLIGHT_RPCS + E50_DOCS.len() as u32 + E50_UNCLEAR_RPCS + OFFLINE_CLOSING;
/// The ten documents, and the closing helper's END and Z.
const E50_DOC_CAP: u32 = E50_DOCS.len() as u32 + 2;

/// The three questions E50 asks, each with the plan documents its answer rests on.
const E50_QUESTIONS: [(&str, &[u32]); 3] = [
    ("day_apart", &[4, 5, 7, 8]),
    ("another_cashier", &[5, 6, 7]),
    ("three_shifts", &[8, 9]),
];

fn signer_name(s: Signer) -> &'static str {
    match s {
        Signer::Key1 => "key 1",
        Signer::Key2 => "key 2",
    }
}

impl E50Doc {
    fn label(self) -> String {
        let what = match self.kind {
            E50Kind::Begin => "offline BEGIN".to_string(),
            E50Kind::Open => format!("offline SHIFT_OPEN {}", self.shift),
            E50Kind::Sale => format!("offline sale S{}", self.shift),
            E50Kind::Z => format!("offline Z of shift {}", self.shift),
            E50Kind::End => "END".to_string(),
        };
        format!("#{} {what} ({})", self.n, signer_name(self.signer))
    }

    /// Local number: the BEGIN = the server's last + 1; then per shift (the protocol's rule,
    /// as E6 / E48): the shift open 0, its sale 1, its Z 2; the END after S3 is 2.
    fn di(self, server_last_di: u32) -> u32 {
        match self.kind {
            E50Kind::Begin => server_last_di + 1,
            E50Kind::Open => 0,
            E50Kind::Sale => 1,
            E50Kind::Z | E50Kind::End => 2,
        }
    }

    /// What the production builder builds; the Z of shift `s` is NO = `z1` + s − 1 with its
    /// one 1.00 cash sale.
    fn doc_kind(self, z1: u32) -> DocKind {
        match self.kind {
            E50Kind::Begin => DocKind::Begin,
            E50Kind::Open => DocKind::ShiftOpen,
            E50Kind::Sale => DocKind::Sale,
            E50Kind::Z => sales_z(z1 + self.shift - 1, 1),
            E50Kind::End => DocKind::End,
        }
    }
}

fn e50_d1(r: chrono::DateTime<chrono::Utc>) -> chrono::DateTime<chrono::Utc> {
    r - chrono::Duration::hours(E50_HOURS_BACK)
}

/// The instant of `d` for a run at `r` (`None` for the END: dated when it is built).
fn e50_at(d: E50Doc, r: chrono::DateTime<chrono::Utc>) -> Option<chrono::DateTime<chrono::Utc>> {
    d.at_min.map(|m| e50_d1(r) + chrono::Duration::minutes(m))
}

/// D1 under the harness's rule for a backdated document ([`backdate_checked`], E3b / E19b):
/// its `<TS>` later than the server's last document's and at least 60 s before `r`.  A
/// refusal names the earliest moment E50 can run.
fn e50_d1_checked(
    r: chrono::DateTime<chrono::Utc>,
    server_last_ts: Option<&str>,
) -> Result<chrono::DateTime<chrono::Utc>, String> {
    let d1 = e50_d1(r);
    let d1_ts = kyiv_ts(d1).0;
    if parse_kyiv_ts(&d1_ts).is_none() {
        return Err(format!(
            "D1 = R - 50 h = {d1_ts} falls into a Kyiv clock change; run an hour later"
        ));
    }
    if backdate_checked(Some(&d1_ts), server_last_ts, r).is_ok() {
        return Ok(d1);
    }
    let last = server_last_ts.unwrap_or_default();
    match server_last_ts.and_then(parse_kyiv_ts) {
        None => Err(format!(
            "the server's last document has no readable <TS> ({last:?}); D1 = R - 50 h = \
             {d1_ts} cannot be checked against it"
        )),
        Some(t) => {
            let earliest =
                t + chrono::Duration::hours(E50_HOURS_BACK) + chrono::Duration::minutes(1);
            Err(format!(
                "D1 = R - 50 h = {d1_ts} (Kyiv) is not later than the server's last document's \
                 <TS> {last}: the harness's backdating rule refuses it. E50 can run from {} \
                 (Kyiv) on - the server's last document + 50 h + 1 min - with no document sent \
                 on this register before then",
                kyiv_ts(earliest).0
            ))
        }
    }
}

/// E50's nine codes, from `PRRO_LIVE_EXPERIMENT_OFFLINE_CODES` only.  The code request is NOT
/// used: it is a document the server then holds as its last one, dated now, and the BEGIN
/// (dated D1 = R − 50 h) would be dated before it — the harness's backdating rule
/// ([`backdate_checked`]) refuses a document not later than the server's last.
fn e50_codes_checked(
    codes: Option<&str>,
    allow_request: Option<&str>,
) -> Result<Vec<String>, String> {
    if codes.is_some() {
        return codes_checked(codes, E50_CODES);
    }
    let why = "E50 does not use the code request: the request is a document the server then \
               holds as its last, dated now, and the BEGIN dated R - 50 h would be dated before \
               it, which the harness's backdating rule refuses";
    if allow_request == Some("1") {
        Err(format!(
            "{ENV_ALLOW_CODE_REQUEST}=1 is not enough here - {why}; give {E50_CODES} unused \
             codes in {ENV_OFFLINE_CODES} (taken by a separate request at least 50 h before the \
             run)"
        ))
    } else {
        Err(format!(
            "{E50_CODES} unused offline codes are needed in {ENV_OFFLINE_CODES} \
             (comma-separated); {why}"
        ))
    }
}

/// One offline document of E50's package, built locally (unsigned).
#[derive(Debug, Clone)]
struct E50PkgDoc {
    doc: E50Doc,
    kind: DocKind,
    di: u32,
    /// Its `<TS>` (Kyiv `YYYYMMDDHHMMSS`) and the same digits as the envelope `date_time`.
    ts: String,
    dt: i64,
    code: String,
    prev: [u8; 32],
    xml: Vec<u8>,
    hash: [u8; 32],
}

/// E50's offline documents 1–9 through the production builders, for a run at `r`: each dated
/// D1 + its minutes, `<MAC ID='code n'>` = H(the previous unsigned XML) — the first from
/// `tip` — numbered by [`E50Doc::di`], the Zs NO `z1`, `z1` + 1.  The END is not in it (it is
/// dated when it is built).  Refuses fewer than nine codes, and times that do not increase.
fn e50_package(
    fiscal_number: &str,
    tn: &str,
    r: chrono::DateTime<chrono::Utc>,
    tip: [u8; 32],
    server_last_di: u32,
    z1: u32,
    codes: &[String],
) -> Result<Vec<E50PkgDoc>, String> {
    if codes.len() < E50_CODES {
        return Err(format!(
            "{} offline code(s), {E50_CODES} needed",
            codes.len()
        ));
    }
    let mut prev = tip;
    let mut last_dt: Option<i64> = None;
    let mut out = Vec::new();
    for doc in E50_DOCS {
        let Some(at) = e50_at(doc, r) else {
            continue;
        };
        let (ts, dt) = kyiv_ts(at);
        if last_dt.is_some_and(|l| dt <= l) {
            return Err(format!(
                "{}: its Kyiv time {ts} is not after the document before it (a clock change \
                 inside the 50 h?); nothing built",
                doc.label()
            ));
        }
        let code = codes[doc.n as usize - 1].clone();
        let kind = doc.doc_kind(z1);
        let di = doc.di(server_last_di);
        let xml = doc_xml(
            &kind,
            fiscal_number,
            tn,
            &ts,
            Some(&prev),
            di,
            Some(code.as_str()),
        )?;
        let hash = sha256(&xml);
        out.push(E50PkgDoc {
            doc,
            kind,
            di,
            ts,
            dt,
            code,
            prev,
            xml,
            hash,
        });
        prev = hash;
        last_dt = Some(dt);
    }
    Ok(out)
}

/// The shift open — (shift, its sales) — when the server holds the first `held` documents.
fn e50_open_shift(held: usize) -> Option<(u32, u32)> {
    let docs = &E50_DOCS[..held.min(E50_DOCS.len())];
    let last = docs
        .iter()
        .rev()
        .find(|d| matches!(d.kind, E50Kind::Open | E50Kind::Z))?;
    (last.kind == E50Kind::Open).then(|| {
        let sales = docs
            .iter()
            .filter(|d| d.kind == E50Kind::Sale && d.shift == last.shift)
            .count() as u32;
        (last.shift, sales)
    })
}

/// Online unless the BEGIN is held without the END.
fn e50_online(held: usize) -> bool {
    held == 0 || held >= E50_DOCS.len()
}

/// What the closing helper ([`Run::close`]) sends when the server holds the first `held`
/// documents and reports the state they imply: an END from the server's tip when offline, a
/// Z (key 1) when a shift is open — its number `z1` + the Zs held, its sales.
fn e50_cleanup(held: usize, z1: u32) -> String {
    let z = e50_open_shift(held).map(|(shift, sales)| {
        format!(
            "Z of shift {shift} NO={} ({sales} sale(s), {sales}.00 cash) by key 1",
            z1 + shift - 1
        )
    });
    match (!e50_online(held), z) {
        (true, Some(z)) => format!("END from the server's tip, then {z}"),
        (true, None) => "END from the server's tip only (no shift open)".into(),
        (false, Some(z)) => z,
        (false, None) => "nothing to send (no shift open, online)".into(),
    }
}

/// One plan document sent, and what became of it.
#[derive(Debug, Clone)]
struct E50Sent {
    n: u32,
    hash: [u8; 32],
    ts: String,
    sent: Sent,
    /// [`answer_summary`] of the answer.
    answer: String,
}

fn e50_list(ns: &[u32]) -> String {
    ns.iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// One question's answer in words, from the plan documents sent (in order; the plan stops at
/// the first one not accepted).
fn e50_answer(docs: &[u32], sent: &[E50Sent]) -> String {
    let accepted: Vec<u32> = docs
        .iter()
        .copied()
        .filter(|n| sent.iter().any(|s| s.n == *n && s.sent == Sent::Accepted))
        .collect();
    if accepted.len() == docs.len() {
        return "accepted".into();
    }
    let stop = sent.iter().find(|s| s.sent != Sent::Accepted);
    match stop {
        Some(s) if docs.contains(&s.n) => {
            let what = if s.sent == Sent::Refused {
                "refused"
            } else {
                "no clear answer"
            };
            if accepted.is_empty() {
                format!("{what} at #{}", s.n)
            } else {
                format!(
                    "{what} at #{} (after {} accepted)",
                    s.n,
                    e50_list(&accepted)
                )
            }
        }
        _ => {
            let at = match (stop, sent.last()) {
                (Some(s), _) => format!("the plan stopped at #{}", s.n),
                (None, Some(s)) => format!("the plan stopped after #{}", s.n),
                (None, None) => "no document was sent".into(),
            };
            if accepted.is_empty() {
                format!("not reached ({at})")
            } else {
                let missing: Vec<u32> = docs
                    .iter()
                    .copied()
                    .filter(|n| !accepted.contains(n))
                    .collect();
                format!(
                    "partly: {} accepted, {} not reached ({at})",
                    e50_list(&accepted),
                    e50_list(&missing)
                )
            }
        }
    }
}

/// Hours and minutes from one Kyiv `<TS>` to another.
fn e50_span(from_ts: &str, to_ts: &str) -> Option<String> {
    let m = (parse_kyiv_ts(to_ts)? - parse_kyiv_ts(from_ts)?).num_minutes();
    Some(format!("{} h {:02} min", m / 60, m % 60))
}

/// The session's length by its documents' times: from the BEGIN's `<TS>` to the END's — or,
/// without an accepted END, to the last document accepted.
fn e50_session_length(sent: &[E50Sent]) -> String {
    let Some(begin) = sent.iter().find(|s| s.n == 1 && s.sent == Sent::Accepted) else {
        return "no session: the BEGIN was not accepted".into();
    };
    let last = sent
        .iter()
        .rev()
        .find(|s| s.sent == Sent::Accepted)
        .unwrap_or(begin);
    let span = e50_span(&begin.ts, &last.ts).unwrap_or_else(|| "unreadable times".into());
    if last.n == E50_DOCS.len() as u32 {
        format!(
            "{span} by the documents' times (BEGIN {} -> END {})",
            begin.ts, last.ts
        )
    } else {
        format!(
            "not closed by the plan's END; {span} by the documents' times (BEGIN {} -> #{} {})",
            begin.ts, last.n, last.ts
        )
    }
}

/// The verdict's answers: the three questions, and the session's length.
fn e50_verdict(sent: &[E50Sent]) -> Vec<(&'static str, String)> {
    let mut v: Vec<(&'static str, String)> = E50_QUESTIONS
        .iter()
        .map(|(q, docs)| (*q, e50_answer(docs, sent)))
        .collect();
    v.push(("session_length", e50_session_length(sent)));
    v
}

/// The server's code and text out of an [`answer_summary`] (`REFUSED(code: text)`,
/// `OTHER(error)`); `-` where there is no code.
fn e50_code_text(summary: &str) -> (String, String) {
    let inner = |p: &str| summary.strip_prefix(p).and_then(|s| s.strip_suffix(')'));
    if let Some((code, text)) = inner("REFUSED(").and_then(|s| s.split_once(": ")) {
        return (code.to_string(), text.to_string());
    }
    if let Some(e) = inner("OTHER(") {
        return ("-".into(), e.to_string());
    }
    ("-".into(), summary.to_string())
}

/// Which document the server's tip is: one of the plan's, the tip before the run, or neither
/// (the closing helper's own END / Z, or another).
fn e50_tip_is(tip: Option<[u8; 32]>, preflight_tip: Option<[u8; 32]>, sent: &[E50Sent]) -> String {
    let Some(t) = tip else {
        return "unreadable".into();
    };
    if let Some(s) = sent.iter().rev().find(|s| s.hash == t) {
        return E50_DOCS[s.n as usize - 1].label();
    }
    if preflight_tip == Some(t) {
        return "the server's tip before the run".into();
    }
    "not one of the plan's documents (the closing's END / Z, or another)".into()
}

// ─── E51 pure helpers: an offline session with NO document, between shifts ──────────

/// The documents E51 may send, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum E51Doc {
    Begin,
    /// The question: the END chained from the BEGIN, nothing between them.
    End,
    /// The online SHIFT_OPEN after the END.
    Open,
    // The way out of a session the server still holds: E6's shape, in the same session.
    WayOpen,
    WayZ,
    WayEnd,
}

impl E51Doc {
    fn label(self) -> &'static str {
        match self {
            E51Doc::Begin => "offline BEGIN (no shift open)",
            E51Doc::End => "END of the empty session",
            E51Doc::Open => "online SHIFT_OPEN after the END",
            E51Doc::WayOpen => "way out: offline SHIFT_OPEN",
            E51Doc::WayZ => "way out: offline Z (no sale)",
            E51Doc::WayEnd => "way out: END",
        }
    }
}

/// The BEGIN's `<TS>` is this many minutes before the moment it is built.
const E51_BACK_MIN: i64 = 3;
/// Offline codes E51 must hold before it starts: the BEGIN takes the first; the way out (sent
/// only if the server keeps the session open) takes the other two.
const E51_CODES: usize = 3;
/// The codes of the way out alone: its SHIFT_OPEN and its Z.
const E51_WAY_OUT_CODES: usize = 2;
/// The way out: three documents, each with a `lastChk` after an unclear answer.
const E51_WAY_OUT_RPCS: u32 = 3 * 2;
/// The closing helper's worst case, and one more `statusRro` when it sent a document after its
/// last one.
const E51_FINISH_RPCS: u32 = OFFLINE_CLOSING + 1;
/// E51, worst case: preflight; BEGIN and END (+ a `lastChk` after an unclear answer each);
/// `statusRro`; ≤3 `lastChk`; SHIFT_OPEN (+ `lastChk`); `statusRro` after its refusal; the way
/// out; the closing.  With all accepted the run sends 12.
const E51_CAP: u32 =
    PREFLIGHT_RPCS + 4 + 1 + SETTLE_READS + 2 + 1 + E51_WAY_OUT_RPCS + E51_FINISH_RPCS;
/// BEGIN, END, SHIFT_OPEN; the way out's three; the closing's END and Z.
const E51_DOC_CAP: u32 = 3 + 3 + 2;
/// `live_e51_finish_open_session`: preflight, END (+ `lastChk`), the way out, the closing.
const E51_FINISH_CAP: u32 = PREFLIGHT_RPCS + 2 + E51_WAY_OUT_RPCS + E51_FINISH_RPCS;
const E51_FINISH_DOC_CAP: u32 = 1 + 3 + 2;

/// E51's messages in order (each `sendChkV2` is a "key 1" line).
fn e51_plan(code_request: bool) -> Vec<(&'static str, &'static str, &'static str)> {
    let mut plan = vec![
        (
            "statusRro (preflight: no shift open, online)",
            "key 1 (read)",
            "-",
        ),
        ("lastChk (preflight: the server's tip)", "key 1 (read)", "-"),
    ];
    if code_request {
        plan.push((
            "code request with the shift CLOSED, SIZE = PRRO_LIVE_EXPERIMENT_CODE_COUNT (default 6)",
            "key 1 (code request)",
            "the server's tip",
        ));
        plan.push((
            "lastChk (the request is the tip now); then a pause, so the BEGIN is dated after it",
            "key 1 (read)",
            "-",
        ));
    }
    plan.extend([
        (
            "offline BEGIN, DI = the server's last + 1, <TS> = now - 3 min, code 1",
            "key 1",
            "the server's tip",
        ),
        (
            "END, DI = the BEGIN's + 1, <TS> = now, bare <MAC> (no code) - only if the BEGIN is held",
            "key 1",
            "H(BEGIN)",
        ),
        ("statusRro (after the END)", "key 1 (read)", "-"),
        (
            "lastChk (after the END: the tip; <=3 reads until it agrees)",
            "key 1 (read)",
            "-",
        ),
        (
            "online SHIFT_OPEN, DI 0, <TS> = now - whatever the END's answer",
            "key 1",
            "the server's tip",
        ),
        (
            "statusRro - only if that SHIFT_OPEN was not accepted",
            "key 1 (read)",
            "-",
        ),
        (
            "way out, offline SHIFT_OPEN, DI 0, now, code 2 - only if the server still holds the session",
            "key 1",
            "the server's tip",
        ),
        (
            "way out, offline Z, DI 1, now, code 3, NO = the Z number, no sale - only then",
            "key 1",
            "H(way out's SHIFT_OPEN)",
        ),
        (
            "way out, END, DI 2, now, bare <MAC> - only then",
            "key 1",
            "H(way out's Z)",
        ),
        ("closing: statusRro", "key 1 (read)", "-"),
        (
            "closing: lastChk + END - only if the server reports OFFLINE",
            "key 1",
            "the server's tip",
        ),
        (
            "closing: <=3 lastChk + online Z, NO = the Z number, no sale - only if a shift is open",
            "key 1",
            "the server's tip",
        ),
        (
            "closing: statusRro and lastChk (final)",
            "key 1 (read)",
            "-",
        ),
    ]);
    plan
}

/// The BEGIN's instant for a run at `r`, under the harness's rule for a backdated document
/// ([`backdate_checked`]): later than the server's last document and at least 60 s ago.  A
/// refusal names the earliest moment E51 can run.
fn e51_begin_checked(
    r: chrono::DateTime<chrono::Utc>,
    server_last_ts: Option<&str>,
) -> Result<chrono::DateTime<chrono::Utc>, String> {
    let back = chrono::Duration::minutes(E51_BACK_MIN);
    let ts = kyiv_ts(r - back).0;
    backdate_checked(Some(&ts), server_last_ts, r).map_err(|e| {
        let earliest = server_last_ts
            .and_then(parse_kyiv_ts)
            .map(|t| kyiv_ts(t + back + chrono::Duration::seconds(1)).0)
            .unwrap_or_else(|| "-".into());
        format!(
            "the BEGIN's <TS> = now - {E51_BACK_MIN} min = {ts} (Kyiv) must be later than the \
             server's last document's {}; E51 can run from {earliest} (Kyiv) on [{e}]",
            server_last_ts.unwrap_or("- (unreadable)")
        )
    })
}

/// One document E51 sent, and what became of it.
#[derive(Debug, Clone)]
struct E51Sent {
    doc: E51Doc,
    hash: [u8; 32],
    code: Option<String>,
    sent: Sent,
    /// Whether the server holds it: by the answer, or — after an unclear one — by its tip.
    held: Option<bool>,
    /// [`answer_summary`] of the answer.
    answer: String,
}

/// A document's outcome for the result line: `accepted`, `refused:<code>`, `unclear(…)`,
/// `not_sent`.
fn e51_outcome(doc: E51Doc, sent: &[E51Sent]) -> String {
    let Some(s) = sent.iter().find(|s| s.doc == doc) else {
        return "not_sent".into();
    };
    match (s.sent, s.held) {
        (Sent::Accepted, _) => "accepted".into(),
        (Sent::Refused, _) => format!("refused:{}", e50_code_text(&s.answer).0),
        (Sent::Unknown, Some(true)) => "unclear(held)".into(),
        (Sent::Unknown, Some(false)) => "unclear(not_held)".into(),
        (Sent::Unknown, None) => "unclear(held_unknown)".into(),
    }
}

/// `statusRro` for the result line.
fn e51_state_text(open_shift: bool, online: bool) -> String {
    format!(
        "{},{}",
        if online {
            "online"
        } else {
            "OFFLINE(session_open)"
        },
        if open_shift {
            "shift_OPEN"
        } else {
            "shift_closed"
        }
    )
}

/// The codes no document the server holds (or may hold) carries.
fn e51_unused_codes(codes: &[String], sent: &[E51Sent]) -> Vec<String> {
    codes
        .iter()
        .filter(|c| {
            !sent
                .iter()
                .any(|s| s.code.as_ref() == Some(*c) && s.held != Some(false))
        })
        .cloned()
        .collect()
}

/// What is left open and the command that finishes it by hand; `None` = clean (no shift open,
/// online).  `state` = the last `statusRro` — (shift open, online) — or `None` when unknown.
fn e51_by_hand(
    state: Option<(bool, bool)>,
    z_no: u32,
    unused: &[String],
) -> Option<(String, String)> {
    let close_shift = format!(
        "{ENV_GATE}=1 {ENV_EXPERIMENT}=live_close_leftover_shift {ENV_Z_NO}={z_no} \
         {ENV_Z_SUM_KOP}=0 {ENV_Z_SELL_COUNT}=0"
    );
    let codes = match unused.get(..E51_WAY_OUT_CODES) {
        Some(c) => format!(" {ENV_OFFLINE_CODES}={}", c.join(",")),
        None => format!(
            " (sends only an END; add {ENV_OFFLINE_CODES}=<{E51_WAY_OUT_CODES} unused codes> for \
             the offline shift + Z + END after a refusal)"
        ),
    };
    let end_session = format!(
        "{ENV_GATE}=1 {ENV_EXPERIMENT}=live_e51_finish_open_session {ENV_Z_NO}={z_no}{codes}"
    );
    let same = "with the same register, taxpayer, key and log variables as this run";
    match state {
        Some((false, true)) => None,
        Some((true, online)) => Some((
            if online {
                "the SHIFT is OPEN (no sale in it), the register online".into()
            } else {
                "the SHIFT is OPEN (no sale in it) and an offline SESSION is OPEN".into()
            },
            format!("{close_shift} (it sends an END first if the server reports OFFLINE), {same}"),
        )),
        Some((false, false)) => Some((
            "an offline SESSION is OPEN, no shift open".into(),
            format!("{end_session}, {same}"),
        )),
        None => Some((
            "UNKNOWN: statusRro did not answer after the last document".into(),
            format!(
                "run both, {same}; each reads the state first and refuses, sending nothing, \
                 when it is not its case: [session open, no shift] {end_session} | [shift open] \
                 {close_shift}"
            ),
        )),
    }
}

// ─── Live runtime ───────────────────────────────────────────────────────────

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Which key signs: key 1 (`PRRO_LIVE_DPS_JKS_PATH`, always the shift opener and the
/// read-RPC signer) or key 2 (`PRRO_LIVE_EXPERIMENT_KEY2_PATH`, E9 only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signer {
    Key1,
    Key2,
}

/// A signed document ready to send, with everything the log records about it.
struct Built {
    kind: &'static str,
    /// Subject key id of the key that signed (public; never key material).
    signer_ski: String,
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

/// The answer to one `sendChkV2`, and the hash a refusal's `store` names.
fn answer_of(result: Result<CheckAck, DpsError>) -> (Answer, Option<[u8; 32]>) {
    match result {
        Ok(ack) => (Answer::Ok(ack), None),
        Err(e) => {
            let store = regex_extract_store_hash(&e.to_string());
            match e {
                DpsError::Server { code, message } => (Answer::Refused { code, message }, store),
                other => (Answer::Other(format!("{other:?}")), store),
            }
        }
    }
}

/// What a SEND line records about the document sent (never its bytes).
fn send_fields(label: &str, b: &Built) -> Vec<(&'static str, String)> {
    vec![
        ("event", "SEND".into()),
        ("label", label.into()),
        ("type", b.kind.into()),
        ("signer_ski", b.signer_ski.clone()),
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
    ]
}

/// What a SEND line records about the answer (never its byte fields).
fn answer_fields(
    answer: &Answer,
    store: Option<[u8; 32]>,
    diag: String,
) -> Vec<(&'static str, String)> {
    let mut fields: Vec<(&'static str, String)> = Vec::new();
    match answer {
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
    fields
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
    /// Length of the returned document's signed bytes: 0 = the register has no document.
    data_sign_len: usize,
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
    /// The key `sign` uses now (key 1 unless an experiment switches).
    signer: Signer,
    session2: Option<SigningSession>,
    ski1: String,
    ski2: Option<String>,
    /// Who signs the closing Z, and who signs a second Z after a clear refusal.
    z_first: Signer,
    z_fallback: Option<Signer>,
    /// 1.00 UAH sales already in an open shift at preflight (E3b; from E3a's log).
    prior_sales: u32,
    /// `<TS>` of our shift open, for E3a's last line.
    shift_open_ts: Option<String>,
    /// At preflight: the server's last document's `<TS>` and the online flag.
    server_last_ts: Option<String>,
    server_online: Option<bool>,
    /// At preflight: the id `lastChk` returned (E28 compares it after its send).
    server_last_id: Option<String>,
    /// At most this many `sendChkV2` in the run (`None` = only the RPC cap; E28 sets it).
    doc_cap: Option<u32>,
    docs_sent: u32,
    /// The fields of the last LEFT line (E28 repeats them on its final line).
    last_left: String,
    /// The answer to the last document sent by `send_doc`, verbatim (code and text).
    last_answer: String,
    /// E41/E42 only: a test-only channel for the RPCs the gateway's client does not have
    /// (`delLastChk`, `delLastChkId`) — same address, same TLS setup.
    raw_channel: Option<tonic::transport::Channel>,
    /// E45: a code request's log line carries the count and a few samples, never the list.
    codes_sample_only: bool,
    /// The last `statusRro` answered: (shift open, online, documents sent before it) — E50's
    /// and E51's final lines.  Set by [`Run::status`]; nothing reads it to decide what is sent.
    last_status: Option<(bool, bool, u32)>,
    /// The last `lastChk` answered: id, tip, the fields read — E50's final line.  Set by
    /// [`Run::last`]; only E51 decides by it (its BEGIN must be later than that document).
    last_read: Option<(String, Option<[u8; 32]>, DocSummary)>,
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
        let ski1 = key_id(session.cert_der()).unwrap_or_else(|e| refuse(e));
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
            signer: Signer::Key1,
            session2: None,
            ski1,
            ski2: None,
            z_first: Signer::Key1,
            z_fallback: None,
            prior_sales: 0,
            shift_open_ts: None,
            server_last_ts: None,
            server_online: None,
            server_last_id: None,
            doc_cap: None,
            docs_sent: 0,
            last_left: String::new(),
            last_answer: String::new(),
            raw_channel: None,
            codes_sample_only: false,
            last_status: None,
            last_read: None,
        })
    }

    /// E9: open the second key.  Panics — before any message — if it cannot be opened,
    /// has no certificate, or is the same key (same subject key id) as key 1.
    fn load_key2(&mut self) {
        let name = self.name;
        let refuse = |why: String| -> ! { panic!("{name} REFUSED before any message: {why}") };
        let (Some(path), Some(pass)) = (env(ENV_KEY2_PATH), env(ENV_KEY2_PASS)) else {
            refuse(format!("{ENV_KEY2_PATH} and {ENV_KEY2_PASS} are required"))
        };
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|e| refuse(format!("cannot read key 2: {}", e.kind())));
        let opened = key_file::open(Path::new(&path), &bytes, &pass)
            .unwrap_or_else(|e| refuse(format!("cannot open key 2: {e}")));
        if let CertificateSource::Missing { expected } = &opened.certificate {
            refuse(format!(
                "key 2 has no certificate and none is at {}",
                expected.display()
            ));
        }
        let session = SigningSession::from_extracted("live-experiment-2".to_string(), opened.key)
            .unwrap_or_else(|e| refuse(format!("key 2 signing session: {e:?}")));
        let ski2 = key_id(session.cert_der()).unwrap_or_else(|e| refuse(e));
        if same_key_id(&ski2, &self.ski1) {
            refuse(format!(
                "key 2 has the same subject key id as key 1 ({ski2}); E9 needs two cashiers"
            ));
        }
        self.session2 = Some(session);
        self.ski2 = Some(ski2);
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
            Ok(s) => {
                self.last_status = Some((s.open_shift, s.online, self.docs_sent));
                let is_key2 = self
                    .ski2
                    .as_deref()
                    .map(|k2| same_key_id(&s.last_signer, k2).to_string())
                    .unwrap_or_default();
                self.note(&[
                    ("event", "STATUS".into()),
                    ("label", label.into()),
                    ("open_shift", s.open_shift.to_string()),
                    ("online", s.online.to_string()),
                    ("last_signer", s.last_signer.clone()),
                    (
                        "last_signer_is_key1",
                        same_key_id(&s.last_signer, &self.ski1).to_string(),
                    ),
                    ("last_signer_is_key2", is_key2),
                ])
            }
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
                self.last_read = Some((ack.id.clone(), tip, s.clone()));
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
                    data_sign_len: ack.data_sign.len(),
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
        let (session, signer_ski) = match self.signer {
            Signer::Key1 => (&self.session, self.ski1.clone()),
            Signer::Key2 => match (&self.session2, &self.ski2) {
                (Some(s), Some(ski)) => (s, ski.clone()),
                _ => return Err("key 2 is not loaded".into()),
            },
        };
        let signed = self
            .provider
            .sign_cms_detached(SignCmsRequest {
                session,
                canonical_xml: &xml,
                profile: CmsProfile::Dstu4145WithGost34311Pb,
            })
            .await
            .map_err(|e| format!("sign {kind}: {e:?}"))?;
        Ok(Built {
            kind,
            signer_ski,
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
        if doc_cap_reached(self.doc_cap, self.docs_sent) {
            let why = format!(
                "document cap {} reached; NOT sending {}",
                self.doc_cap.unwrap_or_default(),
                b.kind
            );
            self.note(&[("event", "CAP_REACHED".into()), ("detail", why.clone())]);
            return Err(why);
        }
        self.take_rpc(b.kind)?;
        self.docs_sent += 1;
        let (result, observation) = self.channel()?.send_chk_observed(b.envelope.clone()).await;
        let diag = format!("{:?}", observation.diagnostics());
        let (answer, store) = answer_of(result);
        let mut fields = send_fields(label, b);
        fields.extend(answer_fields(&answer, store, diag));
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
        self.server_last_id = Some(last.id.clone());
        self.server_last_di = summary.as_ref().and_then(|s| s.di);
        self.server_last_ts = summary.as_ref().and_then(|s| s.ts.clone());
        self.server_online = Some(status.online);
        if expect_open_shift {
            self.shift_open_sent = true;
            self.may_need_end = true;
            // Numbering continues from the server's last document in the open shift.
            self.last_accepted_di = self.server_last_di;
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
        self.shift_open_ts = Some(ts);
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

    /// Behind `PRRO_LIVE_EXPERIMENT_ALLOW_CODE_REQUEST=1` only: ONE T=112 request for
    /// `size` codes (production `t112::build_t112_request`), then `lastChk` — the request
    /// moves the chain, so the tip and the last DI are re-read from the server, never
    /// assumed.  Fails (nothing further sent by the caller) on fewer than `min_needed`.
    async fn request_codes(&mut self, size: u32, min_needed: usize) -> Result<Vec<String>, String> {
        use prro::transports::dps::t112::{build_t112_request, kyiv_comp_date_now};
        // Inside a shift (E18): the next number after our last accepted document;
        // before a shift: the server's last DI + 1.
        let di = self
            .last_accepted_di
            .or(self.server_last_di)
            .map(|d| d + 1)
            .ok_or("server's last DI unknown; no code request sent")?;
        let prev = self.expected_tip;
        let prev_hex = prev.map(|p| hex_lower(&p)).unwrap_or_default();
        let req = build_t112_request(
            &self.fiscal_number,
            &self.tn,
            di,
            size,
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
            ("label", format!("code request (SIZE {size})")),
            ("signer_ski", b.signer_ski.clone()),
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
                fields.push((
                    "codes",
                    if self.codes_sample_only {
                        code_sample(&resp.codes)
                    } else {
                        resp.codes.join(",")
                    },
                ));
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
        let last = self.last("after the code request").await?;
        let (Some(tip), Some(last_di)) = (last.tip, last.summary.as_ref().and_then(|s| s.di))
        else {
            return Err("tip unreadable after the code request; nothing further sent".into());
        };
        self.note(&[
            ("event", "TIP_AFTER_CODE_REQUEST".into()),
            ("tip_is_request", (tip == b.unsigned_sha).to_string()),
            ("server_last_di", last_di.to_string()),
        ]);
        self.expected_tip = Some(tip);
        self.server_last_di = Some(last_di);
        if self.last_accepted_di.is_some() {
            // Inside a shift the next document numbers on from what the server holds.
            self.last_accepted_di = Some(last_di);
        }
        if codes.len() < min_needed {
            return Err(format!(
                "the code request returned {} code(s), {min_needed} needed; nothing further sent",
                codes.len()
            ));
        }
        Ok(codes)
    }

    /// Build and sign one document of `kind` at instant `at` (its `<TS>` and the
    /// envelope `date_time`, as production `stage_send` does for every document, the
    /// drain included).  `code = Some` makes it an OFFLINE document exactly as
    /// production signs one: `<MAC ID='code'>` in the signed bytes and `id_offline =
    /// code` on the wire.  Local only.
    async fn build_doc(
        &self,
        kind: DocKind,
        di: u32,
        at: chrono::DateTime<chrono::Utc>,
        prev: Option<[u8; 32]>,
        code: Option<String>,
    ) -> Result<Built, String> {
        let (ts, dt) = kyiv_ts(at);
        let xml = doc_xml(
            &kind,
            &self.fiscal_number,
            &self.tn,
            &ts,
            prev.as_ref(),
            di,
            code.as_deref(),
        )?;
        let (label, wire_local_number, check_type) = wire_shape(&kind, di);
        self.sign(
            label,
            xml,
            di,
            wire_local_number,
            prev,
            check_type,
            code.clone(),
            code,
            dt,
        )
        .await
    }

    /// Send a document of an offline session (or its END); an accepted one moves our
    /// chain bookkeeping.  Returns whether it was accepted.
    async fn send_session_doc(&mut self, label: &str, b: &Built) -> Result<bool, String> {
        Ok(self.send_doc(label, b).await? == Sent::Accepted)
    }

    /// Send any built document: an accepted one moves the chain and the numbering, a
    /// sale is booked for the Z, a BEGIN or an unclear answer allows the closing END.
    async fn send_doc(&mut self, label: &str, b: &Built) -> Result<Sent, String> {
        if b.kind == "OFFLINE_BEGIN" {
            // From here the server may be in an offline session: allow the closing END
            // (sent only if the server then reports the register offline).
            self.may_need_end = true;
        }
        let out = self.send(label, b).await?;
        if b.kind == "SALE" {
            self.record_sale(b, &out);
        }
        self.last_answer = answer_summary(&out.answer);
        match out.answer {
            Answer::Ok(_) => {
                self.expected_tip = Some(b.unsigned_sha);
                self.last_accepted_di = Some(b.di);
                Ok(Sent::Accepted)
            }
            Answer::Refused { .. } => Ok(Sent::Refused),
            Answer::Other(_) => {
                // Outcome unknown: the closing step may need an END.
                self.may_need_end = true;
                Ok(Sent::Unknown)
            }
        }
    }

    /// The next document of `kind`: next local number, now, chained from our tip.
    async fn next_doc(&self, kind: DocKind, code: Option<String>) -> Result<Built, String> {
        self.build_doc(
            kind,
            self.next_di(),
            chrono::Utc::now(),
            self.expected_tip,
            code,
        )
        .await
    }

    /// Shift open + one online sale (both must be accepted).
    async fn open_with_online_sale(&mut self) -> Result<(), String> {
        self.open_shift().await?;
        let sale = self.next_doc(DocKind::Sale, None).await?;
        expect(
            self.send_doc("online sale", &sale).await?,
            "the online sale",
        )
    }

    /// The codes: given, or requested now (one request).
    async fn codes_for(&mut self, source: CodesSource, min: usize) -> Result<Vec<String>, String> {
        match source {
            CodesSource::Given(c) => Ok(c),
            CodesSource::Request(n) => self.request_codes(n, min).await,
        }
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
                // An answer without an id (possible for an offline document) still
                // registers this sale once.
                let key = if ack.id.is_empty() {
                    "accepted-without-id".to_string()
                } else {
                    ack.id.clone()
                };
                self.sales[idx].ids.insert(key);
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
        let mut sum = SALE_SUM_KOP * i64::from(self.prior_sales);
        let mut count = self.prior_sales;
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
        // Nothing was sent that can leave a shift or an offline session open.
        if !self.shift_open_sent && !self.may_need_end {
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
        if !status.online {
            if !self.may_need_end {
                let last = self.last("final").await.ok();
                self.left(
                    Some(status.open_shift),
                    last.as_ref(),
                    "server reports OFFLINE unexpectedly; nothing sent",
                );
                return false;
            }
            if let Err(e) = self.send_end().await {
                let last = self.last("final").await.ok();
                self.left(
                    Some(status.open_shift),
                    last.as_ref(),
                    &format!("END not sent/accepted: offline session LEFT OPEN: {e}"),
                );
                return false;
            }
        }
        if !status.open_shift {
            if status.online {
                let last = self.last("final").await.ok();
                self.left(Some(false), last.as_ref(), "no open shift; no Z sent");
                return true;
            }
            // The END above was accepted; confirm the register is back online.
            let after = self.status("final").await.ok();
            let last = self.last("final").await.ok();
            let clean = matches!(after, Some(ref s) if !s.open_shift && s.online);
            self.left(
                after.as_ref().map(|s| s.open_shift),
                last.as_ref(),
                &format!(
                    "no open shift; END sent; online_after={:?}",
                    after.map(|s| s.online)
                ),
            );
            return clean;
        }
        // Z by `z_first`; a second Z by `z_fallback` only after a clear refusal.
        let mut signers = vec![self.z_first];
        if let Some(f) = self.z_fallback.filter(|f| *f != self.z_first) {
            signers.push(f);
        }
        let mut z_answer = String::new();
        for (i, signer) in signers.into_iter().enumerate() {
            let last = if i == 0 {
                self.settled_last().await
            } else {
                self.last("close: before the second Z").await
            };
            let last = match last {
                Ok(l) => l,
                Err(e) => {
                    self.left(Some(true), None, &format!("lastChk failed at closing: {e}"));
                    return false;
                }
            };
            match self.send_z(&last, signer).await {
                Ok(a @ Answer::Refused { .. }) => {
                    z_answer.push_str(&format!("[{:?}: {}] ", signer, answer_summary(&a)));
                }
                Ok(a) => {
                    z_answer.push_str(&format!("[{:?}: {}]", signer, answer_summary(&a)));
                    break;
                }
                Err(e) => {
                    z_answer.push_str(&format!("[{signer:?}: {e}]"));
                    break;
                }
            }
        }
        let open_after = self.status("final").await.ok().map(|s| s.open_shift);
        let last = self.last("final").await.ok();
        self.left(open_after, last.as_ref(), &format!("z_answer={z_answer}"));
        open_after == Some(false)
    }

    /// Read the tip until it equals the one our accepted answers imply (≤ SETTLE_READS).
    async fn settled_last(&mut self) -> Result<LastDoc, String> {
        let mut reads = 0;
        loop {
            reads += 1;
            let l = self.last(&format!("close: settle read {reads}")).await;
            let agrees = matches!(&l, Ok(d) if d.tip.is_some() && d.tip == self.expected_tip);
            if agrees || reads >= SETTLE_READS || l.is_err() {
                return l;
            }
            tokio::time::sleep(Duration::from_secs(SETTLE_PAUSE_SECS)).await;
        }
    }

    /// One Z, signed by `signer`, chained from the tip in `last`; DI = its DI + 1.
    async fn send_z(&mut self, last: &LastDoc, signer: Signer) -> Result<Answer, String> {
        let (Some(tip), Some(di)) = (last.tip, last.summary.as_ref().and_then(|s| s.di)) else {
            return Err("server tip unreadable; no Z sent".into());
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
        self.note(&[
            ("event", "Z_TOTALS".into()),
            ("z_number", self.z_number.to_string()),
            ("sum_kop", sum.to_string()),
            ("sell_count", count.to_string()),
            ("signer", format!("{signer:?}")),
        ]);
        let xml = z_xml(
            &self.fiscal_number,
            &self.tn,
            &ts,
            Some(&tip),
            z_di,
            self.z_number,
            sum,
            count,
        )?;
        let previous_signer = self.signer;
        self.signer = signer;
        let built = self
            .sign(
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
            .await;
        self.signer = previous_signer;
        let out = self.send("close: Z report", &built?).await?;
        self.note(&[
            ("event", "Z_ATTEMPT".into()),
            ("signer", format!("{signer:?}")),
            (
                "signer_is_shift_opener",
                (signer == Signer::Key1).to_string(),
            ),
            ("answer", answer_summary(&out.answer)),
        ]);
        Ok(out.answer)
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
        let fields: Vec<(&str, String)> = vec![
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
        ];
        self.last_left = fields[1..]
            .iter()
            .map(|(k, v)| kv(k, v))
            .collect::<Vec<_>>()
            .join(" ");
        self.note(&fields);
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

impl Run {
    /// E3a's end: NO Z — the shift is left open on purpose for E3b.  Reads the state
    /// (`statusRro` + `lastChk`) and writes the line E3b needs.
    async fn leave_open_and_finish(
        mut self,
        body: Result<Result<Vec<String>, String>, Box<dyn std::any::Any + Send>>,
        phase_b: &str,
    ) {
        let (codes, outcome) = match &body {
            Ok(Ok(c)) => (c.join(","), "completed".to_string()),
            Ok(Err(e)) => (String::new(), format!("stopped: {e}")),
            Err(_) => (String::new(), "panicked".to_string()),
        };
        self.note(&[("event", "BODY".into()), ("outcome", outcome.clone())]);
        let status = self.status("final").await.ok();
        let last = self.last("final").await.ok();
        let (_, shift_sales) = self.z_totals(None);
        let s = last
            .as_ref()
            .and_then(|l| l.summary.clone())
            .unwrap_or_default();
        self.note(&[
            ("event", "LEFT".into()),
            (
                "shift",
                match status.as_ref().map(|s| s.open_shift) {
                    Some(true) => format!("OPEN (on purpose, for {phase_b})"),
                    Some(false) => "CLOSED".into(),
                    None => "UNKNOWN".into(),
                },
            ),
            (
                "online",
                status
                    .as_ref()
                    .map(|s| s.online.to_string())
                    .unwrap_or_default(),
            ),
            (
                "shift_open_ts",
                self.shift_open_ts.clone().unwrap_or_default(),
            ),
            ("codes", codes),
            (
                "server_tip",
                last.as_ref()
                    .and_then(|l| l.tip)
                    .map(|t| hex_lower(&t))
                    .unwrap_or_default(),
            ),
            ("server_last_ts", s.ts.clone().unwrap_or_default()),
            (
                "server_last_di",
                s.di.map(|d| d.to_string()).unwrap_or_default(),
            ),
            ("z_number", self.z_number.to_string()),
            ("shift_sales", shift_sales.to_string()),
            ("messages_used", format!("{}/{}", self.rpcs, self.cap)),
            (
                "next",
                format!(
                    "{phase_b} with {ENV_OFFLINE_CODES}=<codes> {ENV_Z_NO}={} \
                     {ENV_SHIFT_SALES}={shift_sales} {ENV_BACKDATE_TS}=<after server_last_ts, \
                     at least 60 s ago>",
                    self.z_number
                ),
            ),
        ]);
        assert!(
            matches!(body, Ok(Ok(_))),
            "{}: {outcome} — see the LEFT line; close with live_close_leftover_shift if needed",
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
        CodeSource::Request => run
            .request_codes(1, 1)
            .await?
            .into_iter()
            .next()
            .ok_or("no code")?,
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

// ─── E9 — a sale signed by another registered cashier ───────────────────────

/// **E9 — may another registered cashier sign inside a shift key 1 opened?**
///
/// Key 1 = `PRRO_LIVE_DPS_JKS_PATH`/`_PASS` (opens the shift; signs the reads), key 2 =
/// `PRRO_LIVE_EXPERIMENT_KEY2_PATH`/`_PASS` (required; refused before any message if it
/// cannot be opened, has no certificate, or has key 1's subject key id).  Every SEND line
/// carries `signer_ski`.
///
/// Messages, in order (cap 16):
/// 1. `statusRro`, `lastChk` (preflight).
/// 2. SHIFT_OPEN signed by key 1 (DI 0).
/// 3. SALE S1 signed by **key 2** (DI 1, `<MAC>` = H(shift open)).
/// 4. `lastChk`.
/// 5. Only if S1 was accepted: SALE S2 signed by key 1 (DI 2, `<MAC>` = H(S1)).
/// 6. `statusRro` (`last_signer` logged and matched against both keys).
/// 7. Closing: `statusRro`, ≤3 `lastChk`, Z signed by **key 2** if S1 was accepted (else
///    key 1); if that Z is clearly refused: `lastChk` + a second Z signed by key 1;
///    `statusRro`, `lastChk`.  `Z_ATTEMPT` lines say who signed and the answer.
///
/// Confirms "another registered senior may sign inside the shift": S1 accepted.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e9_sale_signed_by_another_cashier() {
    let Some(mut run) = Run::arm("live_e9_sale_signed_by_another_cashier") else {
        return;
    };
    run.load_key2();
    run.connect(E9_CAP).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e9_body(&mut run)).catch_unwind().await;
    run.close_and_finish(body).await;
}

async fn e9_body(run: &mut Run) -> Result<(), String> {
    run.note(&[
        ("event", "E9_KEYS".into()),
        ("key1_ski", run.ski1.clone()),
        ("key2_ski", run.ski2.clone().unwrap_or_default()),
    ]);
    run.open_shift().await?;
    let prev = run.expected_tip;
    run.signer = Signer::Key2;
    let s1 = run.build_sale(prev).await;
    run.signer = Signer::Key1;
    let s1 = s1?;
    let out1 = run.send("E9 sale S1 signed by key 2", &s1).await?;
    run.record_sale(&s1, &out1);
    let s1_ok = matches!(out1.answer, Answer::Ok(_));
    if s1_ok {
        run.z_first = Signer::Key2;
        run.z_fallback = Some(Signer::Key1);
    }
    run.note(&[
        ("event", "E9_S1".into()),
        ("signed_by", "key 2 (not the shift opener)".into()),
        ("answer", answer_summary(&out1.answer)),
    ]);
    let _ = run.last("E9 after S1").await;
    if s1_ok {
        let prev = run.expected_tip;
        let s2 = run.build_sale(prev).await?;
        let out2 = run.send("E9 sale S2 signed by key 1", &s2).await?;
        run.record_sale(&s2, &out2);
        run.note(&[
            ("event", "E9_S2".into()),
            (
                "chain_continues_across_signers",
                matches!(out2.answer, Answer::Ok(_)).to_string(),
            ),
            ("answer", answer_summary(&out2.answer)),
        ]);
    }
    if let Ok(s) = run.status("E9 last signer").await {
        let ski2 = run.ski2.clone().unwrap_or_default();
        run.note(&[
            ("event", "E9_LAST_SIGNER".into()),
            ("last_signer", s.last_signer.clone()),
            (
                "is_key1",
                same_key_id(&s.last_signer, &run.ski1).to_string(),
            ),
            ("is_key2", same_key_id(&s.last_signer, &ski2).to_string()),
        ]);
    }
    Ok(())
}

// ─── E9b — a Z signed by another senior cashier ─────────────────────────────

/// **E9b — may a senior cashier close (Z) a shift another cashier opened?**
///
/// Keys exactly as E9: key 1 = `PRRO_LIVE_DPS_JKS_PATH`/`_PASS` (opens the shift, signs
/// the sale and every read), key 2 = `PRRO_LIVE_EXPERIMENT_KEY2_PATH`/`_PASS` (required;
/// refused before any message if it cannot be opened, has no certificate, or has key 1's
/// subject key id).
///
/// Messages, in order (cap 13):
/// 1. `statusRro`, `lastChk` (preflight: shift closed, online).
/// 2. SHIFT_OPEN signed by key 1 (DI 0).
/// 3. SALE signed by key 1 (DI 1, 1.00 UAH) — the Z has a turnover.
/// 4. Closing: `statusRro`; ≤3 `lastChk`; **Z signed by key 2** (DI 2, 1 sale); only after
///    a clear refusal: `lastChk` + a second Z signed by key 1; `statusRro` (its line logs
///    `last_signer` and whether it is key 1 or key 2); `lastChk`.  Each Z has a
///    `Z_ATTEMPT` line with the signer and the full answer (code and message).
///
/// Confirms "a senior cashier can close a shift opened by another cashier": the Z by
/// key 2 is accepted.  Leaves: closed (by key 2, or by key 1 after a refusal).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e9b_z_signed_by_another_senior() {
    let Some(mut run) = Run::arm("live_e9b_z_signed_by_another_senior") else {
        return;
    };
    run.load_key2();
    run.connect(E9B_CAP).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e9b_body(&mut run)).catch_unwind().await;
    run.close_and_finish(body).await;
}

async fn e9b_body(run: &mut Run) -> Result<(), String> {
    run.note(&[
        ("event", "E9B_KEYS".into()),
        ("key1_ski", run.ski1.clone()),
        ("key2_ski", run.ski2.clone().unwrap_or_default()),
    ]);
    run.open_shift().await?;
    // From here the closing Z is signed by key 2 first, by key 1 only after a refusal.
    run.z_first = Signer::Key2;
    run.z_fallback = Some(Signer::Key1);
    let prev = run.expected_tip;
    let sale = run.build_sale(prev).await?;
    let out = run.send("E9b sale signed by key 1", &sale).await?;
    run.record_sale(&sale, &out);
    if !matches!(out.answer, Answer::Ok(_)) {
        return Err(format!(
            "the sale was not accepted ({}); the closing still tries the Z by key 2",
            answer_summary(&out.answer)
        ));
    }
    Ok(())
}

// ─── E3 — documents signed long after their own time (two phases) ───────────

/// **E3a — get codes, open a shift, one online sale, and LEAVE THE SHIFT OPEN.**
///
/// Codes: `PRRO_LIVE_EXPERIMENT_OFFLINE_CODES` (≥3, comma-separated) — then nothing is
/// requested; or `PRRO_LIVE_EXPERIMENT_ALLOW_CODE_REQUEST=1` — one request for
/// `PRRO_LIVE_EXPERIMENT_CODE_COUNT` codes (default 6, max 10).  Neither → refuses.
///
/// Messages, in order (cap 6, or 8 with the code request):
/// 1. `statusRro`, `lastChk` (preflight: shift closed, online).
/// 2. Only with the request: T=112 (`SIZE` = count; DI = server's last DI + 1, `<MAC>` =
///    server tip) — the codes are logged — then `lastChk` (the tip moves to the request).
/// 3. SHIFT_OPEN (DI 0, `<MAC>` = the server's tip).
/// 4. SALE (DI 1, 1.00 UAH).
/// 5. `statusRro`, `lastChk`.  NO Z.
///
/// Leaves: the shift OPEN on purpose.  The LEFT line gives `shift_open_ts`, `codes`,
/// `server_tip`, `server_last_ts`, `z_number`, `shift_sales` — the inputs of E3b.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e3a_open_and_leave_open() {
    let Some(mut run) = Run::arm("live_e3a_open_and_leave_open") else {
        return;
    };
    let source = codes_source_checked(
        env(ENV_OFFLINE_CODES).as_deref(),
        env(ENV_ALLOW_CODE_REQUEST).as_deref(),
        env(ENV_CODE_COUNT).as_deref(),
        3,
    )
    .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    let cap = match source {
        CodesSource::Given(_) => E3A_CAP,
        CodesSource::Request(_) => E3A_CAP + CODE_REQUEST_RPCS,
    };
    run.connect(cap).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e3a_body(&mut run, source))
        .catch_unwind()
        .await;
    run.leave_open_and_finish(body, "E3b").await;
}

async fn e3a_body(run: &mut Run, source: CodesSource) -> Result<Vec<String>, String> {
    let codes = match source {
        CodesSource::Given(c) => c,
        CodesSource::Request(n) => run.request_codes(n, 3).await?,
    };
    run.note(&[("event", "E3A_CODES".into()), ("codes", codes.join(","))]);
    run.open_shift().await?;
    let prev = run.expected_tip;
    let sale = run.build_sale(prev).await?;
    let out = run.send("E3a online sale", &sale).await?;
    run.record_sale(&sale, &out);
    if !matches!(out.answer, Answer::Ok(_)) {
        return Err(format!(
            "the sale was not accepted: {}",
            answer_summary(&out.answer)
        ));
    }
    Ok(codes)
}

/// **E3b — an offline session whose documents are signed NOW but dated in the past.**
///
/// Needs: an OPEN shift (E3a's), `PRRO_LIVE_EXPERIMENT_OFFLINE_CODES` (≥3 unused),
/// `PRRO_LIVE_EXPERIMENT_SHIFT_SALES` and `PRRO_LIVE_EXPERIMENT_Z_NO` (from E3a's LEFT
/// line), `PRRO_LIVE_EXPERIMENT_BACKDATE_TS` = Kyiv `YYYYMMDDHHMMSS` later than the
/// server's last document's `<TS>` and at least 60 s in the past.  Refuses before any
/// document otherwise (also if the server reports the register offline).
///
/// All four documents are built and signed NOW, chained from the server's tip, numbered
/// on from the server's last DI (k):
/// 1. `statusRro`, `lastChk` (preflight).
/// 2. BEGIN (DI k+1, `<TS>` = backdate, `<MAC ID='code1'>` = server tip, `id_offline` = code1).
/// 3. Offline SALE 1 (DI k+2, `<TS>` = backdate + 30 s, `<MAC ID='code2'>` = H(BEGIN)).
/// 4. Offline SALE 2 (DI k+3, `<TS>` = backdate + 60 s, `<MAC ID='code3'>` = H(sale 1)).
/// 5. END (DI k+4, `<TS>` = now, bare `<MAC>` = H(sale 2), no `id_offline` — production's
///    drain END is online-shaped and carries no code).
///
/// Every envelope's `date_time` is the document's OWN `<TS>` (production
/// `stage_send::build_send_envelope` does exactly this for drained documents; no switch
/// needed).  A document not accepted stops the sends.  Then the closing (cap 15 in all):
/// `statusRro`; [if offline: `lastChk` + END from the server's tip]; ≤3 `lastChk`; Z
/// (shift sales + accepted offline sales); `statusRro`, `lastChk`.
///
/// Confirms: all four accepted.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e3b_backdated_offline_session() {
    let Some(mut run) = Run::arm("live_e3b_backdated_offline_session") else {
        return;
    };
    let codes = codes_checked(env(ENV_OFFLINE_CODES).as_deref(), 3)
        .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    run.prior_sales = shift_sales_checked(env(ENV_SHIFT_SALES).as_deref())
        .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    run.connect(E3B_CAP).await;
    run.preflight(true, false).await;
    let checked = if run.server_online != Some(true) {
        Err("the server reports the register OFFLINE".to_string())
    } else {
        backdate_checked(
            env(ENV_BACKDATE_TS).as_deref(),
            run.server_last_ts.as_deref(),
            chrono::Utc::now(),
        )
    };
    let backdate = match checked {
        Ok(at) => at,
        Err(why) => {
            run.note(&[("event", "REFUSED".into()), ("detail", why.clone())]);
            panic!("REFUSED (nothing fiscal sent; the shift stays as it was): {why}");
        }
    };
    let body = AssertUnwindSafe(e3b_body(&mut run, codes, backdate))
        .catch_unwind()
        .await;
    run.close_and_finish(body).await;
}

async fn e3b_body(
    run: &mut Run,
    codes: Vec<String>,
    backdate: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    let now = chrono::Utc::now();
    let k = run.next_di();
    let tip = run.expected_tip;
    let sec = chrono::Duration::seconds;
    let begin = run
        .build_doc(DocKind::Begin, k, backdate, tip, Some(codes[0].clone()))
        .await?;
    let s1 = run
        .build_doc(
            DocKind::Sale,
            k + 1,
            backdate + sec(30),
            Some(begin.unsigned_sha),
            Some(codes[1].clone()),
        )
        .await?;
    let s2 = run
        .build_doc(
            DocKind::Sale,
            k + 2,
            backdate + sec(60),
            Some(s1.unsigned_sha),
            Some(codes[2].clone()),
        )
        .await?;
    let end = run
        .build_doc(DocKind::End, k + 3, now, Some(s2.unsigned_sha), None)
        .await?;
    run.note(&[
        ("event", "E3B_SIGNED".into()),
        ("signed_at_kyiv", kyiv_ts(now).0),
        ("backdate", kyiv_ts(backdate).0),
        (
            "signed_seconds_after_backdate",
            (now - backdate).num_seconds().to_string(),
        ),
    ]);
    for (label, doc) in [
        ("E3b BEGIN (backdated)", &begin),
        ("E3b offline sale 1 (backdate + 30 s)", &s1),
        ("E3b offline sale 2 (backdate + 60 s)", &s2),
        ("E3b END (now)", &end),
    ] {
        if !run.send_session_doc(label, doc).await? {
            return Err(format!(
                "{label} not accepted; the remaining documents are NOT sent"
            ));
        }
    }
    Ok(())
}

// ─── E4 — sending interrupted and resumed ───────────────────────────────────

/// **E4 — a drain interrupted for minutes, resumed with a document created after the
/// first send.**
///
/// Codes: ≥3 in `PRRO_LIVE_EXPERIMENT_OFFLINE_CODES`, or the code request (as E3a).
/// `PRRO_LIVE_EXPERIMENT_E4_WAIT_S` = the pause (default 600, max 900).
///
/// Messages, in order (cap 18, or 20 with the code request):
/// 1. `statusRro`, `lastChk` (preflight); [T=112 + `lastChk`].
/// 2. SHIFT_OPEN (DI 0); online SALE (DI 1).
/// 3. BEGIN (DI 2, TS now, `<MAC ID='code1'>` = H(sale)), offline SALE 1 (DI 3, TS now,
///    code2) — both sent at once.
/// 4. Pause `E4_WAIT_S` seconds; nothing is sent.  Then `lastChk`.
/// 5. Offline SALE 2 CREATED NOW (DI 4, TS now — later than the first send, code3),
///    then END (DI 5, TS now, bare `<MAC>`, no code).
/// 6. Closing (Z = 3 sales).
///
/// A document not accepted stops the sends; the closing sends an END first if the server
/// reports the register offline.  Confirms: all accepted, in order.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e4_interrupted_drain() {
    let Some(mut run) = Run::arm("live_e4_interrupted_drain") else {
        return;
    };
    let source = codes_source_checked(
        env(ENV_OFFLINE_CODES).as_deref(),
        env(ENV_ALLOW_CODE_REQUEST).as_deref(),
        env(ENV_CODE_COUNT).as_deref(),
        3,
    )
    .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    let wait_s = e4_wait_checked(env(ENV_E4_WAIT_S).as_deref())
        .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    let cap = match source {
        CodesSource::Given(_) => E4_CAP,
        CodesSource::Request(_) => E4_CAP + CODE_REQUEST_RPCS,
    };
    run.connect(cap).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e4_body(&mut run, source, wait_s))
        .catch_unwind()
        .await;
    run.close_and_finish(body).await;
}

async fn e4_body(run: &mut Run, source: CodesSource, wait_s: u64) -> Result<(), String> {
    let codes = match source {
        CodesSource::Given(c) => c,
        CodesSource::Request(n) => run.request_codes(n, 3).await?,
    };
    run.open_shift().await?;
    let prev = run.expected_tip;
    let sale = run.build_sale(prev).await?;
    let out = run.send("E4 online sale", &sale).await?;
    run.record_sale(&sale, &out);
    if !matches!(out.answer, Answer::Ok(_)) {
        return Err(format!(
            "the online sale was not accepted: {}",
            answer_summary(&out.answer)
        ));
    }
    let now = chrono::Utc::now;
    let begin = run
        .build_doc(
            DocKind::Begin,
            run.next_di(),
            now(),
            run.expected_tip,
            Some(codes[0].clone()),
        )
        .await?;
    if !run.send_session_doc("E4 BEGIN", &begin).await? {
        return Err("BEGIN not accepted; nothing further sent".into());
    }
    let s1 = run
        .build_doc(
            DocKind::Sale,
            run.next_di(),
            now(),
            run.expected_tip,
            Some(codes[1].clone()),
        )
        .await?;
    if !run.send_session_doc("E4 offline sale 1", &s1).await? {
        return Err("offline sale 1 not accepted; nothing further sent".into());
    }
    run.note(&[
        ("event", "E4_WAIT_START".into()),
        ("seconds", wait_s.to_string()),
    ]);
    tokio::time::sleep(Duration::from_secs(wait_s)).await;
    run.note(&[("event", "E4_WAIT_END".into())]);
    let _ = run.last("E4 after the pause").await;
    let s2 = run
        .build_doc(
            DocKind::Sale,
            run.next_di(),
            now(),
            run.expected_tip,
            Some(codes[2].clone()),
        )
        .await?;
    if !run
        .send_session_doc("E4 offline sale 2 (created after the pause)", &s2)
        .await?
    {
        return Err("offline sale 2 not accepted; END not sent here".into());
    }
    let end = run
        .build_doc(DocKind::End, run.next_di(), now(), run.expected_tip, None)
        .await?;
    if !run.send_session_doc("E4 END", &end).await? {
        return Err("END not accepted".into());
    }
    Ok(())
}

// ─── E6 — a shift opened offline ────────────────────────────────────────────

/// **E6 — a whole shift inside an offline session: BEGIN, offline SHIFT_OPEN, offline
/// sale, offline Z, END.**
///
/// Codes: ≥4 in `PRRO_LIVE_EXPERIMENT_OFFLINE_CODES`, or the code request (as E3a).
/// Numbering (`PRRO_LIVE_EXPERIMENT_E6_NUMBERING`): `protocol` (default) — the shift open
/// is 0 (`251051_(1).md` :101, :34) and checks after it count from 1 (:348); `production`
/// — the gateway's one counter per register (the shift open consumes a number, sends 0).
/// With the server's last DI = k: protocol → BEGIN k+1, SHIFT_OPEN 0, SALE 1, Z 2, END 3;
/// production → k+1, 0, k+3, k+4, k+5.
///
/// Messages, in order (cap 16, or 18 with the code request):
/// 1. `statusRro`, `lastChk` (preflight: shift closed); [T=112 + `lastChk`].
/// 2. BEGIN (`<MAC ID='code1'>` = server tip, `id_offline` = code1, ServiceChk).
/// 3. SHIFT_OPEN as an OFFLINE document (`<C T="108">`, DI 0, wire `local_number` 0,
///    `<MAC ID='code2'>` = H(BEGIN), `id_offline` = code2, ServiceChk).
/// 4. Offline SALE (`<MAC ID='code3'>`, Chk).
/// 5. Offline Z (`<Z NO>` = next Z number, 1 sale, `<MAC ID='code4'>`, ZReport).
/// 6. END (bare `<MAC>` = H(Z), no code, ServiceChk).  All TS = now (each at its build).
/// 7. Closing: `statusRro`; if offline: `lastChk` + END; if a shift is still open: ≤3
///    `lastChk` + an ONLINE Z; `statusRro`, `lastChk`.
///
/// Confirms: all five accepted and the register ends closed and online.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e6_offline_shift_open() {
    let Some(mut run) = Run::arm("live_e6_offline_shift_open") else {
        return;
    };
    let source = codes_source_checked(
        env(ENV_OFFLINE_CODES).as_deref(),
        env(ENV_ALLOW_CODE_REQUEST).as_deref(),
        env(ENV_CODE_COUNT).as_deref(),
        4,
    )
    .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    let production = e6_numbering_checked(env(ENV_E6_NUMBERING).as_deref())
        .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    let cap = match source {
        CodesSource::Given(_) => E6_CAP,
        CodesSource::Request(_) => E6_CAP + CODE_REQUEST_RPCS,
    };
    run.connect(cap).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e6_body(&mut run, source, production))
        .catch_unwind()
        .await;
    run.close_and_finish(body).await;
}

async fn e6_body(run: &mut Run, source: CodesSource, production: bool) -> Result<(), String> {
    let codes = match source {
        CodesSource::Given(c) => c,
        CodesSource::Request(n) => run.request_codes(n, 4).await?,
    };
    let k = run.server_last_di.ok_or("server's last DI unknown")?;
    let [d_begin, d_open, d_sale, d_z, d_end] = e6_numbering(k, production);
    run.note(&[
        ("event", "E6_NUMBERING".into()),
        (
            "scheme",
            if production { "production" } else { "protocol" }.into(),
        ),
        ("dis", format!("{d_begin},{d_open},{d_sale},{d_z},{d_end}")),
    ]);
    let now = chrono::Utc::now;
    let begin = run
        .build_doc(
            DocKind::Begin,
            d_begin,
            now(),
            run.expected_tip,
            Some(codes[0].clone()),
        )
        .await?;
    if !run.send_session_doc("E6 BEGIN", &begin).await? {
        return Err("BEGIN not accepted; nothing further sent".into());
    }
    let open = run
        .build_doc(
            DocKind::ShiftOpen,
            d_open,
            now(),
            run.expected_tip,
            Some(codes[1].clone()),
        )
        .await?;
    run.shift_open_sent = true;
    if !run.send_session_doc("E6 offline SHIFT_OPEN", &open).await? {
        return Err("offline SHIFT_OPEN not accepted; nothing further sent".into());
    }
    let sale = run
        .build_doc(
            DocKind::Sale,
            d_sale,
            now(),
            run.expected_tip,
            Some(codes[2].clone()),
        )
        .await?;
    if !run.send_session_doc("E6 offline sale", &sale).await? {
        return Err("offline sale not accepted; nothing further sent".into());
    }
    let (sum_kop, sell_count) = run.z_totals(None);
    let z = DocKind::Z {
        z_no: run.z_number,
        sum_kop,
        sell_count,
    };
    let z = run
        .build_doc(z, d_z, now(), run.expected_tip, Some(codes[3].clone()))
        .await?;
    if !run.send_session_doc("E6 offline Z", &z).await? {
        return Err("offline Z not accepted; the closing step handles END and the Z".into());
    }
    let end = run
        .build_doc(DocKind::End, d_end, now(), run.expected_tip, None)
        .await?;
    if !run.send_session_doc("E6 END", &end).await? {
        return Err("END not accepted".into());
    }
    Ok(())
}

fn e6_numbering_checked(v: Option<&str>) -> Result<bool, String> {
    match v {
        None | Some("protocol") => Ok(false),
        Some("production") => Ok(true),
        Some(other) => Err(format!(
            "{ENV_E6_NUMBERING}={other:?} must be `protocol` or `production`"
        )),
    }
}

// ─── E19 — an offline session interrupted for hours (two phases) ────────────

/// **E19a — open a shift and an offline session, then STOP with both open.**
///
/// Codes: ≥4 (`PRRO_LIVE_EXPERIMENT_OFFLINE_CODES`, or the code request).
///
/// Messages, in order (cap 8, or 10 with the code request):
/// 1. `statusRro`, `lastChk` (preflight: shift closed, online); [T=112 + `lastChk`].
/// 2. SHIFT_OPEN (DI 0); online SALE (DI 1).
/// 3. BEGIN (DI 2, `<MAC ID='code1'>`), offline sale O1 (DI 3, `<MAC ID='code2'>`), TS now.
/// 4. `statusRro`, `lastChk`.  No END, no Z.
///
/// Leaves: shift OPEN and register OFFLINE on purpose.  The LEFT line gives the codes
/// left, the tip, the last DI, O1's `<TS>` (`server_last_ts`), the Z number and
/// `shift_sales` (2) — everything E19b needs.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e19a_open_session_and_leave() {
    let Some(mut run) = Run::arm("live_e19a_open_session_and_leave") else {
        return;
    };
    let source = codes_source_env(4);
    run.connect(E19A_CAP + req_extra(&source)).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e19a_body(&mut run, source))
        .catch_unwind()
        .await;
    run.leave_open_and_finish(body, "E19b").await;
}

async fn e19a_body(run: &mut Run, source: CodesSource) -> Result<Vec<String>, String> {
    let codes = run.codes_for(source, 4).await?;
    run.open_with_online_sale().await?;
    let begin = run.next_doc(DocKind::Begin, Some(codes[0].clone())).await?;
    expect(run.send_doc("E19a BEGIN", &begin).await?, "BEGIN")?;
    let o1 = run.next_doc(DocKind::Sale, Some(codes[1].clone())).await?;
    expect(run.send_doc("E19a offline sale O1", &o1).await?, "O1")?;
    Ok(codes[2..].to_vec())
}

/// **E19b — finish E19a's offline session hours later, one document signed late.**
///
/// Needs: the server reporting a shift OPEN and the register OFFLINE (refuses otherwise),
/// `PRRO_LIVE_EXPERIMENT_OFFLINE_CODES` (≥2, E19a's codes left), `PRRO_LIVE_EXPERIMENT_
/// SHIFT_SALES` and `PRRO_LIVE_EXPERIMENT_Z_NO` (E19a's LEFT line), `PRRO_LIVE_EXPERIMENT_
/// BACKDATE_TS` later than O1's `<TS>` (the server's last document) and ≥60 s ago.
///
/// Messages, in order (cap 14), numbered on from the server's last DI (k):
/// 1. `statusRro`, `lastChk` (preflight).
/// 2. Offline sale O2 (DI k+1, `<TS>` = backdate, `<MAC ID='code1'>` = server tip) — BUILT
///    AND SIGNED NOW.  A refusal is logged and the run continues.
/// 3. Offline sale O3 (next DI, TS now, `<MAC ID='code2'>`, chained from the last
///    accepted document).
/// 4. END (bare `<MAC>`, TS now).
/// 5. Closing: `statusRro`; [END from the server's tip if still offline]; ≤3 `lastChk`;
///    Z counting E19a's sales + accepted O2/O3; `statusRro`, `lastChk`.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e19b_finish_session_hours_later() {
    let Some(mut run) = Run::arm("live_e19b_finish_session_hours_later") else {
        return;
    };
    let codes = codes_checked(env(ENV_OFFLINE_CODES).as_deref(), 2)
        .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    run.prior_sales = shift_sales_checked(env(ENV_SHIFT_SALES).as_deref())
        .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    run.connect(E19B_CAP).await;
    run.preflight(true, false).await;
    let checked = if run.server_online != Some(false) {
        Err("the server does not report the register OFFLINE (E19a's session)".to_string())
    } else {
        backdate_checked(
            env(ENV_BACKDATE_TS).as_deref(),
            run.server_last_ts.as_deref(),
            chrono::Utc::now(),
        )
    };
    let backdate = match checked {
        Ok(at) => at,
        Err(why) => {
            run.note(&[("event", "REFUSED".into()), ("detail", why.clone())]);
            panic!("REFUSED (nothing fiscal sent; the register stays as it was): {why}");
        }
    };
    let body = AssertUnwindSafe(e19b_body(&mut run, codes, backdate))
        .catch_unwind()
        .await;
    run.close_and_finish(body).await;
}

async fn e19b_body(
    run: &mut Run,
    codes: Vec<String>,
    backdate: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    let now = chrono::Utc::now();
    let o2 = run
        .build_doc(
            DocKind::Sale,
            run.next_di(),
            backdate,
            run.expected_tip,
            Some(codes[0].clone()),
        )
        .await?;
    run.note(&[
        ("event", "E19B_O2_SIGNED".into()),
        ("o2_ts", kyiv_ts(backdate).0),
        ("signed_at", kyiv_ts(now).0),
        (
            "signed_seconds_after_ts",
            (now - backdate).num_seconds().to_string(),
        ),
    ]);
    let o2_sent = run
        .send_doc("E19b offline sale O2 (late-signed)", &o2)
        .await?;
    if o2_sent == Sent::Unknown {
        return Err("O2: no clear answer; nothing further sent".into());
    }
    let o3 = run.next_doc(DocKind::Sale, Some(codes[1].clone())).await?;
    expect(run.send_doc("E19b offline sale O3 (now)", &o3).await?, "O3")?;
    let end = run.next_doc(DocKind::End, None).await?;
    expect(run.send_doc("E19b END", &end).await?, "END")
}

// ─── E10 — an accepted offline document sent again ──────────────────────────

/// **E10 — is an accepted offline document accepted a second time (identical bytes)?**
///
/// Codes: ≥2.  Messages, in order (cap 18, or 20 with the code request):
/// 1. `statusRro`, `lastChk`; [T=112 + `lastChk`].
/// 2. SHIFT_OPEN (DI 0), online SALE (DI 1).
/// 3. BEGIN (DI 2, code1), offline sale O1 (DI 3, code2) — must be accepted.
/// 4. **The identical O1 envelope again** (same `envelope_sha256`): full answer + `store`.
/// 5. `lastChk`.
/// 6. END (DI 4, bare `<MAC>` = H(O1)).
/// 7. Closing (Z = 2 sales, or 3 if the server gave the duplicate a new id).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e10_resend_accepted_offline_document() {
    let Some(mut run) = Run::arm("live_e10_resend_accepted_offline_document") else {
        return;
    };
    let source = codes_source_env(2);
    run.connect(E10_CAP + req_extra(&source)).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e10_body(&mut run, source))
        .catch_unwind()
        .await;
    run.close_and_finish(body).await;
}

async fn e10_body(run: &mut Run, source: CodesSource) -> Result<(), String> {
    let codes = run.codes_for(source, 2).await?;
    run.open_with_online_sale().await?;
    let begin = run.next_doc(DocKind::Begin, Some(codes[0].clone())).await?;
    expect(run.send_doc("E10 BEGIN", &begin).await?, "BEGIN")?;
    let o1 = run.next_doc(DocKind::Sale, Some(codes[1].clone())).await?;
    let first = run.send("E10 offline sale O1", &o1).await?;
    run.record_sale(&o1, &first);
    let Answer::Ok(first_ack) = &first.answer else {
        return Err("O1 not accepted; it is NOT sent again".into());
    };
    let first_id = first_ack.id.clone();
    run.expected_tip = Some(o1.unsigned_sha);
    run.last_accepted_di = Some(o1.di);
    let again = run.send("E10 the identical O1 envelope again", &o1).await?;
    run.record_sale(&o1, &again);
    run.note(&[
        ("event", "E10_VERDICT".into()),
        ("second_send", answer_summary(&again.answer)),
        (
            "same_id",
            matches!(&again.answer, Answer::Ok(a) if a.id == first_id).to_string(),
        ),
        (
            "store_names_O1",
            again
                .store
                .map(|s| (s == o1.unsigned_sha).to_string())
                .unwrap_or_default(),
        ),
    ]);
    let _ = run.last("E10 after the second send").await;
    let end = run.next_doc(DocKind::End, None).await?;
    expect(run.send_doc("E10 END", &end).await?, "END")
}

// ─── E12 — a session continued without its END ──────────────────────────────

/// **E12 — what the server does with a document that does not belong inside an open
/// offline session.**  `PRRO_LIVE_EXPERIMENT_E12_VARIANT` (required):
/// `online_sale` | `second_begin` | `z_without_end`.  Codes: ≥2 (≥3 for `second_begin`).
///
/// Messages, in order (cap 17, or 19 with the code request):
/// 1. `statusRro`, `lastChk`; [T=112 + `lastChk`].
/// 2. SHIFT_OPEN (DI 0), online SALE (DI 1), BEGIN (DI 2, code1), offline sale O1 (DI 3,
///    code2) — all must be accepted.
/// 3. The variant's document (DI 4, TS now, chained from H(O1)): `online_sale` — a SALE
///    with a bare `<MAC>` and no `id_offline`; `second_begin` — a BEGIN with code3;
///    `z_without_end` — an ONLINE Z (bare `<MAC>`, 2 sales).  Answer logged in full.
/// 4. Always: END (next DI, bare `<MAC>` = the last accepted document).
/// 5. Closing (an online Z if a shift is still open).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e12_session_without_end() {
    let Some(mut run) = Run::arm("live_e12_session_without_end") else {
        return;
    };
    let variant = variant_env(ENV_E12_VARIANT, E12_VARIANTS);
    let source = codes_source_env(e12_codes(variant));
    run.connect(E12_CAP + req_extra(&source)).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e12_body(&mut run, source, variant))
        .catch_unwind()
        .await;
    run.close_and_finish(body).await;
}

async fn e12_body(run: &mut Run, source: CodesSource, variant: &str) -> Result<(), String> {
    let codes = run.codes_for(source, e12_codes(variant)).await?;
    run.open_with_online_sale().await?;
    let begin = run.next_doc(DocKind::Begin, Some(codes[0].clone())).await?;
    expect(run.send_doc("E12 BEGIN", &begin).await?, "BEGIN")?;
    let o1 = run.next_doc(DocKind::Sale, Some(codes[1].clone())).await?;
    expect(run.send_doc("E12 offline sale O1", &o1).await?, "O1")?;
    let probe = match variant {
        "online_sale" => run.next_doc(DocKind::Sale, None).await?,
        "second_begin" => run.next_doc(DocKind::Begin, Some(codes[2].clone())).await?,
        _ => {
            let (sum_kop, sell_count) = run.z_totals(None);
            let z = DocKind::Z {
                z_no: run.z_number,
                sum_kop,
                sell_count,
            };
            run.next_doc(z, None).await?
        }
    };
    let sent = run
        .send_doc(&format!("E12 {variant} inside the open session"), &probe)
        .await?;
    run.note(&[
        ("event", "E12_VERDICT".into()),
        ("variant", variant.into()),
        ("result", format!("{sent:?}")),
    ]);
    if sent == Sent::Unknown {
        return Err("no clear answer to the variant's document; END left to the closing".into());
    }
    let end = run.next_doc(DocKind::End, None).await?;
    expect(run.send_doc("E12 END", &end).await?, "END")
}

// ─── E13 — offline code rules ───────────────────────────────────────────────

/// **E13 — how the server treats offline codes.**  `PRRO_LIVE_EXPERIMENT_E13_VARIANT`
/// (required):
/// * `same_code_twice` (codes ≥2; cap 16, or 18 with the request): SHIFT_OPEN; BEGIN
///   (code1); offline sale (code2); a second offline sale with **code2 again** (log);
///   END; closing.
/// * `out_of_order` (codes ≥3, c1, c2, c3 in the order given/received; cap 15, or 17):
///   SHIFT_OPEN; BEGIN with **c3** (log; a refusal ends the variant); offline sale with
///   **c1** (log); END; closing.
/// * `old_batch_after_new` (needs `PRRO_LIVE_EXPERIMENT_ALLOW_CODE_REQUEST=1`; cap 20):
///   request batch A (SIZE 2) + `lastChk`, request batch B (SIZE 2) + `lastChk` (both
///   logged, `E13_BATCHES` names them); SHIFT_OPEN; BEGIN with A's first code (log); if
///   clearly refused: BEGIN with B's first code; an offline sale with the same batch's
///   second code; END; closing.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e13_offline_code_rules() {
    let Some(mut run) = Run::arm("live_e13_offline_code_rules") else {
        return;
    };
    let variant = variant_env(ENV_E13_VARIANT, E13_VARIANTS);
    let source = if variant == "old_batch_after_new" {
        if env(ENV_ALLOW_CODE_REQUEST).as_deref() != Some("1") {
            panic!(
                "REFUSED before any message: old_batch_after_new needs {ENV_ALLOW_CODE_REQUEST}=1"
            );
        }
        None
    } else {
        Some(codes_source_env(e13_codes(variant)))
    };
    let extra = source.as_ref().map(req_extra).unwrap_or(0);
    run.connect(e13_cap(variant) + extra).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e13_body(&mut run, source, variant))
        .catch_unwind()
        .await;
    run.close_and_finish(body).await;
}

async fn e13_body(run: &mut Run, source: Option<CodesSource>, variant: &str) -> Result<(), String> {
    let (begin_code, sale_code) = match (variant, source) {
        ("old_batch_after_new", _) => {
            let a = run.request_codes(2, 2).await?;
            let b = run.request_codes(2, 2).await?;
            run.note(&[
                ("event", "E13_BATCHES".into()),
                ("batch_a", a.join(",")),
                ("batch_b", b.join(",")),
            ]);
            run.open_shift().await?;
            let begin_a = run.next_doc(DocKind::Begin, Some(a[0].clone())).await?;
            match run
                .send_doc("E13 BEGIN with batch A's code", &begin_a)
                .await?
            {
                Sent::Accepted => (None, a[1].clone()),
                Sent::Refused => (Some(b[0].clone()), b[1].clone()),
                Sent::Unknown => return Err("BEGIN (batch A): no clear answer".into()),
            }
        }
        (_, Some(source)) => {
            let codes = run.codes_for(source, e13_codes(variant)).await?;
            run.note(&[
                ("event", "E13_CODES".into()),
                ("codes_in_order", codes.join(",")),
            ]);
            run.open_shift().await?;
            if variant == "out_of_order" {
                (Some(codes[2].clone()), codes[0].clone())
            } else {
                (Some(codes[0].clone()), codes[1].clone())
            }
        }
        _ => return Err("internal: no codes source".into()),
    };
    if let Some(code) = begin_code {
        let begin = run.next_doc(DocKind::Begin, Some(code)).await?;
        let sent = run
            .send_doc(&format!("E13 {variant}: BEGIN"), &begin)
            .await?;
        run.note(&[
            ("event", "E13_BEGIN".into()),
            ("result", format!("{sent:?}")),
        ]);
        if sent != Sent::Accepted {
            return if sent == Sent::Refused {
                Ok(())
            } else {
                Err("BEGIN: no clear answer".into())
            };
        }
    }
    let sale = run.next_doc(DocKind::Sale, Some(sale_code.clone())).await?;
    let sent = run
        .send_doc(&format!("E13 {variant}: offline sale"), &sale)
        .await?;
    run.note(&[
        ("event", "E13_SALE".into()),
        ("result", format!("{sent:?}")),
    ]);
    if variant == "same_code_twice" && sent == Sent::Accepted {
        let again = run.next_doc(DocKind::Sale, Some(sale_code)).await?;
        let sent = run
            .send_doc(
                "E13 same_code_twice: a second sale with the SAME code",
                &again,
            )
            .await?;
        run.note(&[
            ("event", "E13_SAME_CODE".into()),
            ("result", format!("{sent:?}")),
        ]);
        if sent == Sent::Unknown {
            return Err("second sale: no clear answer".into());
        }
    } else if sent == Sent::Unknown {
        return Err("offline sale: no clear answer".into());
    }
    let end = run.next_doc(DocKind::End, None).await?;
    expect(run.send_doc("E13 END", &end).await?, "END")
}

// ─── E11 — an offline Z (or BEGIN) signed by another senior ─────────────────

/// **E11 — may another senior sign the OFFLINE Z (default) or the BEGIN (variant)?**
///
/// Key 2 required exactly as in E9.  `PRRO_LIVE_EXPERIMENT_E11_BEGIN_SIGNER` = `key1`
/// (default) or `key2` — the variant changes ONLY the BEGIN's signer.  Codes: ≥4 by
/// default, ≥3 in the `key2` variant.
///
/// Default (cap 19, or 21 with the code request):
/// 1. `statusRro`, `lastChk`; [T=112 + `lastChk`].
/// 2. SHIFT_OPEN (key 1, DI 0); BEGIN (key 1, DI 1, code1); offline sale (key 1, DI 2,
///    code2) — must be accepted.
/// 3. OFFLINE Z signed by **key 2** (DI 3, code3, 1 sale); only after a clear refusal:
///    OFFLINE Z by key 1 (DI 3, code4).
/// 4. END (DI 4, bare `<MAC>`) signed by the key whose Z was accepted; only after a clear
///    refusal: END by the other key.
/// 5. `statusRro` (`last_signer` matched to key 1 / key 2); closing.
///
/// `key2` variant (cap 17, or 19): as above but the BEGIN is signed by **key 2** and
/// everything else by key 1 (one Z, one END).  A refused BEGIN ends the variant; the
/// closing then closes the shift with an online Z by key 1.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e11_offline_z_signed_by_another_senior() {
    let Some(mut run) = Run::arm("live_e11_offline_z_signed_by_another_senior") else {
        return;
    };
    let begin_by_key2 = match env(ENV_E11_BEGIN_SIGNER) {
        None => false,
        Some(_) => variant_env(ENV_E11_BEGIN_SIGNER, E11_BEGIN_SIGNERS) == "key2",
    };
    let min = if begin_by_key2 { 3 } else { 4 };
    let source = codes_source_env(min);
    run.load_key2();
    run.connect(e11_cap(begin_by_key2) + req_extra(&source))
        .await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e11_body(&mut run, source, begin_by_key2))
        .catch_unwind()
        .await;
    run.close_and_finish(body).await;
}

/// Build the next document signed by `signer` (key 1 restored afterwards).
async fn next_doc_signed(
    run: &mut Run,
    signer: Signer,
    kind: DocKind,
    code: Option<String>,
) -> Result<Built, String> {
    run.signer = signer;
    let b = run.next_doc(kind, code).await;
    run.signer = Signer::Key1;
    b
}

async fn e11_body(run: &mut Run, source: CodesSource, begin_by_key2: bool) -> Result<(), String> {
    let min = if begin_by_key2 { 3 } else { 4 };
    let codes = run.codes_for(source, min).await?;
    run.note(&[
        ("event", "E11_KEYS".into()),
        ("key1_ski", run.ski1.clone()),
        ("key2_ski", run.ski2.clone().unwrap_or_default()),
        (
            "begin_signer",
            if begin_by_key2 { "key2" } else { "key1" }.into(),
        ),
    ]);
    run.open_shift().await?;
    let begin_signer = if begin_by_key2 {
        Signer::Key2
    } else {
        Signer::Key1
    };
    let begin = next_doc_signed(run, begin_signer, DocKind::Begin, Some(codes[0].clone())).await?;
    let sent = run
        .send_doc(&format!("E11 BEGIN signed by {begin_signer:?}"), &begin)
        .await?;
    run.note(&[
        ("event", "E11_BEGIN".into()),
        ("result", format!("{sent:?}")),
    ]);
    if sent != Sent::Accepted {
        return if sent == Sent::Refused {
            Ok(())
        } else {
            Err("BEGIN: no clear answer".into())
        };
    }
    let sale = run.next_doc(DocKind::Sale, Some(codes[1].clone())).await?;
    expect(
        run.send_doc("E11 offline sale (key 1)", &sale).await?,
        "the offline sale",
    )?;
    let (sum_kop, sell_count) = run.z_totals(None);
    let z_kind = DocKind::Z {
        z_no: run.z_number,
        sum_kop,
        sell_count,
    };
    // The offline Z: key 2 first (default) or key 1 (variant); key 1 after a refusal.
    let z_plan: Vec<(Signer, String)> = if begin_by_key2 {
        vec![(Signer::Key1, codes[2].clone())]
    } else {
        vec![
            (Signer::Key2, codes[2].clone()),
            (Signer::Key1, codes[3].clone()),
        ]
    };
    let mut z_signer = None;
    for (signer, code) in z_plan {
        let z = next_doc_signed(run, signer, z_kind.clone(), Some(code)).await?;
        let sent = run
            .send_doc(&format!("E11 OFFLINE Z signed by {signer:?}"), &z)
            .await?;
        run.note(&[
            ("event", "Z_ATTEMPT".into()),
            ("offline", "true".into()),
            ("signer", format!("{signer:?}")),
            (
                "signer_is_shift_opener",
                (signer == Signer::Key1).to_string(),
            ),
            ("result", format!("{sent:?}")),
        ]);
        match sent {
            Sent::Accepted => {
                z_signer = Some(signer);
                break;
            }
            Sent::Refused => continue,
            Sent::Unknown => return Err("offline Z: no clear answer".into()),
        }
    }
    let first = z_signer.unwrap_or(Signer::Key1);
    let other = if first == Signer::Key1 {
        Signer::Key2
    } else {
        Signer::Key1
    };
    for signer in [first, other] {
        let end = next_doc_signed(run, signer, DocKind::End, None).await?;
        let sent = run
            .send_doc(&format!("E11 END signed by {signer:?}"), &end)
            .await?;
        run.note(&[
            ("event", "E11_END".into()),
            ("signer", format!("{signer:?}")),
            ("result", format!("{sent:?}")),
        ]);
        if sent != Sent::Refused {
            break;
        }
    }
    let _ = run.status("E11 last signer").await;
    Ok(())
}

// ─── E14 — tolerance for a document's time ──────────────────────────────────

/// **E14 — how far may a document's time be from the server's clock?**
///
/// `PRRO_LIVE_EXPERIMENT_TS_OFFSET_S` (required, -7200..=7200).  Messages (cap 12):
/// 1. `statusRro`, `lastChk`.
/// 2. SHIFT_OPEN (normal time, DI 0).
/// 3. SALE (DI 1) whose `<TS>` AND envelope `date_time` = now + offset — answer in full.
/// 4. A normal SALE (next DI, TS now).
/// 5. Closing (online Z, TS now).
///
/// Note: after an ACCEPTED positive offset, the normal sale and the Z are dated BEFORE
/// it; if the server refuses that, the shift stays open until real time passes the
/// offset (≤ 2 h) — then `live_close_leftover_shift`.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e14_document_time_tolerance() {
    let Some(mut run) = Run::arm("live_e14_document_time_tolerance") else {
        return;
    };
    let offset = ts_offset_checked(env(ENV_TS_OFFSET_S).as_deref())
        .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    run.connect(E14_CAP).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e14_body(&mut run, offset))
        .catch_unwind()
        .await;
    run.close_and_finish(body).await;
}

async fn e14_body(run: &mut Run, offset: i64) -> Result<(), String> {
    run.open_shift().await?;
    let at = chrono::Utc::now() + chrono::Duration::seconds(offset);
    let shifted = run
        .build_doc(DocKind::Sale, run.next_di(), at, run.expected_tip, None)
        .await?;
    let sent = run
        .send_doc(&format!("E14 sale dated now {offset:+} s"), &shifted)
        .await?;
    run.note(&[
        ("event", "E14_VERDICT".into()),
        ("offset_s", offset.to_string()),
        ("ts", kyiv_ts(at).0),
        ("result", format!("{sent:?}")),
    ]);
    if sent == Sent::Unknown {
        return Err("the shifted sale: no clear answer".into());
    }
    let normal = run.next_doc(DocKind::Sale, None).await?;
    expect(
        run.send_doc("E14 normal sale", &normal).await?,
        "the normal sale",
    )
}

// ─── E15 — Z report checks ──────────────────────────────────────────────────

/// **E15 — does the server check a Z's totals / number?**
/// `PRRO_LIVE_EXPERIMENT_E15_VARIANT` (required): `wrong_totals` | `wrong_number`.
///
/// Messages (cap 12):
/// 1. `statusRro`, `lastChk`.
/// 2. SHIFT_OPEN (DI 0), SALE (DI 1, 1.00 UAH).
/// 3. The wrong Z (DI 2, chained from H(sale)): `wrong_totals` — claims 2 sales / 2.00 UAH;
///    `wrong_number` — `<Z NO>` = the expected number + 5.  Answer in full.  If it is
///    ACCEPTED, a `WRONG_Z_ACCEPTED` line is logged and nothing more is sent (the shift is
///    closed by it).
/// 4. Closing: if the shift is still open, the CORRECT Z (1 sale, expected number).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e15_z_report_checks() {
    let Some(mut run) = Run::arm("live_e15_z_report_checks") else {
        return;
    };
    let variant = variant_env(ENV_E15_VARIANT, E15_VARIANTS);
    run.connect(E15_CAP).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e15_body(&mut run, variant))
        .catch_unwind()
        .await;
    run.close_and_finish(body).await;
}

async fn e15_body(run: &mut Run, variant: &str) -> Result<(), String> {
    run.open_shift().await?;
    let sale = run.next_doc(DocKind::Sale, None).await?;
    expect(run.send_doc("E15 sale", &sale).await?, "the sale")?;
    let (sum_kop, sell_count) = run.z_totals(None);
    let wrong = if variant == "wrong_totals" {
        DocKind::Z {
            z_no: run.z_number,
            sum_kop: sum_kop + SALE_SUM_KOP,
            sell_count: sell_count + 1,
        }
    } else {
        DocKind::Z {
            z_no: run.z_number + 5,
            sum_kop,
            sell_count,
        }
    };
    let z = run.next_doc(wrong.clone(), None).await?;
    let sent = run.send_doc(&format!("E15 {variant} Z"), &z).await?;
    run.note(&[
        ("event", "E15_VERDICT".into()),
        ("variant", variant.into()),
        ("wrong_z", format!("{wrong:?}")),
        ("result", format!("{sent:?}")),
    ]);
    if sent == Sent::Accepted {
        run.note(&[
            ("event", "WRONG_Z_ACCEPTED".into()),
            (
                "detail",
                "the server took a wrong Z; the shift is closed by it".into(),
            ),
        ]);
    }
    Ok(())
}

// ─── E16 — local number rules ───────────────────────────────────────────────

/// **E16 — which local numbers does the server accept?**
/// `PRRO_LIVE_EXPERIMENT_E16_VARIANT` (required); all sales online, correctly chained:
/// * `gap`: SHIFT_OPEN 0, sale 1, sale **3**.
/// * `repeat`: SHIFT_OPEN 0, sale 1, sale **1 again** with different content (another item).
/// * `continuous`: production's per-register counter with k = the server's last DI:
///   SHIFT_OPEN (it consumes k+1 but production sends 0 — the builder and
///   `stage_send` force 0), sales **k+2**, **k+3**.
/// * `backwards`: SHIFT_OPEN 0, sale **2**, sale **1**.
///
/// After the first clear refusal the planned sales stop and ONE sale with the correct
/// number (last accepted + 1) is sent.  Messages (cap 13): `statusRro`, `lastChk`;
/// SHIFT_OPEN; ≤2 planned sales; ≤1 corrected sale; closing (online Z).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e16_local_number_rules() {
    let Some(mut run) = Run::arm("live_e16_local_number_rules") else {
        return;
    };
    let variant = variant_env(ENV_E16_VARIANT, E16_VARIANTS);
    run.connect(E16_CAP).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e16_body(&mut run, variant))
        .catch_unwind()
        .await;
    run.close_and_finish(body).await;
}

/// E16's planned sales as (DI, kind); `k` = the server's last DI at preflight.
fn e16_plan(variant: &str, k: u32) -> Vec<(u32, DocKind)> {
    match variant {
        "gap" => vec![(1, DocKind::Sale), (3, DocKind::Sale)],
        "repeat" => vec![(1, DocKind::Sale), (1, DocKind::SaleAlt)],
        "continuous" => vec![(k + 2, DocKind::Sale), (k + 3, DocKind::Sale)],
        _ => vec![(2, DocKind::Sale), (1, DocKind::Sale)],
    }
}

async fn e16_body(run: &mut Run, variant: &str) -> Result<(), String> {
    let k = run.server_last_di.ok_or("server's last DI unknown")?;
    run.open_shift().await?;
    for (di, kind) in e16_plan(variant, k) {
        let b = run
            .build_doc(kind, di, chrono::Utc::now(), run.expected_tip, None)
            .await?;
        let sent = run
            .send_doc(&format!("E16 {variant}: sale numbered {di}"), &b)
            .await?;
        run.note(&[
            ("event", "E16_STEP".into()),
            ("di", di.to_string()),
            ("result", format!("{sent:?}")),
        ]);
        match sent {
            Sent::Accepted => continue,
            Sent::Unknown => return Err("no clear answer; nothing further sent".into()),
            Sent::Refused => {
                let fixed = run.next_doc(DocKind::Sale, None).await?;
                let sent = run
                    .send_doc("E16 the sale again with the correct number", &fixed)
                    .await?;
                run.note(&[
                    ("event", "E16_CORRECTED".into()),
                    ("di", fixed.di.to_string()),
                    ("result", format!("{sent:?}")),
                ]);
                break;
            }
        }
    }
    Ok(())
}

// ─── E17 — documents out of the shift's state ───────────────────────────────

/// **E17 — documents that do not fit the shift's state.**
/// `PRRO_LIVE_EXPERIMENT_E17_VARIANT` (required); messages (cap 11):
/// * `sale_without_shift`: `statusRro`, `lastChk` (shift closed); a SALE (DI 1, chained
///   from the server's tip) — logged; closing (a Z only if the server reports a shift).
/// * `second_open`: SHIFT_OPEN (DI 0); a second SHIFT_OPEN (DI 0, chained from the first)
///   — logged; closing (online Z).
/// * `z_without_shift`: a Z (DI = server's last + 1, the next Z number, 0 sales) with no
///   shift open — logged; closing (a Z only if the server reports a shift).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e17_out_of_state() {
    let Some(mut run) = Run::arm("live_e17_out_of_state") else {
        return;
    };
    let variant = variant_env(ENV_E17_VARIANT, E17_VARIANTS);
    run.connect(E17_CAP).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e17_body(&mut run, variant))
        .catch_unwind()
        .await;
    run.close_and_finish(body).await;
}

async fn e17_body(run: &mut Run, variant: &str) -> Result<(), String> {
    let probe = match variant {
        "sale_without_shift" => {
            run.build_doc(DocKind::Sale, 1, chrono::Utc::now(), run.expected_tip, None)
                .await?
        }
        "second_open" => {
            run.open_shift().await?;
            run.build_doc(
                DocKind::ShiftOpen,
                0,
                chrono::Utc::now(),
                run.expected_tip,
                None,
            )
            .await?
        }
        _ => {
            let k = run.server_last_di.ok_or("server's last DI unknown")?;
            let z = DocKind::Z {
                z_no: run.z_number,
                sum_kop: 0,
                sell_count: 0,
            };
            run.build_doc(z, k + 1, chrono::Utc::now(), run.expected_tip, None)
                .await?
        }
    };
    // The closing reads the shift state whatever happened (a stray accept is closed).
    run.shift_open_sent = true;
    let sent = run.send_doc(&format!("E17 {variant}"), &probe).await?;
    run.note(&[
        ("event", "E17_VERDICT".into()),
        ("variant", variant.into()),
        ("result", format!("{sent:?}")),
    ]);
    Ok(())
}

// ─── E18 — a code request inside an open offline session ────────────────────

/// **E18 — may codes be requested while an offline session is open?**
///
/// Codes: ≥2 (given, or one request BEFORE the shift).  Messages (cap 18, or 20):
/// 1. `statusRro`, `lastChk`; [T=112 + `lastChk`].
/// 2. SHIFT_OPEN (DI 0), online SALE (DI 1), BEGIN (DI 2, code1), offline sale (DI 3,
///    code2).
/// 3. **A code request, SIZE 2, inside the session** (DI 4, bare `<MAC>` = H(sale)) —
///    answer and codes logged; `lastChk` (the tip and DI are re-read from the server).
/// 4. END (next DI, bare `<MAC>` = the server's tip); closing.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e18_code_request_during_offline_session() {
    let Some(mut run) = Run::arm("live_e18_code_request_during_offline_session") else {
        return;
    };
    let source = codes_source_env(2);
    run.connect(E18_CAP + req_extra(&source)).await;
    run.preflight(false, false).await;
    let body = AssertUnwindSafe(e18_body(&mut run, source))
        .catch_unwind()
        .await;
    run.close_and_finish(body).await;
}

async fn e18_body(run: &mut Run, source: CodesSource) -> Result<(), String> {
    let codes = run.codes_for(source, 2).await?;
    run.open_with_online_sale().await?;
    let begin = run.next_doc(DocKind::Begin, Some(codes[0].clone())).await?;
    expect(run.send_doc("E18 BEGIN", &begin).await?, "BEGIN")?;
    let o1 = run.next_doc(DocKind::Sale, Some(codes[1].clone())).await?;
    expect(
        run.send_doc("E18 offline sale", &o1).await?,
        "the offline sale",
    )?;
    match run.request_codes(2, 0).await {
        Ok(new_codes) => run.note(&[
            ("event", "E18_VERDICT".into()),
            ("result", "ACCEPTED inside the session".into()),
            ("codes", new_codes.join(",")),
        ]),
        Err(e) => {
            run.note(&[
                ("event", "E18_VERDICT".into()),
                ("result", "NOT ACCEPTED inside the session".into()),
                ("detail", e),
            ]);
            let _ = run.last("E18 after the code request").await;
        }
    }
    let end = run.next_doc(DocKind::End, None).await?;
    expect(run.send_doc("E18 END", &end).await?, "END")
}

// ─── E26 — identical copies of one receipt sent at the same time ────────────

/// What one concurrently sent copy got back, with monotonic instants.
struct CopyResult {
    copy: usize,
    released: std::time::Instant,
    sent: std::time::Instant,
    answered: std::time::Instant,
    answer: Answer,
    store: Option<[u8; 32]>,
    diag: String,
}

/// One copy: wait at the barrier, wait this copy's offset, send ONCE on its own
/// connection, time the answer.  No retry.
async fn send_copy(
    ch: Arc<GrpcDpsChannel>,
    envelope: CheckEnvelope,
    barrier: Arc<tokio::sync::Barrier>,
    copy: usize,
    delay: Duration,
) -> CopyResult {
    barrier.wait().await;
    let released = std::time::Instant::now();
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let sent = std::time::Instant::now();
    let (result, observation) = ch.send_chk_observed(envelope).await;
    let answered = std::time::Instant::now();
    let diag = format!("{:?}", observation.diagnostics());
    let (answer, store) = answer_of(result);
    CopyResult {
        copy,
        released,
        sent,
        answered,
        answer,
        store,
        diag,
    }
}

fn ms_since(t0: std::time::Instant, t: std::time::Instant) -> String {
    format!(
        "{:.1}",
        t.saturating_duration_since(t0).as_secs_f64() * 1000.0
    )
}

/// **E26 — does the server ever issue two fiscal numbers for two (or more) byte-identical
/// copies of one receipt sent at the same time?**
///
/// Round plan: `PRRO_LIVE_EXPERIMENT_ROUNDS` (default `2,2,2,2,2,2+20,2+100,4`: rounds 1–5
/// two copies together, 6–7 the second copy 20 / 100 ms after the first, 8 four copies
/// together; `N+MS` = copy i waits i × MS ms after the barrier).  Pause 2 s between rounds.
///
/// Calls, in order (cap = 10 + Σ(2·copies + 1) = 54 for the default plan):
/// 1. `statusRro`, `lastChk` on the main connection (preflight: shift closed, online, tip
///    readable).
/// 2. SHIFT_OPEN (DI 0) on the main connection.
/// 3. Per round: ONE sale (1.00 UAH, next DI, chained from the current tip) built and
///    signed once; its envelope cloned per copy and the copies' envelope hashes checked
///    equal; per copy a NEW connection to the test server, warmed with one `statusRro`;
///    then every copy's single `sendChkV2` released together by a barrier (each on its own
///    connection, in parallel tasks); then `lastChk` on the main connection.  The round's
///    connections are dropped.  An id in any answer or `lastChk` showing the document →
///    accepted, the next round chains from it; no id and the tip still the predecessor →
///    the next round chains from the unchanged tip; anything else (or a copy without a
///    clear answer) → no more rounds.
/// 4. Closing on the main connection: `statusRro`, ≤3 `lastChk`, Z counting each accepted
///    document ONCE, `statusRro`, `lastChk`.
///
/// At most: 1 + Σcopies + 1 `sendChkV2` calls (20 by default: shift open, 18 copies of 8
/// distinct sales, Z); at most 1 + max copies connections at a time (5 by default).
/// Log: a SEND line per copy (round, copy, offset, send/answer ms since the barrier),
/// `TWO_NUMBERS` the moment a round has two different ids, an `E26_ROUND` table line per
/// round after the closing, and one `VERDICT` line.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e26_two_identical_copies_at_once() {
    let Some(mut run) = Run::arm("live_e26_two_identical_copies_at_once") else {
        return;
    };
    let plan = rounds_checked(env(ENV_ROUNDS).as_deref())
        .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    run.connect(e26_cap(&plan)).await;
    run.preflight(false, false).await;
    run.note(&[
        ("event", "E26_PLAN".into()),
        (
            "rounds",
            plan.iter()
                .map(|r| format!("{}+{}", r.copies, r.offset_ms))
                .collect::<Vec<_>>()
                .join(","),
        ),
    ]);
    let mut recs: Vec<RoundRec> = Vec::new();
    let mut stop: Option<String> = None;
    let body = AssertUnwindSafe(e26_body(&mut run, &plan, &mut recs, &mut stop))
        .catch_unwind()
        .await;
    let body_outcome = match &body {
        Ok(Ok(())) => "completed".to_string(),
        Ok(Err(e)) => format!("stopped: {e}"),
        Err(_) => "panicked".to_string(),
    };
    run.note(&[("event", "BODY".into()), ("outcome", body_outcome.clone())]);
    let closed = run.close().await;
    if !closed {
        let (sum, count) = run.z_totals(None);
        run.note(&[
            ("event", "LEFT_HINT".into()),
            (
                "detail",
                format!(
                    "close with live_close_leftover_shift: {ENV_Z_NO}={} {ENV_Z_SUM_KOP}={sum} \
                     {ENV_Z_SELL_COUNT}={count}",
                    run.z_number
                ),
            ),
        ]);
    }
    for r in &recs {
        run.note(&[
            ("event", "E26_ROUND".into()),
            ("round", r.round.to_string()),
            ("copies", r.copies.to_string()),
            ("offset_ms", r.offset_ms.to_string()),
            ("ids", r.ids.join(",")),
            (
                "lastchk_ours",
                r.lastchk_ours.map(|b| b.to_string()).unwrap_or_default(),
            ),
            ("clean", r.clean.to_string()),
            ("answers", r.cells.join(" ")),
        ]);
    }
    let stop_reason = stop.or(match &body {
        Ok(Ok(())) => None,
        _ => Some(body_outcome.clone()),
    });
    let verdict = e26_verdict(&recs, plan.len(), stop_reason.as_deref());
    run.note(&[("event", "VERDICT".into()), ("verdict", verdict.clone())]);
    assert!(
        closed,
        "E26: the shift may be LEFT OPEN — see the LEFT and LEFT_HINT lines; verdict: {verdict}"
    );
    assert!(
        matches!(body, Ok(Ok(()))),
        "E26: body {body_outcome}; verdict: {verdict}"
    );
}

async fn e26_body(
    run: &mut Run,
    plan: &[RoundPlan],
    recs: &mut Vec<RoundRec>,
    stop: &mut Option<String>,
) -> Result<(), String> {
    run.open_shift().await?;
    for (n, rp) in plan.iter().enumerate() {
        let round = n + 1;
        if round > 1 {
            tokio::time::sleep(Duration::from_secs(E26_PAUSE_SECS)).await;
        }
        let need = 2 * rp.copies as u32 + 1;
        if run.cap.saturating_sub(run.rpcs) < need + CLOSING_RPCS {
            *stop = Some(format!("round {round}: not enough of the message cap left"));
            break;
        }
        // ONE signed document; every copy is a clone of the same envelope.
        let sale = run.next_doc(DocKind::Sale, None).await?;
        let envelopes: Vec<CheckEnvelope> = (0..rp.copies).map(|_| sale.envelope.clone()).collect();
        let hashes: Vec<[u8; 32]> = envelopes.iter().map(|e| e.wire_hash()).collect();
        if !all_same_hash(&hashes) {
            *stop = Some(format!("round {round}: the copies are not byte-identical"));
            break;
        }
        run.note(&[
            ("event", "E26_ROUND_START".into()),
            ("round", round.to_string()),
            ("copies", rp.copies.to_string()),
            ("offset_ms", rp.offset_ms.to_string()),
            ("di", sale.di.to_string()),
            ("prev", sale.prev.map(|p| hex_lower(&p)).unwrap_or_default()),
            ("unsigned_sha256", hex_lower(&sale.unsigned_sha)),
            ("envelope_sha256_all_copies", hex_lower(&hashes[0])),
        ]);
        // One NEW connection per copy, each warmed with one harmless read.
        let mut channels: Vec<Arc<GrpcDpsChannel>> = Vec::new();
        for i in 0..rp.copies {
            let ch =
                match GrpcDpsChannel::connect(run.endpoint, Duration::from_secs(CALL_TIMEOUT_SECS))
                    .await
                {
                    Ok(ch) => ch,
                    Err(e) => {
                        *stop = Some(format!("round {round}: connection {i} failed: {e:?}"));
                        break;
                    }
                };
            run.take_rpc("statusRro (warm-up)")?;
            let sign = run.fn_sign()?;
            match ch.status_rro(&sign).await {
                Ok(s) => run.note(&[
                    ("event", "E26_WARM".into()),
                    ("round", round.to_string()),
                    ("connection", i.to_string()),
                    ("open_shift", s.open_shift.to_string()),
                ]),
                Err(e) => {
                    *stop = Some(format!("round {round}: warm-up {i} failed: {e:?}"));
                    break;
                }
            }
            channels.push(Arc::new(ch));
        }
        if stop.is_some() {
            break;
        }
        for _ in 0..rp.copies {
            run.take_rpc("SALE copy")?;
        }
        let barrier = Arc::new(tokio::sync::Barrier::new(rp.copies));
        let handles: Vec<_> = channels
            .iter()
            .zip(envelopes)
            .enumerate()
            .map(|(i, (ch, env))| {
                tokio::spawn(send_copy(
                    ch.clone(),
                    env,
                    barrier.clone(),
                    i,
                    Duration::from_millis(copy_delay_ms(rp, i)),
                ))
            })
            .collect();
        let mut results: Vec<CopyResult> = Vec::new();
        for (i, h) in handles.into_iter().enumerate() {
            match h.await {
                Ok(r) => results.push(r),
                Err(e) => {
                    let now = std::time::Instant::now();
                    results.push(CopyResult {
                        copy: i,
                        released: now,
                        sent: now,
                        answered: now,
                        answer: Answer::Other(format!("send task failed: {e}")),
                        store: None,
                        diag: String::new(),
                    });
                }
            }
        }
        drop(channels);
        let t0 = results
            .iter()
            .map(|r| r.released)
            .min()
            .unwrap_or_else(std::time::Instant::now);
        let mut cells = Vec::new();
        for r in &results {
            let mut fields = send_fields(&format!("E26 round {round} copy {}", r.copy), &sale);
            fields.push(("round", round.to_string()));
            fields.push(("copy", r.copy.to_string()));
            fields.push(("offset_ms", copy_delay_ms(rp, r.copy).to_string()));
            fields.push(("send_ms", ms_since(t0, r.sent)));
            fields.push(("answer_ms", ms_since(t0, r.answered)));
            fields.extend(answer_fields(&r.answer, r.store, r.diag.clone()));
            run.note(&fields);
            cells.push(format!(
                "c{}:{}@{}->{}ms",
                r.copy,
                answer_summary(&r.answer),
                ms_since(t0, r.sent),
                ms_since(t0, r.answered)
            ));
        }
        let answers: Vec<&Answer> = results.iter().map(|r| &r.answer).collect();
        let ids = distinct_ids(&answers);
        let unclear = results
            .iter()
            .filter(|r| matches!(r.answer, Answer::Other(_)))
            .count();
        if ids.len() >= 2 {
            run.note(&[
                ("event", "TWO_NUMBERS".into()),
                (
                    "detail",
                    format!("TWO NUMBERS: round {round} ids {}", ids.join(", ")),
                ),
            ]);
        }
        let last = run.last(&format!("E26 after round {round}")).await;
        let tip = match &last {
            Ok(l) => l
                .tip
                .map(|t| classify_tip(&t, &sale.unsigned_sha, sale.prev.as_ref())),
            Err(_) => None,
        };
        let decision = decide_round(ids.len(), tip);
        run.note(&[
            ("event", "E26_DECISION".into()),
            ("round", round.to_string()),
            ("ids", ids.join(",")),
            ("unclear_copies", unclear.to_string()),
            ("tip", format!("{tip:?}")),
            ("decision", format!("{decision:?}")),
        ]);
        if decision == RoundDecision::Accepted {
            // Counted ONCE whatever the number of ids.
            run.sales.push(SaleRec {
                unsigned_sha: sale.unsigned_sha,
                sum_kop: SALE_SUM_KOP,
                ids: BTreeSet::from(["accepted-once".to_string()]),
                unknown: false,
            });
            run.expected_tip = Some(sale.unsigned_sha);
            run.last_accepted_di = Some(sale.di);
        }
        let interpretable = !matches!(decision, RoundDecision::Stop(_));
        recs.push(RoundRec {
            round,
            copies: rp.copies,
            offset_ms: rp.offset_ms,
            ids,
            cells,
            lastchk_ours: tip.map(|t| t == TipVerdict::SentDoc),
            clean: interpretable && unclear == 0,
        });
        if let RoundDecision::Stop(why) = decision {
            *stop = Some(format!("round {round}: {why}"));
            break;
        }
        if unclear > 0 {
            *stop = Some(format!(
                "round {round}: {unclear} cop(y/ies) without a clear answer (connection trouble)"
            ));
            break;
        }
    }
    Ok(())
}

// ─── E28 — an empty previous hash on a register with history ────────────────

/// What E28 recorded about its one document (filled in as the body goes).
#[derive(Default)]
struct E28Rec {
    /// `None` = nothing reached the wire.
    sent: Option<Sent>,
    answer: String,
    code: String,
    /// The refusal's text, or the error of an unclear answer, as received.
    message: String,
    store: Option<[u8; 32]>,
    chk: Option<[u8; 32]>,
    doc_sha: Option<[u8; 32]>,
    open_after: Option<bool>,
    online_after: Option<bool>,
    tip_after: Option<[u8; 32]>,
    tip_after_is: Option<TipVerdict>,
    last_id_after: Option<String>,
}

fn hex_opt(h: Option<[u8; 32]>) -> String {
    h.map(|h| hex_lower(&h)).unwrap_or_default()
}

fn shift_word(open: Option<bool>) -> &'static str {
    match open {
        Some(true) => "OPEN",
        Some(false) => "CLOSED",
        None => "UNKNOWN",
    }
}

/// **E28 — a shift open whose previous hash is EMPTY, sent for a register that already
/// has a document chain at the server.**
///
/// Premise: on an empty database the gateway signs its first document with NO chain seed.
/// A fresh register's `node_state` row is created with `last_known_unsigned_xml_sha256`
/// NULL and `next_lnd` 1 (`boot_phase::run_boot_reconciliation`, branch (a)); the boot tip
/// guard does not run while nothing was ever submitted (`run_boot_tip_guard` →
/// `SkippedNoAckTail`, no wire call); `stage_sign` pins the NULL seed and turns it into an
/// empty `previous_hash` (`build_canonical_and_sign_no_tx`: `unwrap_or_default`); the
/// builder writes it as a bare, empty `<MAC></MAC>` (`xml::emit_mac`).  So a gateway
/// started on a new database for a register the tax service already knows (a reinstall, a
/// lost database, a register coming from another program) sends exactly this as its first
/// document.  Expected: a refusal, `-12 ERROR_BAD_HASH_PREV` with `store` = the server's
/// tip — a guess; the run records whatever comes.
///
/// The document is built the gateway's way with no seed (`Run::build_doc`, `prev = None`):
/// `<C T="108">`, `<DAT DI="0" ZN="0">`, `<O SM="0">`, `<TS>` = now (Kyiv), bare
/// `<MAC></MAC>`; wire `local_number` 0, ServiceChk, empty `id_offline`, `date_time` =
/// `<TS>`.  The gateway's allocator gives this shift open lnd 1 on a fresh ledger, but the
/// builder forces `DI="0"` (`xml::emit_shift_open`) and `stage_send::build_send_envelope`
/// forces `local_number` 0, so the lnd reaches neither the signed bytes nor the wire.
///
/// Messages, in order (cap 12 RPCs; separately, at most 2 `sendChkV2` — the document cap):
/// 1. `statusRro`, `lastChk` (preflight): the shift must be CLOSED, the register online,
///    the last document readable and of THIS register and taxpayer (`DI` readable, not an
///    offline BEGIN), the next Z number derivable (the last document is a Z, or
///    `PRRO_LIVE_EXPERIMENT_Z_NO`).  Otherwise REFUSED, and nothing fiscal is sent.
/// 2. The SHIFT_OPEN with the empty `<MAC>` — sent ONCE, never repeated, whatever comes
///    back (a refusal, an id, or no clear answer).
/// 3. `statusRro`, `lastChk`: the state right after it (shift, tip id and hash).
/// 4. Closing: `statusRro`; then
///    * shift closed and online (refused, or a lost answer that took no effect): `lastChk`;
///      nothing more is sent (7 RPCs, 1 document in all);
///    * shift open (the server took it, whatever the answer said): ≤3 `lastChk`, ONE Z
///      (0 sales, the next Z number) chained from the tip the SERVER reports (its `DI` + 1),
///      `statusRro`, `lastChk` (12 RPCs, 2 documents);
///    * register offline: nothing is sent (an END is never sent by E28).
///
/// Lines: the SEND line (answer, code, text verbatim, `store`); `E28_AFTER` (the state
/// after the send, the `chk` hash of the answer); LEFT (how the register was left); then
/// the result line `event=E28_VERDICT verdict=…` — `RefusedWithoutEffect`,
/// `NoAnswerWithoutEffect`, `AcceptedAndClosed`, `AcceptedNotClosed`, `Unknown` or
/// `NotSent` ([`e28_verdict`]).  If the register is not confirmed closed, the very last
/// line is `REGISTER_NOT_CLOSED` with the LEFT state and the cleanup command, and the
/// test fails.
///
/// End state: refused / lost without effect → as before (shift closed, tip unchanged);
/// taken → closed by the Z (the server's chain then ends with our shift open and that Z);
/// taken and the Z refused → shift OPEN at the server, close it by hand with
/// `live_close_leftover_shift` (`PRRO_LIVE_EXPERIMENT_Z_NO` as printed, 0 sales).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e28_empty_previous_hash_with_history() {
    let Some(mut run) = Run::arm("live_e28_empty_previous_hash_with_history") else {
        return;
    };
    run.doc_cap = Some(E28_DOC_CAP);
    run.connect(E28_CAP).await;
    run.preflight(false, false).await;
    let tip_before = run.expected_tip;
    let last_id_before = run.server_last_id.clone().unwrap_or_default();
    let mut rec = E28Rec::default();
    let body = AssertUnwindSafe(e28_body(&mut run, &mut rec))
        .catch_unwind()
        .await;
    let body_outcome = match &body {
        Ok(Ok(())) => "completed".to_string(),
        Ok(Err(e)) => format!("stopped: {e}"),
        Err(_) => "panicked".to_string(),
    };
    run.note(&[("event", "BODY".into()), ("outcome", body_outcome.clone())]);
    // A Z only if the server reports a shift open; never an END (`may_need_end` stays
    // false — a shift open cannot open an offline session).
    let closed = run.close().await;
    let verdict = e28_verdict(rec.sent, rec.open_after, rec.tip_after_is, closed);
    run.note(&[
        ("event", "E28_VERDICT".into()),
        ("verdict", format!("{verdict:?}")),
        ("answer", rec.answer.clone()),
        ("code", rec.code.clone()),
        ("message", rec.message.clone()),
        ("store", hex_opt(rec.store)),
        (
            "store_is_tip_before",
            rec.store
                .map(|s| (Some(s) == tip_before).to_string())
                .unwrap_or_default(),
        ),
        ("chk", hex_opt(rec.chk)),
        ("tip_before", hex_opt(tip_before)),
        ("tip_after", hex_opt(rec.tip_after)),
        (
            "tip_after_is",
            rec.tip_after_is
                .map(|t| format!("{t:?}"))
                .unwrap_or_else(|| "UNREADABLE".into()),
        ),
        ("last_id_before", last_id_before),
        (
            "last_id_after",
            rec.last_id_after.clone().unwrap_or_default(),
        ),
        ("shift_after_send", shift_word(rec.open_after).into()),
        (
            "online_after_send",
            rec.online_after.map(|b| b.to_string()).unwrap_or_default(),
        ),
        ("register_closed_at_end", closed.to_string()),
        (
            "doc",
            "SHIFT_OPEN mac=empty di=0 wire_local_number=0".into(),
        ),
        ("doc_sha256", hex_opt(rec.doc_sha)),
        ("documents_sent", format!("{}/{E28_DOC_CAP}", run.docs_sent)),
        ("messages_used", format!("{}/{}", run.rpcs, run.cap)),
    ]);
    if !closed {
        let left = run.last_left.clone();
        run.note(&[
            ("event", "REGISTER_NOT_CLOSED".into()),
            ("left", left),
            (
                "close_by_hand",
                format!(
                    "{ENV_EXPERIMENT}=live_close_leftover_shift {ENV_Z_NO}={} {ENV_Z_SUM_KOP}=0 \
                     {ENV_Z_SELL_COUNT}=0",
                    run.z_number
                ),
            ),
            ("our_doc_sha256", hex_opt(rec.doc_sha)),
        ]);
    }
    assert!(
        closed,
        "E28: the register is NOT confirmed closed — see the REGISTER_NOT_CLOSED line; \
         verdict {verdict:?}"
    );
    assert!(
        matches!(body, Ok(Ok(()))),
        "E28: body {body_outcome}; verdict {verdict:?}"
    );
}

async fn e28_body(run: &mut Run, rec: &mut E28Rec) -> Result<(), String> {
    let tip_before = run
        .expected_tip
        .ok_or("the server's tip is unknown; nothing sent")?;
    // The gateway's first document on an empty database: no seed → `<MAC></MAC>`.
    let doc = run
        .build_doc(DocKind::ShiftOpen, 0, chrono::Utc::now(), None, None)
        .await?;
    if doc.prev.is_some()
        || doc.envelope.local_number != 0
        || doc.envelope.check_type != DpsCheckType::ServiceChk
        || !doc.envelope.id_offline.is_empty()
    {
        return Err("internal: not the fresh-database shift open; nothing sent".into());
    }
    rec.doc_sha = Some(doc.unsigned_sha);
    // The closing reads the shift state whatever the answer: a shift this opened is closed.
    run.shift_open_sent = true;
    let out = run
        .send("E28 shift open with an EMPTY previous hash", &doc)
        .await?;
    let (sent, code, text) = match &out.answer {
        Answer::Ok(_) => (Sent::Accepted, String::new(), String::new()),
        Answer::Refused { code, message } => (Sent::Refused, code.to_string(), message.clone()),
        Answer::Other(e) => (Sent::Unknown, String::new(), e.clone()),
    };
    rec.sent = Some(sent);
    rec.answer = answer_summary(&out.answer);
    rec.code = code;
    rec.chk = tagged_hash(&text, "chk ");
    rec.message = text;
    rec.store = out.store;
    if sent == Sent::Accepted {
        run.expected_tip = Some(doc.unsigned_sha);
        run.last_accepted_di = Some(0);
    }
    // Never re-sent, whatever the answer: read what the server holds now.
    let status = run.status("E28 after the send").await.ok();
    let last = run.last("E28 after the send").await.ok();
    rec.open_after = status.as_ref().map(|s| s.open_shift);
    rec.online_after = status.as_ref().map(|s| s.online);
    rec.tip_after = last.as_ref().and_then(|l| l.tip);
    rec.last_id_after = last.as_ref().map(|l| l.id.clone());
    rec.tip_after_is = rec
        .tip_after
        .map(|t| classify_tip(&t, &doc.unsigned_sha, Some(&tip_before)));
    if rec.tip_after_is == Some(TipVerdict::SentDoc) {
        // The server holds our shift open, whatever the answer said: the Z chains from it.
        run.expected_tip = Some(doc.unsigned_sha);
        run.last_accepted_di = Some(0);
    }
    run.note(&[
        ("event", "E28_AFTER".into()),
        ("answer", rec.answer.clone()),
        ("store", hex_opt(rec.store)),
        (
            "store_is_tip_before",
            rec.store
                .map(|s| (s == tip_before).to_string())
                .unwrap_or_default(),
        ),
        ("chk", hex_opt(rec.chk)),
        ("open_shift_after", shift_word(rec.open_after).into()),
        (
            "online_after",
            rec.online_after.map(|b| b.to_string()).unwrap_or_default(),
        ),
        ("tip_after", hex_opt(rec.tip_after)),
        (
            "tip_after_is",
            rec.tip_after_is
                .map(|t| format!("{t:?}"))
                .unwrap_or_else(|| "UNREADABLE".into()),
        ),
        (
            "last_id_after",
            rec.last_id_after.clone().unwrap_or_default(),
        ),
        (
            "last_doc_after",
            last.as_ref()
                .and_then(|l| l.summary.as_ref())
                .map(DocSummary::kind)
                .unwrap_or_default(),
        ),
    ]);
    Ok(())
}

// ─── E31–E38 — cash rounding ────────────────────────────────────────────────

impl Run {
    /// A log line carrying the EXACT unsigned XML of a document (it holds no secret): the
    /// usual `key=value` prefix, then `xml=` and the XML as it is, unquoted, last.
    fn note_xml(&mut self, label: &str, xml: &[u8]) {
        self.step += 1;
        let utc = chrono::Utc::now().to_rfc3339();
        let text = prro::xml::cp1251::decode(xml)
            .unwrap_or_else(|| String::from_utf8_lossy(xml).into_owned());
        let line = format!(
            "{} xml={text}",
            log_line(
                &utc,
                self.name,
                self.step,
                self.rpcs,
                self.cap,
                &[
                    ("event", "XML".into()),
                    ("label", label.into()),
                    ("bytes", xml.len().to_string()),
                ],
            )
        );
        println!("{line}");
        let _ = writeln!(self.log, "{line}");
        let _ = self.log.flush();
    }

    /// Sign and send ONE hand-built document chained from our tip with the next local
    /// number; an accepted one moves the tip and the numbering.  Logs its XML first.
    async fn send_hand(
        &mut self,
        label: &str,
        kind: &'static str,
        xml_for: impl Fn(&str, &str, &str, Option<&[u8; 32]>, u32) -> Result<Vec<u8>, String>,
        check_type: DpsCheckType,
        id_cancel: Option<String>,
    ) -> Result<SendOutcome, String> {
        let di = self.next_di();
        let prev = self.expected_tip;
        let (ts, dt) = kyiv_ts(chrono::Utc::now());
        let xml = xml_for(&self.fiscal_number, &self.tn, &ts, prev.as_ref(), di)?;
        self.note_xml(label, &xml);
        let mut b = self
            .sign(kind, xml, di, di as i32, prev, check_type, None, None, dt)
            .await?;
        if let Some(id) = id_cancel {
            self.note(&[("event", "ID_CANCEL".into()), ("id_cancel", id.clone())]);
            b.envelope.id_cancel = id;
        }
        let out = self.send(label, &b).await?;
        if matches!(out.answer, Answer::Ok(_)) {
            self.expected_tip = Some(b.unsigned_sha);
            self.last_accepted_di = Some(di);
        }
        Ok(out)
    }
}

/// What a rounding run recorded, for its VERDICT line.
#[derive(Default)]
struct RoundingRec {
    /// Per document: `label: answer`.
    docs: Vec<String>,
    z_test: String,
    z_fallback: String,
    tally: ShiftTally,
}

/// The one-line verdict of a rounding run.
fn rounding_verdict(exp: RoundingExp, rec: &RoundingRec, closed: bool) -> String {
    format!(
        "{exp:?}: {} | Z under test: {} | Z after it: {} | register {}",
        if rec.docs.is_empty() {
            "no document".to_string()
        } else {
            rec.docs.join("; ")
        },
        if rec.z_test.is_empty() {
            "-"
        } else {
            rec.z_test.as_str()
        },
        if rec.z_fallback.is_empty() {
            "-"
        } else {
            rec.z_fallback.as_str()
        },
        if closed { "CLOSED" } else { "NOT CLOSED" }
    )
}

const SERVER_TOTALS_NOTE: &str = "no read of the server's own shift totals exists on the test \
    server: the gRPC service has none (sendChkV2 / lastChk / ping / statusRro / infoRro), and \
    the command API that answers LastShiftTotals (RNDSUM / NORNDSUM) is production-only; \
    nothing sent";

/// One rounding experiment, start to end.  See the test functions for what each sends.
async fn run_rounding(name: &'static str, exp: RoundingExp) {
    let Some(mut run) = Run::arm(name) else {
        return;
    };
    let e33_smb_total = match env(ENV_E33_SMB).as_deref() {
        None | Some("cash") => false,
        Some("total") => true,
        Some(other) => {
            panic!("REFUSED before any message: {ENV_E33_SMB}={other:?} must be cash or total")
        }
    };
    let (cap, doc_cap) = rounding_caps(exp);
    run.doc_cap = Some(doc_cap);
    run.connect(cap).await;
    run.preflight(false, false).await;
    let mut rec = RoundingRec::default();
    let body = AssertUnwindSafe(rounding_body(&mut run, exp, e33_smb_total, &mut rec))
        .catch_unwind()
        .await;
    let body_outcome = match &body {
        Ok(Ok(())) => "completed".to_string(),
        Ok(Err(e)) => format!("stopped: {e}"),
        Err(_) => "panicked".to_string(),
    };
    run.note(&[("event", "BODY".into()), ("outcome", body_outcome.clone())]);
    // Last resort only: if the server still reports the shift open (both Zs refused, or no
    // clear answer), the closing sends a plain Z from the production builder.
    run.z_totals_override = Some((rec.tally.cash_in, rec.tally.sells));
    let closed = run.close().await;
    if matches!(exp, RoundingExp::E31 | RoundingExp::E35) {
        run.note(&[
            ("event", "SERVER_TOTALS".into()),
            ("detail", SERVER_TOTALS_NOTE.into()),
        ]);
    }
    let verdict = rounding_verdict(exp, &rec, closed);
    run.note(&[("event", "VERDICT".into()), ("verdict", verdict.clone())]);
    if !closed {
        let left = run.last_left.clone();
        run.note(&[
            ("event", "REGISTER_NOT_CLOSED".into()),
            ("left", left),
            (
                "close_by_hand",
                format!(
                    "{ENV_EXPERIMENT}=live_close_leftover_shift {ENV_Z_NO}={} {ENV_Z_SUM_KOP}={} \
                     {ENV_Z_SELL_COUNT}={}",
                    run.z_number, rec.tally.cash_in, rec.tally.sells
                ),
            ),
        ]);
    }
    assert!(
        closed,
        "{name}: the register is NOT confirmed closed; {verdict}"
    );
    assert!(
        matches!(body, Ok(Ok(()))),
        "{name}: body {body_outcome}; {verdict}"
    );
}

async fn rounding_body(
    run: &mut Run,
    exp: RoundingExp,
    e33_smb_total: bool,
    rec: &mut RoundingRec,
) -> Result<(), String> {
    run.open_shift().await?;
    let mut sale_id: Option<String> = None;
    for step in rounding_plan(exp, e33_smb_total) {
        let id_cancel = if step.refers_to_sale {
            match &sale_id {
                Some(id) => Some(id.clone()),
                None => {
                    rec.docs.push(format!(
                        "{}: NOT SENT (the sale was not accepted)",
                        step.label
                    ));
                    continue;
                }
            }
        } else {
            None
        };
        let check = step.check.clone();
        let out = run
            .send_hand(
                step.label,
                if check.ret { "RETURN" } else { "SALE_HAND" },
                move |f, t, ts, prev, di| hand_check_xml(f, t, ts, prev, di, &check),
                DpsCheckType::Chk,
                id_cancel,
            )
            .await?;
        rec.docs
            .push(format!("{}: {}", step.label, answer_summary(&out.answer)));
        match &out.answer {
            Answer::Ok(ack) => {
                rec.tally.add(&step.check);
                if !step.check.ret {
                    sale_id = Some(ack.id.clone());
                }
            }
            Answer::Refused { .. } => {}
            Answer::Other(_) => {
                return Err(format!(
                    "{}: no clear answer; no more documents (the closing decides)",
                    step.label
                ))
            }
        }
    }
    let (test_mode, fallback_mode) = rounding_z_modes(exp);
    let z_no = run.z_number;
    let z = rec.tally.z(z_no, test_mode);
    let out = run
        .send_hand(
            &format!("{exp:?} Z under test ({test_mode:?})"),
            "Z_REPORT",
            move |f, t, ts, prev, di| hand_z_xml(f, t, ts, prev, di, &z),
            DpsCheckType::ZReport,
            None,
        )
        .await?;
    rec.z_test = answer_summary(&out.answer);
    match out.answer {
        Answer::Ok(_) => Ok(()),
        Answer::Other(_) => Err("the Z under test: no clear answer (the closing decides)".into()),
        Answer::Refused { .. } => {
            let z = rec.tally.z(z_no, fallback_mode);
            let out = run
                .send_hand(
                    &format!("{exp:?} Z after the refusal ({fallback_mode:?})"),
                    "Z_REPORT",
                    move |f, t, ts, prev, di| hand_z_xml(f, t, ts, prev, di, &z),
                    DpsCheckType::ZReport,
                    None,
                )
                .await?;
            rec.z_fallback = answer_summary(&out.answer);
            run.note(&[
                ("event", "Z_AFTER_REFUSAL".into()),
                ("accepted", matches!(out.answer, Answer::Ok(_)).to_string()),
                ("answer", rec.z_fallback.clone()),
            ]);
            Ok(())
        }
    }
}

/// **E31 — is cash rounding accepted at all?**  (cap 14 calls, 6 documents)
///
/// SHIFT_OPEN (DI 0); then, each chained from the last accepted document:
/// (a) goods 50.51, `<M N="2" NM="CASH" SM="5050" SMB="5051" SMM="1" T="0">`, `<E SM="5051">`;
/// (b) goods 50.57, `<M N="2" NM="CASH" SM="5060" SMB="5057" SMP="3" T="0">`, `<E SM="5057">`;
/// then the Z under test, from the ACCEPTED documents: `<M NM="CASH" SMI="10110" SMIM="1"
/// SMIP="3" SMO="0" T="0">` (both accepted), `<NC NI="2" NO="0">`.  A refused document is
/// logged and the run goes on; a refused Z is followed by a plain Z (no rounding totals).
/// No read of the server's shift totals exists on the test server (logged).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e31_rounding_accepted() {
    run_rounding("live_e31_rounding_accepted", RoundingExp::E31).await;
}

/// **E32 — does the server check the rounding arithmetic?**  (cap 14 calls, 6 documents)
///
/// SHIFT_OPEN; (a) 50.51 with `SM="5050" SMB="5051" SMM="5"` (5051 − 5 ≠ 5050);
/// (b) 50.51 with `SM="5040" SMB="5051" SMM="1"` (5051 − 1 ≠ 5040); Z from what was
/// accepted, rounding totals AS SENT (`SMIM` = the sum of the accepted rows' `SMM`); after a
/// refusal, a plain Z.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e32_rounding_wrong_arithmetic() {
    run_rounding("live_e32_rounding_wrong_arithmetic", RoundingExp::E32).await;
}

/// **E33 — rounding when a card pays part.**  (cap 13 calls, 5 documents)
///
/// SHIFT_OPEN; goods 50.51 paid `<M N="2" NM="CARD" SM="3000" T="1">` + `<M N="3" NM="CASH"
/// SM="2050" SMB="2051" SMM="1" T="0">`, `<E SM="5051">`: rounding applies to the cash part
/// only, so `SMB` is the cash part before rounding (default).  `PRRO_LIVE_EXPERIMENT_E33_SMB=
/// total` writes the whole receipt instead (`SMB="5051"`).  Z: `<M NM="CARD" SMI="3000"
/// SMO="0" T="1">` + `<M NM="CASH" SMI="2050" SMIM="1" SMO="0" T="0">`; after a refusal, plain.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e33_rounding_with_card() {
    run_rounding("live_e33_rounding_with_card", RoundingExp::E33).await;
}

/// **E34 — rounding with change** (the format's own example, `530962.md` :359).
/// (cap 13 calls, 5 documents)
///
/// SHIFT_OPEN; goods 565.55, `<M N="2" NM="CASH" RM="3440" SM="60000" SMB="56555" SMP="5"
/// T="0">` (rounded total 565.60, change 600.00 − 565.60), `<E SM="56555">`; Z with cash net
/// of change: `<M NM="CASH" SMI="56560" SMIP="5" SMO="0" T="0">`; after a refusal, plain.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e34_rounding_with_change() {
    run_rounding("live_e34_rounding_with_change", RoundingExp::E34).await;
}

/// **E35 — a Z WITHOUT rounding totals after a rounded receipt.**  (cap 13 calls, 5 docs)
///
/// SHIFT_OPEN; the rounded-down sale of E31(a); the Z under test `<M NM="CASH" SMI="5050"
/// SMO="0" T="0">` (no `SMIM`); if refused, the correct Z (`SMIM="1"`).  No read of the
/// server's shift totals exists on the test server (logged).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e35_z_without_rounding_totals() {
    run_rounding("live_e35_z_without_rounding_totals", RoundingExp::E35).await;
}

/// **E36 — a Z with a NEGATIVE rounding total.**  (cap 13 calls, 5 documents)
///
/// SHIFT_OPEN; the rounded-down sale of E31(a); the Z under test `<M NM="CASH" SMI="5050"
/// SMIM="-1" SMO="0" T="0">`; if refused, the correct Z (`SMIM="1"`).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e36_z_negative_rounding_total() {
    run_rounding("live_e36_z_negative_rounding_total", RoundingExp::E36).await;
}

/// **E37 — a rounded RETURN.**  (cap 14 calls, 6 documents)
///
/// SHIFT_OPEN; the rounded-down sale of E31(a); if it was accepted, its RETURN: `<C T="1">`,
/// goods 50.51, `<M N="2" NM="CASH" SM="5050" SMB="5051" SMM="1" T="0">` (no `RM`),
/// `<E SM="5051">`, envelope `id_cancel` = the sale's fiscal number (production's RETURN
/// reference); Z `<M NM="CASH" SMI="5050" SMIM="1" SMO="5050" SMOM="1" T="0">`, `<NC NI="1"
/// NO="1">`; after a refusal, plain.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e37_rounded_return() {
    run_rounding("live_e37_rounded_return", RoundingExp::E37).await;
}

/// **E38 — a receipt whose total differs from its lines.**  (cap 14 calls, 6 documents)
///
/// SHIFT_OPEN; (a) one line `<P SM="10000">`, `<E SM="15000">`, cash `SM="15000"`; (b) one
/// line `<P SM="10000">`, `<E SM="5000">`, cash `SM="5000"`; Z with the payment forms as
/// sent (`<M NM="CASH" SMI="20000" SMO="0" T="0">` if both accepted; the lines' turnover is
/// also 200.00 — with no tax group the Z carries no turnover of its own).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e38_total_differs_from_lines() {
    run_rounding("live_e38_total_differs_from_lines", RoundingExp::E38).await;
}

// ─── E40 — an END signed by an ordinary non-opener, inside an open shift ────

impl Run {
    /// E40's preflight.  A register with NO document is allowed (its first document then
    /// carries an empty previous hash; `statusRro` failing is tolerated only there — a new
    /// register was seen to answer it with a transport error); a register WITH documents
    /// needs `PRRO_LIVE_EXPERIMENT_Z_NO` and passes the usual checks.  Returns whether the
    /// register has no document.  Panics — before anything fiscal is sent — otherwise.
    async fn preflight_e40(&mut self) -> bool {
        let refuse = |run: &mut Run, why: String| -> ! {
            run.note(&[("event", "REFUSED".into()), ("detail", why.clone())]);
            panic!("{} REFUSED (nothing fiscal sent): {why}", run.name)
        };
        let status = self.status("preflight").await;
        let last = self.last("preflight").await;
        let history = register_history(match &last {
            Ok(l) => Ok((l.data_sign_len, l.tip.is_some() && l.summary.is_some())),
            Err(e) => Err(e.as_str()),
        });
        match (&status, history) {
            (_, RegisterHistory::Unreadable) => {
                refuse(self, "the last document cannot be read".into())
            }
            (Ok(s), _) if s.open_shift || !s.online => refuse(
                self,
                format!(
                    "the server reports open_shift={} online={}",
                    s.open_shift, s.online
                ),
            ),
            (Err(e), RegisterHistory::Documents) => refuse(self, format!("statusRro failed: {e}")),
            _ => {}
        }
        let z_env = env(ENV_Z_NO);
        if history == RegisterHistory::NoDocument {
            self.expected_tip = None;
            // So that a code request, if any, is local number 1.
            self.server_last_di = Some(0);
            self.server_online = status.as_ref().ok().map(|s| s.online);
            self.z_number = match z_env.as_deref().map(|v| v.trim().parse::<u32>()) {
                None => 1,
                Some(Ok(n)) if n >= 1 => n,
                Some(_) => refuse(self, format!("{ENV_Z_NO} must be a positive number")),
            };
            self.note(&[
                ("event", "PREFLIGHT_OK".into()),
                (
                    "register",
                    "NO DOCUMENT: the first document carries an empty <MAC>".into(),
                ),
                (
                    "status_read",
                    status
                        .as_ref()
                        .map(|_| "ok")
                        .unwrap_or("failed (tolerated)")
                        .into(),
                ),
                (
                    "tn_check",
                    "none possible (no document to compare the taxpayer code with)".into(),
                ),
                ("z_number", self.z_number.to_string()),
            ]);
            return true;
        }
        // A register with documents: the usual checks, and the Z number must be given.
        let (Ok(l), Ok(s)) = (&last, &status) else {
            refuse(self, "internal: the reads are missing".into())
        };
        let summary = l.summary.clone().unwrap_or_default();
        let problems = preflight_problems(
            false,
            s.open_shift,
            s.online,
            Some(&summary),
            &self.fiscal_number,
            &self.tn,
        );
        if !problems.is_empty() {
            refuse(self, problems.join("; "));
        }
        self.z_number = match z_env.as_deref().map(|v| v.trim().parse::<u32>()) {
            Some(Ok(n)) if n >= 1 => n,
            _ => refuse(
                self,
                format!("the register has documents: {ENV_Z_NO} is required"),
            ),
        };
        self.expected_tip = l.tip;
        self.server_last_di = summary.di;
        self.server_last_ts = summary.ts.clone();
        self.server_online = Some(s.online);
        self.server_last_id = Some(l.id.clone());
        self.note(&[
            ("event", "PREFLIGHT_OK".into()),
            ("register", "has documents".into()),
            ("tip", hex_opt(self.expected_tip)),
            (
                "server_last_di",
                summary.di.map(|d| d.to_string()).unwrap_or_default(),
            ),
            ("z_number", self.z_number.to_string()),
        ]);
        false
    }
}

/// What E40 recorded, for its LEFT and VERDICT lines.
#[derive(Default)]
struct E40Rec {
    /// Per step: `what: answer`.
    steps: Vec<String>,
    end_key2: String,
    end_key1: String,
    end_key1_refused: bool,
    sale_after_end: String,
    z_answer: String,
    z_id: Option<String>,
}

/// One Z by key 1 from the accepted sales, chained from our tip, next local number.
async fn e40_z(run: &mut Run, rec: &mut E40Rec, label: &str) -> Result<Sent, String> {
    let (sum_kop, sell_count) = run.z_totals(None);
    let z = DocKind::Z {
        z_no: run.z_number,
        sum_kop,
        sell_count,
    };
    let b = run.next_doc(z, None).await?;
    let out = run.send(label, &b).await?;
    rec.z_answer = answer_summary(&out.answer);
    rec.steps.push(format!("{label}: {}", rec.z_answer));
    Ok(match out.answer {
        Answer::Ok(ack) => {
            rec.z_id = Some(ack.id);
            Sent::Accepted
        }
        Answer::Refused { .. } => Sent::Refused,
        Answer::Other(_) => Sent::Unknown,
    })
}

async fn e40_step(run: &mut Run, rec: &mut E40Rec, label: &str, b: &Built) -> Result<Sent, String> {
    let sent = run.send_doc(label, b).await?;
    rec.steps.push(format!("{label}: {}", run.last_answer));
    Ok(sent)
}

async fn e40_body(run: &mut Run, source: CodesSource, rec: &mut E40Rec) -> Result<(), String> {
    // 1. Codes: given, or ONE request for 2 — before the shift, as E2 / E3a / E13 did.
    let codes = match source {
        CodesSource::Given(c) => c,
        CodesSource::Request(_) => run.request_codes(2, 2).await?,
    };
    rec.steps.push(format!("codes: {}", codes.join(",")));
    // 2. Shift open (key 1).
    run.open_shift().await?;
    rec.steps.push("SHIFT_OPEN (key 1): accepted".into());
    // 3. Online sale (key 1).
    let s1 = run.next_doc(DocKind::Sale, None).await?;
    let sent = e40_step(run, rec, "E40 online sale (key 1)", &s1).await?;
    expect(sent, "the online sale")?;
    // 4. Offline BEGIN + offline sale (key 1), chained as the gateway chains.
    let begin = run.next_doc(DocKind::Begin, Some(codes[0].clone())).await?;
    let sent = e40_step(run, rec, "E40 offline BEGIN (key 1)", &begin).await?;
    expect(sent, "BEGIN")?;
    let o1 = run.next_doc(DocKind::Sale, Some(codes[1].clone())).await?;
    let sent = e40_step(run, rec, "E40 offline sale (key 1)", &o1).await?;
    expect(sent, "the offline sale")?;
    // 5. END signed by KEY 2 — an ordinary cashier who did not open the shift.
    let end2 = next_doc_signed(run, Signer::Key2, DocKind::End, None).await?;
    let sent = e40_step(
        run,
        rec,
        "E40 END signed by key 2 (ordinary cashier, not the opener)",
        &end2,
    )
    .await?;
    rec.end_key2 = run.last_answer.clone();
    run.note(&[
        ("event", "E40_END_BY_KEY2".into()),
        ("result", format!("{sent:?}")),
        ("answer", rec.end_key2.clone()),
    ]);
    match sent {
        Sent::Accepted => {}
        Sent::Unknown => return Err("the END by key 2: no clear answer".into()),
        Sent::Refused => {
            // 6. Recovery: the same END signed by key 1.
            let end1 = run.next_doc(DocKind::End, None).await?;
            let sent =
                e40_step(run, rec, "E40 END again, signed by key 1 (recovery)", &end1).await?;
            rec.end_key1 = run.last_answer.clone();
            if sent != Sent::Accepted {
                rec.end_key1_refused = sent == Sent::Refused;
                return Err("the END by key 1 was not accepted either".into());
            }
        }
    }
    // 7. An online sale: the session is closed at the server.
    let s2 = run.next_doc(DocKind::Sale, None).await?;
    let sent = e40_step(run, rec, "E40 online sale after the END (key 1)", &s2).await?;
    rec.sale_after_end = run.last_answer.clone();
    expect(sent, "the online sale after the END")?;
    // 8. Z (key 1).
    let sent = e40_z(run, rec, "E40 Z (key 1)").await?;
    expect(sent, "the Z")
}

/// After the body: if our Z did not close the shift, close it from what the SERVER holds —
/// `lastChk`; an END by key 1 if a session is open (never one already refused); a Z.
/// Returns whether the register is left closed, and the LEFT fields.
async fn e40_close(run: &mut Run, rec: &mut E40Rec) -> (bool, &'static str, Option<String>) {
    if let Some(id) = rec.z_id.clone() {
        return (
            true,
            "CLOSED by the experiment's Z (from its answer)",
            Some(id),
        );
    }
    if !run.shift_open_sent {
        return (true, "CLOSED (no shift was opened)", None);
    }
    let Ok(l) = run.last("E40 closing: what the server holds").await else {
        return (false, "UNKNOWN (lastChk failed)", None);
    };
    let last_id = Some(l.id.clone());
    let Some((shift_open, session_open)) = open_from_last(l.data_sign_len, l.summary.as_ref())
    else {
        return (false, "UNKNOWN (the last document cannot be read)", last_id);
    };
    if !shift_open {
        return (
            true,
            "CLOSED (the server's last document is not inside a shift)",
            last_id,
        );
    }
    run.expected_tip = l.tip;
    run.last_accepted_di = l.summary.as_ref().and_then(|s| s.di);
    if session_open {
        if rec.end_key1_refused {
            return (
                false,
                "OPEN, offline session OPEN (both ENDs refused)",
                last_id,
            );
        }
        let Ok(end) = run.next_doc(DocKind::End, None).await else {
            return (false, "OPEN, offline session OPEN (END not built)", last_id);
        };
        if !matches!(
            e40_step(run, rec, "E40 closing: END (key 1)", &end).await,
            Ok(Sent::Accepted)
        ) {
            return (
                false,
                "OPEN, offline session OPEN (closing END refused)",
                last_id,
            );
        }
    }
    match e40_z(run, rec, "E40 closing: Z (key 1)").await {
        Ok(Sent::Accepted) => (true, "CLOSED by the closing Z", rec.z_id.clone()),
        _ => (false, "OPEN (the closing Z was not accepted)", last_id),
    }
}

/// **E40 — an offline session END signed by an ORDINARY cashier who did NOT open the shift,
/// inside the still-open shift.**  (E11's END came after the shift's own offline Z, with
/// the shift already closed — it does not answer this.)
///
/// Keys: key 1 = `PRRO_LIVE_DPS_JKS_PATH`/`_PASS` opens the shift and signs every document
/// but one, and every read; key 2 = `PRRO_LIVE_EXPERIMENT_KEY2_PATH`/`_PASS` (required,
/// refused if unopenable, certificate-less or the same key) signs ONLY the END.  Key 2 must
/// be an ORDINARY cashier of the register: the test does not check the role.
///
/// Register: meant for one with NO document yet (its first document then carries an
/// empty `<MAC>`; `statusRro` failing is tolerated only then); a register with documents
/// needs `PRRO_LIVE_EXPERIMENT_Z_NO`, else REFUSED.  Codes: `PRRO_LIVE_EXPERIMENT_OFFLINE_
/// CODES` (≥2) or `PRRO_LIVE_EXPERIMENT_ALLOW_CODE_REQUEST=1` (ONE request for 2, before
/// the shift — so on a register with no document the request is the first document).
///
/// Messages, in order ([`e40_plan`]; 12 with the code request, 10 without):
/// `statusRro`, `lastChk`; [T=112 SIZE 2 + `lastChk`]; SHIFT_OPEN (key 1); online sale 1.00
/// (key 1); offline BEGIN (key 1, code 1); offline sale 1.00 (key 1, code 2); **END signed by
/// key 2** (bare `<MAC>` = H(offline sale)), answer logged verbatim (`E40_END_BY_KEY2`); only
/// if refused: the same END by key 1; online sale 1.00 (key 1); Z (key 1, the accepted sales,
/// 3.00 cash).  Cap 14 / 12 messages and 9 documents: the plan + 2 for a closing after an
/// unexpected answer.  The first unexpected answer (other than the END by key 2) stops the
/// documents; then `lastChk` and, from what the server holds, an END by key 1 if a session
/// is open (never one key 1 already had refused) and a Z.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e40_end_by_ordinary_non_opener() {
    let Some(mut run) = Run::arm("live_e40_end_by_ordinary_non_opener") else {
        return;
    };
    let source = codes_source_env(2);
    let request = matches!(source, CodesSource::Request(_));
    run.load_key2();
    run.doc_cap = Some(E40_DOC_CAP);
    run.connect(e40_cap(request)).await;
    let no_document = run.preflight_e40().await;
    for (i, (what, key, chain)) in e40_plan(request).iter().enumerate() {
        run.note(&[
            ("event", "E40_PLAN".into()),
            ("n", (i + 1).to_string()),
            ("message", (*what).into()),
            ("signed_by", (*key).into()),
            ("chained_from", (*chain).into()),
        ]);
    }
    run.note(&[
        ("event", "E40_KEYS".into()),
        ("key1_ski", run.ski1.clone()),
        ("key2_ski", run.ski2.clone().unwrap_or_default()),
        ("register_without_document", no_document.to_string()),
    ]);
    let mut rec = E40Rec::default();
    let body = AssertUnwindSafe(e40_body(&mut run, source, &mut rec))
        .catch_unwind()
        .await;
    let body_outcome = match &body {
        Ok(Ok(())) => "completed".to_string(),
        Ok(Err(e)) => format!("stopped: {e}"),
        Err(_) => "panicked".to_string(),
    };
    run.note(&[("event", "BODY".into()), ("outcome", body_outcome.clone())]);
    let (closed, state, last_id) = e40_close(&mut run, &mut rec).await;
    run.note(&[
        ("event", "LEFT".into()),
        ("shift", state.into()),
        ("z_number", run.z_number.to_string()),
        ("last_fiscal_id", last_id.clone().unwrap_or_default()),
        ("messages_used", format!("{}/{}", run.rpcs, run.cap)),
        ("documents_sent", format!("{}/{E40_DOC_CAP}", run.docs_sent)),
    ]);
    run.note(&[
        ("event", "E40_VERDICT".into()),
        ("end_by_key2", rec.end_key2.clone()),
        (
            "end_by_key1",
            if rec.end_key1.is_empty() {
                "-".into()
            } else {
                rec.end_key1.clone()
            },
        ),
        ("sale_after_end", rec.sale_after_end.clone()),
        ("z", rec.z_answer.clone()),
        (
            "register",
            if closed { "CLOSED" } else { "NOT CLOSED" }.into(),
        ),
        ("steps", rec.steps.join(" | ")),
    ]);
    if !closed {
        let (sum, count) = run.z_totals(None);
        run.note(&[
            ("event", "REGISTER_NOT_CLOSED".into()),
            ("state", state.into()),
            (
                "close_by_hand",
                format!(
                    "{ENV_EXPERIMENT}=live_close_leftover_shift {ENV_Z_NO}={} {ENV_Z_SUM_KOP}={sum} \
                     {ENV_Z_SELL_COUNT}={count}",
                    run.z_number
                ),
            ),
        ]);
    }
    assert!(
        closed,
        "E40: the register is NOT confirmed closed ({state})"
    );
    assert!(matches!(body, Ok(Ok(()))), "E40: body {body_outcome}");
}

// ─── E41 / E42 — revoking the last check ────────────────────────────────────

/// What a `delLastChk` / `delLastChkId` answered.
struct DelOutcome {
    /// Status OK (1) and no gRPC-level error.
    ok: bool,
    /// For the run's summary: `status=… (NAME) text=… id=…`, or the gRPC error.
    summary: String,
}

impl Run {
    /// ONE `delLastChk` (`by_id = None`) or `delLastChkId` (`by_id = Some(id)`), signed like
    /// `lastChk` (the register number, ATTACHED CAdES with a signing time), on a test-only
    /// channel to the same checked test address.  Logged in full; no retry.
    async fn del_last(&mut self, label: &str, by_id: Option<String>) -> Result<DelOutcome, String> {
        use tonic::codegen::http::uri::PathAndQuery;
        let method = if by_id.is_some() {
            "delLastChkId"
        } else {
            "delLastChk"
        };
        self.take_rpc(method)?;
        let sign = self.fn_sign()?;
        if self.raw_channel.is_none() {
            let ep = tonic::transport::Endpoint::from_shared(self.endpoint.to_string())
                .map_err(|e| format!("invalid endpoint: {e}"))?
                .timeout(Duration::from_secs(CALL_TIMEOUT_SECS))
                .connect_timeout(Duration::from_secs(CALL_TIMEOUT_SECS))
                .tls_config(tonic::transport::ClientTlsConfig::new().with_native_roots())
                .map_err(|e| format!("tls config: {e}"))?;
            let ch = ep.connect().await.map_err(|e| format!("connect: {e}"))?;
            self.raw_channel = Some(ch);
        }
        let ch = self.raw_channel.clone().ok_or("no channel")?;
        let mut grpc = tonic::client::Grpc::new(ch);
        let result = match grpc.ready().await {
            Err(e) => Err(format!("channel not ready: {e}")),
            Ok(()) => match &by_id {
                None => {
                    let mut req = tonic::Request::new(DelRequest {
                        rro_fn_sign: sign.0,
                    });
                    req.set_timeout(Duration::from_secs(CALL_TIMEOUT_SECS));
                    grpc.unary(
                        req,
                        PathAndQuery::from_static(DEL_LAST_CHK_PATH),
                        tonic::codec::ProstCodec::<DelRequest, DelResponse>::default(),
                    )
                    .await
                    .map(|r| r.into_inner())
                    .map_err(|s| format!("{s:?}"))
                }
                Some(id) => {
                    let mut req = tonic::Request::new(DelRequestId {
                        id: id.clone(),
                        rro_fn_sign: sign.0,
                    });
                    req.set_timeout(Duration::from_secs(CALL_TIMEOUT_SECS));
                    grpc.unary(
                        req,
                        PathAndQuery::from_static(DEL_LAST_CHK_ID_PATH),
                        tonic::codec::ProstCodec::<DelRequestId, DelResponse>::default(),
                    )
                    .await
                    .map(|r| r.into_inner())
                    .map_err(|s| format!("{s:?}"))
                }
            },
        };
        let mut fields: Vec<(&str, String)> = vec![
            ("event", "DEL".into()),
            ("label", label.into()),
            ("method", method.into()),
            ("by_id", by_id.clone().unwrap_or_default()),
        ];
        let out = match result {
            Ok(r) => {
                let content = if r.data_sign.is_empty() {
                    None
                } else {
                    extract_econtent(&r.data_sign).ok()
                };
                let doc = content
                    .as_deref()
                    .map(parse_doc_summary)
                    .map(|s| s.kind())
                    .unwrap_or_default();
                fields.extend([
                    ("status", r.status.to_string()),
                    ("status_name", check_status_name(r.status).into()),
                    ("text", r.error_message.clone()),
                    ("id", r.id.clone()),
                    ("id_sign_len", r.id_sign.len().to_string()),
                    ("data_sign_len", r.data_sign.len().to_string()),
                    ("data_doc", doc),
                    ("data_sha256", hex_opt(content.as_deref().map(sha256))),
                ]);
                DelOutcome {
                    ok: r.status == 1,
                    summary: format!(
                        "status={} ({}) text={:?} id={}",
                        r.status,
                        check_status_name(r.status),
                        r.error_message,
                        r.id
                    ),
                }
            }
            Err(e) => {
                fields.push(("error", e.clone()));
                DelOutcome {
                    ok: false,
                    summary: format!("NO ANSWER: {e}"),
                }
            }
        };
        self.note(&fields);
        Ok(out)
    }
}

/// Close from what the SERVER holds: `lastChk`; an END by key 1 if an offline session is
/// open and `may_send_end`; a Z with `run.z_totals(None)` (set `z_totals_override` first).
/// Returns (closed, state for the LEFT line, last fiscal id).
async fn lean_close(
    run: &mut Run,
    may_send_end: bool,
    label: &str,
    z_kind: Option<DocKind>,
) -> (bool, String, Option<String>) {
    let Ok(l) = run.last(&format!("{label}: what the server holds")).await else {
        return (false, "UNKNOWN (lastChk failed)".into(), None);
    };
    let mut last_id = Some(l.id.clone());
    let Some((shift_open, session_open)) = open_from_last(l.data_sign_len, l.summary.as_ref())
    else {
        return (
            false,
            "UNKNOWN (the last document cannot be read)".into(),
            last_id,
        );
    };
    if !shift_open && !session_open {
        return (
            true,
            "CLOSED (the server's last document is not inside a shift)".into(),
            last_id,
        );
    }
    run.expected_tip = l.tip;
    run.last_accepted_di = l.summary.as_ref().and_then(|s| s.di);
    if session_open {
        if !may_send_end {
            return (
                false,
                "OPEN, offline session OPEN (no END allowed here)".into(),
                last_id,
            );
        }
        let end = match run.next_doc(DocKind::End, None).await {
            Ok(b) => b,
            Err(e) => {
                return (
                    false,
                    format!("OPEN, offline session OPEN (END: {e})"),
                    last_id,
                )
            }
        };
        match run.send(&format!("{label}: END (key 1)"), &end).await {
            Ok(SendOutcome {
                answer: Answer::Ok(ack),
                ..
            }) => {
                run.expected_tip = Some(end.unsigned_sha);
                run.last_accepted_di = Some(end.di);
                last_id = Some(ack.id);
            }
            _ => {
                return (
                    false,
                    "OPEN, offline session OPEN (the closing END was not accepted)".into(),
                    last_id,
                )
            }
        }
    }
    let z = z_kind.unwrap_or_else(|| {
        let (sum_kop, sell_count) = run.z_totals(None);
        DocKind::Z {
            z_no: run.z_number,
            sum_kop,
            sell_count,
        }
    });
    let what = format!("{z:?}");
    let built = match run.next_doc(z, None).await {
        Ok(b) => b,
        Err(e) => return (false, format!("OPEN (Z not built: {e})"), last_id),
    };
    match run.send(&format!("{label}: Z (key 1)"), &built).await {
        Ok(SendOutcome {
            answer: Answer::Ok(ack),
            ..
        }) => (true, format!("CLOSED by the Z {what}"), Some(ack.id)),
        _ => (false, "OPEN (the Z was not accepted)".into(), last_id),
    }
}

/// The LEFT and VERDICT lines of E41 / E42, the cleanup hint if needed, and the asserts.
fn revoke_finish(
    run: &mut Run,
    name: &str,
    closed: bool,
    state: &str,
    last_id: Option<String>,
    steps: &[String],
    body: &Result<Result<(), String>, Box<dyn std::any::Any + Send>>,
) {
    let body_outcome = match body {
        Ok(Ok(())) => "completed".to_string(),
        Ok(Err(e)) => format!("stopped: {e}"),
        Err(_) => "panicked".to_string(),
    };
    run.note(&[
        ("event", "LEFT".into()),
        ("shift", state.into()),
        ("z_number", run.z_number.to_string()),
        ("last_fiscal_id", last_id.unwrap_or_default()),
        ("messages_used", format!("{}/{}", run.rpcs, run.cap)),
        (
            "documents_sent",
            format!("{}/{}", run.docs_sent, run.doc_cap.unwrap_or_default()),
        ),
    ]);
    run.note(&[
        ("event", "VERDICT".into()),
        ("body", body_outcome.clone()),
        (
            "register",
            if closed { "CLOSED" } else { "NOT CLOSED" }.into(),
        ),
        ("steps", steps.join(" | ")),
    ]);
    if !closed {
        let (sum, count) = run.z_totals(None);
        run.note(&[
            ("event", "REGISTER_NOT_CLOSED".into()),
            ("state", state.into()),
            (
                "close_by_hand",
                format!(
                    "{ENV_EXPERIMENT}=live_close_leftover_shift {ENV_Z_NO}={} {ENV_Z_SUM_KOP}={sum} \
                     {ENV_Z_SELL_COUNT}={count}",
                    run.z_number
                ),
            ),
        ]);
    }
    assert!(
        closed,
        "{name}: the register is NOT confirmed closed ({state})"
    );
    assert!(matches!(body, Ok(Ok(()))), "{name}: body {body_outcome}");
}

/// What E41 recorded.
#[derive(Default)]
struct E41Rec {
    steps: Vec<String>,
    /// Sales the server took (S1, then S2 or S2'), and whether each was then deleted.
    held: Vec<(&'static str, Option<String>, bool)>,
}

impl E41Rec {
    /// (sum, count) of the accepted sales, the deleted ones left out or not.
    fn totals(&self, leave_out_deleted: bool) -> (i64, u32) {
        let n = self
            .held
            .iter()
            .filter(|(_, _, deleted)| !(leave_out_deleted && *deleted))
            .count() as u32;
        (SALE_SUM_KOP * i64::from(n), n)
    }
}

/// **E41 — `delLastChk` after an accepted sale** (and `delLastChkId`, and "only once").
///
/// Key 1 only.  Preflight as the others (shift closed, online; Z number = the tip's Z + 1
/// or `PRRO_LIVE_EXPERIMENT_Z_NO`).  Messages ([`e41_plan`]; cap 14, 6 documents):
/// `statusRro`, `lastChk`; SHIFT_OPEN (DI 0); S1 1.00 cash (DI 1, `<MAC>` = H(shift open));
/// **`delLastChk`** (answer verbatim); `lastChk` — is the tip S1 or the shift open?; S2 1.00
/// cash (DI 2) chained from **H(shift open)**, as if S1 never existed; only if S2 is refused,
/// S2' (DI 2) chained from **H(S1)**; **`delLastChk` again**; **`delLastChkId`** with the id
/// of the accepted S2 / S2'; then `lastChk` + a Z chained from the server's tip with the
/// sales it should still hold (deleted ones left out); if that Z is refused, `lastChk` + a
/// cleanup Z with every accepted sale.  An unclear answer stops the documents and goes to
/// that closing.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e41_del_last_check_after_a_sale() {
    let Some(mut run) = Run::arm("live_e41_del_last_check_after_a_sale") else {
        return;
    };
    run.doc_cap = Some(E41_DOC_CAP);
    run.connect(e41_plan().len() as u32).await;
    run.preflight(false, false).await;
    for (i, (what, key, chain)) in e41_plan().iter().enumerate() {
        run.note(&[
            ("event", "E41_PLAN".into()),
            ("n", (i + 1).to_string()),
            ("message", (*what).into()),
            ("signed_by", (*key).into()),
            ("chained_from", (*chain).into()),
        ]);
    }
    let mut rec = E41Rec::default();
    let body = AssertUnwindSafe(e41_body(&mut run, &mut rec))
        .catch_unwind()
        .await;
    let (mut closed, mut state, mut last_id): (bool, String, Option<String>) =
        (true, "CLOSED (no shift was opened)".into(), None);
    if run.shift_open_sent {
        run.z_totals_override = Some(rec.totals(true));
        (closed, state, last_id) =
            lean_close(&mut run, false, "E41 Z with the deletes", None).await;
        if !closed && state.starts_with("OPEN (the Z") {
            run.z_totals_override = Some(rec.totals(false));
            (closed, state, last_id) = lean_close(&mut run, false, "E41 cleanup Z", None).await;
        }
    }
    rec.steps.push(format!("closing: {state}"));
    revoke_finish(&mut run, "E41", closed, &state, last_id, &rec.steps, &body);
}

async fn e41_body(run: &mut Run, rec: &mut E41Rec) -> Result<(), String> {
    run.open_shift().await?;
    let h_open = run
        .expected_tip
        .ok_or("internal: no tip after the shift open")?;
    rec.steps.push("SHIFT_OPEN: accepted".into());
    // S1.
    let s1 = run
        .build_doc(DocKind::Sale, 1, chrono::Utc::now(), Some(h_open), None)
        .await?;
    let out = run.send("E41 sale S1", &s1).await?;
    rec.steps
        .push(format!("S1: {}", answer_summary(&out.answer)));
    let Answer::Ok(ack) = out.answer else {
        return Err("S1 was not accepted; nothing to delete".into());
    };
    rec.held.push(("S1", Some(ack.id), false));
    // delLastChk.
    let del = run.del_last("E41 delLastChk after S1", None).await?;
    rec.steps.push(format!("delLastChk: {}", del.summary));
    if del.ok {
        rec.held[0].2 = true;
    }
    // Where is the tip now?
    let tip = match run.last("E41 after the delete").await {
        Ok(l) => match l.tip {
            Some(t) if t == s1.unsigned_sha => "S1",
            Some(t) if t == h_open => "the shift open",
            Some(_) => "another document",
            None => "unreadable",
        },
        Err(_) => "lastChk failed",
    };
    rec.steps.push(format!("tip after the delete: {tip}"));
    run.note(&[
        ("event", "E41_TIP_AFTER_DELETE".into()),
        ("tip_is", tip.into()),
    ]);
    // S2 from the shift open; S2' from S1 if refused.
    let mut s2_id = None;
    for (label, prev) in [
        ("S2 chained from the shift open", h_open),
        ("S2' chained from S1", s1.unsigned_sha),
    ] {
        let b = run
            .build_doc(DocKind::Sale, 2, chrono::Utc::now(), Some(prev), None)
            .await?;
        let out = run.send(&format!("E41 {label}"), &b).await?;
        rec.steps
            .push(format!("{label}: {}", answer_summary(&out.answer)));
        match out.answer {
            Answer::Ok(ack) => {
                rec.held.push(("S2", Some(ack.id.clone()), false));
                s2_id = Some(ack.id);
                break;
            }
            Answer::Refused { .. } => continue,
            Answer::Other(_) => return Err(format!("{label}: no clear answer")),
        }
    }
    // delLastChk again: the protocol allows it once.
    let del2 = run.del_last("E41 delLastChk a second time", None).await?;
    rec.steps
        .push(format!("second delLastChk: {}", del2.summary));
    if del2.ok {
        if let Some(last) = rec.held.last_mut() {
            last.2 = true;
        }
    }
    // delLastChkId with S2's id.
    match s2_id {
        Some(id) => {
            let del3 = run
                .del_last("E41 delLastChkId with S2's id", Some(id))
                .await?;
            rec.steps.push(format!("delLastChkId: {}", del3.summary));
            if del3.ok {
                if let Some(last) = rec.held.last_mut() {
                    last.2 = true;
                }
            }
        }
        None => rec
            .steps
            .push("delLastChkId: NOT SENT (no S2 was accepted)".into()),
    }
    Ok(())
}

/// What E42 recorded.
#[derive(Default)]
struct E42Rec {
    steps: Vec<String>,
    /// Sales the server holds per the answers: S1 (until deleted), S1'.
    held: u32,
    /// A BEGIN was accepted or got no clear answer: the closing may send an END.
    session_maybe_open: bool,
}

/// **E42 — a lost answer, then offline while the server holds the "lost" sale.**
///
/// Key 1 only.  Codes: `PRRO_LIVE_EXPERIMENT_OFFLINE_CODES` (≥3) or `PRRO_LIVE_EXPERIMENT_
/// ALLOW_CODE_REQUEST=1` (ONE request for 3, before the shift).  Messages ([`e42_plan`];
/// cap 15 with the request, 13 without; 9 documents): `statusRro`, `lastChk`; [T=112 SIZE 3
/// + `lastChk`]; SHIFT_OPEN (DI 0); S1 1.00 cash (DI 1) — accepted, its answer then IGNORED
/// as WebCheck would after a lost answer; **BEGIN A** (DI 2, code 1) chained from H(shift
/// open), the last document "we know" — E2 says `-12` naming H(S1); only if A is refused:
/// **`delLastChk`** (revoke S1), and if that is accepted **BEGIN B** (DI 2, code 2) chained
/// from H(shift open) again; then the re-issued offline S1' (S1's content, DI 3, code 3)
/// chained from the accepted BEGIN; END (DI 4, bare `<MAC>`); Z (DI 5) with the sales the
/// server holds (S1' only when S1 was deleted).  Any other unexpected answer stops the
/// documents; the closing then reads `lastChk` and sends an END (if a session is open) and
/// a Z.  The LEFT line says if a session could not be ended.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e42_lost_answer_then_offline() {
    let Some(mut run) = Run::arm("live_e42_lost_answer_then_offline") else {
        return;
    };
    let source = codes_source_env(3);
    let request = matches!(source, CodesSource::Request(_));
    run.doc_cap = Some(E42_DOC_CAP);
    run.connect(e42_plan(request).len() as u32).await;
    run.preflight(false, false).await;
    for (i, (what, key, chain)) in e42_plan(request).iter().enumerate() {
        run.note(&[
            ("event", "E42_PLAN".into()),
            ("n", (i + 1).to_string()),
            ("message", (*what).into()),
            ("signed_by", (*key).into()),
            ("chained_from", (*chain).into()),
        ]);
    }
    let mut rec = E42Rec::default();
    let body = AssertUnwindSafe(e42_body(&mut run, source, &mut rec))
        .catch_unwind()
        .await;
    let done = matches!(body, Ok(Ok(())));
    let (closed, state, last_id) = if done {
        (
            true,
            "CLOSED by the experiment's Z".to_string(),
            run.server_last_id.clone(),
        )
    } else if run.shift_open_sent {
        run.z_totals_override = Some((SALE_SUM_KOP * i64::from(rec.held), rec.held));
        lean_close(&mut run, rec.session_maybe_open, "E42 closing", None).await
    } else {
        (true, "CLOSED (no shift was opened)".to_string(), None)
    };
    rec.steps.push(format!("closing: {state}"));
    revoke_finish(&mut run, "E42", closed, &state, last_id, &rec.steps, &body);
}

async fn e42_send(run: &mut Run, rec: &mut E42Rec, label: &str, b: &Built) -> Result<Sent, String> {
    let out = run.send(label, b).await?;
    rec.steps
        .push(format!("{label}: {}", answer_summary(&out.answer)));
    Ok(match out.answer {
        Answer::Ok(ack) => {
            run.server_last_id = Some(ack.id);
            Sent::Accepted
        }
        Answer::Refused { .. } => Sent::Refused,
        Answer::Other(_) => Sent::Unknown,
    })
}

async fn e42_body(run: &mut Run, source: CodesSource, rec: &mut E42Rec) -> Result<(), String> {
    let codes = match source {
        CodesSource::Given(c) => c,
        CodesSource::Request(_) => run.request_codes(3, 3).await?,
    };
    rec.steps.push(format!("codes: {}", codes.join(",")));
    run.open_shift().await?;
    let h_open = run
        .expected_tip
        .ok_or("internal: no tip after the shift open")?;
    rec.steps.push("SHIFT_OPEN: accepted".into());
    let now = chrono::Utc::now;
    // S1 — accepted, and then its answer is IGNORED: the lost answer.
    let s1 = run
        .build_doc(DocKind::Sale, 1, now(), Some(h_open), None)
        .await?;
    let sent = e42_send(run, rec, "E42 sale S1 (its answer will be IGNORED)", &s1).await?;
    if sent != Sent::Accepted {
        return Err("S1 was not accepted: the premise (the server holds S1) is false".into());
    }
    rec.held = 1;
    // BEGIN A from the shift open (the last document we know).
    let begin_a = run
        .build_doc(
            DocKind::Begin,
            2,
            now(),
            Some(h_open),
            Some(codes[0].clone()),
        )
        .await?;
    // The hash of the BEGIN the server accepted: S1' chains from it.
    let mut begin_hash = begin_a.unsigned_sha;
    let sent = e42_send(
        run,
        rec,
        "E42 BEGIN A chained from the shift open",
        &begin_a,
    )
    .await?;
    match sent {
        Sent::Accepted => rec.session_maybe_open = true,
        Sent::Unknown => {
            rec.session_maybe_open = true;
            return Err("BEGIN A: no clear answer".into());
        }
        Sent::Refused => {
            // Variant B: revoke S1, then BEGIN chained from the shift open again.
            let del = run.del_last("E42 delLastChk (revoke S1)", None).await?;
            rec.steps.push(format!("delLastChk: {}", del.summary));
            if !del.ok {
                return Err("S1 could not be revoked; the server still holds it".into());
            }
            rec.held = 0;
            let begin_b = run
                .build_doc(
                    DocKind::Begin,
                    2,
                    now(),
                    Some(h_open),
                    Some(codes[1].clone()),
                )
                .await?;
            begin_hash = begin_b.unsigned_sha;
            let sent = e42_send(
                run,
                rec,
                "E42 BEGIN B chained from the shift open",
                &begin_b,
            )
            .await?;
            rec.session_maybe_open = sent != Sent::Refused;
            expect(sent, "BEGIN B")?;
        }
    }
    // The re-issued sale S1' (S1's content) offline, then END and Z.
    let s1r = run
        .build_doc(
            DocKind::Sale,
            3,
            now(),
            Some(begin_hash),
            Some(codes[2].clone()),
        )
        .await?;
    let sent = e42_send(run, rec, "E42 re-issued offline sale S1'", &s1r).await?;
    expect(sent, "S1'")?;
    rec.held += 1;
    let end = run
        .build_doc(DocKind::End, 4, now(), Some(s1r.unsigned_sha), None)
        .await?;
    let sent = e42_send(run, rec, "E42 END", &end).await?;
    expect(sent, "END")?;
    rec.session_maybe_open = false;
    let z = DocKind::Z {
        z_no: run.z_number,
        sum_kop: SALE_SUM_KOP * i64::from(rec.held),
        sell_count: rec.held,
    };
    let z = run
        .build_doc(z, 5, now(), Some(end.unsigned_sha), None)
        .await?;
    let sent = e42_send(run, rec, "E42 Z", &z).await?;
    expect(sent, "the Z")
}

// ─── E43–E46 — revoking, delays, code lists, non-sale tips ──────────────────

/// Sign and send ONE document (key 1) with an explicit local number and previous hash;
/// an accepted one is recorded in `held` and moves the tip.  `id_cancel`: a return's
/// reference to its sale (production RETURN).  Anything but an acceptance is an error.
#[allow(clippy::too_many_arguments)]
async fn held_send(
    run: &mut Run,
    held: &mut Held,
    label: &'static str,
    held_kind: HeldKind,
    kind: DocKind,
    di: u32,
    prev: [u8; 32],
    code: Option<String>,
    id_cancel: Option<String>,
) -> Result<HeldDoc, String> {
    let mut b = run
        .build_doc(kind, di, chrono::Utc::now(), Some(prev), code)
        .await?;
    if let Some(id) = id_cancel {
        b.envelope.id_cancel = id;
    }
    let out = run.send(&format!("{} {label}", run.name), &b).await?;
    held.steps
        .push(format!("{label}: {}", answer_summary(&out.answer)));
    match out.answer {
        Answer::Ok(ack) => {
            let doc = HeldDoc {
                label,
                kind: held_kind,
                id: ack.id,
                hash: b.unsigned_sha,
                date_time: b.envelope.date_time,
                revoked: false,
            };
            held.docs.push(doc.clone());
            run.expected_tip = Some(b.unsigned_sha);
            run.last_accepted_di = Some(di);
            if held_kind == HeldKind::Boundary && b.kind == "OFFLINE_BEGIN" {
                held.session_maybe_open = true;
            }
            if b.kind == "OFFLINE_END" {
                held.session_maybe_open = false;
            }
            Ok(doc)
        }
        other => {
            if b.kind == "OFFLINE_BEGIN" && matches!(other, Answer::Other(_)) {
                held.session_maybe_open = true;
            }
            Err(format!("{label} not accepted: {}", answer_summary(&other)))
        }
    }
}

/// `lastChk`, logged with which document the tip is; returns that name.
async fn held_tip(run: &mut Run, held: &mut Held, shift_open: [u8; 32], label: &str) -> String {
    let name = match run.last(label).await {
        Ok(l) => held.tip_name(l.tip, shift_open),
        Err(_) => "lastChk failed".into(),
    };
    run.note(&[
        ("event", "TIP".into()),
        ("label", label.into()),
        ("tip_is", name.clone()),
    ]);
    held.steps.push(format!("{label}: the tip is {name}"));
    name
}

/// The experiment's own Z if it closed the shift; else a Z from what the server holds with
/// the revoked documents left out, and — only if that Z is refused and something was
/// revoked — a cleanup Z with everything accepted.
async fn close_with_held(
    run: &mut Run,
    held: &Held,
    label: &str,
) -> (bool, String, Option<String>) {
    if let Some(id) = &held.z_id {
        return (
            true,
            "CLOSED by the experiment's Z".into(),
            Some(id.clone()),
        );
    }
    if !run.shift_open_sent && !held.session_maybe_open {
        return (true, "CLOSED (no shift was opened)".into(), None);
    }
    let first = held.z(run.z_number, true);
    let (closed, state, last_id) = lean_close(
        run,
        held.session_maybe_open,
        &format!("{label} Z (revoked left out)"),
        Some(first),
    )
    .await;
    if closed || !state.starts_with("OPEN (the Z") || !held.any_revoked() {
        return (closed, state, last_id);
    }
    let cleanup = held.z(run.z_number, false);
    lean_close(run, false, &format!("{label} cleanup Z"), Some(cleanup)).await
}

/// The plan, one line per message, before anything is sent.
fn note_plan(run: &mut Run, event: &str, plan: &[(&str, &str, &str)]) {
    for (i, (what, key, chain)) in plan.iter().enumerate() {
        run.note(&[
            ("event", event.into()),
            ("n", (i + 1).to_string()),
            ("message", (*what).into()),
            ("signed_by", (*key).into()),
            ("chained_from", (*chain).into()),
        ]);
    }
}

/// **E43 — `delLastChkId` on the live tip** (key 1; cap 16 messages, 6 documents).
///
/// Shift open; S1 (DI 1) → **`delLastChkId(id1)`** (logged; a refusal such as `-1 Invalid
/// type chk` is logged and the run goes on); `lastChk` — is the tip the shift open?; S2
/// (DI 2) chained from the shift open if the server's tip is the shift open, from S1 if it
/// is S1; S3 (DI 3) from S2; **`delLastChkId(id of S2)`** — S2 is NOT the last document;
/// `lastChk`; **`delLastChkId(id of S3)`**; `lastChk`; then `lastChk` + a Z with the sales
/// the answers say remain, and only if that is refused `lastChk` + a cleanup Z.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e43_del_last_check_id_on_the_tip() {
    let Some(mut run) = Run::arm("live_e43_del_last_check_id_on_the_tip") else {
        return;
    };
    run.doc_cap = Some(plan_docs(&e43_plan()));
    run.connect(e43_plan().len() as u32).await;
    run.preflight(false, false).await;
    note_plan(&mut run, "E43_PLAN", &e43_plan());
    let mut held = Held::default();
    let body = AssertUnwindSafe(e43_body(&mut run, &mut held))
        .catch_unwind()
        .await;
    let (closed, state, last_id) = close_with_held(&mut run, &held, "E43").await;
    held.steps.push(format!("closing: {state}"));
    revoke_finish(&mut run, "E43", closed, &state, last_id, &held.steps, &body);
}

async fn e43_body(run: &mut Run, held: &mut Held) -> Result<(), String> {
    run.open_shift().await?;
    let h_open = run
        .expected_tip
        .ok_or("internal: no tip after the shift open")?;
    let s1 = held_send(
        run,
        held,
        "S1",
        HeldKind::Sale,
        DocKind::Sale,
        1,
        h_open,
        None,
        None,
    )
    .await?;
    let del = run
        .del_last("E43 delLastChkId(id of S1, the tip)", Some(s1.id.clone()))
        .await?;
    held.steps
        .push(format!("delLastChkId(S1): {}", del.summary));
    if del.ok {
        held.revoke_id(&s1.id);
    } else if del.summary.contains("Invalid type chk") {
        run.note(&[
            ("event", "E43_SAME_AS_E41".into()),
            (
                "detail",
                "delLastChkId on the live tip refused like E41's: Invalid type chk".into(),
            ),
        ]);
    }
    let tip = held_tip(run, held, h_open, "E43 after delLastChkId(S1)").await;
    let prev = match tip.as_str() {
        "the shift open" => h_open,
        "S1" => s1.hash,
        other => return Err(format!("the tip is {other}; S2 is not sent")),
    };
    let s2 = held_send(
        run,
        held,
        "S2",
        HeldKind::Sale,
        DocKind::Sale,
        2,
        prev,
        None,
        None,
    )
    .await?;
    let s3 = held_send(
        run,
        held,
        "S3",
        HeldKind::Sale,
        DocKind::Sale,
        3,
        s2.hash,
        None,
        None,
    )
    .await?;
    for (target, label) in [
        (&s2, "E43 delLastChkId(id of S2, NOT the last)"),
        (&s3, "E43 delLastChkId(id of S3)"),
    ] {
        let del = run.del_last(label, Some(target.id.clone())).await?;
        held.steps.push(format!("{label}: {}", del.summary));
        if del.ok {
            held.revoke_id(&target.id);
        }
        held_tip(run, held, h_open, &format!("{label}: then")).await;
    }
    Ok(())
}

/// The LEFT line of a phase that leaves the shift OPEN on purpose (E44 `open` and
/// `after_wait`), with what the next phase needs.
fn left_open_on_purpose(run: &mut Run, sale: &HeldDoc, shift_sales: u32, next: &str) {
    run.note(&[
        ("event", "LEFT".into()),
        ("shift", format!("OPEN (on purpose, for {next})")),
        ("sale", sale.label.into()),
        ("sale_id", sale.id.clone()),
        ("sale_hash", hex_lower(&sale.hash)),
        ("sale_ts", sale.date_time.to_string()),
        ("z_number", run.z_number.to_string()),
        ("shift_sales", shift_sales.to_string()),
        ("messages_used", format!("{}/{}", run.rpcs, run.cap)),
        (
            "next",
            format!(
                "{ENV_E44_PHASE}={next} {ENV_E44_TIP}={} {ENV_SHIFT_SALES}={shift_sales} {ENV_Z_NO}={}",
                hex_lower(&sale.hash),
                run.z_number
            ),
        ),
    ]);
}

/// **E44 — revoke after a delay**, three phases (`PRRO_LIVE_EXPERIMENT_E44_PHASE`), key 1.
///
/// * `open` (cap 8, 4 documents): shift open; S1 1.00 cash; the shift is LEFT OPEN on
///   purpose — the LEFT line prints S1's id, hash, time and what `after_wait` needs.
/// * `after_wait` (cap 9, 3 documents): needs `PRRO_LIVE_EXPERIMENT_E44_TIP` (S1's hash),
///   `PRRO_LIVE_EXPERIMENT_SHIFT_SALES`, `PRRO_LIVE_EXPERIMENT_Z_NO`; refuses unless the
///   shift is open, the register online and the server's tip that hash.  **`delLastChk`**
///   (with the seconds since the sale's own `<TS>`), `lastChk` (has the tip moved back?),
///   S2 1.00 cash chained from the server's tip after the delete — then LEFT OPEN again.
/// * `finish` (cap 8, 2 documents): the same checks for S2; `delLastChk`, `lastChk`, then
///   `lastChk` + a Z with the sales that remain (cleanup Z after a refusal).
/// A phase that fails after its own shift open closes the shift (`open`), and an
/// `after_wait` whose S2 is refused closes it too.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e44_revoke_after_a_delay() {
    let Some(mut run) = Run::arm("live_e44_revoke_after_a_delay") else {
        return;
    };
    let phase = variant_env(ENV_E44_PHASE, E44_PHASES);
    let plan = e44_plan(phase);
    run.doc_cap = Some(plan_docs(&plan));
    if phase == "open" {
        run.connect(plan.len() as u32).await;
        run.preflight(false, false).await;
        note_plan(&mut run, "E44_PLAN", &plan);
        let mut held = Held::default();
        let body = AssertUnwindSafe(e44_open(&mut run, &mut held))
            .catch_unwind()
            .await;
        if let (Ok(Ok(())), Some(s1)) = (&body, held.docs.first().cloned()) {
            left_open_on_purpose(&mut run, &s1, 1, "after_wait");
            return;
        }
        let (closed, state, last_id) = close_with_held(&mut run, &held, "E44 open").await;
        revoke_finish(
            &mut run,
            "E44 open",
            closed,
            &state,
            last_id,
            &held.steps,
            &body,
        );
        return;
    }
    let tip = hash_checked(env(ENV_E44_TIP).as_deref())
        .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    let sales_before = shift_sales_checked(env(ENV_SHIFT_SALES).as_deref())
        .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    run.connect(plan.len() as u32).await;
    run.preflight(true, false).await;
    let state_ok = run.server_online == Some(true) && run.expected_tip == Some(tip);
    if !state_ok {
        let why = format!(
            "the server is not as the previous phase left it: online={:?} tip={} (expected {})",
            run.server_online,
            hex_opt(run.expected_tip),
            hex_lower(&tip)
        );
        run.note(&[("event", "REFUSED".into()), ("detail", why.clone())]);
        panic!("REFUSED (nothing fiscal sent): {why}");
    }
    note_plan(&mut run, "E44_PLAN", &plan);
    let mut held = Held::default();
    let mut remaining = sales_before;
    let body = AssertUnwindSafe(e44_revoke(&mut run, &mut held, tip, phase, &mut remaining))
        .catch_unwind()
        .await;
    if phase == "after_wait" {
        if let (Ok(Ok(())), Some(s2)) = (&body, held.docs.last().cloned()) {
            left_open_on_purpose(&mut run, &s2, remaining, "finish");
            return;
        }
    }
    // finish, or an after_wait whose S2 failed: close with the sales that remain.
    let (z_remaining, z_all) = (
        sales_z(run.z_number, remaining),
        sales_z(run.z_number, sales_before),
    );
    let (mut closed, mut state, mut last_id) =
        lean_close(&mut run, false, "E44 Z", Some(z_remaining)).await;
    if !closed && state.starts_with("OPEN (the Z") && remaining != sales_before {
        (closed, state, last_id) = lean_close(&mut run, false, "E44 cleanup Z", Some(z_all)).await;
    }
    held.steps.push(format!("closing: {state}"));
    revoke_finish(&mut run, "E44", closed, &state, last_id, &held.steps, &body);
}

async fn e44_open(run: &mut Run, held: &mut Held) -> Result<(), String> {
    run.open_shift().await?;
    let h_open = run
        .expected_tip
        .ok_or("internal: no tip after the shift open")?;
    held_send(
        run,
        held,
        "S1",
        HeldKind::Sale,
        DocKind::Sale,
        1,
        h_open,
        None,
        None,
    )
    .await?;
    Ok(())
}

async fn e44_revoke(
    run: &mut Run,
    held: &mut Held,
    tip: [u8; 32],
    phase: &str,
    remaining: &mut u32,
) -> Result<(), String> {
    let elapsed = seconds_since(run.server_last_ts.as_deref(), chrono::Utc::now());
    let del = run
        .del_last(
            &format!(
                "E44 delLastChk {} s after the sale's time",
                elapsed.unwrap_or(-1)
            ),
            None,
        )
        .await?;
    held.steps.push(format!("delLastChk: {}", del.summary));
    if del.ok {
        *remaining = remaining.saturating_sub(1);
    }
    let last = run.last("E44 after the delete").await?;
    let moved_back = last.tip.is_some() && last.tip != Some(tip);
    let s = last.summary.clone().unwrap_or_default();
    run.note(&[
        ("event", "E44_AFTER_DELETE".into()),
        (
            "seconds_since_sale",
            elapsed.map(|e| e.to_string()).unwrap_or_default(),
        ),
        ("delete_ok", del.ok.to_string()),
        ("tip_moved_back", moved_back.to_string()),
        ("tip_doc", s.kind()),
        ("tip_di", s.di.map(|d| d.to_string()).unwrap_or_default()),
        ("tip", hex_opt(last.tip)),
    ]);
    held.steps
        .push(format!("tip moved back: {moved_back} ({})", s.kind()));
    if phase != "after_wait" {
        return Ok(());
    }
    let (prev, di) = match (last.tip, s.di) {
        (Some(t), Some(d)) => (t, d + 1),
        _ => return Err("the tip after the delete cannot be read; S2 is not sent".into()),
    };
    held_send(
        run,
        held,
        "S2",
        HeldKind::Sale,
        DocKind::Sale,
        di,
        prev,
        None,
        None,
    )
    .await?;
    *remaining += 1;
    Ok(())
}

/// **E45 — what a code request returns** (key 1; needs
/// `PRRO_LIVE_EXPERIMENT_ALLOW_CODE_REQUEST=1`; cap 16 messages, 7 documents).
///
/// Code request 1 (SIZE 3) + `lastChk`; code request 2 (SIZE 3) + `lastChk` — each logged as
/// a count, the first 5 and the last 2 codes, and request 2 against request 1 (identical?,
/// counts and samples of the difference), never a whole list; shift open; offline BEGIN
/// with the FIRST code of list 2; one offline sale with the SECOND; END; code request 3
/// (SIZE 3) + `lastChk` — the count, whether the two used codes are gone, whether new codes
/// appeared (a refusal is logged and the run goes on); Z (1 sale).  After an unexpected
/// answer: `lastChk`, an END if a session is open, a Z.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e45_what_a_code_request_returns() {
    let Some(mut run) = Run::arm("live_e45_what_a_code_request_returns") else {
        return;
    };
    if env(ENV_ALLOW_CODE_REQUEST).as_deref() != Some("1") {
        panic!("REFUSED before any message: E45 needs {ENV_ALLOW_CODE_REQUEST}=1");
    }
    run.codes_sample_only = true;
    run.doc_cap = Some(plan_docs(&e45_plan()));
    run.connect(e45_plan().len() as u32).await;
    run.preflight(false, false).await;
    note_plan(&mut run, "E45_PLAN", &e45_plan());
    let mut held = Held::default();
    let body = AssertUnwindSafe(e45_body(&mut run, &mut held))
        .catch_unwind()
        .await;
    let (closed, state, last_id) = close_with_held(&mut run, &held, "E45").await;
    held.steps.push(format!("closing: {state}"));
    revoke_finish(&mut run, "E45", closed, &state, last_id, &held.steps, &body);
}

async fn e45_body(run: &mut Run, held: &mut Held) -> Result<(), String> {
    let first = run.request_codes(3, 2).await?;
    run.note(&[
        ("event", "E45_CODES".into()),
        ("request", "1".into()),
        ("codes", code_sample(&first)),
    ]);
    let second = run.request_codes(3, 2).await?;
    let (gone, new) = code_diff(&first, &second);
    run.note(&[
        ("event", "E45_CODES".into()),
        ("request", "2".into()),
        ("codes", code_sample(&second)),
        ("identical_to_1", (first == second).to_string()),
        ("vs_1", diff_summary(&gone, &new)),
    ]);
    held.steps.push(format!(
        "codes: {} then {} (identical {})",
        first.len(),
        second.len(),
        first == second
    ));
    run.open_shift().await?;
    let h_open = run
        .expected_tip
        .ok_or("internal: no tip after the shift open")?;
    let (c1, c2) = (second[0].clone(), second[1].clone());
    let begin = held_send(
        run,
        held,
        "BEGIN",
        HeldKind::Boundary,
        DocKind::Begin,
        1,
        h_open,
        Some(c1.clone()),
        None,
    )
    .await?;
    let sale = held_send(
        run,
        held,
        "offline sale",
        HeldKind::Sale,
        DocKind::Sale,
        2,
        begin.hash,
        Some(c2.clone()),
        None,
    )
    .await?;
    held_send(
        run,
        held,
        "END",
        HeldKind::Boundary,
        DocKind::End,
        3,
        sale.hash,
        None,
        None,
    )
    .await?;
    match run.request_codes(3, 0).await {
        Ok(third) => {
            let (gone, new) = code_diff(&second, &third);
            let used_gone = !third.contains(&c1) && !third.contains(&c2);
            run.note(&[
                ("event", "E45_CODES".into()),
                ("request", "3".into()),
                ("codes", code_sample(&third)),
                ("used_codes_gone", used_gone.to_string()),
                ("vs_2", diff_summary(&gone, &new)),
            ]);
            held.steps.push(format!(
                "codes 3: {} (used gone {used_gone}, new {})",
                third.len(),
                new.len()
            ));
        }
        Err(e) => {
            run.note(&[
                ("event", "E45_CODES".into()),
                ("request", "3".into()),
                ("refused", e.clone()),
            ]);
            held.steps.push(format!("code request 3: {e}"));
        }
    }
    let z = held.z(run.z_number, true);
    let b = run.next_doc(z, None).await?;
    let out = run.send("E45 Z", &b).await?;
    held.steps
        .push(format!("Z: {}", answer_summary(&out.answer)));
    match out.answer {
        Answer::Ok(ack) => {
            held.z_id = Some(ack.id);
            Ok(())
        }
        other => Err(format!("the Z: {}", answer_summary(&other))),
    }
}

/// **E46 — `delLastChk` when the tip is not a sale** (key 1; cap 14 messages, 6 documents).
///
/// Shift open; service deposit 1.00 (DI 1, production `<C T="2">`); **`delLastChk`**;
/// `lastChk` — is the deposit still the tip?; sale 1.00 cash (DI 2) chained from the
/// server's tip; its cash RETURN (DI 3, production `<C T="1">`, envelope `id_cancel` = the
/// sale's id); **`delLastChk`**; `lastChk` — which document is the tip?; then `lastChk` + a
/// Z with what the answers say remains (deposit `<IO>`, sales, returns), and only if that
/// is refused `lastChk` + a cleanup Z with everything accepted.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e46_del_last_check_after_non_sales() {
    let Some(mut run) = Run::arm("live_e46_del_last_check_after_non_sales") else {
        return;
    };
    run.doc_cap = Some(plan_docs(&e46_plan()));
    run.connect(e46_plan().len() as u32).await;
    run.preflight(false, false).await;
    note_plan(&mut run, "E46_PLAN", &e46_plan());
    let mut held = Held::default();
    let body = AssertUnwindSafe(e46_body(&mut run, &mut held))
        .catch_unwind()
        .await;
    let (closed, state, last_id) = close_with_held(&mut run, &held, "E46").await;
    held.steps.push(format!("closing: {state}"));
    revoke_finish(&mut run, "E46", closed, &state, last_id, &held.steps, &body);
}

async fn e46_body(run: &mut Run, held: &mut Held) -> Result<(), String> {
    run.open_shift().await?;
    let h_open = run
        .expected_tip
        .ok_or("internal: no tip after the shift open")?;
    let dep = held_send(
        run,
        held,
        "deposit",
        HeldKind::Deposit,
        DocKind::ServiceIn { amount_kop: 100 },
        1,
        h_open,
        None,
        None,
    )
    .await?;
    let del = run
        .del_last("E46 delLastChk after the deposit", None)
        .await?;
    held.steps
        .push(format!("delLastChk after the deposit: {}", del.summary));
    if del.ok {
        held.revoke_last();
    }
    let tip = held_tip(run, held, h_open, "E46 after the first delLastChk").await;
    let prev = match tip.as_str() {
        "deposit" => dep.hash,
        "the shift open" => h_open,
        other => return Err(format!("the tip is {other}; the sale is not sent")),
    };
    let sale = held_send(
        run,
        held,
        "sale",
        HeldKind::Sale,
        DocKind::Sale,
        2,
        prev,
        None,
        None,
    )
    .await?;
    held_send(
        run,
        held,
        "return",
        HeldKind::Return,
        DocKind::Return,
        3,
        sale.hash,
        None,
        Some(sale.id.clone()),
    )
    .await?;
    let del = run
        .del_last("E46 delLastChk after the return", None)
        .await?;
    held.steps
        .push(format!("delLastChk after the return: {}", del.summary));
    if del.ok {
        held.revoke_last();
    }
    held_tip(run, held, h_open, "E46 after the second delLastChk").await;
    Ok(())
}

// ─── E48 — an offline Z, then an offline shift open, in ONE offline session ─

/// What E48 recorded, for its STATE, LEFT and VERDICT lines.
#[derive(Default)]
struct E48Rec {
    steps: Vec<String>,
    /// Every document the body sent, in order.
    sent: Vec<E48Sent>,
    /// The server's tip at preflight, and after the codes step (the code request, if any).
    preflight_tip: Option<[u8; 32]>,
    pre_package_tip: Option<[u8; 32]>,
    codes_returned: Option<usize>,
    codes_used: Vec<String>,
    /// `statusRro` right after the body: (shift open, online).
    status_after: Option<(bool, bool)>,
    cleanup: Option<E48Cleanup>,
    /// Every Z the cleanup sent: `label NO=n: answer`.
    z_answers: Vec<String>,
}

impl E48Rec {
    fn outcome(&self, d: E48Doc) -> Option<Sent> {
        self.sent.iter().find(|s| s.doc == d).map(|s| s.sent)
    }

    /// In words: accepted / refused / no clear answer (with the answer) / not sent.
    fn answer(&self, d: E48Doc) -> String {
        match self.sent.iter().find(|s| s.doc == d) {
            Some(s) => match s.sent {
                Sent::Accepted => format!("accepted {}", s.answer),
                Sent::Refused => format!("refused {}", s.answer),
                Sent::Unknown => format!("no clear answer {}", s.answer),
            },
            None => "not sent".into(),
        }
    }
}

/// Send one of E48's documents (exactly one `sendChkV2`) and record what became of it.
async fn e48_send(run: &mut Run, rec: &mut E48Rec, doc: E48Doc, b: &Built) -> Result<Sent, String> {
    let sent = run.send_doc(&format!("E48 {}", doc.label()), b).await?;
    rec.sent.push(E48Sent {
        doc,
        hash: b.unsigned_sha,
        sent,
        answer: run.last_answer.clone(),
    });
    rec.steps
        .push(format!("{}: {}", doc.label(), run.last_answer));
    Ok(sent)
}

async fn e48_body(run: &mut Run, source: CodesSource, rec: &mut E48Rec) -> Result<(), String> {
    let now = chrono::Utc::now;
    // 2. Shift 1, online, chained from the server's tip.
    let open1 = run
        .build_doc(DocKind::ShiftOpen, 0, now(), run.expected_tip, None)
        .await?;
    run.shift_open_sent = true;
    expect(
        e48_send(run, rec, E48Doc::Open1, &open1).await?,
        "the online SHIFT_OPEN",
    )?;
    // 3. One online sale, so shift 1 holds an online receipt before the outage.
    let s0 = run.next_doc(DocKind::Sale, None).await?;
    expect(
        e48_send(run, rec, E48Doc::Sale0, &s0).await?,
        "the online sale",
    )?;
    // 4. The codes: given, or ONE request (`SIZE` = the desired pool, E45/E47); a request
    //    moves the tip, which the package then chains from.
    let codes = run.codes_for(source, E48_CODES).await;
    rec.pre_package_tip = run.expected_tip;
    let codes = codes.inspect_err(|e| rec.steps.push(format!("codes: {e}")))?;
    rec.codes_returned = Some(codes.len());
    rec.codes_used = codes[..E48_CODES].to_vec();
    run.note(&[
        ("event", "E48_CODES".into()),
        ("returned", codes.len().to_string()),
        ("used", rec.codes_used.join(",")),
    ]);
    rec.steps.push(format!(
        "codes: {} returned, used {}",
        codes.len(),
        rec.codes_used.join(",")
    ));
    // 5. The package, built and signed locally before any of it is sent.
    let tip = run
        .expected_tip
        .ok_or("internal: no tip before the package")?;
    let (ts, dt) = kyiv_ts(now());
    let pkg = e48_package(
        &run.fiscal_number,
        &run.tn,
        &ts,
        tip,
        run.next_di(),
        run.z_number,
        &codes,
    )?;
    let mut built = Vec::new();
    for d in &pkg {
        let (kind, wire_local_number, check_type) = wire_shape(&d.kind, d.di);
        let b = run
            .sign(
                kind,
                d.xml.clone(),
                d.di,
                wire_local_number,
                Some(d.prev),
                check_type,
                Some(d.code.clone()),
                Some(d.code.clone()),
                dt,
            )
            .await?;
        run.note(&[
            ("event", "E48_PACKAGE".into()),
            ("doc", d.doc.label().into()),
            ("di", d.di.to_string()),
            ("wire_local_number", wire_local_number.to_string()),
            ("code", d.code.clone()),
            ("prev", hex_lower(&d.prev)),
            ("unsigned_sha256", hex_lower(&d.hash)),
        ]);
        built.push(b);
    }
    // 6. Deliver one by one; nothing that depends on a document not taken is sent.
    for (d, b) in pkg.iter().zip(&built) {
        match e48_send(run, rec, d.doc, b).await? {
            Sent::Accepted => {}
            Sent::Refused => {
                run.note(&[
                    ("event", "E48_STOP".into()),
                    ("doc", d.doc.label().into()),
                    ("answer", run.last_answer.clone()),
                    (
                        "detail",
                        "nothing that depends on it is sent; statusRro + lastChk, then the \
                         cleanup"
                            .into(),
                    ),
                ]);
                return Ok(());
            }
            Sent::Unknown => {
                return Err(format!(
                    "{}: no clear answer; nothing further sent",
                    d.doc.label()
                ))
            }
        }
    }
    // 7. END, as the earlier offline experiments send it (bare `<MAC>` = H(S2), no code).
    let end = run.next_doc(DocKind::End, None).await?;
    match e48_send(run, rec, E48Doc::End, &end).await? {
        Sent::Unknown => Err("END: no clear answer".into()),
        _ => Ok(()),
    }
}

/// The cleanup's END: online-shaped, chained from `tip`, local number `di`.  Returns its hash.
async fn e48_cleanup_end(
    run: &mut Run,
    rec: &mut E48Rec,
    tip: [u8; 32],
    di: u32,
) -> Result<[u8; 32], String> {
    let b = run
        .build_doc(DocKind::End, di, chrono::Utc::now(), Some(tip), None)
        .await?;
    let out = run.send("E48 cleanup END", &b).await?;
    let summary = answer_summary(&out.answer);
    rec.steps.push(format!("cleanup END: {summary}"));
    match out.answer {
        Answer::Ok(_) => Ok(b.unsigned_sha),
        _ => Err(format!("not accepted: {summary}")),
    }
}

/// One Z of `sales` 1.00 cash sales, number `z_no`, chained from `tip`, local number `di`.
#[allow(clippy::too_many_arguments)]
async fn e48_send_z(
    run: &mut Run,
    rec: &mut E48Rec,
    label: &str,
    z_no: u32,
    sales: u32,
    tip: [u8; 32],
    di: u32,
) -> Result<Answer, String> {
    let b = run
        .build_doc(
            sales_z(z_no, sales),
            di,
            chrono::Utc::now(),
            Some(tip),
            None,
        )
        .await?;
    let out = run.send(label, &b).await?;
    let summary = answer_summary(&out.answer);
    rec.steps
        .push(format!("{label} NO={z_no} ({sales} sale(s)): {summary}"));
    rec.z_answers.push(format!("{label} NO={z_no}: {summary}"));
    Ok(out.answer)
}

/// Always runs after the body.  `statusRro` + `lastChk` establish what the server holds;
/// then ([`e48_cleanup_choice`]) an END if an offline session is open, a Z if a shift is
/// open, a fallback Z with the other number after a refusal of that Z's content, and the
/// final `statusRro` + `lastChk`.  Returns whether the register is left closed and online,
/// and the words for the LEFT line.
async fn e48_cleanup(run: &mut Run, rec: &mut E48Rec) -> (bool, String) {
    let status = match run
        .status("E48 after the package: what the server holds")
        .await
    {
        Ok(s) => s,
        Err(e) => {
            return (
                false,
                format!("UNKNOWN (statusRro failed: {e}); nothing sent"),
            )
        }
    };
    rec.status_after = Some((status.open_shift, status.online));
    let last = run.last("E48 after the package: the tip").await.ok();
    let tip = last.as_ref().and_then(|l| l.tip);
    let tip_di = last
        .as_ref()
        .and_then(|l| l.summary.as_ref())
        .and_then(|s| s.di);
    let (held, held_from, tip_is) =
        match e48_held_from_tip(tip, rec.preflight_tip, rec.pre_package_tip, &rec.sent) {
            Some((h, name)) => (h, "the tip", name),
            None => (
                e48_held_by_answers(&rec.sent),
                "the answers (the tip is not one of ours)",
                if tip.is_some() {
                    "another document"
                } else {
                    "unreadable"
                },
            ),
        };
    let expected = e48_expected_state(held);
    let choice = e48_cleanup_choice(held, status.open_shift, status.online, run.z_number);
    rec.cleanup = Some(choice);
    run.note(&[
        ("event", "E48_STATE".into()),
        ("open_shift", status.open_shift.to_string()),
        ("online", status.online.to_string()),
        ("tip_is", tip_is.into()),
        ("held", format!("{held} of {}", E48_DOCS.len())),
        ("held_from", held_from.into()),
        ("expected_open_shift", expected.0.to_string()),
        ("expected_online", expected.1.to_string()),
        (
            "agrees",
            (expected == (status.open_shift, status.online)).to_string(),
        ),
        ("cleanup", choice.describe()),
    ]);
    rec.steps.push(format!(
        "after the body: open_shift={} online={} tip={tip_is}",
        status.open_shift, status.online
    ));
    if !choice.end && choice.z.is_none() {
        // statusRro: no shift open and online.
        return (true, "CLOSED and online: nothing to send".into());
    }
    let (Some(mut tip), Some(mut di)) = (tip, tip_di) else {
        return (
            false,
            "NOT CLOSED: the server's tip cannot be read; nothing sent".into(),
        );
    };
    let mut trouble: Option<String> = None;
    if choice.end {
        match e48_cleanup_end(run, rec, tip, di + 1).await {
            Ok(h) => {
                tip = h;
                di += 1;
            }
            Err(e) => trouble = Some(format!("the offline session is OPEN: the cleanup END {e}")),
        }
    }
    if let (true, Some(z)) = (trouble.is_none(), choice.z) {
        match e48_send_z(run, rec, "E48 cleanup Z", z.z_no, z.sales, tip, di + 1).await {
            Ok(Answer::Ok(_)) => {}
            Ok(Answer::Refused { code, message }) if e48_fallback_after(code) => {
                let fallback = match run.last("E48 before the fallback Z").await {
                    Ok(LastDoc {
                        tip: Some(t),
                        summary: Some(DocSummary { di: Some(d), .. }),
                        ..
                    }) => {
                        e48_send_z(
                            run,
                            rec,
                            "E48 fallback Z (the other number)",
                            z.fallback_z_no,
                            z.sales,
                            t,
                            d + 1,
                        )
                        .await
                    }
                    _ => Err("the tip cannot be read; no fallback Z".into()),
                };
                if !matches!(fallback, Ok(Answer::Ok(_))) {
                    trouble = Some(format!(
                        "the cleanup Z was refused ({code}: {message}) and the fallback Z \
                         was not accepted"
                    ));
                }
            }
            Ok(a) => trouble = Some(format!("the cleanup Z: {}", answer_summary(&a))),
            Err(e) => trouble = Some(format!("the cleanup Z: {e}")),
        }
    }
    let after = run.status("E48 final").await.ok();
    let _ = run.last("E48 final").await;
    let trouble = trouble.unwrap_or_default();
    match after {
        Some(s) if !s.open_shift && s.online => {
            (true, "CLOSED and online (final statusRro)".into())
        }
        Some(s) => (
            false,
            format!(
                "NOT CLOSED: open_shift={} online={} {trouble}",
                s.open_shift, s.online
            ),
        ),
        None => (
            false,
            format!("UNKNOWN (the final statusRro failed) {trouble}"),
        ),
    }
}

/// E48's LEFT and VERDICT lines, and the hint for closing by hand.
fn e48_finish(run: &mut Run, rec: &E48Rec, closed: bool, state: &str, body_outcome: &str) {
    run.note(&[
        ("event", "LEFT".into()),
        ("shift", state.into()),
        ("z_number", run.z_number.to_string()),
        ("messages_used", format!("{}/{}", run.rpcs, run.cap)),
        (
            "documents_sent",
            format!("{}/{}", run.docs_sent, run.doc_cap.unwrap_or_default()),
        ),
    ]);
    let status = rec
        .status_after
        .map(|(o, n)| format!("open_shift={o} online={n}"))
        .unwrap_or_else(|| "statusRro failed".into());
    let status_after_end = if rec.outcome(E48Doc::End) == Some(Sent::Accepted) {
        status
    } else {
        format!("- (the END was not accepted; after the body: {status})")
    };
    let mut z_numbers = vec![format!(
        "offline Z of shift 1 NO={}: {}",
        run.z_number,
        rec.answer(E48Doc::Z1)
    )];
    z_numbers.extend(rec.z_answers.iter().cloned());
    run.note(&[
        ("event", "VERDICT".into()),
        ("offline_z", rec.answer(E48Doc::Z1)),
        ("offline_shift_open_after_the_z", rec.answer(E48Doc::Open2)),
        ("s2", rec.answer(E48Doc::S2)),
        ("end", rec.answer(E48Doc::End)),
        ("status_after_end", status_after_end),
        ("z_numbers", z_numbers.join("; ")),
        (
            "register",
            if closed {
                format!("CLOSED, key 1 free: {state}")
            } else {
                format!("NOT CLOSED: {state}")
            },
        ),
        (
            "codes",
            format!(
                "{} returned, used {}",
                rec.codes_returned
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "-".into()),
                rec.codes_used.join(",")
            ),
        ),
        ("body", body_outcome.into()),
        ("steps", rec.steps.join(" | ")),
    ]);
    if !closed {
        let hint = match rec.cleanup.and_then(|c| c.z) {
            Some(z) => format!(
                "{ENV_EXPERIMENT}=live_close_leftover_shift {ENV_Z_NO}={} {ENV_Z_SUM_KOP}={} \
                 {ENV_Z_SELL_COUNT}={} (it sends an END first if the server reports an offline \
                 session)",
                z.z_no,
                SALE_SUM_KOP * i64::from(z.sales),
                z.sales
            ),
            None => "no shift to close; an open offline session needs an END by hand \
                     (live_close_leftover_shift refuses without an open shift)"
                .into(),
        };
        run.note(&[
            ("event", "REGISTER_NOT_CLOSED".into()),
            ("state", state.into()),
            ("close_by_hand", hint),
        ]);
    }
}

/// **E48 — an offline Z of shift 1 followed by an offline SHIFT_OPEN of shift 2 inside ONE
/// offline session.**  Authorised by the operator on 2026-12-16, for the test server only.
///
/// Why: on the gateway an outage longer than a day stops the register on day 2 — the 24-hour
/// auto-Z closes the shift OFFLINE and the gateway's own shift state machine refuses a new
/// shift until that Z is delivered.  That is the gateway's rule; this asks the server.  E6
/// (a shift opened offline when the server's shift was closed) is the nearest evidence.
///
/// Key 1 only (`PRRO_LIVE_DPS_JKS_PATH`/`_PASS`), past the gateway.  Codes:
/// `PRRO_LIVE_EXPERIMENT_OFFLINE_CODES` (≥5) or `PRRO_LIVE_EXPERIMENT_ALLOW_CODE_REQUEST=1`
/// (ONE request after the online sale, `SIZE` = `PRRO_LIVE_EXPERIMENT_CODE_COUNT`, default 6,
/// ≥5 — the desired pool size, E45/E47; the answer's count and a sample are logged, and the
/// five used).  The first Z's number: `PRRO_LIVE_EXPERIMENT_Z_NO`, else the server's last Z
/// + 1 (preflight); shift 2's Z is that + 1.
///
/// Messages ([`e48_plan`]; cap 20 with the code request, 18 without; 11 documents), the plan
/// and every branch (`E48_PLAN`, `E48_BRANCH`) logged before anything is sent:
/// `statusRro`, `lastChk` (refuses unless no shift is open, online, the tip readable);
/// SHIFT_OPEN of shift 1 (DI 0); online sale S0 1.00 (DI 1); [code request + `lastChk`];
/// the package built and signed locally — offline BEGIN (code 1) → offline sale S1 (code 2)
/// → offline Z of shift 1 (code 3; S0 + S1, 2.00) → offline SHIFT_OPEN of shift 2 (DI 0,
/// code 4) → offline sale S2 (DI 1, code 5), each chained from the one before — delivered
/// one by one; END (bare `<MAC>`) only after S2.  The first document not taken stops the
/// sends (nothing depending on it goes).  Then always: `statusRro` + `lastChk` (what the
/// server holds: the tip names our last document held), an END if an offline session is
/// open, a Z for the shift held open (shift 2: NO + 1 with S2; shift 1: NO with S0 + S1),
/// after a refusal of that Z's content `lastChk` + a Z with the other number, and the final
/// `statusRro` + `lastChk`.  The cleanup's 8 messages and 3 documents are reserved: the body
/// stops at its own share of the cap, never mid-package without the cleanup.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e48_offline_z_then_offline_shift_open() {
    let Some(mut run) = Run::arm("live_e48_offline_z_then_offline_shift_open") else {
        return;
    };
    let source = codes_source_env(E48_CODES);
    let request = matches!(source, CodesSource::Request(_));
    let plan = e48_plan(request);
    let (cap, doc_cap) = (plan.len() as u32, plan_docs(&plan));
    run.codes_sample_only = true;
    run.doc_cap = Some(doc_cap);
    run.connect(cap).await;
    run.preflight(false, false).await;
    note_plan(&mut run, "E48_PLAN", &plan);
    let fallback_lines = {
        let base = e48_cleanup_base(request);
        lines_text(&[base + 4, base + 5])
    };
    for (name, stop) in e48_branches(request) {
        let (lines, cleanup) = e48_branch(stop, request, run.z_number);
        let fallback = match cleanup.z {
            Some(z) => format!(
                "lines {fallback_lines} only if that Z is refused for its content: Z NO={}",
                z.fallback_z_no
            ),
            None => "-".into(),
        };
        run.note(&[
            ("event", "E48_BRANCH".into()),
            ("branch", name.into()),
            ("sends", lines_text(&lines)),
            ("cleanup", cleanup.describe()),
            ("fallback", fallback),
        ]);
    }
    // The body may not use the cleanup's share.
    run.cap = cap - E48_CLEANUP_RPCS;
    run.doc_cap = Some(doc_cap - E48_CLEANUP_DOCS);
    run.note(&[
        ("event", "E48_BUDGET".into()),
        ("body_messages", run.cap.to_string()),
        ("body_documents", (doc_cap - E48_CLEANUP_DOCS).to_string()),
        ("cleanup_messages", E48_CLEANUP_RPCS.to_string()),
        ("cleanup_documents", E48_CLEANUP_DOCS.to_string()),
    ]);
    let mut rec = E48Rec {
        preflight_tip: run.expected_tip,
        ..E48Rec::default()
    };
    let body = AssertUnwindSafe(e48_body(&mut run, source, &mut rec))
        .catch_unwind()
        .await;
    let body_outcome = match &body {
        Ok(Ok(())) => "completed".to_string(),
        Ok(Err(e)) => format!("stopped: {e}"),
        Err(_) => "panicked".to_string(),
    };
    run.note(&[("event", "BODY".into()), ("outcome", body_outcome.clone())]);
    run.cap = cap;
    run.doc_cap = Some(doc_cap);
    let (closed, state) = e48_cleanup(&mut run, &mut rec).await;
    e48_finish(&mut run, &rec, closed, &state, &body_outcome);
    assert!(
        closed,
        "E48: the register is NOT confirmed closed ({state})"
    );
    assert!(matches!(body, Ok(Ok(()))), "E48: body {body_outcome}");
}

// ─── E50 — a day's gap, another cashier, three shifts in ONE offline session ─

/// What E50 recorded, for its STOPPED, VERDICT and FINAL lines.
#[derive(Default)]
struct E50Rec {
    /// The Z number of shift 1 (the preflight's); shift 2 and 3 take + 1 and + 2.
    z1: u32,
    preflight_tip: Option<[u8; 32]>,
    /// Every plan document sent, in order.
    sent: Vec<E50Sent>,
    /// The `E50_STOPPED` line in short, for the verdict.
    stopped: Option<String>,
}

/// Send one plan document (exactly one `sendChkV2`, through [`Run::send_doc`]) and record it.
/// An accepted Z closes its shift for the closing helper: its Z is then the next shift's
/// (number + 1, only that shift's sales).  After an unclear answer, ONE `lastChk`: whether
/// the document is the server's tip decides the same bookkeeping.  The first document not
/// accepted is logged as `E50_STOPPED` with the server's code and text.
async fn e50_send(
    run: &mut Run,
    rec: &mut E50Rec,
    doc: E50Doc,
    ts: &str,
    b: &Built,
) -> Result<Sent, String> {
    let sent = match run.send_doc(&format!("E50 {}", doc.label()), b).await {
        Ok(s) => s,
        Err(e) => {
            run.note(&[
                ("event", "E50_STOPPED".into()),
                ("at", doc.n.to_string()),
                ("doc", doc.label()),
                ("code", "-".into()),
                ("text", format!("not sent: {e}")),
            ]);
            rec.stopped = Some(format!("at=#{} {}: not sent: {e}", doc.n, doc.label()));
            return Err(e);
        }
    };
    rec.sent.push(E50Sent {
        n: doc.n,
        hash: b.unsigned_sha,
        ts: ts.to_string(),
        sent,
        answer: run.last_answer.clone(),
    });
    let held = match sent {
        Sent::Accepted => Some(true),
        Sent::Refused => Some(false),
        Sent::Unknown => run
            .last(&format!("E50 after the unclear answer to #{}", doc.n))
            .await
            .ok()
            .and_then(|l| l.tip)
            .map(|t| t == b.unsigned_sha),
    };
    if sent == Sent::Unknown && held == Some(true) {
        // The server holds it: book it as accepted (the chain, and a sale for the Z).
        run.expected_tip = Some(b.unsigned_sha);
        run.last_accepted_di = Some(b.di);
        if let Some(s) = run
            .sales
            .iter_mut()
            .find(|s| s.unsigned_sha == b.unsigned_sha)
        {
            s.ids.insert("held per the tip".into());
        }
    }
    if held == Some(true) && doc.kind == E50Kind::Z {
        run.z_number += 1;
        run.sales.clear();
    }
    if sent != Sent::Accepted {
        let (code, text) = e50_code_text(&run.last_answer);
        let held_per_tip = match (sent, held) {
            (Sent::Refused, _) => "-",
            (_, Some(true)) => "yes (it is the server's tip)",
            (_, Some(false)) => "no (the server's tip is another document)",
            (_, None) => "unknown (the tip cannot be read)",
        };
        run.note(&[
            ("event", "E50_STOPPED".into()),
            ("at", doc.n.to_string()),
            ("doc", doc.label()),
            (
                "answer",
                if sent == Sent::Refused {
                    "REFUSED"
                } else {
                    "NO_CLEAR_ANSWER"
                }
                .into(),
            ),
            ("code", code),
            ("text", text),
            ("held_per_tip", held_per_tip.into()),
            (
                "detail",
                "nothing further of the plan is sent; the closing helper leaves the register \
                 clean"
                    .into(),
            ),
        ]);
        rec.stopped = Some(format!(
            "at=#{} {}: {}",
            doc.n,
            doc.label(),
            run.last_answer
        ));
    }
    Ok(sent)
}

async fn e50_body(run: &mut Run, rec: &mut E50Rec, pkg: &[E50PkgDoc]) -> Result<(), String> {
    // Everything of days 1-3 signed first, each by its own key, before anything is sent — as
    // a drain finds the documents of an outage.
    let mut built = Vec::new();
    for d in pkg {
        let (kind, wire_local_number, check_type) = wire_shape(&d.kind, d.di);
        run.signer = d.doc.signer;
        let b = run
            .sign(
                kind,
                d.xml.clone(),
                d.di,
                wire_local_number,
                Some(d.prev),
                check_type,
                Some(d.code.clone()),
                Some(d.code.clone()),
                d.dt,
            )
            .await;
        run.signer = Signer::Key1;
        let b = b?;
        run.note(&[
            ("event", "E50_SIGNED".into()),
            ("doc", d.doc.label()),
            ("ts", d.ts.clone()),
            ("di", d.di.to_string()),
            ("wire_local_number", wire_local_number.to_string()),
            ("code", d.code.clone()),
            ("signer_ski", b.signer_ski.clone()),
            ("prev", hex_lower(&d.prev)),
            ("unsigned_sha256", hex_lower(&d.hash)),
        ]);
        built.push(b);
    }
    // Delivered in order; the first one not accepted stops the plan.
    for (d, b) in pkg.iter().zip(&built) {
        if d.doc.kind == E50Kind::Open {
            run.shift_open_sent = true;
        }
        match e50_send(run, rec, d.doc, &d.ts, b).await? {
            Sent::Accepted => {}
            Sent::Refused => return Ok(()),
            Sent::Unknown => {
                return Err(format!(
                    "{}: no clear answer; nothing further sent",
                    d.doc.label()
                ))
            }
        }
    }
    // 10. The END, as the drain mints it: online-shaped (bare `<MAC>` = H(S3), no code),
    //     dated now, key 1.
    let end = run.next_doc(DocKind::End, None).await?;
    let ts = end.envelope.date_time.to_string();
    match e50_send(run, rec, E50_DOCS[E50_DOCS.len() - 1], &ts, &end).await? {
        Sent::Unknown => Err("END: no clear answer".into()),
        _ => Ok(()),
    }
}

/// The plan, the times and every branch's cleanup, logged before anything is sent.
fn e50_note_plan(run: &mut Run, z1: u32, r: chrono::DateTime<chrono::Utc>, pkg: &[E50PkgDoc]) {
    run.note(&[
        ("event", "E50_TIMES".into()),
        ("r_kyiv", kyiv_ts(r).0),
        ("d1_kyiv", kyiv_ts(e50_d1(r)).0),
        (
            "server_last_ts",
            run.server_last_ts.clone().unwrap_or_default(),
        ),
        (
            "z_numbers",
            format!(
                "shift 1 NO={z1}, shift 2 NO={}, shift 3 NO={}",
                z1 + 1,
                z1 + 2
            ),
        ),
        ("key1_ski", run.ski1.clone()),
        ("key2_ski", run.ski2.clone().unwrap_or_default()),
    ]);
    for d in pkg {
        let from = if d.doc.n == 1 {
            "the server's tip".to_string()
        } else {
            format!("H(#{})", d.doc.n - 1)
        };
        run.note(&[
            ("event", "E50_PLAN".into()),
            ("n", d.doc.n.to_string()),
            ("doc", d.doc.label()),
            ("ts", d.ts.clone()),
            ("di", d.di.to_string()),
            ("code", d.code.clone()),
            ("chained_from", from),
        ]);
    }
    let end = E50_DOCS[E50_DOCS.len() - 1];
    run.note(&[
        ("event", "E50_PLAN".into()),
        ("n", end.n.to_string()),
        ("doc", end.label()),
        ("ts", "now (built after #9 is accepted)".into()),
        ("di", end.di(0).to_string()),
        ("code", "- (bare <MAC>, no id_offline)".into()),
        ("chained_from", "H(#9)".into()),
    ]);
    run.note(&[
        ("event", "E50_PLAN".into()),
        ("n", "closing".into()),
        (
            "doc",
            "statusRro; lastChk + END from the server's tip if OFFLINE; <=3 lastChk; Z of the \
             shift open (key 1); statusRro; lastChk"
                .into(),
        ),
        ("ts", "now".into()),
    ]);
    for held in 0..=E50_DOCS.len() {
        let branch = match E50_DOCS.get(held) {
            Some(d) => format!("refused at {}", d.label()),
            None => "all accepted".into(),
        };
        run.note(&[
            ("event", "E50_BRANCH".into()),
            ("branch", branch),
            ("cleanup", e50_cleanup(held, z1)),
        ]);
    }
    run.note(&[
        ("event", "E50_BUDGET".into()),
        ("messages", E50_CAP.to_string()),
        ("documents", E50_DOC_CAP.to_string()),
    ]);
}

/// E50's VERDICT and its last line — what the server reports; returns whether the register
/// is left clean (no shift open, online, per the last `statusRro`).
fn e50_finish(run: &mut Run, rec: &E50Rec, closed: bool, body_outcome: &str) -> bool {
    let z1 = rec.z1;
    let mut v: Vec<(&str, String)> = vec![("event", "E50_VERDICT".into())];
    v.extend(e50_verdict(&rec.sent));
    v.extend([
        ("stopped", rec.stopped.clone().unwrap_or_else(|| "-".into())),
        (
            "z_numbers",
            format!(
                "shift 1 NO={z1}, shift 2 NO={}, shift 3 NO={}",
                z1 + 1,
                z1 + 2
            ),
        ),
        ("key1_ski", run.ski1.clone()),
        ("key2_ski", run.ski2.clone().unwrap_or_default()),
        (
            "steps",
            rec.sent
                .iter()
                .map(|s| format!("#{}: {}", s.n, s.answer))
                .collect::<Vec<_>>()
                .join(" | "),
        ),
        ("body", body_outcome.into()),
    ]);
    run.note(&v);
    let clean = closed && matches!(run.last_status, Some((false, true, _)));
    let (shift, online, after) = match run.last_status {
        Some((open, online, at)) => (
            if open { "OPEN" } else { "CLOSED" },
            if online { "online" } else { "OFFLINE" },
            run.docs_sent.saturating_sub(at).to_string(),
        ),
        None => ("UNKNOWN", "unknown", "-".into()),
    };
    let (id, tip, s) = run.last_read.clone().unwrap_or_default();
    let mut f: Vec<(&str, String)> = vec![
        ("event", "E50_FINAL".into()),
        ("shift", shift.into()),
        ("online", online.into()),
        ("documents_after_that_status", after),
        ("last_doc", s.kind()),
        ("last_di", s.di.map(|d| d.to_string()).unwrap_or_default()),
        ("last_ts", s.ts.clone().unwrap_or_default()),
        ("last_id", id),
        ("tip", hex_opt(tip)),
        ("tip_is", e50_tip_is(tip, rec.preflight_tip, &rec.sent)),
        (
            "register",
            if clean {
                "CLEAN: no shift open, online"
            } else {
                "NOT CLEAN"
            }
            .into(),
        ),
        ("messages_used", format!("{}/{}", run.rpcs, run.cap)),
        ("documents_sent", format!("{}/{E50_DOC_CAP}", run.docs_sent)),
    ];
    if !clean {
        let hint = if matches!(run.last_status, Some((true, _, _))) {
            let (sum, count) = run.z_totals(tip);
            format!(
                "{ENV_EXPERIMENT}=live_close_leftover_shift {ENV_Z_NO}={} {ENV_Z_SUM_KOP}={sum} \
                 {ENV_Z_SELL_COUNT}={count} (it sends an END first if the server reports an \
                 offline session)",
                run.z_number
            )
        } else {
            "no shift open per the last statusRro; an open offline session needs an END by hand \
             (live_close_leftover_shift refuses without an open shift)"
                .into()
        };
        f.push(("close_by_hand", hint));
    }
    run.note(&f);
    clean
}

/// **E50 — a multi-day outage as a drain delivers it: a day's gap, another cashier, three
/// shifts in ONE offline session.**  Authorised by the operator on 2026-12-20, for the test
/// server only.
///
/// Why: E48 showed the server takes an offline Z and the next shift's offline open in one
/// session — but all of its offline documents carried the same second, one cashier, two
/// shifts.  Before the gateway lets a register open the next shift on day 2 of an outage,
/// this asks the server about what a real multi-day outage delivers.
///
/// Keys: key 1 (`PRRO_LIVE_DPS_JKS_PATH`/`_PASS`) and key 2 (`PRRO_LIVE_EXPERIMENT_KEY2_PATH`/
/// `_PASS`, another cashier: a different subject key id, refused before any message
/// otherwise).  Codes: NINE unused ones in `PRRO_LIVE_EXPERIMENT_OFFLINE_CODES` — never the
/// code request ([`e50_codes_checked`]: the request is a document dated now that the server
/// holds as its last, and the BEGIN dated R − 50 h would be dated before it, which the
/// harness's backdating rule refuses).  Shift 1's Z number: `PRRO_LIVE_EXPERIMENT_Z_NO`, else
/// the server's last Z + 1 (preflight; the variable is required when the server's last
/// document is not a Z — e.g. the request that gave the codes).
///
/// R = the moment after the preflight; D1 = R − 50 h; it must be later than the server's last
/// document's `<TS>` ([`e50_d1_checked`] — the refusal names the earliest moment to run).
/// Every document of days 1–3 is OFFLINE (`<MAC ID='code n'>` = H(the one before), the first
/// from the server's tip; `id_offline` = the code; envelope `date_time` = its own `<TS>`),
/// built and signed at the run before anything is sent, then delivered in order:
///
/// | # | document | `<TS>` | DI | signer |
/// |---|---|---|---|---|
/// | 1 | BEGIN | D1 | server's last + 1 | key 1 |
/// | 2 | SHIFT_OPEN 1 | D1 + 1 min | 0 | key 1 |
/// | 3 | sale S1 1.00 cash | D1 + 2 min | 1 | key 1 |
/// | 4 | Z of shift 1, NO = z, 1 sale | D1 + 23 h 50 min | 2 | key 1 |
/// | 5 | SHIFT_OPEN 2 | D1 + 24 h 10 min | 0 | key 2 |
/// | 6 | sale S2 | D1 + 24 h 11 min | 1 | key 2 |
/// | 7 | Z of shift 2, NO = z + 1, 1 sale | D1 + 48 h | 2 | key 2 |
/// | 8 | SHIFT_OPEN 3 | D1 + 48 h 10 min | 0 | key 1 |
/// | 9 | sale S3 | D1 + 48 h 11 min | 1 | key 1 |
/// | 10 | END (bare `<MAC>`, no code) | now | 2 | key 1 |
///
/// Then the closing helper ([`Run::close`]): `statusRro`; [`lastChk` + END from the
/// server's tip if OFFLINE]; ≤3 `lastChk`; Z of the shift open (key 1 — E9b: any registered
/// signer may close another cashier's shift; all accepted: shift 3, NO = z + 2, 1 sale);
/// `statusRro`, `lastChk`.  The first document refused or not clearly answered stops the
/// plan (`E50_STOPPED`, the server's code and text; after an unclear answer one `lastChk`
/// says whether the server holds it), and the closing helper leaves the register clean.
/// Messages: cap 22 (2 + 10 + 1 + 9); documents: cap 12.  The plan, the times and every
/// branch's cleanup are logged before anything is sent (`E50_TIMES`, `E50_PLAN`,
/// `E50_BRANCH`); at the end `E50_VERDICT` (the three questions, the session's length by its
/// documents' times) and `E50_FINAL` (what the server reports).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e50_three_shifts_two_cashiers_days_apart() {
    let Some(mut run) = Run::arm("live_e50_three_shifts_two_cashiers_days_apart") else {
        return;
    };
    let codes = e50_codes_checked(
        env(ENV_OFFLINE_CODES).as_deref(),
        env(ENV_ALLOW_CODE_REQUEST).as_deref(),
    )
    .unwrap_or_else(|e| panic!("REFUSED before any message: {e}"));
    run.load_key2();
    run.doc_cap = Some(E50_DOC_CAP);
    run.connect(E50_CAP).await;
    run.preflight(false, false).await;
    let refuse = |run: &mut Run, why: String| -> ! {
        run.note(&[("event", "REFUSED".into()), ("detail", why.clone())]);
        panic!("E50 REFUSED (nothing fiscal sent; the register stays as it was): {why}")
    };
    let r = chrono::Utc::now();
    if let Err(why) = e50_d1_checked(r, run.server_last_ts.as_deref()) {
        refuse(&mut run, why);
    }
    let (Some(tip), Some(k)) = (run.expected_tip, run.server_last_di) else {
        refuse(
            &mut run,
            "the server's tip or last DI is unknown after the preflight".into(),
        )
    };
    let pkg = match e50_package(&run.fiscal_number, &run.tn, r, tip, k, run.z_number, &codes) {
        Ok(p) => p,
        Err(why) => refuse(&mut run, why),
    };
    let mut rec = E50Rec {
        z1: run.z_number,
        preflight_tip: run.expected_tip,
        ..E50Rec::default()
    };
    e50_note_plan(&mut run, rec.z1, r, &pkg);
    let body = AssertUnwindSafe(e50_body(&mut run, &mut rec, &pkg))
        .catch_unwind()
        .await;
    let body_outcome = match &body {
        Ok(Ok(())) => "completed".to_string(),
        Ok(Err(e)) => format!("stopped: {e}"),
        Err(_) => "panicked".to_string(),
    };
    run.note(&[("event", "BODY".into()), ("outcome", body_outcome.clone())]);
    let closed = run.close().await;
    let clean = e50_finish(&mut run, &rec, closed, &body_outcome);
    assert!(
        clean,
        "E50: the register is NOT left clean — see the E50_FINAL line; body {body_outcome}"
    );
    assert!(matches!(body, Ok(Ok(()))), "E50: body {body_outcome}");
}

// ─── E51 — an offline session with NO document, between shifts ──────────────

/// What E51 recorded, for its RESULT and LEFT_OPEN lines.
#[derive(Default)]
struct E51Rec {
    codes: Vec<String>,
    /// How the codes were come by (the code request with the shift closed is a fact of its own).
    codes_from: String,
    sent: Vec<E51Sent>,
    /// [`e51_state_text`] of the `statusRro` right after the END.
    status_after: Option<String>,
}

/// Send one document (exactly one `sendChkV2`, through [`Run::send_doc`]) and record it.
/// Returns whether the server holds it: by the answer; after an unclear one by ONE `lastChk`
/// (`None` = the tip cannot be read).  A Z held moves the Z number on.
async fn e51_send(
    run: &mut Run,
    rec: &mut E51Rec,
    doc: E51Doc,
    b: &Built,
) -> Result<Option<bool>, String> {
    let sent = run.send_doc(&format!("E51 {}", doc.label()), b).await?;
    let answer = run.last_answer.clone();
    let held = match sent {
        Sent::Accepted => Some(true),
        Sent::Refused => Some(false),
        Sent::Unknown => run
            .last(&format!("E51 after the unclear answer to: {}", doc.label()))
            .await
            .ok()
            .and_then(|l| l.tip)
            .map(|t| t == b.unsigned_sha),
    };
    if held == Some(true) {
        run.expected_tip = Some(b.unsigned_sha);
        run.last_accepted_di = Some(b.di);
        if doc == E51Doc::WayZ {
            run.z_number += 1;
        }
    }
    let (code, text) = e50_code_text(&answer);
    rec.sent.push(E51Sent {
        doc,
        hash: b.unsigned_sha,
        code: b.mac_id.clone(),
        sent,
        held,
        answer: answer.clone(),
    });
    let mut fields = vec![
        ("event", "E51_ANSWER".into()),
        ("doc", doc.label().into()),
        ("outcome", e51_outcome(doc, &rec.sent)),
    ];
    if sent != Sent::Accepted {
        fields.push(("code", code));
        fields.push(("text", text));
    }
    run.note(&fields);
    Ok(held)
}

fn e51_note_signed(run: &mut Run, docs: &[(E51Doc, &Built)]) {
    for (doc, b) in docs {
        run.note(&[
            ("event", "E51_SIGNED".into()),
            ("doc", doc.label().into()),
            ("di", b.di.to_string()),
            ("date_time", b.envelope.date_time.to_string()),
            ("code", b.mac_id.clone().unwrap_or_default()),
            ("prev", hex_opt(b.prev)),
            ("unsigned_sha256", hex_lower(&b.unsigned_sha)),
        ]);
    }
}

/// The way out of a session the server keeps open with no shift: an offline SHIFT_OPEN, an
/// offline Z and the END inside the SAME session (the shape E6 proved, here without a sale),
/// all three signed before the first is sent; the first not held stops it.
async fn e51_way_out(run: &mut Run, rec: &mut E51Rec) -> Result<(), String> {
    let codes = e51_unused_codes(&rec.codes, &rec.sent);
    let [c_open, c_z, ..] = codes.as_slice() else {
        return Err(format!(
            "the way out needs {E51_WAY_OUT_CODES} unused codes, {} left",
            codes.len()
        ));
    };
    let now = chrono::Utc::now();
    let open = run
        .build_doc(
            DocKind::ShiftOpen,
            0,
            now,
            run.expected_tip,
            Some(c_open.clone()),
        )
        .await?;
    let z = DocKind::Z {
        z_no: run.z_number,
        sum_kop: 0,
        sell_count: 0,
    };
    let z = run
        .build_doc(z, 1, now, Some(open.unsigned_sha), Some(c_z.clone()))
        .await?;
    let end = run
        .build_doc(DocKind::End, 2, now, Some(z.unsigned_sha), None)
        .await?;
    let docs = [
        (E51Doc::WayOpen, &open),
        (E51Doc::WayZ, &z),
        (E51Doc::WayEnd, &end),
    ];
    e51_note_signed(run, &docs);
    run.shift_open_sent = true;
    for (doc, b) in docs {
        if e51_send(run, rec, doc, b).await? != Some(true) {
            return Err(format!(
                "{}: not held by the server; the way out stops here",
                doc.label()
            ));
        }
    }
    Ok(())
}

async fn e51_body(run: &mut Run, source: CodesSource, rec: &mut E51Rec) -> Result<(), String> {
    // The codes: given, or ONE request — with the shift closed, a fact of its own.
    if let CodesSource::Request(n) = source {
        let r = run.request_codes(n, E51_CODES).await;
        rec.codes_from = match &r {
            Ok(c) => format!("request_with_shift_closed:served({}_codes)", c.len()),
            // Refused, unanswered, or fewer than three codes: the note's detail says which.
            Err(_) => "request_with_shift_closed:no_usable_answer".into(),
        };
        run.note(&[
            ("event", "E51_CODES_WITH_SHIFT_CLOSED".into()),
            (
                "server_state_before",
                run.last_status
                    .map(|(open, online, _)| e51_state_text(open, online))
                    .unwrap_or_default(),
            ),
            ("asked", n.to_string()),
            ("result", rec.codes_from.clone()),
            ("detail", r.as_ref().err().cloned().unwrap_or_default()),
        ]);
        rec.codes = r?;
        // The request is the server's last document, dated now; the BEGIN must be dated later
        // than it and still be a few minutes back.
        let wait_s = E51_BACK_MIN as u64 * 60 + 5;
        run.note(&[
            ("event", "E51_WAIT".into()),
            ("seconds", wait_s.to_string()),
            ("detail", "so the BEGIN is dated after the request".into()),
        ]);
        tokio::time::sleep(Duration::from_secs(wait_s)).await;
    } else if let CodesSource::Given(c) = source {
        rec.codes_from = "given".into();
        rec.codes = c;
    }
    run.note(&[
        ("event", "E51_CODES".into()),
        ("begin", rec.codes[0].clone()),
        (
            "reserved_for_the_way_out",
            rec.codes[1..E51_CODES].join(","),
        ),
    ]);
    // BEGIN and END signed together before anything is sent.
    let now = chrono::Utc::now();
    let last_ts = run.last_read.as_ref().and_then(|(_, _, s)| s.ts.clone());
    let begin_at = e51_begin_checked(now, last_ts.as_deref())?;
    let di = run.server_last_di.ok_or("server's last DI unknown")? + 1;
    let begin = run
        .build_doc(
            DocKind::Begin,
            di,
            begin_at,
            run.expected_tip,
            Some(rec.codes[0].clone()),
        )
        .await?;
    let end = run
        .build_doc(DocKind::End, di + 1, now, Some(begin.unsigned_sha), None)
        .await?;
    e51_note_signed(run, &[(E51Doc::Begin, &begin), (E51Doc::End, &end)]);
    // 1. BEGIN.
    if e51_send(run, rec, E51Doc::Begin, &begin).await? != Some(true) {
        return Err("the BEGIN is not held by the server; the question was not reached".into());
    }
    // 2. The END, nothing between them.
    let end_held = e51_send(run, rec, E51Doc::End, &end).await?;
    // 3. What the server reports after it.
    rec.status_after = Some(match run.status("E51 after the END").await {
        Ok(s) => e51_state_text(s.open_shift, s.online),
        Err(_) => "unreadable".into(),
    });
    match run.settled_last().await.ok().and_then(|l| l.tip) {
        Some(tip) => {
            for s in rec.sent.iter_mut().filter(|s| s.hash == tip) {
                s.held = Some(true);
            }
            if run.expected_tip != Some(tip) {
                run.note(&[
                    ("event", "TIP_DISAGREES".into()),
                    ("server_tip", hex_lower(&tip)),
                    ("expected_tip", hex_opt(run.expected_tip)),
                    (
                        "detail",
                        "the next document is chained from the SERVER's tip".into(),
                    ),
                ]);
                run.expected_tip = Some(tip);
            }
        }
        None if end_held.is_none() => {
            return Err("the END: no clear answer and the tip cannot be read".into())
        }
        None => {}
    }
    // 4. The online SHIFT_OPEN, whatever the END's answer (after a refusal `-16` is expected).
    let open = run
        .build_doc(
            DocKind::ShiftOpen,
            0,
            chrono::Utc::now(),
            run.expected_tip,
            None,
        )
        .await?;
    run.shift_open_sent = true;
    match e51_send(run, rec, E51Doc::Open, &open).await? {
        // 5. Its Z: the closing helper.
        Some(true) => return Ok(()),
        None => return Err("the online SHIFT_OPEN: no clear answer".into()),
        Some(false) => {}
    }
    let s = run
        .status("E51 after the online SHIFT_OPEN was not accepted")
        .await?;
    if s.online || s.open_shift {
        return Ok(());
    }
    e51_way_out(run, rec).await
}

/// E51's RESULT line and, when the register is not left clean, the LEFT_OPEN line after it
/// (what is open, and the command that finishes it).  Returns whether it is left clean.
async fn e51_finish(run: &mut Run, rec: &E51Rec, event: &str, body_outcome: &str) -> bool {
    // The closing helper may have sent a document after its last `statusRro`: read again.
    let fresh = |run: &Run| {
        run.last_status
            .filter(|(_, _, at)| *at == run.docs_sent)
            .map(|(open, online, _)| (open, online))
    };
    let mut state = fresh(run);
    if state.is_none() {
        let _ = run.status("E51 final").await;
        state = fresh(run);
    }
    let left = e51_by_hand(
        state,
        run.z_number,
        &e51_unused_codes(&rec.codes, &rec.sent),
    );
    run.note(&[
        ("event", event.into()),
        ("empty_session_end", e51_outcome(E51Doc::End, &rec.sent)),
        ("status_after", rec.status_after.clone().unwrap_or_default()),
        ("shift_open_after", e51_outcome(E51Doc::Open, &rec.sent)),
        ("begin", e51_outcome(E51Doc::Begin, &rec.sent)),
        ("way_out_open", e51_outcome(E51Doc::WayOpen, &rec.sent)),
        ("way_out_z", e51_outcome(E51Doc::WayZ, &rec.sent)),
        ("way_out_end", e51_outcome(E51Doc::WayEnd, &rec.sent)),
        ("codes_from", rec.codes_from.clone()),
        (
            "register",
            state
                .map(|(open, online)| e51_state_text(open, online))
                .unwrap_or_else(|| "UNKNOWN".into()),
        ),
        ("messages_used", format!("{}/{}", run.rpcs, run.cap)),
        ("documents_sent", run.docs_sent.to_string()),
        ("body", body_outcome.into()),
        (
            "steps",
            rec.sent
                .iter()
                .map(|s| format!("{}: {}", s.doc.label(), s.answer))
                .collect::<Vec<_>>()
                .join(" | "),
        ),
    ]);
    if let Some((what, command)) = &left {
        run.note(&[
            ("event", "E51_LEFT_OPEN".into()),
            ("left", what.clone()),
            ("finish_by_hand", command.clone()),
        ]);
    }
    left.is_none()
}

/// **E51 — an offline session that holds NO document, while the register has no open shift.**
/// Authorised by the operator on 2026-12-22, for the test server only.
///
/// Why: the gateway's fix for a stuck return (bd `PRRO_GATE-mj78`) closes such a session by
/// delivering its BEGIN and its END with nothing between them, between two shifts.  Every
/// earlier run had documents in the session (E6, E48, E50) or was inside a shift (E12).
///
/// Key 1 only (`PRRO_LIVE_DPS_JKS_PATH`/`_PASS`), past the gateway.  Codes:
/// `PRRO_LIVE_EXPERIMENT_OFFLINE_CODES` (≥3) or, when that is not set,
/// `PRRO_LIVE_EXPERIMENT_ALLOW_CODE_REQUEST=1` — ONE request with the shift closed, `SIZE` =
/// `PRRO_LIVE_EXPERIMENT_CODE_COUNT` (default 6, ≥3), logged as `E51_CODES_WITH_SHIFT_CLOSED`;
/// the run then waits 3 min 5 s, because the BEGIN (now − 3 min) must be dated after the
/// request.  ONE code is consumed (the BEGIN's); the way out consumes two more.  The Z number:
/// `PRRO_LIVE_EXPERIMENT_Z_NO`, else the server's last Z + 1 (preflight).
///
/// Messages ([`e51_plan`], logged before anything is sent; 12 with everything accepted, cap 29
/// or 31 with the request; 8 documents at most):
/// 1. `statusRro`, `lastChk` (preflight: shift closed, online, the tip readable, the server's
///    last document older than 3 minutes); [T=112 + `lastChk`].
/// 2. BEGIN (DI k+1, `<TS>` = now − 3 min, `<MAC ID='code1'>` = the server's tip) and END
///    (DI k+2, now, bare `<MAC>` = H(BEGIN), no code), signed together, sent one by one.  The
///    BEGIN not held by the server stops the run.
/// 3. `statusRro`, `lastChk` (≤3 until the tip agrees).
/// 4. Online SHIFT_OPEN (DI 0) — after a refused END too (`-16` expected).
/// 5. Only if it is not accepted: `statusRro`, and if the server still holds the session the
///    way out inside it — offline SHIFT_OPEN (code 2), offline Z without a sale (code 3), END.
/// 6. Closing ([`Run::close`]): `statusRro`; [`lastChk` + END if still OFFLINE]; [≤3 `lastChk` +
///    online Z if a shift is open]; `statusRro`, `lastChk`.
///
/// `E51_RESULT` answers the question; `E51_LEFT_OPEN` follows it, as the last line, only when
/// the register is not left online with the shift closed: what is open, and the command.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e51_empty_offline_session_between_shifts() {
    let Some(mut run) = Run::arm("live_e51_empty_offline_session_between_shifts") else {
        return;
    };
    let source = codes_source_env(E51_CODES);
    let request = matches!(source, CodesSource::Request(_));
    run.codes_sample_only = true;
    run.doc_cap = Some(E51_DOC_CAP);
    run.connect(E51_CAP + req_extra(&source)).await;
    run.preflight(false, false).await;
    if !request {
        if let Err(why) = e51_begin_checked(chrono::Utc::now(), run.server_last_ts.as_deref()) {
            run.note(&[("event", "REFUSED".into()), ("detail", why.clone())]);
            panic!("E51 REFUSED (nothing fiscal sent; the register stays as it was): {why}");
        }
    }
    note_plan(&mut run, "E51_PLAN", &e51_plan(request));
    let mut rec = E51Rec::default();
    let body = AssertUnwindSafe(e51_body(&mut run, source, &mut rec))
        .catch_unwind()
        .await;
    let body_outcome = match &body {
        Ok(Ok(())) => "completed".to_string(),
        Ok(Err(e)) => format!("stopped: {e}"),
        Err(_) => "panicked".to_string(),
    };
    run.note(&[("event", "BODY".into()), ("outcome", body_outcome.clone())]);
    run.close().await;
    let clean = e51_finish(&mut run, &rec, "E51_RESULT", &body_outcome).await;
    assert!(
        clean,
        "E51: the register is NOT left clean — see the E51_LEFT_OPEN line; body {body_outcome}"
    );
    assert!(matches!(body, Ok(Ok(()))), "E51: body {body_outcome}");
}

/// **E51's finish by hand — end an offline session left open with NO shift open.**  Not an
/// experiment; the command of the `E51_LEFT_OPEN` line ([`live_close_leftover_shift`] refuses
/// without an open shift).
///
/// Needs `PRRO_LIVE_EXPERIMENT_Z_NO`; `PRRO_LIVE_EXPERIMENT_OFFLINE_CODES` (≥2 unused) for the
/// way out — without them only an END is tried.  Never requests codes.  Messages (cap 20, 6
/// documents): `statusRro`, `lastChk` (refuses unless the server reports OFFLINE and no shift
/// open); END (now, bare `<MAC>`) from the server's tip; if refused, the way out inside the
/// session ([`e51_way_out`]); then the common closing.
#[tokio::test]
#[ignore = "LIVE tax-service cleanup: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e51_finish_open_session() {
    let Some(mut run) = Run::arm("live_e51_finish_open_session") else {
        return;
    };
    let before = |e: String| -> ! { panic!("REFUSED before any message: {e}") };
    let mut rec = E51Rec {
        codes_from: "given".into(),
        ..E51Rec::default()
    };
    if let Some(list) = env(ENV_OFFLINE_CODES) {
        rec.codes = codes_checked(Some(&list), E51_WAY_OUT_CODES).unwrap_or_else(|e| before(e));
    }
    run.z_number = match env(ENV_Z_NO).and_then(|v| v.trim().parse::<u32>().ok()) {
        Some(n) if n >= 1 => n,
        _ => before(format!("{ENV_Z_NO} is required (a positive number)")),
    };
    run.doc_cap = Some(E51_FINISH_DOC_CAP);
    run.connect(E51_FINISH_CAP).await;
    let refuse = |run: &mut Run, why: String| -> ! {
        run.note(&[("event", "REFUSED".into()), ("detail", why.clone())]);
        panic!("{} REFUSED (nothing fiscal sent): {why}", run.name)
    };
    let status = match run.status("preflight").await {
        Ok(s) => s,
        Err(e) => refuse(&mut run, format!("statusRro failed: {e}")),
    };
    if status.open_shift || status.online {
        refuse(
            &mut run,
            format!(
                "the server reports {}; this closes only an open offline session with no shift \
                 open (a shift open: live_close_leftover_shift)",
                e51_state_text(status.open_shift, status.online)
            ),
        );
    }
    let last = match run.last("preflight").await {
        Ok(l) => l,
        Err(e) => refuse(&mut run, format!("lastChk failed: {e}")),
    };
    // The state is checked above; here only the last document (register, taxpayer, DI).
    let problems = preflight_problems(
        true,
        true,
        status.online,
        last.summary.as_ref(),
        &run.fiscal_number,
        &run.tn,
    );
    let (Some(tip), Some(di), true) = (
        last.tip,
        last.summary.as_ref().and_then(|s| s.di),
        problems.is_empty(),
    ) else {
        refuse(
            &mut run,
            format!(
                "the server's last document cannot be used: {}",
                problems.join("; ")
            ),
        )
    };
    run.expected_tip = Some(tip);
    run.server_last_di = Some(di);
    run.may_need_end = true;
    let body = AssertUnwindSafe(async {
        let end = run
            .build_doc(DocKind::End, di + 1, chrono::Utc::now(), Some(tip), None)
            .await?;
        match e51_send(&mut run, &mut rec, E51Doc::End, &end).await? {
            Some(true) => Ok(()),
            Some(false) if !rec.codes.is_empty() => e51_way_out(&mut run, &mut rec).await,
            _ => Err("the END was not taken; no way out was tried".to_string()),
        }
    })
    .catch_unwind()
    .await;
    let body_outcome = match &body {
        Ok(Ok(())) => "completed".to_string(),
        Ok(Err(e)) => format!("stopped: {e}"),
        Err(_) => "panicked".to_string(),
    };
    run.note(&[("event", "BODY".into()), ("outcome", body_outcome.clone())]);
    run.close().await;
    let clean = e51_finish(&mut run, &rec, "E51_FINISH_RESULT", &body_outcome).await;
    assert!(
        clean,
        "the register is NOT left clean — see the E51_LEFT_OPEN line; {body_outcome}"
    );
}

// ─── E52, E54, E55, E56 — what the four share ───────────────────────────────
//
// One sender ([`px_send`]) and two readers ([`px_status`], [`px_last`]) through which every
// message of these four goes after the preflight.  They write a SENDING line before a document
// leaves and an ANSWER line after it, keep the service's numeric code and text as they came, and
// hold the rule "after an answer that is not an acceptance NOTHING is sent, not even a read, for
// 310 s".  Nothing is repeated and there is no loop over the wire.

/// The silence after any answer that is not an acceptance (the service's request limiter).
const PX_QUIET_SECS: u64 = 310;
/// `SIZE` of the codes request (the service may return more: its whole unused pool).
const PX_CODES_SIZE: u32 = 3;
/// The pause after a codes request, E51's: a BEGIN dated 3 minutes back is still after it.
const PX_AFTER_REQUEST_SECS: u64 = E51_BACK_MIN as u64 * 60 + 5;
/// [`Built::kind`] of a codes request.
const PX_REQUEST: &str = "T112_ASK_CODES";
/// The final read: `statusRro` + `lastChk`.
const PX_FINAL_RPCS: u32 = 2;

/// E55: preflight, request + `lastChk`, BEGIN #1, END, BEGIN #2, its END (only if BEGIN #2 is
/// accepted), final read.
const E55_CAP: u32 = PREFLIGHT_RPCS + CODE_REQUEST_RPCS + 4 + PX_FINAL_RPCS;
/// Messages of E55 that are not reads, the request included.
const E55_DOC_CAP: u32 = 5;
/// E54: preflight, the END, final read.
const E54_CAP: u32 = PREFLIGHT_RPCS + 1 + PX_FINAL_RPCS;
const E54_DOC_CAP: u32 = 1;
/// E56: preflight, request + `lastChk`, shift open, the sale, `statusRro` + `lastChk`, Z, final
/// read.
const E56_CAP: u32 = PREFLIGHT_RPCS + CODE_REQUEST_RPCS + 2 + 2 + 1 + PX_FINAL_RPCS;
const E56_DOC_CAP: u32 = 4;
/// E52, worst case (the stale request accepted, the shift open on the request refused):
/// preflight, D1, D2, request + `lastChk`, shift open refused, `lastChk`, shift open, Z, final
/// read.
const E52_CAP: u32 = PREFLIGHT_RPCS + 2 + CODE_REQUEST_RPCS + 1 + 1 + 1 + 1 + PX_FINAL_RPCS;
const E52_DOC_CAP: u32 = 6;

/// The answer to one message.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PxReply {
    Accepted {
        id: String,
        codes: Vec<String>,
    },
    /// The service answered with a status code; `text` is its text, untouched.
    Refused {
        code: i32,
        text: String,
    },
    /// No answer that can be read (transport, decode).
    Unreadable(String),
}

/// Unlike [`answer_of`], keeps the numeric code of EVERY status the service answered: the
/// gateway's client reports `-1` / `-13` / `-14` and `-4` as errors of their own, the first
/// three with the status name put before the text (taken off again here).
fn px_refusal(e: DpsError) -> PxReply {
    let own_text = |m: String| {
        [
            "ERROR_VEREFY: ",
            "ERROR_NOT_REGISTERED_RRO: ",
            "ERROR_NOT_REGISTERED_SIGNER: ",
        ]
        .iter()
        .find_map(|p| m.strip_prefix(p).map(str::to_string))
        .unwrap_or(m)
    };
    match e {
        DpsError::Server { code, message } | DpsError::Indeterminate { code, message, .. } => {
            PxReply::Refused {
                code,
                text: message,
            }
        }
        DpsError::Authorization { code, message, .. } => PxReply::Refused {
            code,
            text: own_text(message),
        },
        other => PxReply::Unreadable(format!("{other:?}")),
    }
}

/// `-3` (not saved) and `-4` (unknown; also the limiter) do not say whether the document was
/// taken (E26): only the service's last document does.
fn px_says_nothing(code: i32) -> bool {
    matches!(code, -3 | -4)
}

fn px_reply_text(r: &PxReply) -> String {
    match r {
        PxReply::Accepted { .. } => "ACCEPTED".into(),
        PxReply::Refused { code, text } => format!(
            "REFUSED code {code} text [{text}]{}",
            if px_says_nothing(*code) {
                " (this code does not say whether it was taken: see the final tip)"
            } else {
                ""
            }
        ),
        PxReply::Unreadable(e) => format!("NO READABLE ANSWER [{e}]"),
    }
}

/// The service's text with nothing lost to the log's one-line quoting ([`kv`] turns a double
/// quote into a single one and a line break into a blank).
fn px_exact(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('"', "\\u0022")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

/// Every 64-digit hash in a text with the word before it (`store`, `chk`).
fn px_hashes_in(text: &str) -> Vec<(String, [u8; 32])> {
    let mut out = Vec::new();
    let mut word = "";
    for token in text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
    {
        match hash_checked(Some(token)) {
            Ok(h) => out.push((word.to_string(), h)),
            Err(_) => word = token,
        }
    }
    out
}

/// What is left of the silence `since` a refusal.
fn px_quiet_left(since: Duration) -> Duration {
    Duration::from_secs(PX_QUIET_SECS).saturating_sub(since)
}

/// One message sent (recorded before it leaves).
#[derive(Debug, Clone)]
struct PxSent {
    /// "D1 = online SHIFT_OPEN (h1)" — also the name of its hash in the log.
    name: String,
    kind: &'static str,
    hash: [u8; 32],
    code: Option<String>,
    /// `None` = no answer was recorded.
    reply: Option<PxReply>,
    /// Whether the service holds it: by the answer, or by its last document.
    held: Option<bool>,
}

#[derive(Default)]
struct PxRec {
    preflight_tip: Option<[u8; 32]>,
    codes: Vec<String>,
    sent: Vec<PxSent>,
    /// When the last answer that is not an acceptance came; nothing leaves for 310 s after it.
    quiet_from: Option<std::time::Instant>,
    /// A shift open was sent and is neither clearly refused nor closed again.
    shift_may_be_open: bool,
    /// A closing of that shift was already tried: never a second time.
    closing_tried: bool,
}

/// What a hash is, in words.
fn px_hash_name(preflight_tip: Option<[u8; 32]>, sent: &[PxSent], h: [u8; 32]) -> String {
    match sent.iter().rev().find(|s| s.hash == h) {
        Some(s) => s.name.clone(),
        None if preflight_tip == Some(h) => "h0 = the service's tip at the preflight".into(),
        None => "NOT a document of this run, nor the tip before it".into(),
    }
}

impl PxRec {
    fn name_of(&self, h: [u8; 32]) -> String {
        px_hash_name(self.preflight_tip, &self.sent, h)
    }

    /// The hashes a refusal's text names, each with what it is.
    fn hashes_named(&self, text: &str) -> String {
        let named: Vec<String> = px_hashes_in(text)
            .into_iter()
            .map(|(word, h)| format!("{word} {} = [{}]", hex_lower(&h), self.name_of(h)))
            .collect();
        if named.is_empty() {
            "no hash".into()
        } else {
            named.join(" | ")
        }
    }

    /// Codes that were never put on the wire (a refused document's code is not offered again).
    fn unused_codes(&self) -> Vec<String> {
        self.codes
            .iter()
            .filter(|c| !self.sent.iter().any(|s| s.code.as_ref() == Some(*c)))
            .take(PX_CODES_SIZE as usize)
            .cloned()
            .collect()
    }
}

/// What the service's last document says about closing the shift of this run.
#[derive(Debug, PartialEq, Eq)]
enum PxClose {
    /// A shift of ours is open; its Z counts this many 1.00 sales.
    Z { sales: u32 },
    /// The last document is not one a shift stays open after.
    NoShift,
    /// The last document is not one our answers explain: nothing is sent.
    Stop,
}

/// `expected` = the tip our accepted answers imply.  The service's tip must be that, or the last
/// message we sent (one whose answer did not say "accepted" but which was taken).
fn px_close_plan(tip: [u8; 32], expected: Option<[u8; 32]>, sent: &[PxSent]) -> PxClose {
    if expected != Some(tip) && sent.last().map(|s| s.hash) != Some(tip) {
        return PxClose::Stop;
    }
    match sent.iter().rev().find(|s| s.hash == tip).map(|s| s.kind) {
        Some("SHIFT_OPEN") => PxClose::Z { sales: 0 },
        Some("SALE") => PxClose::Z { sales: 1 },
        _ => PxClose::NoShift,
    }
}

/// 1.00 sales in the shift; `None` = a sale's fate is not known.
fn px_sales(sent: &[PxSent]) -> Option<u32> {
    let sales: Vec<_> = sent.iter().filter(|s| s.kind == "SALE").collect();
    if sales.iter().any(|s| s.held.is_none()) {
        return None;
    }
    Some(sales.iter().filter(|s| s.held == Some(true)).count() as u32)
}

/// [`e51_by_hand`] with the sale E56 may leave in the shift.
fn px_by_hand(
    state: Option<(bool, bool)>,
    z_no: u32,
    unused: &[String],
    sales: Option<u32>,
) -> Option<(String, String)> {
    let (what, command) = e51_by_hand(state, z_no, unused)?;
    let totals = |n: u32| {
        format!(
            "{ENV_Z_SUM_KOP}={} {ENV_Z_SELL_COUNT}={n}",
            SALE_SUM_KOP * i64::from(n)
        )
    };
    Some(match sales {
        Some(0) => (what, command),
        Some(n) => (
            what.replace("no sale in it", &format!("{n} sale(s) of 1.00 in it")),
            command.replace(&totals(0), &totals(n)),
        ),
        None => (
            what.replace("no sale in it", "ONE sale of 1.00 MAY be in it"),
            format!(
                "{command}; if the service's last document is that sale, {} instead of {}",
                totals(1),
                totals(0)
            ),
        ),
    })
}

/// The VERDICT's `result`: the words "register CLOSED" only for a register the final read showed
/// with the shift closed and online.
fn px_result(finding: &str, state: Option<(bool, bool)>) -> String {
    if state == Some((false, true)) {
        format!("{finding}; register CLOSED")
    } else {
        format!("{finding}; the register is NOT confirmed closed and online: see the LEFT line")
    }
}

/// Wait out the silence after the last refusal, if any of it is left.
async fn px_quiet(run: &mut Run, rec: &mut PxRec) {
    let Some(from) = rec.quiet_from.take() else {
        return;
    };
    let left = px_quiet_left(from.elapsed());
    if !left.is_zero() {
        px_pause(run, left, "nothing is sent for 310 s after the last answer").await;
    }
}

async fn px_pause(run: &mut Run, d: Duration, why: &str) {
    run.note(&[
        ("event", "PAUSE".into()),
        ("seconds", d.as_secs().to_string()),
        ("why", why.into()),
    ]);
    tokio::time::sleep(d).await;
}

/// One `statusRro` → (shift open, online).
async fn px_status(run: &mut Run, rec: &mut PxRec, label: &str) -> Result<(bool, bool), String> {
    px_quiet(run, rec).await;
    let before = run.rpcs;
    let r = run.status(label).await;
    if r.is_err() && run.rpcs > before {
        rec.quiet_from = Some(std::time::Instant::now());
    }
    r.map(|s| (s.open_shift, s.online))
}

/// One `lastChk` → (tip, its DI).  The service's tip becomes ours; a message of ours whose
/// answer did not say so is marked held / not held by it.
async fn px_last(run: &mut Run, rec: &mut PxRec, label: &str) -> Result<([u8; 32], u32), String> {
    px_quiet(run, rec).await;
    let before = run.rpcs;
    let last = match run.last(label).await {
        Ok(l) => l,
        Err(e) => {
            if run.rpcs > before {
                rec.quiet_from = Some(std::time::Instant::now());
            }
            return Err(format!("lastChk ({label}): {e}"));
        }
    };
    let (Some(tip), Some(di)) = (last.tip, last.summary.as_ref().and_then(|s| s.di)) else {
        return Err(format!(
            "lastChk ({label}): the last document cannot be read"
        ));
    };
    let expected = run.expected_tip;
    run.note(&[
        ("event", "TIP".into()),
        ("label", label.into()),
        ("tip", hex_lower(&tip)),
        ("tip_is", rec.name_of(tip)),
        ("as_our_answers_imply", (expected == Some(tip)).to_string()),
    ]);
    if let Some(s) = rec.sent.last_mut().filter(|s| s.held != Some(true)) {
        if s.hash == tip {
            s.held = Some(true);
            if s.kind == "Z_REPORT" {
                run.z_number += 1;
                rec.shift_may_be_open = false;
            }
        } else if expected == Some(tip) {
            s.held = Some(false);
        }
    }
    run.expected_tip = Some(tip);
    run.server_last_di = Some(di);
    Ok((tip, di))
}

/// Send one signed message, once.  SENDING is logged before it leaves, ANSWER before anything
/// else happens.
async fn px_send(run: &mut Run, rec: &mut PxRec, name: &str, b: &Built) -> Result<PxReply, String> {
    px_quiet(run, rec).await;
    if doc_cap_reached(run.doc_cap, run.docs_sent) {
        let why = format!("document cap reached; NOT sending {name}");
        run.note(&[("event", "CAP_REACHED".into()), ("detail", why.clone())]);
        return Err(why);
    }
    run.take_rpc(b.kind)?;
    run.docs_sent += 1;
    let mut fields = send_fields(name, b);
    fields[0] = ("event", "SENDING".into());
    fields.push((
        "prev_is",
        b.prev
            .map(|p| rec.name_of(p))
            .unwrap_or_else(|| "EMPTY".into()),
    ));
    fields.push(("prev_is_the_tip", (b.prev == run.expected_tip).to_string()));
    run.note(&fields);
    rec.sent.push(PxSent {
        name: name.into(),
        kind: b.kind,
        hash: b.unsigned_sha,
        code: b.mac_id.clone(),
        reply: None,
        held: None,
    });
    match b.kind {
        "SHIFT_OPEN" => {
            rec.shift_may_be_open = true;
            rec.closing_tried = false;
        }
        "Z_REPORT" => rec.closing_tried = true,
        _ => {}
    }
    // Stands if anything below ends abnormally.
    rec.quiet_from = Some(std::time::Instant::now());
    let envelope = b.envelope.clone();
    let (reply, diag) = if b.kind == PX_REQUEST {
        let r = run.channel()?.ask_offline_codes(envelope).await;
        let reply = match r {
            Ok(r) => PxReply::Accepted {
                id: String::new(),
                codes: r.codes,
            },
            Err(e) => px_refusal(e),
        };
        (reply, String::new())
    } else {
        let (r, observation) = run.channel()?.send_chk_observed(envelope).await;
        let reply = match r {
            Ok(ack) => PxReply::Accepted {
                id: ack.id,
                codes: Vec::new(),
            },
            Err(e) => px_refusal(e),
        };
        (reply, format!("{:?}", observation.diagnostics()))
    };
    let mut fields: Vec<(&str, String)> = vec![
        ("event", "ANSWER".into()),
        ("to", name.into()),
        ("type", b.kind.into()),
    ];
    match &reply {
        PxReply::Accepted { id, codes } => {
            fields.push(("answer", "ACCEPTED".into()));
            fields.push(("id", id.clone()));
            if b.kind == PX_REQUEST {
                fields.push(("codes", code_sample(codes)));
            }
        }
        PxReply::Refused { code, text } => {
            fields.push(("answer", "REFUSED".into()));
            fields.push(("code", code.to_string()));
            fields.push(("text", text.clone()));
            fields.push(("text_exact", px_exact(text)));
            fields.push(("hashes_named", rec.hashes_named(text)));
        }
        PxReply::Unreadable(e) => {
            fields.push(("answer", "UNREADABLE".into()));
            fields.push(("error", e.clone()));
        }
    }
    fields.push(("diag", diag));
    run.note(&fields);
    let held = match &reply {
        PxReply::Accepted { codes, .. } => {
            rec.quiet_from = None;
            run.expected_tip = Some(b.unsigned_sha);
            run.last_accepted_di = Some(b.di);
            if b.kind == PX_REQUEST {
                rec.codes = codes.clone();
            }
            if b.kind == "Z_REPORT" {
                run.z_number += 1;
                rec.shift_may_be_open = false;
            }
            Some(true)
        }
        PxReply::Refused { code, .. } if !px_says_nothing(*code) => {
            if b.kind == "SHIFT_OPEN" {
                rec.shift_may_be_open = false;
            }
            Some(false)
        }
        _ => None,
    };
    if held != Some(true) {
        rec.quiet_from = Some(std::time::Instant::now());
    }
    if let Some(s) = rec.sent.last_mut() {
        s.reply = Some(reply.clone());
        s.held = held;
    }
    Ok(reply)
}

/// A message that has to be accepted for the experiment to go on.
async fn px_must(run: &mut Run, rec: &mut PxRec, name: &str, b: &Built) -> Result<(), String> {
    match px_send(run, rec, name, b).await? {
        PxReply::Accepted { .. } => Ok(()),
        other => Err(format!("{name}: {}", px_reply_text(&other))),
    }
}

/// Build and sign the codes request (production `t112::build_t112_request`).  Local only.
async fn px_request(run: &Run, di: u32, prev: Option<[u8; 32]>) -> Result<Built, String> {
    use prro::transports::dps::t112::{build_t112_request, kyiv_comp_date_now};
    let req = build_t112_request(
        &run.fiscal_number,
        &run.tn,
        di,
        PX_CODES_SIZE,
        kyiv_comp_date_now(),
        &hex_opt(prev),
    )
    .map_err(|e| e.to_string())?;
    run.sign(
        PX_REQUEST,
        req.xml.into_bytes(),
        di,
        di as i32,
        prev,
        DpsCheckType::ServiceChk,
        None,
        None,
        req.comp_date,
    )
    .await
}

/// An online document of `kind`, now.  Local only.
async fn px_online(
    run: &Run,
    kind: DocKind,
    di: u32,
    prev: Option<[u8; 32]>,
) -> Result<Built, String> {
    run.build_doc(kind, di, chrono::Utc::now(), prev, None)
        .await
}

fn px_z(run: &Run, sales: u32) -> DocKind {
    DocKind::Z {
        z_no: run.z_number,
        sum_kop: SALE_SUM_KOP * i64::from(sales),
        sell_count: sales,
    }
}

/// The codes request at the closed shift on the service's tip, the `lastChk` that must then show
/// the request itself, and the pause.  Returns the first code.
async fn px_codes(run: &mut Run, rec: &mut PxRec) -> Result<String, String> {
    let di = run.server_last_di.ok_or("the service's last DI unknown")? + 1;
    let request = px_request(run, di, run.expected_tip).await?;
    px_must(run, rec, "R = codes request (hR)", &request).await?;
    let c1 = rec
        .codes
        .first()
        .cloned()
        .ok_or("the codes request was answered with no code")?;
    let (tip, _) = px_last(run, rec, "after the codes request").await?;
    if tip != request.unsigned_sha {
        return Err(format!(
            "after the accepted codes request the tip is not the request but [{}]",
            rec.name_of(tip)
        ));
    }
    let spare = rec
        .codes
        .iter()
        .skip(1)
        .take(2)
        .cloned()
        .collect::<Vec<_>>();
    run.note(&[
        ("event", "CODES".into()),
        ("c1", c1.clone()),
        ("next_two", spare.join(",")),
    ]);
    px_pause(
        run,
        Duration::from_secs(PX_AFTER_REQUEST_SECS),
        "so the next document is dated after the request",
    )
    .await;
    Ok(c1)
}

/// Close the shift of this run: one `lastChk`, one Z on the tip it shows, never a second try.
/// `Ok(false)` = the service's last document shows no shift of ours open; nothing sent.
async fn px_close_shift(run: &mut Run, rec: &mut PxRec) -> Result<bool, String> {
    rec.closing_tried = true;
    let expected = run.expected_tip;
    let (tip, di) = px_last(run, rec, "before the closing Z").await?;
    match px_close_plan(tip, expected, &rec.sent) {
        PxClose::Stop => Err(format!(
            "no Z sent: the service's last document is [{}], which our answers do not explain",
            rec.name_of(tip)
        )),
        PxClose::NoShift => {
            rec.shift_may_be_open = false;
            Ok(false)
        }
        PxClose::Z { sales } => {
            let z = px_online(run, px_z(run, sales), di + 1, Some(tip)).await?;
            let name = format!("closing Z = online Z, {sales} sale(s)");
            px_must(run, rec, &name, &z).await.map(|()| true)
        }
    }
}

/// Arm, refuse without the codes-request switch where one is sent, connect (START with the cap),
/// preflight (shift closed, online, tip readable — else REFUSED and nothing sent), log the plan.
async fn px_start(
    name: &'static str,
    (cap, doc_cap): (u32, u32),
    plan: &[(&str, &str, &str)],
    requests_codes: bool,
) -> Option<(Run, PxRec)> {
    let mut run = Run::arm(name)?;
    if requests_codes && env(ENV_ALLOW_CODE_REQUEST).as_deref() != Some("1") {
        panic!(
            "{name} REFUSED before any message: it sends one codes request (SIZE \
             {PX_CODES_SIZE}); set {ENV_ALLOW_CODE_REQUEST}=1"
        );
    }
    run.doc_cap = Some(doc_cap);
    run.connect(cap).await;
    run.preflight(false, false).await;
    note_plan(&mut run, "PLAN", plan);
    let rec = PxRec {
        preflight_tip: run.expected_tip,
        ..PxRec::default()
    };
    Some((run, rec))
}

/// The closing Z if a shift may still be open and none was tried, the final read, LEFT (after a
/// stop, or when the register is not closed and online), and VERDICT as the last line.
async fn px_finish(
    mut run: Run,
    mut rec: PxRec,
    experiment: &str,
    body: Result<Result<String, String>, Box<dyn std::any::Any + Send>>,
) {
    let (finding, stopped) = match body {
        Ok(Ok(f)) => (f, false),
        Ok(Err(e)) => (format!("STOPPED: {e}"), true),
        Err(_) => ("STOPPED: the test's own code panicked".to_string(), true),
    };
    run.note(&[("event", "BODY".into()), ("outcome", finding.clone())]);
    if rec.shift_may_be_open && !rec.closing_tried {
        let r = px_close_shift(&mut run, &mut rec).await;
        run.note(&[
            ("event", "CLEANUP".into()),
            (
                "outcome",
                match r {
                    Ok(true) => "the shift was closed by its Z".into(),
                    Ok(false) => "no shift of ours is open; nothing sent".into(),
                    Err(e) => e,
                },
            ),
        ]);
    }
    let state = px_status(&mut run, &mut rec, "final").await.ok();
    let tip = px_last(&mut run, &mut rec, "final").await.ok();
    let tip_is = tip
        .map(|(t, _)| rec.name_of(t))
        .unwrap_or_else(|| "UNREAD".into());
    let state_text = state
        .map(|(open, online)| e51_state_text(open, online))
        .unwrap_or_else(|| "UNKNOWN".into());
    let clean = state == Some((false, true));
    if stopped || !clean {
        let (what, by_hand) = px_by_hand(
            state,
            run.z_number,
            &rec.unused_codes(),
            px_sales(&rec.sent),
        )
        .unwrap_or_else(|| {
            (
                "nothing open: shift closed, register online".into(),
                "nothing to do".into(),
            )
        });
        run.note(&[
            ("event", "LEFT".into()),
            ("left", what),
            ("by_hand", by_hand),
            ("state", state_text.clone()),
            ("tip", tip.map(|(t, _)| hex_lower(&t)).unwrap_or_default()),
            ("tip_is", tip_is.clone()),
            (
                "tip_di",
                tip.map(|(_, di)| di.to_string()).unwrap_or_default(),
            ),
            ("z_number", run.z_number.to_string()),
            ("unused_codes", rec.unused_codes().join(",")),
        ]);
    }
    let answers = rec
        .sent
        .iter()
        .map(|s| {
            let reply = s
                .reply
                .as_ref()
                .map(px_reply_text)
                .unwrap_or_else(|| "NO ANSWER RECORDED".into());
            format!("{}: {reply}", s.name)
        })
        .collect::<Vec<_>>()
        .join(" | ");
    run.note(&[
        ("event", "VERDICT".into()),
        ("experiment", experiment.into()),
        ("result", px_result(&finding, state)),
        ("state", state_text),
        ("final_tip_is", tip_is),
        ("answers", answers),
        // Needed by the next run when the service's last document is not a Z.
        ("next_z_number", run.z_number.to_string()),
        ("messages_used", format!("{}/{}", run.rpcs, run.cap)),
        ("documents_sent", run.docs_sent.to_string()),
    ]);
    assert!(
        clean,
        "{experiment}: the register is NOT confirmed closed and online — see the LEFT line; {finding}"
    );
    assert!(!stopped, "{experiment}: {finding}");
}

/// A plan line of a read.
const fn px_read(what: &'static str) -> (&'static str, &'static str, &'static str) {
    (what, "key 1 (read)", "-")
}

const PX_PLAN_REQUEST: (&str, &str, &str) = (
    "codes request R (T=112, SIZE 3) at the closed shift, DI = the service's last + 1",
    "key 1 (code request)",
    "the service's tip",
);

// ─── E55 — what the service answers to a second use of an offline code ──────

fn e55_plan() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        px_read("statusRro (preflight: shift closed, online)"),
        px_read("lastChk (preflight: the tip)"),
        PX_PLAN_REQUEST,
        px_read("lastChk (must show R); then a pause of 185 s"),
        (
            "offline BEGIN #1, code c1, DI = R's + 1, <TS> = now - 3 min",
            "key 1",
            "H(R)",
        ),
        (
            "END #1, bare <MAC>, no code, DI + 1, now",
            "key 1",
            "H(BEGIN #1)",
        ),
        (
            "offline BEGIN #2, THE SAME code c1, DI + 1, now - the question",
            "key 1",
            "H(END #1)",
        ),
        (
            "END #2, bare <MAC>, DI + 1, now - ONLY if BEGIN #2 is accepted",
            "key 1",
            "H(BEGIN #2)",
        ),
        px_read("statusRro (final; 310 s after a refusal)"),
        px_read("lastChk (final)"),
    ]
}

/// **E55 — the exact answer to a second use of an offline code** (E13 saw it refused; the code
/// and the text were not recorded).  Key 1 only; no shift is ever opened.
///
/// Messages ([`e55_plan`]; 9 expected, cap 10, 5 of them not reads): preflight; the codes request
/// on the tip and `lastChk`; 185 s; BEGIN #1 (c1), its END at once; BEGIN #2 with c1 again on
/// that END — everything else about it valid (E51's shape, dated now as in E6); 310 s; final
/// read.  BEGIN #2 accepted: its END, then the final read.
///
/// Stops — nothing more but the final read — when the request, BEGIN #1 or an END is not
/// accepted, or the request is not the tip after it.  A session then left open is NOT ended here:
/// the LEFT line names it and the command (`live_e51_finish_open_session`).
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e55_reused_code_refusal_detail() {
    let Some((mut run, mut rec)) = px_start(
        "live_e55_reused_code_refusal_detail",
        (E55_CAP, E55_DOC_CAP),
        &e55_plan(),
        true,
    )
    .await
    else {
        return;
    };
    let body = AssertUnwindSafe(e55_body(&mut run, &mut rec))
        .catch_unwind()
        .await;
    px_finish(run, rec, "E55", body).await;
}

async fn e55_body(run: &mut Run, rec: &mut PxRec) -> Result<String, String> {
    let c1 = px_codes(run, rec).await?;
    let di = run.server_last_di.ok_or("the request's DI unknown")? + 1;
    let now = chrono::Utc::now();
    let last_ts = run.last_read.as_ref().and_then(|(_, _, s)| s.ts.clone());
    let begin_at = e51_begin_checked(now, last_ts.as_deref())?;
    let tip = run.expected_tip;
    let begin1 = run
        .build_doc(DocKind::Begin, di, begin_at, tip, Some(c1.clone()))
        .await?;
    let end1 = run
        .build_doc(DocKind::End, di + 1, now, Some(begin1.unsigned_sha), None)
        .await?;
    px_must(run, rec, "B1 = offline BEGIN #1 with code c1", &begin1).await?;
    px_must(run, rec, "E1 = END of session #1", &end1).await?;
    let begin2 = run
        .build_doc(
            DocKind::Begin,
            di + 2,
            chrono::Utc::now(),
            Some(end1.unsigned_sha),
            Some(c1),
        )
        .await?;
    let name = "B2 = offline BEGIN #2 with THE SAME code c1";
    match px_send(run, rec, name, &begin2).await? {
        PxReply::Accepted { .. } => {
            let end2 = px_online(run, DocKind::End, di + 3, Some(begin2.unsigned_sha)).await?;
            px_must(run, rec, "E2 = END of session #2", &end2).await?;
            Ok("UNEXPECTED: a BEGIN with an already used code was ACCEPTED (its END too)".into())
        }
        r @ PxReply::Refused { .. } => Ok(format!(
            "a BEGIN with an already used code: {}",
            px_reply_text(&r)
        )),
        r => Err(format!("{name}: {}", px_reply_text(&r))),
    }
}

// ─── E54 — an offline-session END with no BEGIN ─────────────────────────────

fn e54_plan() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        px_read("statusRro (preflight: shift closed, online)"),
        px_read("lastChk (preflight: the tip)"),
        (
            "offline-session END, bare <MAC>, no code, DI = the service's last + 1, now - no BEGIN before it",
            "key 1",
            "the service's tip",
        ),
        px_read("statusRro (final; 310 s after a refusal, at once after an acceptance)"),
        px_read("lastChk (final)"),
    ]
}

/// **E54 — an offline-session END with no BEGIN before it.**  Key 1; no codes are needed: an END
/// carries neither a code nor anything else from its BEGIN — `<C T="110">`, a local number, the
/// time, a bare `<MAC>` with the previous hash ([`doc_xml`], exactly E51's).
///
/// Messages ([`e54_plan`]; always 5, cap 5, one document): preflight; the END on the tip; final
/// read — the mode the service shows — 310 s later after a refusal, at once after an acceptance.
/// Nothing else is ever sent, whatever the answer; a register then left offline is named by the
/// LEFT line.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e54_end_without_begin() {
    let Some((mut run, mut rec)) = px_start(
        "live_e54_end_without_begin",
        (E54_CAP, E54_DOC_CAP),
        &e54_plan(),
        false,
    )
    .await
    else {
        return;
    };
    let body = AssertUnwindSafe(e54_body(&mut run, &mut rec))
        .catch_unwind()
        .await;
    px_finish(run, rec, "E54", body).await;
}

async fn e54_body(run: &mut Run, rec: &mut PxRec) -> Result<String, String> {
    let di = run.server_last_di.ok_or("the service's last DI unknown")? + 1;
    let end = px_online(run, DocKind::End, di, run.expected_tip).await?;
    let name = "E = offline-session END without a BEGIN";
    match px_send(run, rec, name, &end).await? {
        PxReply::Accepted { .. } => {
            Ok("UNEXPECTED: an END without a BEGIN was ACCEPTED (the mode after it: state)".into())
        }
        r @ PxReply::Refused { .. } => Ok(format!("an END without a BEGIN: {}", px_reply_text(&r))),
        r => Err(format!("{name}: {}", px_reply_text(&r))),
    }
}

// ─── E56 — an offline document when no offline session exists ───────────────

fn e56_plan() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        px_read("statusRro (preflight: shift closed, online)"),
        px_read("lastChk (preflight: the tip)"),
        PX_PLAN_REQUEST,
        px_read("lastChk (must show R); then a pause of 185 s"),
        ("online SHIFT_OPEN, DI 0, now", "key 1", "H(R)"),
        (
            "sale of 1.00 formed as an OFFLINE document (code c1), DI 1, now, no BEGIN - the question",
            "key 1",
            "H(SHIFT_OPEN)",
        ),
        px_read("after 310 s: statusRro (the shift open, the register online?)"),
        px_read("lastChk (is the sale held?)"),
        (
            "online Z on that tip: no sales, or the 1.00 sale if the service holds it",
            "key 1",
            "the service's tip: H(SHIFT_OPEN), or H(the sale)",
        ),
        px_read("statusRro (final)"),
        px_read("lastChk (final)"),
    ]
}

/// **E56 — an offline-coded sale while no offline session exists.**  Key 1.
///
/// Messages ([`e56_plan`]; always 11, cap 11, 4 of them not reads): preflight; the codes request
/// on the tip and `lastChk`; 185 s; ONLINE shift open; ONE sale with the code in `<MAC ID>` and
/// `id_offline`, as E6 / E13 form one, although no BEGIN was sent; 310 s whatever the answer;
/// `statusRro`, `lastChk`; the ONLINE Z on the tip the service shows — without sales if that is
/// the shift open, counting the 1.00 sale if it is the sale; final read.
///
/// Stops: the request or the shift open not accepted (an unclear shift open that the service
/// turns out to hold is closed by its Z after the pause); after the sale the service reports the
/// register offline or no shift — then no Z is sent, and the LEFT line names what is open and the
/// command (`live_close_leftover_shift`).  A Z not accepted is never tried again.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e56_offline_document_outside_a_session() {
    let Some((mut run, mut rec)) = px_start(
        "live_e56_offline_document_outside_a_session",
        (E56_CAP, E56_DOC_CAP),
        &e56_plan(),
        true,
    )
    .await
    else {
        return;
    };
    let body = AssertUnwindSafe(e56_body(&mut run, &mut rec))
        .catch_unwind()
        .await;
    px_finish(run, rec, "E56", body).await;
}

async fn e56_body(run: &mut Run, rec: &mut PxRec) -> Result<String, String> {
    let c1 = px_codes(run, rec).await?;
    let open = px_online(run, DocKind::ShiftOpen, 0, run.expected_tip).await?;
    px_must(run, rec, "O = online SHIFT_OPEN", &open).await?;
    let sale = run
        .build_doc(
            DocKind::Sale,
            1,
            chrono::Utc::now(),
            Some(open.unsigned_sha),
            Some(c1),
        )
        .await?;
    let name = "S = offline-coded sale with no session";
    let reply = px_send(run, rec, name, &sale).await?;
    // The 310 s are kept after an acceptance too.
    rec.quiet_from = Some(std::time::Instant::now());
    let (shift_open, online) = match px_status(run, rec, "after the sale").await {
        Ok(s) => s,
        Err(e) => {
            rec.closing_tried = true;
            return Err(format!("statusRro after the sale: {e}; no Z sent"));
        }
    };
    if !shift_open || !online {
        rec.closing_tried = true;
        return Err(format!(
            "after the sale ({}) the service reports {}; no Z sent",
            px_reply_text(&reply),
            e51_state_text(shift_open, online)
        ));
    }
    if !px_close_shift(run, rec).await? {
        return Err("the last document shows no shift of ours open; no Z sent".into());
    }
    let held = match px_sales(&rec.sent) {
        Some(0) => "NOT held; the Z has no sales",
        _ => "HELD; the Z counts it",
    };
    let text = format!(
        "an offline-coded sale outside a session: {} - by the tip it is {held}",
        px_reply_text(&reply)
    );
    match reply {
        PxReply::Accepted { .. } => Ok(format!("UNEXPECTED: {text}")),
        PxReply::Refused { .. } => Ok(text),
        PxReply::Unreadable(_) => Err(text),
    }
}

// ─── E52 — a codes request built on an earlier document of ours ─────────────

fn e52_plan() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        px_read("statusRro (preflight: shift closed, online)"),
        px_read("lastChk (preflight: the tip h0)"),
        ("D1 = online SHIFT_OPEN, DI 0, now", "key 1", "h0"),
        ("D2 = online Z, no sales, DI 1, now", "key 1", "h1 = H(D1)"),
        (
            "codes request R (T=112, SIZE 3), DI 2, now - the question",
            "key 1 (code request)",
            "h1 - STALE on purpose, the tip is h2 = H(D2)",
        ),
        px_read("lastChk (what is the tip now; 310 s after a refusal, which ends the run here)"),
        (
            "R accepted: online SHIFT_OPEN, DI 0, now",
            "key 1",
            "hR = H(R)",
        ),
        px_read("only if that is refused: 310 s, lastChk"),
        (
            "only then: online SHIFT_OPEN, DI 0, now",
            "key 1",
            "the service's tip",
        ),
        (
            "online Z, no sales, DI 1, now, for whichever shift opened",
            "key 1",
            "H(that SHIFT_OPEN)",
        ),
        px_read("statusRro (final)"),
        px_read("lastChk (final)"),
    ]
}

/// **E52 — is a codes request built on an EARLIER document of ours taken, and what is the tip
/// after it?**  Key 1.
///
/// Messages ([`e52_plan`]; cap 12, 6 of them not reads): preflight (h0); online shift open D1 on
/// h0; online Z without sales D2 on h1; the codes request on h1, stale; `lastChk`.
/// * Refused (8 in all): the refusal's code, text and the hashes it names, each compared with
///   h0 / h1 / h2; 310 s; `lastChk`; nothing more but the final read.
/// * Accepted, the shift open on hR accepted (10 in all): its Z; final read.
/// * Accepted, the shift open on hR refused (12 in all): 310 s; `lastChk`; a shift open on the
///   tip the service reports; its Z; final read.
///
/// Stops — a shift that may be open is closed by one `lastChk` + one Z after the pause — on any
/// other answer: D1 / D2 not accepted, `-3` / `-4` or no readable answer to the request or to a
/// shift open, a tip that is neither R nor D2.  A Z not accepted is never tried again.  The final
/// read asks `statusRro` first: in the one longest stop (the second shift open unclear) the cap
/// leaves no message for its `lastChk`.
#[tokio::test]
#[ignore = "LIVE tax-service experiment: --features live-dps, --ignored, PRRO_LIVE_DPS=1, PRRO_LIVE_EXPERIMENT=<test name>"]
async fn live_e52_codes_request_on_a_stale_tip() {
    let Some((mut run, mut rec)) = px_start(
        "live_e52_codes_request_on_a_stale_tip",
        (E52_CAP, E52_DOC_CAP),
        &e52_plan(),
        true,
    )
    .await
    else {
        return;
    };
    let body = AssertUnwindSafe(e52_body(&mut run, &mut rec))
        .catch_unwind()
        .await;
    px_finish(run, rec, "E52", body).await;
}

async fn e52_body(run: &mut Run, rec: &mut PxRec) -> Result<String, String> {
    let d1 = px_online(run, DocKind::ShiftOpen, 0, run.expected_tip).await?;
    px_must(run, rec, "h1 = D1, online SHIFT_OPEN", &d1).await?;
    let d2 = px_online(run, px_z(run, 0), 1, Some(d1.unsigned_sha)).await?;
    px_must(run, rec, "h2 = D2, online Z without sales", &d2).await?;
    let request = px_request(run, 2, Some(d1.unsigned_sha)).await?;
    let name = "hR = R, codes request on the STALE h1";
    let reply = px_send(run, rec, name, &request).await?;
    match &reply {
        PxReply::Accepted { .. } => {}
        PxReply::Refused { code, text } => {
            let named = rec.hashes_named(text);
            let (tip, _) = px_last(run, rec, "after the refused request").await?;
            let out = format!(
                "a codes request on a stale tip: {}; the text names {named}; the tip after it is \
                 [{}]",
                px_reply_text(&reply),
                rec.name_of(tip)
            );
            return if px_says_nothing(*code) {
                Err(out)
            } else {
                Ok(out)
            };
        }
        PxReply::Unreadable(_) => return Err(format!("{name}: {}", px_reply_text(&reply))),
    }
    let (tip, _) = px_last(run, rec, "after the accepted request").await?;
    let tip_after = rec.name_of(tip);
    if tip != request.unsigned_sha && tip != d2.unsigned_sha {
        return Err(format!(
            "the stale request was accepted and the tip is neither it nor D2 but [{tip_after}]"
        ));
    }
    let on_request = px_online(run, DocKind::ShiftOpen, 0, Some(request.unsigned_sha)).await?;
    let name = "O1 = online SHIFT_OPEN on hR";
    let reply = px_send(run, rec, name, &on_request).await?;
    let named = match &reply {
        PxReply::Accepted { .. } => {
            let z = px_online(run, px_z(run, 0), 1, Some(on_request.unsigned_sha)).await?;
            px_must(run, rec, "Z1 = online Z without sales on O1", &z).await?;
            return Ok(format!(
                "request on a stale tip accepted; the service re-based on it (lastChk after it: \
                 [{tip_after}])"
            ));
        }
        PxReply::Refused { code, text } if !px_says_nothing(*code) => rec.hashes_named(text),
        _ => return Err(format!("{name}: {}", px_reply_text(&reply))),
    };
    let (tip, _) = px_last(run, rec, "after the refused shift open on hR").await?;
    let wanted = rec.name_of(tip);
    if tip == on_request.unsigned_sha {
        // Refused by the answer, yet the last document: the closing reads and closes it.
        rec.shift_may_be_open = true;
        return Err(format!("{name}: refused, yet it is the service's tip"));
    }
    let on_tip = px_online(run, DocKind::ShiftOpen, 0, Some(tip)).await?;
    px_must(
        run,
        rec,
        "O2 = online SHIFT_OPEN on the service's tip",
        &on_tip,
    )
    .await?;
    let z = px_online(run, px_z(run, 0), 1, Some(on_tip.unsigned_sha)).await?;
    px_must(run, rec, "Z2 = online Z without sales on O2", &z).await?;
    Ok(format!(
        "request on a stale tip accepted (lastChk after it: [{tip_after}]), but a shift open on \
         hR: {}; its text names {named}; the hash the service wanted, proven by the accepted \
         shift open on it: {} = [{wanted}]",
        px_reply_text(&reply),
        hex_lower(&tip)
    ))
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
    assert!(register_checked(Some("4000162280"), Some("4000000055")).is_err());
    assert!(register_checked(Some("400016228"), Some("400016228")).is_err());
    assert!(register_checked(Some("40001622x0"), Some("40001622x0")).is_err());
    assert_eq!(
        register_checked(Some("4000000055"), Some("4000000055")),
        Ok("4000000055".to_string())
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
    assert_eq!(E9_CAP, 16);
    assert_eq!(E9B_CAP, 13);
    assert_eq!((E3A_CAP, E3A_CAP + CODE_REQUEST_RPCS), (6, 8));
    assert_eq!(E3B_CAP, 15);
    assert_eq!((E4_CAP, E4_CAP + CODE_REQUEST_RPCS), (18, 20));
    assert_eq!((E6_CAP, E6_CAP + CODE_REQUEST_RPCS), (16, 18));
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
    let mut z = b"<RQ V ='1'><DAT FN='4000000055' TN='".to_vec();
    z.extend_from_slice(&[0xCF, 0xCD, b' ']);
    z.extend_from_slice(
        b"3000000017' DI='12' ZN='0' V='1'><Z NO='4'><M T='0' NM='CASH' SMI='0' SMO='0'/></Z>\
          <TS>20261212120000</TS></DAT><MAC>ab</MAC></RQ>",
    );
    let s = parse_doc_summary(&z);
    assert_eq!(s.fiscal_number.as_deref(), Some("4000000055"));
    assert_eq!(s.tn_digits.as_deref(), Some("3000000017"));
    assert_eq!((s.di, s.z_no), (Some(12), Some(4)));
    let begin = b"<?xml version='1.0' encoding='windows-1251'?><RQ V ='1'><DAT  FN='4000000055' \
                  TN='3000000017' ZN='' DI='8' V='1'><C T='109'></C><TS>1</TS></DAT>\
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
fn offline_documents_carry_the_code_like_production() {
    let prev = sha256(b"p");
    let at = "20261212120000";
    let code = Some("eYme-jhnkWQ");
    for (kind, di) in [
        (DocKind::ShiftOpen, 0),
        (DocKind::Sale, 3),
        (DocKind::Begin, 2),
        (
            DocKind::Z {
                z_no: 5,
                sum_kop: 100,
                sell_count: 1,
            },
            4,
        ),
    ] {
        let xml = doc_xml(&kind, "4000000055", "3000000017", at, Some(&prev), di, code).unwrap();
        let s = parse_doc_summary(&xml);
        assert_eq!(s.mac_id.as_deref(), code, "{kind:?} must carry <MAC ID>");
        assert_eq!(s.di, Some(di), "{kind:?}");
        let text = String::from_utf8_lossy(&xml).to_string();
        assert!(text.contains(&format!("<MAC ID='eYme-jhnkWQ'>{}</MAC>", hex_lower(&prev))));
    }
    // END: online-shaped, bare <MAC>, as the drain mints it.
    let end = doc_xml(
        &DocKind::End,
        "4000000055",
        "3000000017",
        at,
        Some(&prev),
        6,
        None,
    )
    .unwrap();
    assert_eq!(parse_doc_summary(&end).mac_id, None);
    assert_eq!(parse_doc_summary(&end).kind(), "OFFLINE_END");
    // The online sale builder and the offline one agree byte for byte without a code.
    assert_eq!(
        doc_xml(
            &DocKind::Sale,
            "4000000055",
            "3000000017",
            at,
            Some(&prev),
            3,
            None
        )
        .unwrap(),
        sale_xml("4000000055", "3000000017", at, Some(&prev), 3).unwrap()
    );
}

#[test]
fn wire_shape_follows_production_envelope() {
    assert_eq!(wire_shape(&DocKind::ShiftOpen, 7).1, 0);
    assert_eq!(
        wire_shape(&DocKind::ShiftOpen, 7).2,
        DpsCheckType::ServiceChk
    );
    assert_eq!(
        wire_shape(&DocKind::Sale, 7),
        ("SALE", 7, DpsCheckType::Chk)
    );
    assert_eq!(wire_shape(&DocKind::Begin, 7).2, DpsCheckType::ServiceChk);
    assert_eq!(wire_shape(&DocKind::End, 8).1, 8);
    let z = DocKind::Z {
        z_no: 1,
        sum_kop: 0,
        sell_count: 0,
    };
    assert_eq!(wire_shape(&z, 9), ("Z_REPORT", 9, DpsCheckType::ZReport));
}

#[test]
fn key_ids_compare_like_the_tax_service() {
    assert!(same_key_id("00ab:CD", "ABCD"));
    assert!(same_key_id("abcd", "ABCD"));
    assert!(!same_key_id("ABCD", "ABCE"));
    assert!(!same_key_id("", ""));
    assert!(!same_key_id("zz", "--"));
}

#[test]
fn codes_lists_and_sources() {
    assert_eq!(
        codes_checked(Some("a1, b-2,c_3"), 3),
        Ok(vec!["a1".to_string(), "b-2".to_string(), "c_3".to_string()])
    );
    assert!(codes_checked(Some("a1,b2"), 3).is_err());
    assert!(codes_checked(Some("a1,a1,b2"), 3).is_err());
    assert!(codes_checked(Some("a1,b 2,c3"), 3).is_err());
    assert!(codes_checked(None, 1).is_err());
    assert_eq!(code_count_checked(None), Ok(6));
    assert!(code_count_checked(Some("11")).is_err());
    assert!(code_count_checked(Some("0")).is_err());
    assert_eq!(
        codes_source_checked(None, Some("1"), None, 4),
        Ok(CodesSource::Request(6))
    );
    assert!(codes_source_checked(None, Some("1"), Some("3"), 4).is_err());
    assert!(codes_source_checked(None, None, None, 3).is_err());
    assert!(matches!(
        codes_source_checked(Some("a,b,c"), Some("1"), None, 3),
        Ok(CodesSource::Given(_))
    ));
    assert_eq!(e4_wait_checked(None), Ok(600));
    assert!(e4_wait_checked(Some("901")).is_err());
    assert!(e4_wait_checked(Some("0")).is_err());
    assert_eq!(shift_sales_checked(Some("1")), Ok(1));
    assert!(shift_sales_checked(None).is_err());
    assert_eq!(e6_numbering_checked(None), Ok(false));
    assert_eq!(e6_numbering_checked(Some("production")), Ok(true));
    assert!(e6_numbering_checked(Some("x")).is_err());
}

#[test]
fn batch_three_caps_are_the_documented_numbers() {
    assert_eq!(OFFLINE_CLOSING, 9);
    assert_eq!(E10_CAP, 18);
    assert_eq!((e11_cap(false), e11_cap(true)), (19, 17));
    assert_eq!(E12_CAP, 17);
    assert_eq!(e13_cap("same_code_twice"), 16);
    assert_eq!(e13_cap("out_of_order"), 15);
    assert_eq!(e13_cap("old_batch_after_new"), 20);
    assert_eq!((E14_CAP, E15_CAP, E16_CAP, E17_CAP), (12, 12, 13, 11));
    assert_eq!(E18_CAP, 18);
    assert_eq!((E19A_CAP, E19B_CAP), (8, 14));
    assert_eq!(req_extra(&CodesSource::Request(6)), 2);
    assert_eq!(req_extra(&CodesSource::Given(vec![])), 0);
}

#[test]
fn variants_are_explicit() {
    assert_eq!(variant_checked("V", Some("gap"), E16_VARIANTS), Ok("gap"));
    assert!(variant_checked("V", None, E16_VARIANTS).is_err());
    assert!(variant_checked("V", Some("Gap"), E16_VARIANTS).is_err());
    for v in E12_VARIANTS {
        assert!(e12_codes(v) >= 2);
    }
    assert_eq!(e12_codes("second_begin"), 3);
    assert_eq!(
        (e13_codes("out_of_order"), e13_codes("same_code_twice")),
        (3, 2)
    );
    assert_eq!(ts_offset_checked(Some("-7200")), Ok(-7200));
    assert_eq!(ts_offset_checked(Some("+90")), Ok(90));
    assert!(ts_offset_checked(Some("7201")).is_err());
    assert!(ts_offset_checked(None).is_err());
    assert!(expect(Sent::Accepted, "x").is_ok());
    assert!(expect(Sent::Refused, "x").is_err());
    assert!(expect(Sent::Unknown, "x").is_err());
}

#[test]
fn e16_plans() {
    let dis = |v: &str| {
        e16_plan(v, 9)
            .into_iter()
            .map(|(d, _)| d)
            .collect::<Vec<_>>()
    };
    assert_eq!(dis("gap"), vec![1, 3]);
    assert_eq!(dis("repeat"), vec![1, 1]);
    assert_eq!(dis("continuous"), vec![11, 12]);
    assert_eq!(dis("backwards"), vec![2, 1]);
    // `repeat`: the second sale has the same number and sum but different content.
    let plan = e16_plan("repeat", 0);
    assert_eq!(
        (plan[0].1.clone(), plan[1].1.clone()),
        (DocKind::Sale, DocKind::SaleAlt)
    );
    let prev = sha256(b"p");
    let a = doc_xml(
        &DocKind::Sale,
        "4000000055",
        "1",
        "20261212120000",
        Some(&prev),
        1,
        None,
    )
    .unwrap();
    let b = doc_xml(
        &DocKind::SaleAlt,
        "4000000055",
        "1",
        "20261212120000",
        Some(&prev),
        1,
        None,
    )
    .unwrap();
    assert_ne!(a, b);
    assert_eq!(parse_doc_summary(&b).di, Some(1));
}

#[test]
fn e26_round_plan_parses_and_bounds() {
    let plan = rounds_checked(None).unwrap();
    assert_eq!(plan.len(), 8);
    assert!(plan[..5].iter().all(|r| *r
        == RoundPlan {
            copies: 2,
            offset_ms: 0
        }));
    assert_eq!(
        plan[5],
        RoundPlan {
            copies: 2,
            offset_ms: 20
        }
    );
    assert_eq!(
        plan[6],
        RoundPlan {
            copies: 2,
            offset_ms: 100
        }
    );
    assert_eq!(
        plan[7],
        RoundPlan {
            copies: 4,
            offset_ms: 0
        }
    );
    assert_eq!(
        rounds_checked(Some(" 3 , 2+50 ")).unwrap(),
        vec![
            RoundPlan {
                copies: 3,
                offset_ms: 0
            },
            RoundPlan {
                copies: 2,
                offset_ms: 50
            }
        ]
    );
    for bad in ["", ",", "1", "9", "2+x", "2+1001", "x", "2,,2"] {
        assert!(
            rounds_checked(Some(bad)).is_err(),
            "{bad:?} must be refused"
        );
    }
    assert!(rounds_checked(Some(&vec!["2"; 21].join(","))).is_err());
    assert!(rounds_checked(Some(&vec!["2"; 20].join(","))).is_ok());
    // Copy i waits i × offset.
    let r = RoundPlan {
        copies: 4,
        offset_ms: 20,
    };
    assert_eq!(
        (0..4).map(|i| copy_delay_ms(&r, i)).collect::<Vec<_>>(),
        vec![0, 20, 40, 60]
    );
    // The default plan's cap: 2 + 1 + (8 × 2 copies... ) + 7.
    assert_eq!(e26_cap(&plan), 54);
    assert_eq!(
        e26_cap(&[RoundPlan {
            copies: 2,
            offset_ms: 0
        }]),
        15
    );
}

#[test]
fn e26_copies_are_byte_identical_clones() {
    let envelope = CheckEnvelope {
        rro_fn: "4000000055".into(),
        date_time: 20_261_213_120_000,
        check_sign: vec![1, 2, 3, 4],
        local_number: 3,
        check_type: DpsCheckType::Chk,
        id_offline: String::new(),
        id_cancel: String::new(),
    };
    let copies: Vec<CheckEnvelope> = (0..4).map(|_| envelope.clone()).collect();
    let hashes: Vec<[u8; 32]> = copies.iter().map(|e| e.wire_hash()).collect();
    assert!(all_same_hash(&hashes));
    assert!(!all_same_hash(&[]));
    // Any differing wire field breaks the equality the experiment checks before sending.
    let mut other = envelope.clone();
    other.date_time += 1;
    assert!(!all_same_hash(&[envelope.wire_hash(), other.wire_hash()]));
    let mut other = envelope.clone();
    other.check_sign.push(5);
    assert!(!all_same_hash(&[envelope.wire_hash(), other.wire_hash()]));
}

#[test]
fn e26_round_decisions_and_verdict() {
    let ok = |id: &str| {
        Answer::Ok(CheckAck {
            id: id.into(),
            id_sign: vec![],
            data_sign: vec![],
        })
    };
    let refused = Answer::Refused {
        code: -12,
        message: "x".into(),
    };
    let (a, b, empty) = (ok("A"), ok("B"), ok(""));
    assert_eq!(distinct_ids(&[&a, &refused, &a]), vec!["A".to_string()]);
    assert_eq!(distinct_ids(&[&a, &b]).len(), 2);
    assert!(distinct_ids(&[&empty, &refused]).is_empty());

    assert_eq!(
        decide_round(1, Some(TipVerdict::SentDoc)),
        RoundDecision::Accepted
    );
    assert_eq!(
        decide_round(0, Some(TipVerdict::SentDoc)),
        RoundDecision::Accepted
    );
    assert_eq!(
        decide_round(0, Some(TipVerdict::Predecessor)),
        RoundDecision::NotAccepted
    );
    assert!(matches!(
        decide_round(1, Some(TipVerdict::Predecessor)),
        RoundDecision::Stop(_)
    ));
    assert!(matches!(
        decide_round(0, Some(TipVerdict::Other)),
        RoundDecision::Stop(_)
    ));
    assert!(matches!(decide_round(2, None), RoundDecision::Stop(_)));

    let rec = |round: usize, ids: &[&str], clean: bool| RoundRec {
        round,
        copies: 2,
        offset_ms: 0,
        ids: ids.iter().map(|s| s.to_string()).collect(),
        cells: vec![],
        lastchk_ours: Some(true),
        clean,
    };
    let all_clean: Vec<RoundRec> = (1..=8).map(|r| rec(r, &["A"], true)).collect();
    assert_eq!(
        e26_verdict(&all_clean, 8, None),
        "never two numbers in 8 rounds"
    );
    let mut two = all_clean.clone();
    two[2] = rec(3, &["A", "B"], true);
    assert_eq!(e26_verdict(&two, 8, None), "TWO NUMBERS in rounds [3]");
    assert!(e26_verdict(&all_clean[..5], 8, Some("round 6: x"))
        .starts_with("inconclusive: never two numbers in 5"));
    assert!(
        e26_verdict(&[], 8, Some("shift open refused")).starts_with("inconclusive: no clean round")
    );
    let mut unclear = all_clean.clone();
    unclear[7].clean = false;
    assert!(e26_verdict(&unclear, 8, None).starts_with("inconclusive"));
}

const R_FN: &str = "4000000055";
const R_TN: &str = "3000000017";
const R_TS: &str = "20261213120000";

fn r_xml(c: &HandCheck, di: u32) -> String {
    let prev = sha256(b"p");
    let xml = hand_check_xml(R_FN, R_TN, R_TS, Some(&prev), di, c).unwrap();
    prro::xml::cp1251::decode(&xml).unwrap()
}

fn r_z_xml(z: &HandZ) -> String {
    let prev = sha256(b"p");
    let xml = hand_z_xml(R_FN, R_TN, R_TS, Some(&prev), 9, z).unwrap();
    prro::xml::cp1251::decode(&xml).unwrap()
}

#[test]
fn rounding_cp1251_matches_the_production_decoder() {
    let text = "ПРО_каса Ґґ Єє Іі Її Ёё abc 123 <M SM=\"1\"/>";
    let bytes = cp1251_hand(text).unwrap();
    assert_eq!(prro::xml::cp1251::decode(&bytes).as_deref(), Some(text));
    assert_eq!(cp1251_hand("CASH").unwrap(), b"CASH".to_vec());
    assert!(cp1251_hand("漢").is_err());
}

#[test]
fn hand_sale_without_rounding_is_the_production_sale() {
    // The production builder's sale (SALE_BODY_JSON: one line 1.00, cash 1.00) and the
    // hand-built one with nothing added must be the same bytes.
    let prev = sha256(b"p");
    let hand = HandCheck {
        ret: false,
        lines: one_line(100),
        pays: vec![cash(100)],
        total: 100,
    };
    assert_eq!(
        hand_check_xml(R_FN, R_TN, R_TS, Some(&prev), 3, &hand).unwrap(),
        doc_xml(&DocKind::Sale, R_FN, R_TN, R_TS, Some(&prev), 3, None).unwrap()
    );
}

#[test]
fn hand_z_without_rounding_is_the_production_z() {
    let prev = sha256(b"p");
    let mut tally = ShiftTally::default();
    tally.add(&HandCheck {
        ret: false,
        lines: one_line(100),
        pays: vec![cash(100)],
        total: 100,
    });
    let z = tally.z(7, ZMode::Rounded);
    assert_eq!(
        hand_z_xml(R_FN, R_TN, R_TS, Some(&prev), 4, &z).unwrap(),
        z_xml(R_FN, R_TN, R_TS, Some(&prev), 4, 7, 100, 1).unwrap()
    );
    // A shift with no sale: no payment row, like the production Z.
    let empty = ShiftTally::default().z(7, ZMode::Rounded);
    assert_eq!(
        hand_z_xml(R_FN, R_TN, R_TS, Some(&prev), 4, &empty).unwrap(),
        z_xml(R_FN, R_TN, R_TS, Some(&prev), 4, 7, 0, 0).unwrap()
    );
}

#[test]
fn rounding_documents_carry_the_attributes_as_specified() {
    let docs = |exp, total| {
        rounding_plan(exp, total)
            .iter()
            .map(|s| r_xml(&s.check, 1))
            .collect::<Vec<_>>()
    };
    let e31 = docs(RoundingExp::E31, false);
    assert!(e31[0].contains(r#"<M N="2" NM="CASH" SM="5050" SMB="5051" SMM="1" T="0"></M>"#));
    assert!(
        e31[0].contains(r#"<P C="exp-1" N="1" NM="Test item" PRC="5051" Q="1000" SM="5051"></P>"#)
    );
    assert!(e31[0].contains(&format!(
        r#"<E FN="{R_FN}" N="3" NO="1" SM="5051" TS="{R_TS}"></E>"#
    )));
    assert!(e31[1].contains(r#"<M N="2" NM="CASH" SM="5060" SMB="5057" SMP="3" T="0"></M>"#));
    assert!(e31[1].contains(r#"SM="5057" TS="#));
    let e32 = docs(RoundingExp::E32, false);
    assert!(e32[0].contains(r#"<M N="2" NM="CASH" SM="5050" SMB="5051" SMM="5" T="0"></M>"#));
    assert!(e32[1].contains(r#"<M N="2" NM="CASH" SM="5040" SMB="5051" SMM="1" T="0"></M>"#));
    let e33 = docs(RoundingExp::E33, false);
    assert!(e33[0].contains(
        r#"<M N="2" NM="CARD" SM="3000" T="1"></M><M N="3" NM="CASH" SM="2050" SMB="2051" SMM="1" T="0"></M><E "#
    ));
    assert!(docs(RoundingExp::E33, true)[0].contains(r#"SM="2050" SMB="5051" SMM="1""#));
    let e34 = docs(RoundingExp::E34, false);
    assert!(e34[0]
        .contains(r#"<M N="2" NM="CASH" RM="3440" SM="60000" SMB="56555" SMP="5" T="0"></M>"#));
    assert!(e34[0].contains(r#"SM="56555" TS="#));
    let e37 = docs(RoundingExp::E37, false);
    assert!(e37[0].contains(r#"<C T="0">"#));
    assert!(e37[1].contains(r#"<C T="1">"#));
    assert!(e37[1].contains(r#"<M N="2" NM="CASH" SM="5050" SMB="5051" SMM="1" T="0"></M>"#));
    assert!(!e37[1].contains("RM="));
    assert!(rounding_plan(RoundingExp::E37, false)[1].refers_to_sale);
    let e38 = docs(RoundingExp::E38, false);
    assert!(e38[0].contains(
        r#"PRC="10000" Q="1000" SM="10000"></P><M N="2" NM="CASH" SM="15000" T="0"></M>"#
    ));
    assert!(e38[0].contains(r#"NO="1" SM="15000" TS="#));
    assert!(e38[1].contains(r#"SM="10000"></P><M N="2" NM="CASH" SM="5000" T="0"></M>"#));
    assert!(e38[1].contains(r#"NO="1" SM="5000" TS="#));
    for exp in [RoundingExp::E35, RoundingExp::E36] {
        assert_eq!(rounding_plan(exp, false)[0].check, rounded_down_sale());
    }
    // No document of these experiments is longer than one line of goods + two rows.
    for exp in [RoundingExp::E31, RoundingExp::E34, RoundingExp::E38] {
        assert!(docs(exp, false)
            .iter()
            .all(|x| x.starts_with(r#"<RQ NDv="ПРО_каса" PrV="1.1" V="1"><DAT DI="1""#)));
    }
}

/// The arithmetic the CORRECT rounded documents must satisfy (and E32's must not).
fn rounding_rows_consistent(c: &HandCheck) -> bool {
    let lines: i64 = c.lines.iter().map(|l| l.sum).sum();
    let others: i64 = c.pays.iter().filter(|p| p.t != "0").map(|p| p.sm).sum();
    c.pays.iter().filter(|p| p.t == "0").all(|p| {
        let smb = p.smb.unwrap_or(c.total - others);
        let rounded = smb - p.smm.unwrap_or(0) + p.smp.unwrap_or(0);
        smb == c.total - others
            && rounded % 10 == 0
            && (rounded - smb).abs() <= 5
            && p.sm - p.rm.unwrap_or(0) == rounded
    }) && lines == c.total
}

#[test]
fn rounding_arithmetic_of_the_documents() {
    for exp in [
        RoundingExp::E31,
        RoundingExp::E33,
        RoundingExp::E34,
        RoundingExp::E37,
    ] {
        for s in rounding_plan(exp, false) {
            assert!(rounding_rows_consistent(&s.check), "{exp:?} {}", s.label);
        }
    }
    for s in rounding_plan(RoundingExp::E32, false) {
        assert!(
            !rounding_rows_consistent(&s.check),
            "E32 is wrong on purpose: {}",
            s.label
        );
    }
    // E38: the total is not the lines' sum.
    for s in rounding_plan(RoundingExp::E38, false) {
        assert_ne!(
            s.check.total,
            s.check.lines.iter().map(|l| l.sum).sum::<i64>()
        );
    }
}

#[test]
fn rounding_z_from_what_was_accepted() {
    let tally_of = |exp: RoundingExp| {
        let mut t = ShiftTally::default();
        for s in rounding_plan(exp, false) {
            t.add(&s.check);
        }
        t
    };
    let e31 = tally_of(RoundingExp::E31);
    let z = r_z_xml(&e31.z(47, ZMode::Rounded));
    assert!(z.contains(r#"<Z NO="47"><M NM="CASH" SMI="10110" SMIM="1" SMIP="3" SMO="0" T="0"></M><NC NI="2" NO="0"></NC></Z>"#));
    assert!(z.contains(r#"ZN="47""#));
    let plain = r_z_xml(&e31.z(47, ZMode::Plain));
    assert!(plain.contains(r#"<M NM="CASH" SMI="10110" SMO="0" T="0"></M>"#));
    // Only E31(b) accepted: rounding up only.
    let mut only_b = ShiftTally::default();
    only_b.add(&rounding_plan(RoundingExp::E31, false)[1].check);
    assert!(r_z_xml(&only_b.z(1, ZMode::Rounded))
        .contains(r#"<M NM="CASH" SMI="5060" SMIP="3" SMO="0" T="0"></M>"#));
    let e35 = tally_of(RoundingExp::E35);
    assert!(r_z_xml(&e35.z(1, rounding_z_modes(RoundingExp::E35).0))
        .contains(r#"<M NM="CASH" SMI="5050" SMO="0" T="0"></M>"#));
    assert!(r_z_xml(&e35.z(1, rounding_z_modes(RoundingExp::E35).1))
        .contains(r#"SMI="5050" SMIM="1" SMO="0""#));
    let e36 = tally_of(RoundingExp::E36);
    assert!(r_z_xml(&e36.z(1, rounding_z_modes(RoundingExp::E36).0))
        .contains(r#"SMI="5050" SMIM="-1" SMO="0""#));
    let e37 = tally_of(RoundingExp::E37);
    assert!(r_z_xml(&e37.z(1, ZMode::Rounded)).contains(
        r#"<M NM="CASH" SMI="5050" SMIM="1" SMO="5050" SMOM="1" T="0"></M><NC NI="1" NO="1"></NC>"#
    ));
    assert!(r_z_xml(&tally_of(RoundingExp::E34).z(1, ZMode::Rounded))
        .contains(r#"<M NM="CASH" SMI="56560" SMIP="5" SMO="0" T="0"></M>"#));
    assert!(r_z_xml(&tally_of(RoundingExp::E33).z(1, ZMode::Rounded)).contains(
        r#"<M NM="CARD" SMI="3000" SMO="0" T="1"></M><M NM="CASH" SMI="2050" SMIM="1" SMO="0" T="0"></M>"#
    ));
    assert!(r_z_xml(&tally_of(RoundingExp::E38).z(1, ZMode::Rounded))
        .contains(r#"<M NM="CASH" SMI="20000" SMO="0" T="0"></M><NC NI="2" NO="0">"#));
}

#[test]
fn rounding_caps_modes_and_verdict() {
    assert_eq!(rounding_caps(RoundingExp::E31), (14, 6));
    assert_eq!(rounding_caps(RoundingExp::E32), (14, 6));
    assert_eq!(rounding_caps(RoundingExp::E33), (13, 5));
    assert_eq!(rounding_caps(RoundingExp::E34), (13, 5));
    assert_eq!(rounding_caps(RoundingExp::E35), (13, 5));
    assert_eq!(rounding_caps(RoundingExp::E36), (13, 5));
    assert_eq!(rounding_caps(RoundingExp::E37), (14, 6));
    assert_eq!(rounding_caps(RoundingExp::E38), (14, 6));
    assert_eq!(
        rounding_z_modes(RoundingExp::E31),
        (ZMode::Rounded, ZMode::Plain)
    );
    assert_eq!(
        rounding_z_modes(RoundingExp::E35),
        (ZMode::Plain, ZMode::Rounded)
    );
    assert_eq!(
        rounding_z_modes(RoundingExp::E36),
        (ZMode::NegativeSmim, ZMode::Rounded)
    );
    let rec = RoundingRec {
        docs: vec!["a: OK(id=x)".into()],
        z_test: "OK(id=y)".into(),
        ..RoundingRec::default()
    };
    let v = rounding_verdict(RoundingExp::E35, &rec, true);
    assert_eq!(
        v,
        "E35: a: OK(id=x) | Z under test: OK(id=y) | Z after it: - | register CLOSED"
    );
}

#[test]
fn e40_plan_and_caps() {
    let with_request = e40_plan(true);
    let without = e40_plan(false);
    assert_eq!((with_request.len(), without.len()), (12, 10));
    assert_eq!((e40_cap(true), e40_cap(false)), (14, 12));
    assert_eq!(E40_DOC_CAP, 9);
    // Exactly one message is signed by key 2: the END.
    let by_key2: Vec<_> = with_request.iter().filter(|m| m.1 == "KEY 2").collect();
    assert_eq!(by_key2.len(), 1);
    assert!(by_key2[0].0.starts_with("END"));
    // The order: reads, the code request (if any), shift open, …, Z last.
    assert_eq!(with_request[2].0, "T=112 code request, SIZE 2");
    assert!(with_request[4].0.starts_with("SHIFT_OPEN"));
    assert!(without[2].0.starts_with("SHIFT_OPEN"));
    assert!(with_request.last().unwrap().0.starts_with("Z"));
    // The 8 documents of the plan fit the document cap with one closing Z to spare.
    let docs = without.iter().filter(|m| !m.1.contains("read")).count() as u32;
    assert_eq!(docs + 1, E40_DOC_CAP);
}

#[test]
fn e40_register_history_and_what_is_open() {
    assert_eq!(
        register_history(Ok((0, false))),
        RegisterHistory::NoDocument
    );
    assert_eq!(
        register_history(Ok((2780, true))),
        RegisterHistory::Documents
    );
    assert_eq!(
        register_history(Ok((40, false))),
        RegisterHistory::Unreadable
    );
    assert_eq!(
        register_history(Err("NotFound")),
        RegisterHistory::NoDocument
    );
    assert_eq!(
        register_history(Err("Transport(\"x\")")),
        RegisterHistory::Unreadable
    );
    let doc = |c: Option<&str>, z: Option<u32>, mac_id: Option<&str>| DocSummary {
        c_type: c.map(str::to_string),
        z_no: z,
        mac_id: mac_id.map(str::to_string),
        ..DocSummary::default()
    };
    assert_eq!(open_from_last(0, None), Some((false, false)));
    assert_eq!(open_from_last(100, None), None);
    assert_eq!(
        open_from_last(1, Some(&doc(None, Some(3), None))),
        Some((false, false))
    );
    assert_eq!(
        open_from_last(1, Some(&doc(Some("112"), None, None))),
        Some((false, false))
    );
    assert_eq!(
        open_from_last(1, Some(&doc(Some("108"), None, None))),
        Some((true, false))
    );
    assert_eq!(
        open_from_last(1, Some(&doc(Some("0"), None, None))),
        Some((true, false))
    );
    assert_eq!(
        open_from_last(1, Some(&doc(Some("109"), None, Some("c")))),
        Some((true, true))
    );
    assert_eq!(
        open_from_last(1, Some(&doc(Some("0"), None, Some("c")))),
        Some((true, true))
    );
    assert_eq!(
        open_from_last(1, Some(&doc(Some("110"), None, None))),
        Some((true, false))
    );
}

#[test]
fn del_messages_match_the_protocol_proto() {
    use prost::Message as _;
    // CheckRequest { bytes rro_fn_sign = 3; } → tag 3, length-delimited (0x1a).
    assert_eq!(
        DelRequest {
            rro_fn_sign: vec![1, 2]
        }
        .encode_to_vec(),
        vec![0x1a, 0x02, 1, 2]
    );
    // CheckRequestId { string id = 1; bytes rro_fn_sign = 2; } → 0x0a …, 0x12 ….
    assert_eq!(
        DelRequestId {
            id: "ab".into(),
            rro_fn_sign: vec![9]
        }
        .encode_to_vec(),
        vec![0x0a, 0x02, b'a', b'b', 0x12, 0x01, 9]
    );
    // DelResponse reads the gateway's own generated CheckResponse, a negative status too.
    let theirs = prro::transports::dps::gen::CheckResponse {
        id: "x1".into(),
        status: -12,
        id_sign: vec![7],
        data_sign: vec![8, 9],
        error_message: "store ab chk cd".into(),
    };
    let ours = DelResponse::decode(theirs.encode_to_vec().as_slice()).unwrap();
    assert_eq!(
        (
            ours.id.as_str(),
            ours.status,
            ours.id_sign.len(),
            ours.data_sign.len(),
            ours.error_message.as_str()
        ),
        ("x1", -12, 1, 2, "store ab chk cd")
    );
    assert_eq!(check_status_name(1), "OK");
    assert_eq!(check_status_name(-12), "ERROR_BAD_HASH_PREV");
    assert_eq!(check_status_name(-16), "ERROR_OFFLINE_ID");
    assert_eq!(check_status_name(-99), "not in the protocol");
    assert!(DEL_LAST_CHK_PATH.ends_with("/delLastChk"));
    assert!(DEL_LAST_CHK_ID_PATH.ends_with("/delLastChkId"));
    assert!(DEL_LAST_CHK_PATH.starts_with("/com.programika.rro.ws.chk.ChkIncomeService/"));
}

#[test]
fn e41_e42_plans_and_caps() {
    let e41 = e41_plan();
    assert_eq!(e41.len(), 14);
    assert_eq!(
        e41.iter().filter(|m| m.0.starts_with("delLastChk")).count(),
        3
    );
    let docs41 = e41.iter().filter(|m| m.1 == "key 1").count() as u32;
    assert_eq!(docs41, E41_DOC_CAP);
    assert!(e41[6].2.contains("shift open"));
    assert_eq!(e41[7].2, "H(S1)");
    let (with, without) = (e42_plan(true), e42_plan(false));
    assert_eq!((with.len(), without.len()), (15, 13));
    assert!(with.len() <= 16);
    let docs42 = without.iter().filter(|m| m.1 == "key 1").count() as u32;
    assert_eq!(docs42, E42_DOC_CAP);
    assert!(without[4].2.contains("shift open"));
    // E41's Z totals leave the deleted sales out; the cleanup Z counts them all.
    let rec = E41Rec {
        steps: vec![],
        held: vec![
            ("S1", Some("a".into()), true),
            ("S2", Some("b".into()), false),
        ],
    };
    assert_eq!(rec.totals(true), (SALE_SUM_KOP, 1));
    assert_eq!(rec.totals(false), (2 * SALE_SUM_KOP, 2));
}

#[test]
fn e43_to_e46_plans_and_caps() {
    assert_eq!((e43_plan().len(), plan_docs(&e43_plan())), (16, 6));
    assert_eq!(
        (e44_plan("open").len(), plan_docs(&e44_plan("open"))),
        (8, 4)
    );
    assert_eq!(
        (
            e44_plan("after_wait").len(),
            plan_docs(&e44_plan("after_wait"))
        ),
        (9, 3)
    );
    assert_eq!(
        (e44_plan("finish").len(), plan_docs(&e44_plan("finish"))),
        (8, 2)
    );
    assert_eq!((e45_plan().len(), plan_docs(&e45_plan())), (16, 7));
    assert_eq!((e46_plan().len(), plan_docs(&e46_plan())), (14, 6));
    // The deletes and the code requests are not documents.
    assert_eq!(
        e43_plan()
            .iter()
            .filter(|m| m.0.starts_with("delLastChkId"))
            .count(),
        3
    );
    assert_eq!(
        e45_plan()
            .iter()
            .filter(|m| m.0.starts_with("code request"))
            .count(),
        3
    );
    assert_eq!(
        variant_checked("V", Some("after_wait"), E44_PHASES),
        Ok("after_wait")
    );
    assert!(variant_checked("V", None, E44_PHASES).is_err());
}

#[test]
fn e45_code_lists_are_summarised_never_whole() {
    let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let a = list(&["a", "b", "c", "d", "e", "f", "g"]);
    assert_eq!(code_sample(&a), "count=7 first=a,b,c,d,e last=f,g");
    assert_eq!(code_sample(&list(&["a"])), "count=1 first=a last=a");
    let b = list(&["c", "d", "e", "f", "g", "h"]);
    let (gone, new) = code_diff(&a, &b);
    assert_eq!((gone, new.clone()), (vec!["a", "b"], vec!["h"]));
    assert_eq!(
        diff_summary(&["a", "b", "x", "y"], &new),
        "gone=4 gone_sample=a,b,x new=1 new_sample=h"
    );
}

#[test]
fn e44_hash_and_elapsed() {
    let h = "ab".repeat(32);
    assert_eq!(hash_checked(Some(&h)), Ok([0xab; 32]));
    assert!(hash_checked(Some("ab")).is_err());
    assert!(hash_checked(Some(&format!("{h}00"))).is_err());
    assert!(hash_checked(Some(&"zz".repeat(32))).is_err());
    assert!(hash_checked(None).is_err());
    use chrono::TimeZone;
    let now = chrono::Utc
        .with_ymd_and_hms(2026, 12, 14, 10, 0, 0)
        .unwrap();
    // 2026-12-14 11:59:00 Kyiv = 09:59:00 UTC.
    assert_eq!(seconds_since(Some("20261214115900"), now), Some(60));
    assert_eq!(seconds_since(Some("bad"), now), None);
    assert_eq!(seconds_since(None, now), None);
}

#[test]
fn held_documents_tally_and_tip_names() {
    let doc = |label, kind, id: &str, b: u8| HeldDoc {
        label,
        kind,
        id: id.into(),
        hash: [b; 32],
        date_time: 0,
        revoked: false,
    };
    let mut held = Held::default();
    held.docs.push(doc("deposit", HeldKind::Deposit, "d", 1));
    held.docs.push(doc("sale", HeldKind::Sale, "s", 2));
    held.docs.push(doc("return", HeldKind::Return, "r", 3));
    assert_eq!(held.tip_name(Some([3; 32]), [9; 32]), "return");
    assert_eq!(held.tip_name(Some([9; 32]), [9; 32]), "the shift open");
    assert_eq!(held.tip_name(Some([7; 32]), [9; 32]), "another document");
    assert_eq!(held.tip_name(None, [9; 32]), "unreadable");
    held.revoke_last();
    assert!(held.docs[2].revoked && held.any_revoked());
    held.revoke_id("d");
    assert!(held.docs[0].revoked);
    assert_eq!(
        held.z(5, true),
        DocKind::ZFull {
            z_no: 5,
            cash_in: 100,
            cash_out: 0,
            service_in: 0,
            sells: 1,
            returns: 0
        }
    );
    assert_eq!(
        held.z(5, false),
        DocKind::ZFull {
            z_no: 5,
            cash_in: 100,
            cash_out: 100,
            service_in: 100,
            sells: 1,
            returns: 1
        }
    );
}

#[test]
fn deposit_return_and_full_z_use_the_production_builder() {
    let prev = sha256(b"p");
    let x = |kind: &DocKind, di| {
        prro::xml::cp1251::decode(
            &doc_xml(
                kind,
                "4000000055",
                "3000000017",
                "20261214120000",
                Some(&prev),
                di,
                None,
            )
            .unwrap(),
        )
        .unwrap()
    };
    let dep = x(&DocKind::ServiceIn { amount_kop: 100 }, 1);
    assert!(dep.contains(r#"<C T="2">"#) && dep.contains(r#"SM="100""#));
    assert_eq!(
        wire_shape(&DocKind::ServiceIn { amount_kop: 1 }, 4).2,
        DpsCheckType::ServiceChk
    );
    let ret = x(&DocKind::Return, 3);
    assert!(ret.contains(r#"<C T="1">"#) && ret.contains(r#"DI="3""#));
    assert_eq!(
        wire_shape(&DocKind::Return, 3),
        ("RETURN", 3, DpsCheckType::Chk)
    );
    // A sales-only full Z is byte-identical to the plain production Z.
    assert_eq!(
        x(&sales_z(7, 2), 4),
        x(
            &DocKind::Z {
                z_no: 7,
                sum_kop: 200,
                sell_count: 2
            },
            4
        )
    );
    let full = x(
        &DocKind::ZFull {
            z_no: 7,
            cash_in: 100,
            cash_out: 100,
            service_in: 100,
            sells: 1,
            returns: 1,
        },
        4,
    );
    assert!(
        full.contains(r#"<M NM="CASH" SMI="100" SMO="100" T="0"></M>"#),
        "{full}"
    );
    assert!(
        full.contains("<IO ") && full.contains(r#"<NC NI="1" NO="1"></NC>"#),
        "{full}"
    );
}

#[test]
fn e6_numbering_schemes() {
    assert_eq!(e6_numbering(9, false), [10, 0, 1, 2, 3]);
    assert_eq!(e6_numbering(9, true), [10, 0, 12, 13, 14]);
}

#[test]
fn backdate_must_be_after_the_server_and_a_minute_ago() {
    use chrono::TimeZone;
    // 2026-12-12 12:00:00 Kyiv (+02:00) = 10:00:00 UTC.
    let now = chrono::Utc
        .with_ymd_and_hms(2026, 12, 12, 10, 0, 0)
        .unwrap();
    assert_eq!(
        parse_kyiv_ts("20261212120000"),
        Some(now),
        "Kyiv winter time is UTC+2"
    );
    let last = Some("20261212100000");
    assert!(backdate_checked(Some("20261212115800"), last, now).is_ok());
    assert!(backdate_checked(Some("20261212115901"), last, now).is_err()); // < 60 s ago
    assert!(backdate_checked(Some("20261212100000"), last, now).is_err()); // not after last
    assert!(backdate_checked(Some("20261212095959"), last, now).is_err());
    assert!(backdate_checked(Some("2026121211580"), last, now).is_err());
    assert!(backdate_checked(None, last, now).is_err());
    assert!(backdate_checked(Some("20261212115800"), None, now).is_err());
    assert!(parse_kyiv_ts("20261332000000").is_none());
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
        fiscal_number: Some("4000000055".into()),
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

#[test]
fn e28_document_is_the_gateways_first_shift_open() {
    let (fn_, tn, ts) = ("4000162280", "13667753", "20261213120000");
    // No seed → an empty previous hash, online shape (`stage_sign`: `unwrap_or_default`).
    let h = header(fn_, tn, 0, ts, None);
    assert!(h.previous_hash.is_empty());
    assert!(h.mac_id.is_none());
    let xml = doc_xml(&DocKind::ShiftOpen, fn_, tn, ts, None, 0, None).unwrap();
    let text = String::from_utf8_lossy(&xml).to_string();
    assert!(text.contains("<MAC></MAC>"), "{text}");
    assert!(!text.contains("<MAC ID"), "{text}");
    assert!(text.contains(r#"<C T="108">"#), "{text}");
    assert!(
        text.contains(r#"DI="0""#) && text.contains(r#"ZN="0""#),
        "{text}"
    );
    let s = parse_doc_summary(&xml);
    assert_eq!(
        (s.kind().as_str(), s.di, s.zn.as_deref(), s.mac_id),
        ("SHIFT_OPEN", Some(0), Some("0"), None)
    );
    // The lnd the gateway allocates for it on a fresh ledger (1) reaches neither the bytes
    // (the builder forces DI 0) nor the wire (`local_number` forced to 0).
    assert_eq!(
        doc_xml(&DocKind::ShiftOpen, fn_, tn, ts, None, 1, None).unwrap(),
        xml
    );
    assert_eq!(
        wire_shape(&DocKind::ShiftOpen, 1),
        ("SHIFT_OPEN", 0, DpsCheckType::ServiceChk)
    );
    // The neighbours' shift-open builder gives the same bytes with no seed …
    assert_eq!(shift_open_xml(fn_, tn, ts, None).unwrap(), xml);
    // … and with a seed only the `<MAC>` content differs.
    let tip = sha256(b"tip");
    let seeded = doc_xml(&DocKind::ShiftOpen, fn_, tn, ts, Some(&tip), 0, None).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&seeded).replace(&hex_lower(&tip), ""),
        text
    );
    // At most the document and one Z; 12 RPCs.
    assert_eq!((E28_CAP, E28_DOC_CAP), (12, 2));
    assert!(!doc_cap_reached(None, 1000));
    assert!(!doc_cap_reached(Some(E28_DOC_CAP), 1));
    assert!(doc_cap_reached(Some(E28_DOC_CAP), 2));
}

#[test]
fn e28_refusal_hashes_are_read_from_the_text() {
    let (a, b) = (sha256(b"a"), sha256(b"b"));
    let msg = format!(
        "ERROR_BAD_HASH_PREV store {} chk {}",
        hex_lower(&a),
        hex_lower(&b)
    );
    assert_eq!(tagged_hash(&msg, "chk "), Some(b));
    assert_eq!(tagged_hash(&msg, "store "), Some(a));
    assert_eq!(tagged_hash(&msg, "store "), regex_extract_store_hash(&msg));
    // An empty `chk` (what an empty `<MAC>` may come back as) is no hash.
    let empty = format!("ERROR_BAD_HASH_PREV store {} chk ", hex_lower(&a));
    assert_eq!(tagged_hash(&empty, "chk "), None);
    assert_eq!(
        tagged_hash(&format!("store {} chk -", hex_lower(&a)), "chk "),
        None
    );
    // Not inside a word; upper-case hex and Cyrillic text around it are fine.
    assert_eq!(
        tagged_hash(&format!("lastchk {}", hex_lower(&b)), "chk "),
        None
    );
    assert_eq!(
        tagged_hash(
            &format!("Помилка: chk {}", hex_lower(&b).to_uppercase()),
            "chk "
        ),
        Some(b)
    );
    // A malformed one before a well-formed one is skipped; nothing short panics.
    assert_eq!(
        tagged_hash(&format!("chk abc chk {}", hex_lower(&b)), "chk "),
        Some(b)
    );
    assert_eq!(tagged_hash("", "chk "), None);
    assert_eq!(tagged_hash("chk ффф", "chk "), None);
}

#[test]
fn e28_verdicts() {
    use E28Verdict as V;
    use TipVerdict as T;
    let v = e28_verdict;
    let (ok, refused, lost) = (
        Some(Sent::Accepted),
        Some(Sent::Refused),
        Some(Sent::Unknown),
    );
    assert_eq!(v(None, None, None, true), V::NotSent);
    // Nothing moved: both reads say so.
    assert_eq!(
        v(refused, Some(false), Some(T::Predecessor), true),
        V::RefusedWithoutEffect
    );
    assert_eq!(
        v(refused, Some(false), Some(T::Predecessor), false),
        V::RefusedWithoutEffect
    );
    assert_eq!(
        v(lost, Some(false), Some(T::Predecessor), true),
        V::NoAnswerWithoutEffect
    );
    // Taken, then closed by the Z or not.
    assert_eq!(
        v(ok, Some(true), Some(T::SentDoc), true),
        V::AcceptedAndClosed
    );
    assert_eq!(
        v(ok, Some(true), Some(T::SentDoc), false),
        V::AcceptedNotClosed
    );
    // The server's state decides over the answer: either read showing it taken is enough.
    assert_eq!(
        v(refused, Some(true), Some(T::Predecessor), true),
        V::AcceptedAndClosed
    );
    assert_eq!(v(lost, None, Some(T::SentDoc), false), V::AcceptedNotClosed);
    // Both reads lost: only an OK answer stands for "taken".
    assert_eq!(v(ok, None, None, true), V::AcceptedAndClosed);
    assert_eq!(v(ok, None, None, false), V::AcceptedNotClosed);
    assert_eq!(v(refused, None, None, true), V::Unknown);
    assert_eq!(v(lost, None, None, true), V::Unknown);
    // Partial or contradictory reads.
    assert_eq!(v(refused, Some(false), None, true), V::Unknown);
    assert_eq!(v(refused, None, Some(T::Predecessor), true), V::Unknown);
    assert_eq!(v(refused, Some(false), Some(T::Other), true), V::Unknown);
    assert_eq!(v(ok, Some(false), Some(T::Predecessor), true), V::Unknown);
}

#[test]
fn e48_plan_budget_and_line_numbers() {
    let (with, without) = (e48_plan(true), e48_plan(false));
    assert_eq!((with.len(), without.len()), (20, 18));
    assert_eq!((plan_docs(&with), plan_docs(&without)), (11, 11));
    // The cleanup's share is the plan's last eight lines; the body's share is the rest.
    for plan in [&with, &without] {
        let tail: Vec<&str> = plan[plan.len() - 8..].iter().map(|m| m.1).collect();
        assert_eq!(
            tail,
            [
                "key 1 (read)",
                "key 1 (read)",
                "key 1",
                "key 1",
                "key 1 (read)",
                "key 1",
                "key 1 (read)",
                "key 1 (read)"
            ]
        );
        assert_eq!(
            plan_docs(&plan[plan.len() - 8..]),
            E48_CLEANUP_DOCS,
            "the cleanup's documents"
        );
    }
    assert_eq!(E48_CLEANUP_RPCS, 8);
    // Body: preflight + shift open + sale + [request + lastChk] + 5 package documents + END.
    assert_eq!(
        with.len() as u32 - E48_CLEANUP_RPCS,
        PREFLIGHT_RPCS + 2 + 2 + 6
    );
    assert_eq!(
        without.len() as u32 - E48_CLEANUP_RPCS,
        PREFLIGHT_RPCS + 2 + 6
    );
    assert_eq!(plan_docs(&with) - E48_CLEANUP_DOCS, 8);
    // The code request is not a document (it does not go through `send`).
    assert_eq!(with[4].1, "key 1 (code request)");
    // Each step's line number points at that step's line, with and without the request.
    let needles = [
        (E48Doc::Open1, "SHIFT_OPEN of shift 1"),
        (E48Doc::Sale0, "SALE S0"),
        (E48Doc::Begin, "offline BEGIN"),
        (E48Doc::S1, "offline SALE S1"),
        (E48Doc::Z1, "offline Z of shift 1"),
        (E48Doc::Open2, "offline SHIFT_OPEN of shift 2"),
        (E48Doc::S2, "offline SALE S2"),
        (E48Doc::End, "END, DI 2"),
    ];
    for request in [true, false] {
        let plan = e48_plan(request);
        for (doc, needle) in needles {
            let l = e48_step_lines(E48Step::Doc(doc), request);
            assert_eq!(l.len(), 1, "{doc:?}");
            assert!(
                plan[l[0] as usize - 1].0.starts_with(needle),
                "{doc:?} request={request}: line {} is {:?}",
                l[0],
                plan[l[0] as usize - 1].0
            );
        }
        let base = e48_cleanup_base(request) as usize;
        for (offset, needle) in [
            (0, "statusRro: what the server holds"),
            (1, "lastChk: which of our documents"),
            (2, "cleanup END"),
            (3, "cleanup Z"),
            (4, "lastChk — only if that Z was refused"),
            (5, "fallback Z"),
            (6, "statusRro (final)"),
            (7, "lastChk (final)"),
        ] {
            assert!(
                plan[base + offset - 1].0.starts_with(needle),
                "request={request} offset {offset}"
            );
        }
    }
    assert_eq!(e48_step_lines(E48Step::Codes, true), [5, 6]);
    assert!(with[4].0.starts_with("code request") && with[5].0.starts_with("lastChk"));
    assert!(e48_step_lines(E48Step::Codes, false).is_empty());
    // The chain as printed.
    assert_eq!(with[6].2, "the server's tip (the code request)");
    assert_eq!(without[4].2, "H(S0)");
    for plan in [&with, &without] {
        let from = |needle: &str| plan.iter().find(|m| m.0.starts_with(needle)).unwrap().2;
        assert_eq!(from("offline SALE S1"), "H(BEGIN)");
        assert_eq!(from("offline Z of shift 1"), "H(S1)");
        assert_eq!(from("offline SHIFT_OPEN of shift 2"), "H(offline Z)");
        assert_eq!(from("offline SALE S2"), "H(offline SHIFT_OPEN)");
        assert_eq!(from("END, DI 2"), "H(S2)");
    }
}

#[test]
fn e48_package_order_and_chaining() {
    let tip = sha256(b"the server's tip");
    let codes: Vec<String> = ["c-1", "c-2", "c-3", "c-4", "c-5", "c-6"]
        .iter()
        .map(|c| c.to_string())
        .collect();
    let pkg = e48_package(R_FN, R_TN, R_TS, tip, 3, 9, &codes).unwrap();
    assert_eq!(pkg.iter().map(|d| d.doc).collect::<Vec<_>>(), E48_PACKAGE);
    assert_eq!(
        pkg.iter().map(|d| d.di).collect::<Vec<_>>(),
        [3, 4, 5, 0, 1]
    );
    assert_eq!(
        pkg.iter()
            .map(|d| parse_doc_summary(&d.xml).kind())
            .collect::<Vec<_>>(),
        ["OFFLINE_BEGIN", "SALE", "Z(NO=9)", "SHIFT_OPEN", "SALE"]
    );
    // Each document chained from the one before, the first from the tip; one code each, in
    // order, in the signed bytes.
    let mut prev = tip;
    for (i, d) in pkg.iter().enumerate() {
        assert_eq!(d.prev, prev, "{:?}", d.doc);
        assert_eq!(d.hash, sha256(&d.xml));
        assert_eq!(d.code, codes[i]);
        let s = parse_doc_summary(&d.xml);
        assert_eq!(s.mac_id.as_deref(), Some(codes[i].as_str()));
        assert_eq!(s.di, Some(d.di));
        assert_eq!(s.fiscal_number.as_deref(), Some(R_FN));
        let text = prro::xml::cp1251::decode(&d.xml).unwrap();
        assert!(text.contains(&format!(
            "<MAC ID='{}'>{}</MAC>",
            codes[i],
            hex_lower(&prev)
        )));
        prev = d.hash;
    }
    // On the wire as production sends them.
    assert_eq!(
        pkg.iter()
            .map(|d| wire_shape(&d.kind, d.di))
            .collect::<Vec<_>>(),
        [
            ("OFFLINE_BEGIN", 3, DpsCheckType::ServiceChk),
            ("SALE", 4, DpsCheckType::Chk),
            ("Z_REPORT", 5, DpsCheckType::ZReport),
            ("SHIFT_OPEN", 0, DpsCheckType::ServiceChk),
            ("SALE", 1, DpsCheckType::Chk),
        ]
    );
    // The offline Z and the offline shift open are their online forms plus the code: only
    // the <MAC> element differs.
    for (i, code) in [(2, "c-3"), (3, "c-4")] {
        let d = &pkg[i];
        let online = doc_xml(&d.kind, R_FN, R_TN, R_TS, Some(&d.prev), d.di, None).unwrap();
        assert_eq!(
            prro::xml::cp1251::decode(&d.xml)
                .unwrap()
                .replace(&format!("<MAC ID='{code}'>"), "<MAC>"),
            prro::xml::cp1251::decode(&online).unwrap(),
            "{:?}",
            d.doc
        );
    }
    // Fewer than five codes: nothing is built.
    assert!(e48_package(R_FN, R_TN, R_TS, tip, 3, 9, &codes[..4]).is_err());
}

#[test]
fn e48_the_two_zs() {
    let codes: Vec<String> = (1..=5).map(|i| format!("c{i}")).collect();
    let pkg = e48_package(R_FN, R_TN, R_TS, sha256(b"t"), 2, 9, &codes).unwrap();
    // The offline Z of shift 1: NO 9, S0 + S1 = 2 sales, 2.00 cash.
    let z1 = &pkg[2];
    assert_eq!(
        z1.kind,
        DocKind::ZFull {
            z_no: 9,
            cash_in: 200,
            cash_out: 0,
            service_in: 0,
            sells: 2,
            returns: 0
        }
    );
    let text = prro::xml::cp1251::decode(&z1.xml).unwrap();
    assert!(
        text.contains(r#"SMI="200""#) && text.contains(r#"<NC NI="2""#),
        "{text}"
    );
    assert_eq!(e48_sales(E48Doc::Z1 as usize), (E48_SHIFT1_SALES, 0));
    // Shift 2's Z after everything was taken: NO 10, S2 = 1 sale, 1.00 cash.
    let z2 = e48_cleanup_choice(8, true, true, 9).z.unwrap();
    assert_eq!((z2.shift, z2.z_no, z2.sales), (2, 10, 1));
    assert_eq!(
        sales_z(z2.z_no, z2.sales),
        DocKind::ZFull {
            z_no: 10,
            cash_in: 100,
            cash_out: 0,
            service_in: 0,
            sells: 1,
            returns: 0
        }
    );
    // The offline Z not taken: shift 1 closed online with ITS number and S0 + S1.
    let z = e48_cleanup_choice(4, true, false, 9).z.unwrap();
    assert_eq!((z.shift, z.z_no, z.sales), (1, 9, 2));
}

#[test]
fn e48_cleanup_per_branch() {
    let z1 = 9;
    let expected = |held| {
        let (o, n) = e48_expected_state(held);
        e48_cleanup_choice(held, o, n, z1)
    };
    let z = |shift, z_no, sales, fallback_z_no| {
        Some(E48Z {
            shift,
            z_no,
            sales,
            fallback_z_no,
        })
    };
    let c = |end, z| E48Cleanup { end, z };
    // Nothing held: no shift, online — nothing to send.
    assert_eq!(expected(0), c(false, None));
    // Shift 1 open online (shift open; + S0; or the code request / BEGIN refused).
    assert_eq!(expected(1), c(false, z(1, 9, 0, 10)));
    assert_eq!(expected(2), c(false, z(1, 9, 1, 10)));
    // Inside the session, shift 1 still open (BEGIN; + S1; the offline Z refused).
    assert_eq!(expected(3), c(true, z(1, 9, 1, 10)));
    assert_eq!(expected(4), c(true, z(1, 9, 2, 10)));
    // The offline Z taken, the shift open of shift 2 refused: only the END.
    assert_eq!(expected(5), c(true, None));
    // Shift 2 open inside the session (S2 refused; the END refused).
    assert_eq!(expected(6), c(true, z(2, 10, 0, 9)));
    assert_eq!(expected(7), c(true, z(2, 10, 1, 9)));
    // Everything taken: shift 2 open, online.
    assert_eq!(expected(8), c(false, z(2, 10, 1, 9)));
    // statusRro decides what is sent; the documents held decide the number and totals.
    assert_eq!(
        e48_cleanup_choice(5, true, true, z1),
        c(false, z(2, 10, 0, 9))
    );
    assert_eq!(e48_cleanup_choice(8, false, true, z1), c(false, None));
    assert_eq!(
        e48_cleanup_choice(2, true, false, z1),
        c(true, z(1, 9, 1, 10))
    );
    assert_eq!(
        expected(8).describe(),
        "Z of shift 2 NO=10 (1 sale(s), 1.00 cash)"
    );
    assert_eq!(
        expected(4).describe(),
        "END, then Z of shift 1 NO=9 (2 sale(s), 2.00 cash)"
    );
    assert_eq!(expected(5).describe(), "END only (no shift open)");
    assert_eq!(
        expected(0).describe(),
        "nothing to send (no shift open, online)"
    );
    // The fallback Z only after a refusal that another number could change.
    for code in [-12, -15, -16] {
        assert!(!e48_fallback_after(code), "{code}");
    }
    for code in [-2, -6, -7, -10, -3] {
        assert!(e48_fallback_after(code), "{code}");
    }
}

#[test]
fn e48_branch_plan_lines() {
    let b = |stop, request| e48_branch(stop, request, 9);
    let d = |doc| Some(E48Step::Doc(doc));
    let range = |a: u32, z: u32| (a..=z).collect::<Vec<u32>>();
    let with = |body: Vec<u32>, tail: &[u32]| [body, tail.to_vec()].concat();
    // With the code request (cleanup lines 13..=20; 17-18 = the fallback, never listed).
    assert_eq!(b(None, true).0, with(range(1, 14), &[16, 19, 20]));
    assert_eq!(b(d(E48Doc::Open1), true).0, [1, 2, 3, 13, 14]);
    assert_eq!(
        b(d(E48Doc::Sale0), true).0,
        [1, 2, 3, 4, 13, 14, 16, 19, 20]
    );
    assert_eq!(
        b(Some(E48Step::Codes), true).0,
        [1, 2, 3, 4, 5, 13, 14, 16, 19, 20]
    );
    assert_eq!(
        b(d(E48Doc::Begin), true).0,
        with(range(1, 7), &[13, 14, 16, 19, 20])
    );
    assert_eq!(
        b(d(E48Doc::S1), true).0,
        with(range(1, 8), &[13, 14, 15, 16, 19, 20])
    );
    assert_eq!(
        b(d(E48Doc::Z1), true).0,
        with(range(1, 9), &[13, 14, 15, 16, 19, 20])
    );
    assert_eq!(
        b(d(E48Doc::Open2), true).0,
        with(range(1, 10), &[13, 14, 15, 19, 20])
    );
    assert_eq!(
        b(d(E48Doc::S2), true).0,
        with(range(1, 11), &[13, 14, 15, 16, 19, 20])
    );
    assert_eq!(
        b(d(E48Doc::End), true).0,
        with(range(1, 12), &[13, 14, 15, 16, 19, 20])
    );
    // Without it (cleanup lines 11..=18).
    assert_eq!(b(None, false).0, with(range(1, 12), &[14, 17, 18]));
    assert_eq!(
        b(d(E48Doc::Z1), false).0,
        with(range(1, 7), &[11, 12, 13, 14, 17, 18])
    );
    assert_eq!(
        b(d(E48Doc::Open2), false).0,
        with(range(1, 8), &[11, 12, 13, 17, 18])
    );
    // The cleanup each branch logs.
    assert_eq!(
        b(None, true).1.describe(),
        "Z of shift 2 NO=10 (1 sale(s), 1.00 cash)"
    );
    assert_eq!(
        b(d(E48Doc::Z1), true).1.describe(),
        "END, then Z of shift 1 NO=9 (2 sale(s), 2.00 cash)"
    );
    assert_eq!(
        b(d(E48Doc::Open2), true).1.describe(),
        "END only (no shift open)"
    );
    // Every branch fits the cap with the fallback's two lines too; lines never repeat.
    for request in [true, false] {
        let cap = e48_plan(request).len();
        let branches = e48_branches(request);
        assert_eq!(branches.len(), if request { 10 } else { 9 });
        for (name, stop) in branches {
            let lines = b(stop, request).0;
            assert!(lines.len() + 2 <= cap, "{name}");
            assert!(lines.windows(2).all(|w| w[0] < w[1]), "{name}: {lines:?}");
            assert!(*lines.last().unwrap() as usize <= cap, "{name}");
        }
    }
    assert_eq!(lines_text(&[1, 2, 13]), "1,2,13");
}

#[test]
fn e48_tip_names_what_the_server_holds() {
    let h = |b: u8| [b; 32];
    let rec = |doc, b, sent| E48Sent {
        doc,
        hash: h(b),
        sent,
        answer: String::new(),
    };
    let sent = vec![
        rec(E48Doc::Open1, 1, Sent::Accepted),
        rec(E48Doc::Sale0, 2, Sent::Accepted),
        rec(E48Doc::Begin, 3, Sent::Accepted),
        rec(E48Doc::S1, 4, Sent::Accepted),
        rec(E48Doc::Z1, 5, Sent::Refused),
    ];
    let f = |tip| e48_held_from_tip(tip, Some(h(9)), Some(h(8)), &sent);
    assert_eq!(f(Some(h(9))), Some((0, "the server's tip before the run")));
    assert_eq!(f(Some(h(1))), Some((1, E48Doc::Open1.label())));
    assert_eq!(f(Some(h(2))), Some((2, E48Doc::Sale0.label())));
    assert_eq!(f(Some(h(8))), Some((2, "the code request")));
    assert_eq!(f(Some(h(4))), Some((4, E48Doc::S1.label())));
    // The tip outranks the answer: a refused document the server nevertheless holds.
    assert_eq!(f(Some(h(5))), Some((5, E48Doc::Z1.label())));
    assert_eq!(f(Some(h(7))), None);
    assert_eq!(f(None), None);
    // Without a usable tip: the accepted prefix of the answers.
    assert_eq!(e48_held_by_answers(&sent), 4);
    assert_eq!(e48_held_by_answers(&[]), 0);
    // Expected server state for every count.
    assert_eq!(
        (0..=8).map(e48_expected_state).collect::<Vec<_>>(),
        [
            (false, true),
            (true, true),
            (true, true),
            (true, false),
            (true, false),
            (false, false),
            (true, false),
            (true, false),
            (true, true),
        ]
    );
}

/// E50's run moment in the tests: 2026-12-20 12:00:00 Kyiv (winter, UTC+2) = 10:00:00 UTC;
/// D1 = 2026-12-18 10:00:00 Kyiv.
fn e50_r() -> chrono::DateTime<chrono::Utc> {
    use chrono::TimeZone;
    chrono::Utc
        .with_ymd_and_hms(2026, 12, 20, 10, 0, 0)
        .unwrap()
}

#[test]
fn e50_plan_times_from_r() {
    let r = e50_r();
    assert_eq!(kyiv_ts(r).0, "20261220120000");
    assert_eq!(kyiv_ts(e50_d1(r)).0, "20261218100000", "D1 = R - 50 h");
    let ts: Vec<String> = E50_DOCS
        .iter()
        .filter_map(|d| e50_at(*d, r))
        .map(|t| kyiv_ts(t).0)
        .collect();
    assert_eq!(
        ts,
        [
            "20261218100000", // 1 BEGIN: D1
            "20261218100100", // 2 SHIFT_OPEN 1: + 1 min
            "20261218100200", // 3 S1: + 2 min
            "20261219095000", // 4 Z of shift 1: + 23 h 50 min
            "20261219101000", // 5 SHIFT_OPEN 2: + 24 h 10 min
            "20261219101100", // 6 S2: + 24 h 11 min
            "20261220100000", // 7 Z of shift 2: + 48 h
            "20261220101000", // 8 SHIFT_OPEN 3: + 48 h 10 min
            "20261220101100", // 9 S3: + 48 h 11 min
        ]
    );
    assert_eq!(
        e50_at(E50_DOCS[9], r),
        None,
        "the END is dated when it is built"
    );
    // The last offline document is 1 h 49 min before the run; nothing is in the future.
    assert_eq!(
        r - e50_at(E50_DOCS[8], r).unwrap(),
        chrono::Duration::minutes(109)
    );
    // The session by its documents' times: D1 to an END built at R is 50 h.
    assert_eq!(
        e50_span("20261218100000", "20261220120000").as_deref(),
        Some("50 h 00 min")
    );
    assert_eq!(
        e50_span("20261218100000", "20261219095000").as_deref(),
        Some("23 h 50 min")
    );
    assert_eq!(e50_span("2026121810", "20261219095000"), None);
    // The brief's table: kinds, shifts, signers (key 2 for the whole of shift 2), numbers.
    assert_eq!(
        E50_DOCS.iter().map(|d| d.n).collect::<Vec<_>>(),
        (1..=10).collect::<Vec<_>>()
    );
    assert_eq!(
        E50_DOCS
            .iter()
            .map(|d| (d.kind, d.shift, d.signer))
            .collect::<Vec<_>>(),
        [
            (E50Kind::Begin, 0, Signer::Key1),
            (E50Kind::Open, 1, Signer::Key1),
            (E50Kind::Sale, 1, Signer::Key1),
            (E50Kind::Z, 1, Signer::Key1),
            (E50Kind::Open, 2, Signer::Key2),
            (E50Kind::Sale, 2, Signer::Key2),
            (E50Kind::Z, 2, Signer::Key2),
            (E50Kind::Open, 3, Signer::Key1),
            (E50Kind::Sale, 3, Signer::Key1),
            (E50Kind::End, 0, Signer::Key1),
        ]
    );
    assert_eq!(E50_DOCS[4].label(), "#5 offline SHIFT_OPEN 2 (key 2)");
    assert_eq!(E50_DOCS[9].label(), "#10 END (key 1)");
}

#[test]
fn e50_refuses_when_d1_is_not_after_the_servers_last_document() {
    let r = e50_r();
    // The server's last document a second before D1: D1 is allowed.
    assert_eq!(e50_d1_checked(r, Some("20261218095959")), Ok(e50_d1(r)));
    assert!(e50_d1_checked(r, Some("20261201000000")).is_ok());
    // At D1 or after it: refused, naming the earliest run (the last document + 50 h + 1 min).
    let e = e50_d1_checked(r, Some("20261218100000")).unwrap_err();
    assert!(
        e.contains("D1 = R - 50 h = 20261218100000")
            && e.contains("20261220120100")
            && e.contains("backdating rule"),
        "{e}"
    );
    let e = e50_d1_checked(r, Some("20261220110000")).unwrap_err();
    assert!(e.contains("20261222130100"), "{e}");
    // A last document without a readable time: refused.
    assert!(e50_d1_checked(r, None)
        .unwrap_err()
        .contains("no readable <TS>"));
    assert!(e50_d1_checked(r, Some("2026121809")).is_err());
    // The harness's own rule for a backdated document, nothing looser.
    for last in [
        "20261218095959",
        "20261218100000",
        "20261218100001",
        "20261220115959",
        "20261201000000",
    ] {
        assert_eq!(
            e50_d1_checked(r, Some(last)).is_ok(),
            backdate_checked(Some("20261218100000"), Some(last), r).is_ok(),
            "{last}"
        );
    }
}

#[test]
fn e50_codes_only_from_the_environment() {
    let nine = "c1,c2,c3,c4,c5,c6,c7,c8,c9";
    assert_eq!(e50_codes_checked(Some(nine), None).unwrap().len(), 9);
    // Given codes are used even with the request switch on; the request is never made.
    assert_eq!(e50_codes_checked(Some(nine), Some("1")).unwrap()[8], "c9");
    assert!(e50_codes_checked(Some("c1,c2,c3,c4,c5,c6,c7,c8"), None).is_err());
    let e = e50_codes_checked(None, Some("1")).unwrap_err();
    assert!(
        e.contains(ENV_OFFLINE_CODES) && e.contains("does not use the code request"),
        "{e}"
    );
    let e = e50_codes_checked(None, None).unwrap_err();
    assert!(e.contains(ENV_OFFLINE_CODES) && e.contains('9'), "{e}");
    // Why: a code request dated at the run, held as the server's last document, is later
    // than D1 — the backdating rule then refuses the BEGIN.
    let r = e50_r();
    let request_ts = kyiv_ts(r - chrono::Duration::seconds(30)).0;
    assert!(e50_d1_checked(r, Some(&request_ts)).is_err());
}

#[test]
fn e50_package_numbers_chain_codes_and_signers() {
    let r = e50_r();
    let tip = sha256(b"the server's tip");
    let codes: Vec<String> = (1..=9).map(|i| format!("c-{i}")).collect();
    let pkg = e50_package(R_FN, R_TN, r, tip, 7, 9, &codes).unwrap();
    assert_eq!(
        pkg.iter().map(|d| d.doc.n).collect::<Vec<_>>(),
        (1..=9).collect::<Vec<_>>()
    );
    assert_eq!(
        pkg.iter()
            .map(|d| parse_doc_summary(&d.xml).kind())
            .collect::<Vec<_>>(),
        [
            "OFFLINE_BEGIN",
            "SHIFT_OPEN",
            "SALE",
            "Z(NO=9)",
            "SHIFT_OPEN",
            "SALE",
            "Z(NO=10)",
            "SHIFT_OPEN",
            "SALE"
        ]
    );
    assert_eq!(
        pkg.iter().map(|d| d.di).collect::<Vec<_>>(),
        [8, 0, 1, 2, 0, 1, 2, 0, 1]
    );
    // Each chained from the one before (the first from the tip), its own code in the signed
    // bytes, its own time in <TS> and as the envelope's date_time.
    let mut prev = tip;
    for (i, d) in pkg.iter().enumerate() {
        assert_eq!(d.prev, prev, "{}", d.doc.label());
        assert_eq!(d.hash, sha256(&d.xml));
        assert_eq!(d.code, codes[i]);
        assert_eq!(d.dt.to_string(), d.ts);
        assert_eq!(Some(d.ts.clone()), e50_at(d.doc, r).map(|t| kyiv_ts(t).0));
        let s = parse_doc_summary(&d.xml);
        assert_eq!(s.mac_id.as_deref(), Some(codes[i].as_str()));
        assert_eq!(s.ts.as_deref(), Some(d.ts.as_str()));
        assert_eq!(s.di, Some(d.di));
        assert_eq!(s.fiscal_number.as_deref(), Some(R_FN));
        let text = prro::xml::cp1251::decode(&d.xml).unwrap();
        assert!(text.contains(&format!(
            "<MAC ID='{}'>{}</MAC>",
            codes[i],
            hex_lower(&prev)
        )));
        prev = d.hash;
    }
    // Who signs: key 2 for the whole of shift 2.
    assert_eq!(
        pkg.iter().map(|d| d.doc.signer).collect::<Vec<_>>(),
        [
            Signer::Key1,
            Signer::Key1,
            Signer::Key1,
            Signer::Key1,
            Signer::Key2,
            Signer::Key2,
            Signer::Key2,
            Signer::Key1,
            Signer::Key1
        ]
    );
    // On the wire as production sends them.
    assert_eq!(
        pkg.iter()
            .map(|d| wire_shape(&d.kind, d.di))
            .collect::<Vec<_>>(),
        [
            ("OFFLINE_BEGIN", 8, DpsCheckType::ServiceChk),
            ("SHIFT_OPEN", 0, DpsCheckType::ServiceChk),
            ("SALE", 1, DpsCheckType::Chk),
            ("Z_REPORT", 2, DpsCheckType::ZReport),
            ("SHIFT_OPEN", 0, DpsCheckType::ServiceChk),
            ("SALE", 1, DpsCheckType::Chk),
            ("Z_REPORT", 2, DpsCheckType::ZReport),
            ("SHIFT_OPEN", 0, DpsCheckType::ServiceChk),
            ("SALE", 1, DpsCheckType::Chk),
        ]
    );
    // Each Z: its own shift's one 1.00 cash sale.
    assert_eq!(pkg[3].kind, sales_z(9, 1));
    assert_eq!(pkg[6].kind, sales_z(10, 1));
    assert_eq!(
        sales_z(10, 1),
        DocKind::ZFull {
            z_no: 10,
            cash_in: 100,
            cash_out: 0,
            service_in: 0,
            sells: 1,
            returns: 0
        }
    );
    // The END: no code, after S3 (DI 2), key 1.
    let end = E50_DOCS[9];
    assert_eq!(
        (end.kind, end.di(7), end.signer, end.at_min),
        (E50Kind::End, 2, Signer::Key1, None)
    );
    // Fewer than nine codes: nothing is built.
    assert!(e50_package(R_FN, R_TN, r, tip, 7, 9, &codes[..8]).is_err());
}

#[test]
fn e50_cap_and_the_cleanup_at_each_refusal() {
    // Preflight 2 + ten documents + one read after an unclear answer + the closing helper's
    // worst case (statusRro, lastChk + END, 3 settle reads, Z, statusRro, lastChk).
    assert_eq!(E50_CAP, 22);
    assert_eq!(E50_CAP, PREFLIGHT_RPCS + 10 + 1 + CLOSING_RPCS + END_RPCS);
    assert_eq!(CLOSING_RPCS + END_RPCS, 9);
    assert_eq!(E50_DOC_CAP, 12, "ten documents + the closing END and Z");
    // What the server should hold, document by document: (the shift open and its sales,
    // online).
    assert_eq!(
        (0..=10)
            .map(|h| (e50_open_shift(h), e50_online(h)))
            .collect::<Vec<_>>(),
        [
            (None, true),
            (None, false),
            (Some((1, 0)), false),
            (Some((1, 1)), false),
            (None, false),
            (Some((2, 0)), false),
            (Some((2, 1)), false),
            (None, false),
            (Some((3, 0)), false),
            (Some((3, 1)), false),
            (Some((3, 1)), true),
        ]
    );
    let c = |held| e50_cleanup(held, 9);
    assert_eq!(c(0), "nothing to send (no shift open, online)");
    assert_eq!(c(1), "END from the server's tip only (no shift open)");
    assert_eq!(
        c(2),
        "END from the server's tip, then Z of shift 1 NO=9 (0 sale(s), 0.00 cash) by key 1"
    );
    assert_eq!(
        c(3),
        "END from the server's tip, then Z of shift 1 NO=9 (1 sale(s), 1.00 cash) by key 1"
    );
    assert_eq!(c(4), "END from the server's tip only (no shift open)");
    assert_eq!(
        c(6),
        "END from the server's tip, then Z of shift 2 NO=10 (1 sale(s), 1.00 cash) by key 1"
    );
    assert_eq!(c(7), "END from the server's tip only (no shift open)");
    assert_eq!(
        c(9),
        "END from the server's tip, then Z of shift 3 NO=11 (1 sale(s), 1.00 cash) by key 1"
    );
    assert_eq!(c(10), "Z of shift 3 NO=11 (1 sale(s), 1.00 cash) by key 1");
    // The body's bookkeeping (the Z number + 1 for every Z held) gives the number the
    // cleanup names for the shift open.
    for held in 0..=10 {
        if let Some((shift, _)) = e50_open_shift(held) {
            let zs = E50_DOCS[..held]
                .iter()
                .filter(|d| d.kind == E50Kind::Z)
                .count() as u32;
            assert_eq!(9 + zs, 9 + shift - 1, "held {held}");
        }
    }
}

#[test]
fn e50_verdict_wording() {
    let r = e50_r();
    let ts = |n: u32| match e50_at(E50_DOCS[n as usize - 1], r) {
        Some(t) => kyiv_ts(t).0,
        None => "20261220120005".to_string(),
    };
    let sent_until = |stop: Option<(u32, Sent)>| -> Vec<E50Sent> {
        let last = stop.map(|(n, _)| n).unwrap_or(10);
        (1..=last)
            .map(|n| E50Sent {
                n,
                hash: [n as u8; 32],
                ts: ts(n),
                sent: match stop {
                    Some((s, how)) if s == n => how,
                    _ => Sent::Accepted,
                },
                answer: String::new(),
            })
            .collect()
    };
    let verdict = |stop| e50_verdict(&sent_until(stop));
    let all = verdict(None);
    assert_eq!(
        all,
        [
            ("day_apart", "accepted".to_string()),
            ("another_cashier", "accepted".to_string()),
            ("three_shifts", "accepted".to_string()),
            (
                "session_length",
                "50 h 00 min by the documents' times (BEGIN 20261218100000 -> END \
                 20261220120005)"
                    .to_string()
            ),
        ]
    );
    // The other cashier's shift open refused: two questions stop there.
    let v = verdict(Some((5, Sent::Refused)));
    assert_eq!(v[0].1, "refused at #5 (after #4 accepted)");
    assert_eq!(v[1].1, "refused at #5");
    assert_eq!(v[2].1, "not reached (the plan stopped at #5)");
    assert_eq!(
        v[3].1,
        "not closed by the plan's END; 23 h 50 min by the documents' times (BEGIN \
         20261218100000 -> #4 20261219095000)"
    );
    // S2 refused: the day's gap half answered.
    let v = verdict(Some((6, Sent::Refused)));
    assert_eq!(
        v[0].1,
        "partly: #4,#5 accepted, #7,#8 not reached (the plan stopped at #6)"
    );
    assert_eq!(v[1].1, "refused at #6 (after #5 accepted)");
    // No clear answer to the third shift's open.
    let v = verdict(Some((8, Sent::Unknown)));
    assert_eq!(v[0].1, "no clear answer at #8 (after #4,#5,#7 accepted)");
    assert_eq!(v[1].1, "accepted");
    assert_eq!(v[2].1, "no clear answer at #8");
    // The END refused: every question answered, the session not closed by it.
    let v = verdict(Some((10, Sent::Refused)));
    assert!(v[..3].iter().all(|(_, a)| a == "accepted"), "{v:?}");
    assert!(v[3]
        .1
        .starts_with("not closed by the plan's END; 48 h 11 min"));
    // The BEGIN refused: nothing reached, no session.
    let v = verdict(Some((1, Sent::Refused)));
    assert!(
        v[..3]
            .iter()
            .all(|(_, a)| a == "not reached (the plan stopped at #1)"),
        "{v:?}"
    );
    assert_eq!(v[3].1, "no session: the BEGIN was not accepted");
    // Nothing sent, or the plan cut short without an answer (a cap).
    assert_eq!(
        e50_answer(&[8, 9], &[]),
        "not reached (no document was sent)"
    );
    let two: Vec<E50Sent> = sent_until(None).into_iter().take(2).collect();
    assert_eq!(
        e50_answer(&[8, 9], &two),
        "not reached (the plan stopped after #2)"
    );
    // The STOPPED line's code and text, out of the harness's answer summary.
    assert_eq!(
        e50_code_text(&answer_summary(&Answer::Refused {
            code: -3,
            message: "bad time: too old".into()
        })),
        ("-3".to_string(), "bad time: too old".to_string())
    );
    assert_eq!(
        e50_code_text(&answer_summary(&Answer::Other("Timeout".into()))),
        ("-".to_string(), "Timeout".to_string())
    );
    // Which document the server's tip is.
    let sent = sent_until(Some((6, Sent::Refused)));
    assert_eq!(
        e50_tip_is(Some([5; 32]), Some([0xee; 32]), &sent),
        "#5 offline SHIFT_OPEN 2 (key 2)"
    );
    assert_eq!(
        e50_tip_is(Some([0xee; 32]), Some([0xee; 32]), &sent),
        "the server's tip before the run"
    );
    assert!(e50_tip_is(Some([0xab; 32]), None, &sent).starts_with("not one of the plan's"));
    assert_eq!(e50_tip_is(None, None, &sent), "unreadable");
}

#[test]
fn e51_begin_is_three_minutes_back_and_after_the_servers_last_document() {
    let r = e50_r(); // 12:00:00 Kyiv
    let at = r - chrono::Duration::minutes(3);
    assert_eq!(e51_begin_checked(r, Some("20261220115659")), Ok(at));
    let e = e51_begin_checked(r, Some("20261220115700")).unwrap_err();
    assert!(
        e.contains("20261220115700") && e.contains("from 20261220120001"),
        "{e}"
    );
    assert!(e51_begin_checked(r, None).is_err());
    // After a code request the run waits 3 min 5 s: the BEGIN is dated 5 s after the request.
    let request = kyiv_ts(r - chrono::Duration::seconds(E51_BACK_MIN * 60 + 5)).0;
    assert!(e51_begin_checked(r, Some(&request)).is_ok());
}

#[test]
fn e51_plan_and_caps() {
    assert_eq!((E51_CAP, E51_DOC_CAP), (29, 8));
    assert_eq!((E51_FINISH_CAP, E51_FINISH_DOC_CAP), (20, 6));
    for request in [false, true] {
        assert_eq!(plan_docs(&e51_plan(request)), E51_DOC_CAP);
    }
    let kinds = |request| {
        e51_plan(request)
            .iter()
            .filter(|m| m.1.contains("code request"))
            .count()
    };
    assert_eq!((kinds(false), kinds(true)), (0, 1));
    // The way out's Z: production's offline Z with no sale.
    let z = DocKind::Z {
        z_no: 9,
        sum_kop: 0,
        sell_count: 0,
    };
    let xml = doc_xml(&z, R_FN, R_TN, R_TS, Some(&[1; 32]), 1, Some("c3")).unwrap();
    let s = parse_doc_summary(&xml);
    assert_eq!(
        (s.z_no, s.di, s.mac_id.as_deref()),
        (Some(9), Some(1), Some("c3"))
    );
}

#[test]
fn e51_outcomes_unused_codes_and_the_line_by_hand() {
    let codes: Vec<String> = ["c1", "c2", "c3"].map(String::from).to_vec();
    let rec = |doc, code: Option<&str>, sent, held, answer: &str| E51Sent {
        doc,
        hash: [0; 32],
        code: code.map(String::from),
        sent,
        held,
        answer: answer.into(),
    };
    let mut sent = vec![
        rec(
            E51Doc::Begin,
            Some("c1"),
            Sent::Accepted,
            Some(true),
            "OK(id=1)",
        ),
        rec(
            E51Doc::End,
            None,
            Sent::Refused,
            Some(false),
            "REFUSED(-7: no: documents)",
        ),
        rec(E51Doc::Open, None, Sent::Unknown, None, "OTHER(Timeout)"),
    ];
    assert_eq!(e51_outcome(E51Doc::Begin, &sent), "accepted");
    assert_eq!(e51_outcome(E51Doc::End, &sent), "refused:-7");
    assert_eq!(e51_outcome(E51Doc::Open, &sent), "unclear(held_unknown)");
    assert_eq!(e51_outcome(E51Doc::WayZ, &sent), "not_sent");
    // The BEGIN's code is spent; a refused document's code is not; an unclear one's may be.
    assert_eq!(e51_unused_codes(&codes, &sent), ["c2", "c3"]);
    sent.push(rec(
        E51Doc::WayOpen,
        Some("c2"),
        Sent::Refused,
        Some(false),
        "REFUSED(-1: x)",
    ));
    assert_eq!(e51_unused_codes(&codes, &sent), ["c2", "c3"]);
    sent[3].held = None;
    assert_eq!(e51_unused_codes(&codes, &sent), ["c3"]);

    assert_eq!(e51_by_hand(Some((false, true)), 9, &codes), None);
    let (what, cmd) = e51_by_hand(Some((false, false)), 9, &codes[1..]).unwrap();
    assert!(what.contains("SESSION is OPEN, no shift"), "{what}");
    assert!(
        cmd.starts_with(
            "PRRO_LIVE_DPS=1 PRRO_LIVE_EXPERIMENT=live_e51_finish_open_session \
             PRRO_LIVE_EXPERIMENT_Z_NO=9 PRRO_LIVE_EXPERIMENT_OFFLINE_CODES=c2,c3,"
        ),
        "{cmd}"
    );
    let (_, cmd) = e51_by_hand(Some((false, false)), 9, &codes[2..]).unwrap();
    assert!(cmd.contains("sends only an END"), "{cmd}");
    for online in [true, false] {
        let (what, cmd) = e51_by_hand(Some((true, online)), 9, &codes).unwrap();
        assert_eq!(what.contains("SESSION"), !online, "{what}");
        assert!(
            cmd.starts_with(
                "PRRO_LIVE_DPS=1 PRRO_LIVE_EXPERIMENT=live_close_leftover_shift \
                 PRRO_LIVE_EXPERIMENT_Z_NO=9 PRRO_LIVE_EXPERIMENT_Z_SUM_KOP=0 \
                 PRRO_LIVE_EXPERIMENT_Z_SELL_COUNT=0"
            ),
            "{cmd}"
        );
    }
    let (what, cmd) = e51_by_hand(None, 9, &codes).unwrap();
    assert!(what.starts_with("UNKNOWN"), "{what}");
    assert!(
        cmd.contains("live_e51_finish_open_session") && cmd.contains("live_close_leftover_shift"),
        "{cmd}"
    );
}

#[test]
fn px_plans_name_every_message_of_the_caps() {
    assert_eq!((E55_CAP, E55_DOC_CAP), (10, 5));
    assert_eq!((E54_CAP, E54_DOC_CAP), (5, 1));
    assert_eq!((E56_CAP, E56_DOC_CAP), (11, 4));
    assert_eq!((E52_CAP, E52_DOC_CAP), (12, 6));
    for (plan, cap, docs) in [
        (e55_plan(), E55_CAP, E55_DOC_CAP),
        (e54_plan(), E54_CAP, E54_DOC_CAP),
        (e56_plan(), E56_CAP, E56_DOC_CAP),
        (e52_plan(), E52_CAP, E52_DOC_CAP),
    ] {
        assert_eq!(plan.len() as u32, cap);
        let reads = plan.iter().filter(|m| m.1 == "key 1 (read)").count() as u32;
        assert_eq!(cap - reads, docs);
    }
    assert_eq!(PX_AFTER_REQUEST_SECS, 185);
}

#[test]
fn px_refusals_keep_the_code_and_the_text() {
    use prro::transports::dps::error::AuthorizationKind;
    let refused = |code, text: &str| PxReply::Refused {
        code,
        text: text.into(),
    };
    assert_eq!(
        px_refusal(DpsError::Server {
            code: -16,
            message: "a \"b\"".into()
        }),
        refused(-16, "a \"b\"")
    );
    // The client puts the status name before the text of these three; the log must not.
    assert_eq!(
        px_refusal(DpsError::Authorization {
            code: -1,
            kind: AuthorizationKind::DocumentReject,
            message: "ERROR_VEREFY: bad sign".into(),
        }),
        refused(-1, "bad sign")
    );
    assert!(matches!(
        px_refusal(DpsError::Decode("x".into())),
        PxReply::Unreadable(_)
    ));
    assert!(px_says_nothing(-3) && px_says_nothing(-4) && !px_says_nothing(-12));
    assert_eq!(px_exact("a \"b\"\nc\\"), "a \\u0022b\\u0022\\nc\\\\");
    assert_eq!(px_quiet_left(Duration::from_secs(10)).as_secs(), 300);
    assert!(px_quiet_left(Duration::from_secs(311)).is_zero());
}

fn px_sent(name: &str, kind: &'static str, hash: u8, held: Option<bool>) -> PxSent {
    PxSent {
        name: name.into(),
        kind,
        hash: [hash; 32],
        code: None,
        reply: None,
        held,
    }
}

#[test]
fn px_hashes_of_a_refusal_are_named() {
    let rec = PxRec {
        preflight_tip: Some([0; 32]),
        sent: vec![px_sent("h1 = D1", "SHIFT_OPEN", 1, Some(true))],
        ..PxRec::default()
    };
    let text = format!(
        "ERROR_BAD_HASH_PREV store {} chk {}",
        hex_lower(&[1; 32]),
        hex_lower(&[9; 32])
    );
    let named = rec.hashes_named(&text);
    assert!(named.starts_with("store 0101"), "{named}");
    assert!(named.contains("= [h1 = D1] | chk 0909"), "{named}");
    assert!(named.ends_with("[NOT a document of this run, nor the tip before it]"));
    assert_eq!(rec.hashes_named("store  chk "), "no hash");
    assert!(rec.name_of([0; 32]).starts_with("h0"));
}

#[test]
fn px_a_z_only_on_an_explained_tip() {
    let open = px_sent("O", "SHIFT_OPEN", 1, Some(true));
    let sale = px_sent("S", "SALE", 2, None);
    let (h0, h1, h2) = ([0; 32], [1; 32], [2; 32]);
    let both = [open.clone(), sale];
    // The sale refused or unclear: by the tip it is not held, or it is.
    assert_eq!(px_close_plan(h1, Some(h1), &both), PxClose::Z { sales: 0 });
    assert_eq!(px_close_plan(h2, Some(h1), &both), PxClose::Z { sales: 1 });
    // The sale accepted, yet the tip is the document before it; or a foreign tip.
    assert_eq!(px_close_plan(h1, Some(h2), &both), PxClose::Stop);
    assert_eq!(px_close_plan([7; 32], Some(h1), &both), PxClose::Stop);
    // An unclear shift open: not held, held.
    let unclear = [px_sent("O", "SHIFT_OPEN", 1, None)];
    assert_eq!(px_close_plan(h0, Some(h0), &unclear), PxClose::NoShift);
    assert_eq!(
        px_close_plan(h1, Some(h0), &unclear),
        PxClose::Z { sales: 0 }
    );
    let closed = [open, px_sent("Z", "Z_REPORT", 3, Some(true))];
    assert_eq!(
        px_close_plan([3; 32], Some([3; 32]), &closed),
        PxClose::NoShift
    );
}

#[test]
fn px_left_and_verdict_wording() {
    let clean = Some((false, true));
    assert_eq!(px_result("f", clean), "f; register CLOSED");
    for state in [None, Some((true, true)), Some((false, false))] {
        assert!(!px_result("f", state).contains("register CLOSED"));
        assert!(!px_result("STOPPED: x", state).contains("register CLOSED"));
    }
    assert_eq!(px_by_hand(clean, 9, &[], Some(0)), None);
    let open = Some((true, true));
    let (what, cmd) = px_by_hand(open, 9, &[], Some(1)).unwrap();
    assert!(what.contains("1 sale(s) of 1.00 in it"), "{what}");
    assert!(
        cmd.contains("PRRO_LIVE_EXPERIMENT_Z_SUM_KOP=100 PRRO_LIVE_EXPERIMENT_Z_SELL_COUNT=1"),
        "{cmd}"
    );
    let (what, cmd) = px_by_hand(open, 9, &[], None).unwrap();
    assert!(what.contains("MAY be in it"), "{what}");
    assert!(
        cmd.contains("_Z_SUM_KOP=0 ") && cmd.contains("_Z_SUM_KOP=100 "),
        "{cmd}"
    );
    // A session left open with no shift: E51's finish, with the codes never sent.
    let mut rec = PxRec {
        codes: ["c1", "c2", "c3", "c4", "c5"].map(String::from).to_vec(),
        sent: vec![px_sent("B1", "OFFLINE_BEGIN", 1, Some(true))],
        ..PxRec::default()
    };
    rec.sent[0].code = Some("c1".into());
    assert_eq!(rec.unused_codes(), ["c2", "c3", "c4"]);
    let (_, cmd) = px_by_hand(Some((false, false)), 9, &rec.unused_codes(), Some(0)).unwrap();
    assert!(cmd.contains("live_e51_finish_open_session"), "{cmd}");
    assert!(cmd.contains("OFFLINE_CODES=c2,c3,"), "{cmd}");
    // A sale's fate.
    assert_eq!(px_sales(&[]), Some(0));
    assert_eq!(px_sales(&[px_sent("S", "SALE", 1, Some(false))]), Some(0));
    assert_eq!(px_sales(&[px_sent("S", "SALE", 1, Some(true))]), Some(1));
    assert_eq!(px_sales(&[px_sent("S", "SALE", 1, None)]), None);
}
