//! Admin web UI, slice B — the scheduled Z per register (operator ruling 2026-12-09: "a time
//! per register in the admin, can be turned off — in addition to the mandatory Z after 24 h").
//!
//! Pinned here with a controllable clock, through the EXISTING automatic Z
//! (`App::auto_z_close_over_limit_for_fn`, what the supervisor's tick calls):
//! - set on the register's settings page, the Z fires once its Kyiv time has come since the
//!   shift was opened — not a minute before — closes the shift through the write path, and is
//!   audited; a later tick does nothing;
//! - turned off (the function `prro admin set-scheduled-z` calls), nothing fires at that time;
//! - the setting's own refusals and audit row.

mod admin_ui_common;
mod common;
mod console_stand;

use admin_ui_common::{get, post, send, visible_text};
use chrono::{DateTime, Duration, Timelike, Utc};
use console_stand::*;
use prro::admin_w4_z0::{set_scheduled_z_by, CfgAdminError, ScheduledZChange};
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::services::reconciliation::runtime::RuntimeView;
use prro::services::time_budget::FixedClock;
use prro::services::write_path::AutoZOutcome;
use prro::transports::dps::dto::CheckSignBlob;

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
    assert_eq!(shift_state(s.db()).await, "OPENED");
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

/// One tick of the automatic Z at `now`, as the supervisor runs it.
async fn tick(s: &Stand, now: DateTime<Utc>) -> AutoZOutcome {
    let b = s.registry.get(FN).expect("binding");
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    let view = RuntimeView {
        dps: b.dps.as_ref(),
        signing_ctx: &b.sign_ctx,
        fn_sign: &fn_sign,
    };
    s.app
        .auto_z_close_over_limit_for_fn(FN, &FixedClock::new(now), &view)
        .await
        .expect("tick")
}

