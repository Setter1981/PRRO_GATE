//! The running service's automatic Z (`runtime::supervisor`, its auto-Z loop and
//! `auto_z_tick`): before this file nothing ran the loop itself — every auto-Z test called
//! `App::auto_z_close_over_limit_for_fn` directly, so a tick that did nothing at all stayed
//! green (mutation gate: `replace auto_z_tick with ()`).
//!
//! Pinned here: the whole service, as `prro serve` runs it over a registry, closes a shift
//! that has crossed its 24 hours on its first auto-Z tick — the Z through the write path,
//! the shift CLOSED, the tick's own audit row.

mod admin_ui_common;
mod common;
mod console_stand;

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};

/// The stand's config without any listener (the service binds nothing).
fn no_listeners(dir: &std::path::Path) -> String {
    let p = |name: &str| dir.join(name).display().to_string().replace('\\', "/");
    format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
         secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n",
        p("main.db"),
        p("secure.db"),
    )
}

#[tokio::test]
async fn the_running_service_closes_a_shift_over_24_hours() {
    let s = stand_from(false, no_listeners).await;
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
    // The shift was opened 25 hours ago.
    let opened = (Utc::now() - chrono::Duration::hours(25)).to_rfc3339();
    let n = sqlx::query(
        "UPDATE fiscal_documents SET business_ts = ? WHERE fiscal_number = ? \
         AND doc_type = 'SHIFT_OPEN'",
    )
    .bind(&opened)
    .bind(FN)
    .execute(s.db())
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1);

    // Run the service until the Z is in the ledger — or for twenty seconds at most.
    let pool = s.db().clone();
    let z_arrived = async move {
        for _ in 0..400 {
            let z: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? \
                 AND doc_type = 'Z_REPORT' AND state = 'ACK'",
            )
            .bind(FN)
            .fetch_one(&pool)
            .await
            .unwrap();
            if z > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    prro::runtime::supervisor::run_with_registry(s.app.clone(), Arc::clone(&s.registry), z_arrived)
        .await
        .expect("the service runs and stops");

    assert_eq!(docs_of(s.db(), "Z_REPORT").await, 1, "the service's Z");
    assert_eq!(shift_state(s.db()).await, "CLOSED");
    let audited = count(
        s.db(),
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'AUTO_Z_SHIFT_LIMIT_CLOSED' \
         AND entity_id = ?",
    )
    .await;
    assert_eq!(audited, 1, "the tick's own audit row");
}
