//! Admin web UI, slice B — the scheduled Z: what the mutation gate found unpinned.
//!
//! - a scheduled Z the tax service refuses comes back as `ScheduledEscalated` (never silent,
//!   never `Issued`): the shift stays open, the schedule's audit row is written, nothing is
//!   reported closed (gap of slice B, bd PRRO_GATE-on2);
//! - `prro admin set-scheduled-z` through the REAL binary: `--at` writes that time, turned on;
//!   `--off` turns it off and keeps the time.

mod admin_ui_common;
mod common;
mod console_stand;

use std::path::Path;
use std::process::{Command, Output};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Timelike, Utc};
use console_stand::*;
use prro::admin_w4_z0::{set_scheduled_z_by, ScheduledZChange};
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::services::reconciliation::runtime::RuntimeView;
use prro::services::time_budget::FixedClock;
use prro::services::write_path::AutoZOutcome;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::{AuthorizationKind, DpsError};

/// A tax service that refuses every document it is sent (the document's signature "did not
/// verify" — DPS code -1).
struct RefusingDps;

#[async_trait]
impl DpsChannel for RefusingDps {
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::raw_reply::RawSendObservation,
    ) {
        prro::transports::dps::dto::scripted_observation(self.send_chk(envelope).await)
    }
    async fn send_chk(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Err(DpsError::Authorization {
            code: -1,
            kind: AuthorizationKind::DocumentReject,
            message: "refused by the test".into(),
        })
    }
    async fn last_chk(&self, _f: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        Err(DpsError::NotFound)
    }
    async fn ping(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Ok(CheckAck {
            id: "PING".into(),
            id_sign: vec![],
            data_sign: vec![],
        })
    }
    async fn status_rro(&self, _f: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Ok(StatusSnapshot {
            open_shift: true,
            online: true,
            last_signer: "stub".into(),
        })
    }
    async fn info_rro(&self, _f: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Internal("stub: info_rro not scripted".into()))
    }
    async fn ask_offline_codes(&self, _e: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Internal("stub: no offline codes".into()))
    }
}

/// Open the shift (as 1C would) and return the SHIFT_OPEN's business time.
async fn open_shift(s: &Stand) -> DateTime<Utc> {
    let cmd: CanonicalCommand = serde_json::from_value(serde_json::json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": "SHIFT_OPEN",
        "idempotency_key": "open-1",
        "cashier_id": OPENER,
        "department": null,
        "return_check_number": null,
        "payload": {"totals": {"sale_kopecks": 0, "return_kopecks": 0}}
    }))
    .unwrap();
    let r = handle_command(
        &cmd,
        FN,
        DriverId::new(DRIVER).unwrap(),
        Protocol::Rest,
        s.app.db(),
        s.app.db_secure(),
        s.write_path.as_ref(),
    )
    .await;
    assert!(matches!(r.body, IngressBody::Success(_)), "{r:?}");
    let ts: String = sqlx::query_scalar(
        "SELECT business_ts FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'SHIFT_OPEN'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    DateTime::parse_from_rfc3339(&ts)
        .unwrap()
        .with_timezone(&Utc)
}

/// The Kyiv `HH:MM` of `t`, and the instant that minute starts.
fn kyiv_minute(t: DateTime<Utc>) -> (String, DateTime<Utc>) {
    let k = t.with_timezone(&chrono_tz::Europe::Kiev);
    let at = format!("{:02}:{:02}", k.hour(), k.minute());
    let start = t
        - Duration::seconds(i64::from(k.second()))
        - Duration::nanoseconds(i64::from(k.nanosecond()));
    (at, start)
}