#[tokio::test]
async fn the_scheduled_z_closes_the_shift_at_its_time_and_not_before() {
    let s = stand().await;
    let opened = open_shift(&s).await;
    // Two hours after the shift opened, at a whole minute (Kyiv).
    let (at, due) = kyiv_minute(opened + Duration::hours(2));

    // Set on the register's settings page (the admin entry).
    let (cookie, csrf) = sign_in(&s.router).await;
    let r = send(
        &s.router,
        post(
            &format!("/kasa/{FN}/nalashtuvannia/z-za-rozkladom"),
            Some(&cookie),
            &[("csrf", &csrf), ("enabled", "1"), ("at", &at)],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    assert!(visible_text(&r.body).contains(&format!("щодня о {at}")));
    let page = send(
        &s.router,
        get(&format!("/kasa/{FN}/nalashtuvannia"), Some(&cookie)),
    )
    .await;
    assert!(visible_text(&page.body).contains(&format!("Зараз: щодня о {at}")));

    // A minute before: nothing.
    assert_eq!(
        tick(&s, due - Duration::seconds(60)).await,
        AutoZOutcome::NotDue
    );
    assert_eq!(docs_of(s.db(), "Z_REPORT").await, 0);
    assert_eq!(shift_state(s.db()).await, "OPENED");

    // At its time: the Z, through the write path, the shift closed.
    assert_eq!(
        tick(&s, due + Duration::seconds(30)).await,
        AutoZOutcome::ScheduledIssued
    );
    assert_eq!(docs_of(s.db(), "Z_REPORT").await, 1);
    assert_eq!(shift_state(s.db()).await, "CLOSED");
    let (state, signer): (String, Option<String>) = sqlx::query_as(
        "SELECT state, signed_by_cashier_id FROM fiscal_documents WHERE fiscal_number = ? \
         AND doc_type = 'Z_REPORT'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert_eq!(state, "ACK");
    assert_eq!(
        signer.as_deref(),
        Some(OPENER),
        "signed as the shift's owner"
    );
    let why: Option<String> = sqlx::query_scalar(
        "SELECT correlation_id FROM ingress_inbox WHERE fiscal_number = ? \
         AND operation_type = 'Z_REPORT'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert_eq!(why.as_deref(), Some("scheduled_z"));
    let due_rows = count(
        s.db(),
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'AUTO_Z_SCHEDULED_DUE' \
         AND event_payload_json LIKE '%' || ? || '%'",
    )
    .await;
    assert_eq!(due_rows, 1, "the schedule's Z is audited");
    prro::db::invariant_scan::assert_clean(s.db()).await;

    // A later tick: the shift is closed, nothing to do.
    assert_eq!(
        tick(&s, due + Duration::minutes(10)).await,
        AutoZOutcome::NotDue
    );
    assert_eq!(docs_of(s.db(), "Z_REPORT").await, 1);
}

/// The settings page's folded Z line and its note say whether the schedule is on: "щодня о …"
/// while it is, "Зараз вимкнено." once it is turned off — although the turned-off row keeps
/// its time (for turning it back on), the page never shows that time as in force.
#[tokio::test]
async fn the_settings_page_says_the_scheduled_z_is_off_once_turned_off() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let path = format!("/kasa/{FN}/nalashtuvannia/z-za-rozkladom");
    let page = |s: &Stand, cookie: &str| {
        let router = s.router.clone();
        let cookie = cookie.to_string();
        async move {
            send(
                &router,
                get(&format!("/kasa/{FN}/nalashtuvannia"), Some(&cookie)),
            )
            .await
        }
    };
    let on = |line: &str| {
        format!(
            "<summary><h2>Z-звіт за розкладом</h2><span class=\"now\">{line}</span></summary>"
        )
    };

    let r = send(
        &s.router,
        post(
            &path,
            Some(&cookie),
            &[("csrf", &csrf), ("enabled", "1"), ("at", "22:00")],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let shown = page(&s, &cookie).await.body;
    assert!(
        shown.contains(&on(
            "Зараз: щодня о 22:00 — служба сама зробить Z-звіт, якщо зміна відкрита."
        )),
        "{shown}"
    );
    assert!(!visible_text(&shown).contains("Зараз вимкнено."), "{shown}");

    // Turned off on the same page: the checkbox left empty, the time still in its field.
    let r = send(
        &s.router,
        post(&path, Some(&cookie), &[("csrf", &csrf), ("at", "22:00")]),
    )
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let kept: (i64, i64) =
        sqlx::query_as("SELECT at_minute, enabled FROM scheduled_z WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(s.db())
            .await
            .unwrap();
    assert_eq!(kept, (22 * 60, 0), "off, the time kept");
    let shown = page(&s, &cookie).await.body;
    assert!(shown.contains(&on("Зараз вимкнено.")), "{shown}");
    assert!(!visible_text(&shown).contains("щодня о 22:00"), "{shown}");
}

#[tokio::test]
async fn a_scheduled_z_turned_off_does_not_fire() {
    let s = stand().await;
    let opened = open_shift(&s).await;
    let (at, due) = kyiv_minute(opened + Duration::hours(2));

    // The command line's function: set, then off.
    set_scheduled_z_by(s.db(), FN, ScheduledZChange::At(at.clone()), None)
        .await
        .expect("set");
    set_scheduled_z_by(s.db(), FN, ScheduledZChange::Off, None)
        .await
        .expect("off");
    let row: (i64, i64) =
        sqlx::query_as("SELECT at_minute, enabled FROM scheduled_z WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(s.db())
            .await
            .unwrap();
    assert_eq!(row.1, 0, "off");
    assert_eq!(
        prro::db::repositories::scheduled_z::minute_text(row.0),
        at,
        "the time is kept for turning it back on"
    );

    assert_eq!(
        tick(&s, due + Duration::seconds(30)).await,
        AutoZOutcome::NotDue
    );
    assert_eq!(docs_of(s.db(), "Z_REPORT").await, 0);
    assert_eq!(shift_state(s.db()).await, "OPENED");

    // The 24 h Z stays, schedule or not.
    assert_eq!(
        tick(&s, opened + Duration::hours(24) + Duration::seconds(1)).await,
        AutoZOutcome::Issued
    );
    assert_eq!(shift_state(s.db()).await, "CLOSED");
}

#[tokio::test]
async fn the_setting_refuses_a_bad_time_and_audits_a_change() {
    let s = stand().await;
    for bad in ["24:00", "7", "12:5", ""] {
        assert!(
            matches!(
                set_scheduled_z_by(s.db(), FN, ScheduledZChange::At(bad.into()), None).await,
                Err(CfgAdminError::InvalidScheduledZTime(_))
            ),
            "{bad:?}"
        );
    }
    assert!(matches!(
        set_scheduled_z_by(
            s.db(),
            "4999999999",
            ScheduledZChange::At("22:00".into()),
            None
        )
        .await,
        Err(CfgAdminError::FiscalNumberNotInConfig(_))
    ));
    set_scheduled_z_by(
        s.db(),
        FN,
        ScheduledZChange::At("22:00".into()),
        Some("admin_ui"),
    )
    .await
    .unwrap();
    set_scheduled_z_by(s.db(), FN, ScheduledZChange::At("21:30".into()), None)
        .await
        .unwrap();
    let rows: Vec<(Option<String>, String)> = sqlx::query_as(
        "SELECT actor, event_payload_json FROM audit_log \
         WHERE event_type = 'ADMIN_FN_SCHEDULED_Z_SET' ORDER BY audit_id",
    )
    .fetch_all(s.db())
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0.as_deref(), Some("admin_ui"));
    let last: serde_json::Value = serde_json::from_str(&rows[1].1).unwrap();
    assert_eq!(last["at"], "21:30");
    assert_eq!(last["enabled"], true);
    assert_eq!(last["previous"]["at"], "22:00", "{last}");
    assert_eq!(last["previous"]["enabled"], true);

    // On the page: no time with "on" is refused, nothing written.
    let (cookie, csrf) = sign_in(&s.router).await;
    let r = send(
        &s.router,
        post(
            &format!("/kasa/{FN}/nalashtuvannia/z-za-rozkladom"),
            Some(&cookie),
            &[("csrf", &csrf), ("enabled", "1"), ("at", "25:61")],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 400);
    assert!(visible_text(&r.body).contains("ГГ:ХХ"));
}
