//! Pilot P2, step 0 — `prro doctor --live` reports what DPS holds about a register's
//! operators and where the local key stands among them.
//!
//! Operator ruling 2026-12-06: cashier vs senior cashier is fixed when the register's form
//! 5-ПРРО is filed — it is the tax service's fact, and the gateway should read it from there
//! instead of having it typed in. DPS reports it per operator in `infoRro`. Nothing in this
//! repository has ever recorded a real answer, so the check is deliberately a REPORT: it
//! prints the list and says by which of the key's identifiers — if any — the key is found.
//!
//! Pinned here: the matching rule, and the report built from a scripted answer.

use async_trait::async_trait;

use prro::doctor::live::{
    classify_key_role, dps_operators_report, local_key_ids, normalize_key_id, run_live_from_env,
    KeyRoleVerdict, LiveArgs, LocalKeyIds, MatchedBy,
};
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, DpsOperator, OfflineCodesResponse, RroInfo,
    StatusSnapshot,
};
use prro::transports::dps::error::DpsError;

const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

fn op(serial: &str, status: i32, senior: bool, name: &str) -> DpsOperator {
    DpsOperator {
        serial: serial.to_string(),
        status,
        senior,
        isname: name.to_string(),
    }
}

fn key(serial: &str, ski: &str) -> LocalKeyIds {
    LocalKeyIds {
        cert_serial_hex: serial.to_string(),
        ski_hex: ski.to_string(),
        other_ski_hex: Vec::new(),
    }
}

#[test]
fn key_ids_are_compared_as_bare_uppercase_hex_without_leading_zeros() {
    assert_eq!(normalize_key_id("5BE47000"), "5BE47000");
    assert_eq!(normalize_key_id("5be47000"), "5BE47000");
    assert_eq!(normalize_key_id("005BE47000"), "5BE47000");
    assert_eq!(normalize_key_id("5B:E4:70:00"), "5BE47000");
    assert_eq!(normalize_key_id(" 5b e4 70 00 "), "5BE47000");
    assert_eq!(normalize_key_id("0x5BE47000"), "5BE47000");
    // Trailing zeros are part of the number.
    assert_ne!(normalize_key_id("5BE47"), normalize_key_id("5BE47000"));
    // Nothing comparable in it.
    assert_eq!(normalize_key_id(""), "");
    assert_eq!(normalize_key_id("0000"), "");
    assert_eq!(normalize_key_id("zz--"), "");
}

#[test]
fn a_key_is_found_by_its_certificate_serial() {
    let ops = [
        op("1111", 1, false, "Other Cashier"),
        op("00:5b:e4:70:00", 1, true, "This Cashier"),
    ];
    assert_eq!(
        classify_key_role(&ops, &key("5BE47000", "AABBCC")),
        KeyRoleVerdict::Listed {
            senior: true,
            status: 1,
            matched_by: MatchedBy::CertSerial
        }
    );
}

#[test]
fn a_key_is_found_by_its_subject_key_id_when_the_serial_does_not_match() {
    let ops = [
        op("1111", 1, true, "Other Cashier"),
        op("aabbcc", 3, false, "This Cashier"),
    ];
    assert_eq!(
        classify_key_role(&ops, &key("5BE47000", "AABBCC")),
        KeyRoleVerdict::Listed {
            senior: false,
            status: 3,
            matched_by: MatchedBy::SubjectKeyId
        }
    );
}

/// If one entry matches the serial and another the key id, the serial wins — and the role
/// reported is that entry's, not the other one's.
#[test]
fn the_certificate_serial_is_tried_before_the_subject_key_id() {
    let ops = [
        op("AABBCC", 1, true, "matches the key id"),
        op("5BE47000", 1, false, "matches the serial"),
    ];
    assert_eq!(
        classify_key_role(&ops, &key("5BE47000", "AABBCC")),
        KeyRoleVerdict::Listed {
            senior: false,
            status: 1,
            matched_by: MatchedBy::CertSerial
        }
    );
}

#[test]
fn a_key_that_dps_does_not_list_is_reported_as_such() {
    let ops = [op("1111", 1, true, "A"), op("2222", 1, false, "B")];
    assert_eq!(
        classify_key_role(&ops, &key("5BE47000", "AABBCC")),
        KeyRoleVerdict::NotListed
    );
    assert_eq!(
        classify_key_role(&[], &key("5BE47000", "AABBCC")),
        KeyRoleVerdict::NoOperators
    );
}