#[tokio::test]
async fn a_scheduled_z_the_tax_service_refuses_is_escalated_not_closed() {
    let s = stand().await;
    let opened = open_shift(&s).await;
    let (at, due) = kyiv_minute(opened + Duration::hours(2));
    set_scheduled_z_by(s.db(), FN, ScheduledZChange::At(at.clone()), None)
        .await
        .expect("set");

    let b = s.registry.get(FN).expect("binding");
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    let view = RuntimeView {
        dps: &RefusingDps,
        signing_ctx: &b.sign_ctx,
        fn_sign: &fn_sign,
    };
    let outcome = s
        .app
        .auto_z_close_over_limit_for_fn(FN, &FixedClock::new(due + Duration::seconds(30)), &view)
        .await
        .expect("tick");
    let AutoZOutcome::ScheduledEscalated { code } = &outcome else {
        panic!("a refused scheduled Z must escalate, got {outcome:?}");
    };
    assert!(!code.is_empty());
    assert_ne!(
        shift_state(s.db()).await,
        "CLOSED",
        "nothing reported closed"
    );
    let acked = count(
        s.db(),
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'Z_REPORT' AND state = 'ACK'",
    )
    .await;
    assert_eq!(acked, 0);
    let why: Option<String> = sqlx::query_scalar(
        "SELECT correlation_id FROM ingress_inbox WHERE fiscal_number = ? \
         AND operation_type = 'Z_REPORT'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert_eq!(
        why.as_deref(),
        Some("scheduled_z"),
        "the schedule's Z was tried"
    );
    let due_rows = count(
        s.db(),
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'AUTO_Z_SCHEDULED_DUE' \
         AND event_payload_json LIKE '%' || ? || '%'",
    )
    .await;
    assert_eq!(due_rows, 1);
}

// ─── `prro admin set-scheduled-z`, the real binary ───────────────────────────

fn prro(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .env("RUST_LOG", "error")
        .output()
        .expect("the prro binary must start")
}

fn slashes(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

async fn schedule_row(dir: &Path) -> Option<(i64, i64)> {
    let pool = prro::db::open_pool(&dir.join("main.db"))
        .await
        .expect("open main db");
    let row = sqlx::query_as("SELECT at_minute, enabled FROM scheduled_z WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_optional(&pool)
        .await
        .expect("read scheduled_z");
    pool.close().await;
    row
}

#[tokio::test]
async fn the_command_line_sets_and_turns_off_the_scheduled_z() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = dir.path().join("prro.toml");
    std::fs::write(
        &cfg,
        format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
             secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n",
            slashes(&dir.path().join("main.db")),
            slashes(&dir.path().join("secure.db")),
        ),
    )
    .expect("write config");
    let cfg = cfg.to_str().expect("utf-8 path");
    let ok = |o: &Output, what: &str| {
        assert!(
            o.status.success(),
            "{what}: {}",
            String::from_utf8_lossy(&o.stderr)
        )
    };
    ok(&prro(&["migrate", "--config", cfg]), "migrate");
    ok(
        &prro(&[
            "admin",
            "add-fn",
            "--config",
            cfg,
            "--fn",
            FN,
            "--tax-number",
            "12345678",
            "--fiscal-mode",
            "test",
            "--org-name",
            "ТОВ Тест",
            "--point-name",
            "Магазин 1",
            "--org-address",
            "м. Київ",
        ]),
        "add-fn",
    );

    let set = prro(&[
        "admin",
        "set-scheduled-z",
        "--config",
        cfg,
        "--fn",
        FN,
        "--at",
        "21:45",
    ]);
    ok(&set, "set-scheduled-z --at");
    assert_eq!(
        schedule_row(dir.path()).await,
        Some((21 * 60 + 45, 1)),
        "--at writes that time, turned on"
    );

    let off = prro(&[
        "admin",
        "set-scheduled-z",
        "--config",
        cfg,
        "--fn",
        FN,
        "--off",
    ]);
    ok(&off, "set-scheduled-z --off");
    assert_eq!(
        schedule_row(dir.path()).await,
        Some((21 * 60 + 45, 0)),
        "--off turns it off and keeps the time"
    );

    let bad = prro(&[
        "admin",
        "set-scheduled-z",
        "--config",
        cfg,
        "--fn",
        FN,
        "--at",
        "25:00",
    ]);
    assert!(!bad.status.success(), "a time that is not a time of day");
    assert_eq!(schedule_row(dir.path()).await, Some((21 * 60 + 45, 0)));
}