/// An entry without a usable serial, or a key without a usable identifier, never matches by
/// "both are empty".
#[test]
fn empty_identifiers_never_match() {
    let ops = [op("", 1, true, "no serial"), op("0000", 1, true, "zeros")];
    assert_eq!(
        classify_key_role(&ops, &key("", "")),
        KeyRoleVerdict::NotListed
    );
    assert_eq!(
        classify_key_role(&ops, &key("000", "--")),
        KeyRoleVerdict::NotListed
    );
    assert_eq!(
        classify_key_role(&ops, &key("5BE47000", "")),
        KeyRoleVerdict::NotListed
    );
}

#[test]
fn the_local_key_identifiers_come_from_the_certificate() {
    let ids = local_key_ids(FIXTURE_CERT_DER).expect("the fixture cert parses");
    // `openssl x509 -inform DER -noout -serial` prints `serial=5BE47000` for this file.
    assert_eq!(ids.cert_serial_hex, "5BE47000");
    assert_eq!(
        ids.ski_hex.len(),
        64,
        "a 32-byte key id in hex: {}",
        ids.ski_hex
    );
    assert!(
        ids.ski_hex
            .chars()
            .all(|c| c.is_ascii_digit() || ('A'..='F').contains(&c)),
        "uppercase hex: {}",
        ids.ski_hex
    );
    assert!(local_key_ids(b"not a certificate").is_err());
}

// ── the report, from a scripted DPS answer ──────────────────────────────────

/// A channel that answers `info_rro` and nothing else.
struct InfoOnly(Result<Vec<DpsOperator>, ()>);

#[async_trait]
impl DpsChannel for InfoOnly {
    async fn send_chk(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("the operator report is read-only: send_chk must never be called")
    }
    async fn send_chk_observed(
        &self,
        _: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::RawSendObservation,
    ) {
        unreachable!("the operator report is read-only: send_chk_observed must never be called")
    }
    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        unreachable!("not part of the operator report")
    }
    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("not part of the operator report")
    }
    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        unreachable!("not part of the operator report")
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        match &self.0 {
            Ok(operators) => Ok(RroInfo {
                status_rro: 1,
                open_shift: true,
                online: true,
                last_signer: "LAST-SIGNER".to_string(),
                name: "Shop".to_string(),
                name_to: String::new(),
                addr: "Kyiv".to_string(),
                single_tax: false,
                offline_allowed: true,
                add_num: 0,
                pn: String::new(),
                operators: operators.clone(),
                tins: String::new(),
                lnum: 0,
                name_pay: String::new(),
            }),
            Err(()) => Err(DpsError::Transport("connect: refused".to_string())),
        }
    }
    async fn ask_offline_codes(&self, _: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        unreachable!("the operator report is read-only: ask_offline_codes must never be called")
    }
}

async fn report(answer: Result<Vec<DpsOperator>, ()>, key: &LocalKeyIds) -> Vec<String> {
    dps_operators_report(&InfoOnly(answer), &CheckSignBlob(vec![1, 2, 3]), key).await
}

#[tokio::test]
async fn the_report_lists_every_operator_and_names_this_keys_role() {
    let lines = report(
        Ok(vec![
            op("1111", 1, false, "Cashier One"),
            op("5be47000", 1, true, "Cashier Two"),
        ]),
        &key("5BE47000", "AABBCC"),
    )
    .await;

    assert_eq!(
        lines,
        vec![
            "[INFO] this key: cert serial=5BE47000 subject key id=AABBCC".to_string(),
            "[OK]   operators: DPS lists 2 for this register (open_shift=true \
             last_signer=LAST-SIGNER offline_allowed=true)"
                .to_string(),
            "         - serial=1111 status=1 role=CASHIER name=Cashier One".to_string(),
            "         - serial=5be47000 status=1 role=SENIOR name=Cashier Two".to_string(),
            "[OK]   this key: listed by DPS as SENIOR cashier (status=1), matched by \
             certificate serial"
                .to_string(),
        ]
    );
}

#[tokio::test]
async fn the_report_says_so_when_the_key_is_an_ordinary_cashier_matched_by_key_id() {
    let lines = report(
        Ok(vec![op("AABBCC", 2, false, "Cashier")]),
        &key("5BE47000", "aabbcc"),
    )
    .await;
    assert_eq!(
        lines.last().unwrap(),
        "[OK]   this key: listed by DPS as cashier (status=2), matched by subject key id"
    );
}

#[tokio::test]
async fn the_report_warns_when_the_key_is_not_found_or_nothing_is_listed() {
    let not_listed = report(
        Ok(vec![op("1111", 1, true, "A")]),
        &key("5BE47000", "AABBCC"),
    )
    .await;
    assert_eq!(not_listed.len(), 4, "{not_listed:?}");
    let last = not_listed.last().unwrap();
    assert!(
        last.starts_with("[WARN] this key: none of the listed operators carries"),
        "{last}"
    );
    assert!(last.contains("please send this output back"), "{last}");

    let none = report(Ok(vec![]), &key("5BE47000", "AABBCC")).await;
    assert_eq!(
        none,
        vec![
            "[INFO] this key: cert serial=5BE47000 subject key id=AABBCC".to_string(),
            "[OK]   operators: DPS lists 0 for this register (open_shift=true \
             last_signer=LAST-SIGNER offline_allowed=true)"
                .to_string(),
            "[WARN] this key: DPS returned no operators for this register".to_string(),
        ]
    );
}

/// A failed read is a warning line, not a panic and not a claim about the key.
#[tokio::test]
async fn the_report_survives_a_failed_read() {
    let lines = report(Err(()), &key("5BE47000", "AABBCC")).await;
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(
        lines[0],
        "[INFO] this key: cert serial=5BE47000 subject key id=AABBCC"
    );
    assert!(
        lines[1].starts_with("[WARN] operators: info_rro failed"),
        "{}",
        lines[1]
    );
}

// ── `doctor --live` must not report success without a key ───────────────────

fn live_args() -> LiveArgs {
    LiveArgs {
        fiscal_number: "4000000001".to_string(),
        // Never dialled: every case below fails before the connection.
        host: "https://127.0.0.1:1".to_string(),
    }
}

async fn any_pool() -> (tempfile::TempDir, sqlx::SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .expect("open_pool");
    (dir, pool)
}

/// The live section needs the operator's key. Without it the command must FAIL and say
/// which variable is missing — a run that prints "ALL LIVE CHECKS PASSED" having checked
/// nothing is the worst answer a diagnostic can give. (nextest runs each test in its own
/// process, so changing the environment here cannot leak into another test.)
#[tokio::test]
async fn the_live_section_refuses_to_run_without_a_key() {
    let (_dir, pool) = any_pool().await;
    let codes = prro::config::OfflineCfg::default().auto_replenish();

    std::env::remove_var("PRRO_LIVE_DPS_JKS_PATH");
    std::env::remove_var("PRRO_LIVE_DPS_JKS_PASS");
    let err = run_live_from_env(&pool, &codes, &live_args())
        .await
        .expect_err("no key path: the live section cannot run");
    assert!(
        err.to_string().contains("PRRO_LIVE_DPS_JKS_PATH not set"),
        "{err}"
    );

    std::env::set_var("PRRO_LIVE_DPS_JKS_PATH", "/no/such/key.jks");
    let err = run_live_from_env(&pool, &codes, &live_args())
        .await
        .expect_err("no password: the live section cannot run");
    assert!(
        err.to_string().contains("PRRO_LIVE_DPS_JKS_PASS not set"),
        "{err}"
    );

    std::env::set_var("PRRO_LIVE_DPS_JKS_PASS", "irrelevant");
    let err = run_live_from_env(&pool, &codes, &live_args())
        .await
        .expect_err("a key file that does not exist");
    assert!(
        err.to_string()
            .contains("cannot read JKS at /no/such/key.jks"),
        "{err}"
    );

    // A file that is there but is not a key container.
    let dir = tempfile::tempdir().expect("tempdir");
    let garbage = dir.path().join("garbage.jks");
    std::fs::write(&garbage, b"this is not a key container").expect("write");
    std::env::set_var("PRRO_LIVE_DPS_JKS_PATH", &garbage);
    let err = run_live_from_env(&pool, &codes, &live_args())
        .await
        .expect_err("not a key container");
    assert!(
        err.to_string().contains("JKS load / decrypt failed"),
        "{err}"
    );
}
