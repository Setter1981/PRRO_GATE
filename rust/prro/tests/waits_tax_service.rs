//! "Waits for the tax service" is not "needs a person". A register stopped over a document whose
//! answer was lost, while the held resolver may still settle it by itself, refuses with
//! `503 NODE_WAITS_TAX_SERVICE` and its status says `WAITS_TAX_SERVICE`; every other stop keeps
//! `NODE_STOP_MODE` in both. Driven through the ingress handler, the status route and the real
//! resolver over a scripted tax service.
//!
//! The automatic Z over such a stop: `internal_request_keys.rs`,
//! `an_automatic_z_first_due_while_the_register_is_not_serving`.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::sync::Arc;
use std::time::Duration;

use admin_ui_common::{get, send};
use async_trait::async_trait;
use drain_stop_common::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::server::{router, IngressState};
use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::services::reconciliation::held_resolution::{HeldOutcome, HeldResolution, KeepReason};
use prro::services::reconciliation::RuntimeView;
use sqlx::SqlitePool;

const OPEN: &str = "SHIFT_OPEN";
const SELL: &str = "SELL";
const Z: &str = "Z_REPORT";
const WAITS: (u16, &str) = (503, "NODE_WAITS_TAX_SERVICE");
const STOPPED: (u16, &str) = (503, "NODE_STOP_MODE");
const IN_PROGRESS: (u16, &str) = (202, "IN_PROGRESS");

// ─── drivers ─────────────────────────────────────────────────────────────────

/// One request by the cashier: the HTTP status and the code (an issued document: its state).
async fn ask(g: &Gateway, command: &str, idem: &str) -> (u16, String) {
    let payload = if command == SELL { CASH_SALE } else { NO_GOODS };
    let answer = drive(g, CASHIER_A, command, idem, payload).await;
    (answer.status, answer.code)
}

fn told(answer: &(u16, String)) -> (u16, &str) {
    (answer.0, answer.1.as_str())
}

/// The stop's own reasons in `attention` of `GET /v1/status/:fn`, through the register's router.
async fn stop_reasons(g: &Gateway) -> Vec<String> {
    let listener = router(IngressState {
        main_pool: g.app.db().clone(),
        secure_pool: g.app.db_secure().clone(),
        listener_fn: FN.to_string(),
        driver_id: DriverId::new("drv-test").unwrap(),
        protocol: Protocol::Rest,
        write_path: g.wp.clone(),
        key_valid_to: None,
        registry: None,
    });
    let answer = send(&listener, get(&format!("/v1/status/{FN}"), None)).await;
    assert_eq!(answer.status.as_u16(), 200);
    let status: serde_json::Value = serde_json::from_str(&answer.body).expect("JSON");
    let reasons = status["attention"].as_array().expect("attention");
    reasons
        .iter()
        .map(|r| r.as_str().expect("a code").to_string())
        .filter(|r| r == "WAITS_TAX_SERVICE" || r == "NODE_STOP_MODE")
        .collect()
}

/// One pass of the held resolver, as the service's held-probe loop runs it.
async fn resolver_pass(g: &Gateway) -> HeldResolution {
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    g.app
        .resolve_held_for_fn(FN, &view)
        .await
        .expect("a resolver pass")
        .expect("something held")
}

async fn request_rows(pool: &SqlitePool, idem: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT status FROM ingress_inbox WHERE idempotency_key = ?")
        .bind(idem)
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn exec(pool: &SqlitePool, sql: &str) {
    sqlx::query(sql).execute(pool).await.expect(sql);
}

/// A shift open online with one sale in it.
async fn trading() -> Gateway {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, OPEN, "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, SELL, "sell", CASH_SALE).await;
    g
}

/// The next document `command`: its answer is lost, the tax service without the document.
async fn lose(g: &Gateway, command: &str) {
    g.tax.drop_send_in(0);
    assert_eq!(told(&ask(g, command, "lost").await), IN_PROGRESS);
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "lost").await, "SENDING", "held");
    assert_eq!(node_mode(pool).await, "STOP_MODE", "held");
}

/// The next request over a stop: refused `code` — with no question to the tax service, nothing
/// sent, no document and no row left under its key, one row of `event` more.
async fn refused_over_the_stop(g: &Gateway, idem: &str, code: (u16, &str), event: &str) {
    let pool = g.app.db();
    let asked = (g.tax.sends(), g.tax.last_chks());
    let (documents, said) = (ledger(pool).await, audit_rows(pool, event).await.len());
    assert_eq!(told(&ask(g, SELL, idem).await), code);
    assert_eq!((g.tax.sends(), g.tax.last_chks()), asked, "reads only");
    assert_eq!(ledger(pool).await, documents, "no document");
    assert_eq!(audit_rows(pool, event).await.len(), said + 1);
    let left = request_rows(pool, idem).await;
    assert!(left.is_empty(), "the key is free: {left:?}");
}

const WAITS_ROW: &str = "STAGE_ACQUIRE_WAITS_TAX_SERVICE_REFUSED";
const STOP_ROW: &str = "STAGE_ACQUIRE_STOP_MODE_REFUSED";

/// The connection check's answer, fixed.
struct Link(bool);
#[async_trait]
impl DpsReachability for Link {
    async fn reachable(&self, _timeout: Duration) -> bool {
        self.0
    }
}

/// The register's write path with the automatic entry into offline work on and the connection down.
fn cut_off(g: &mut Gateway) {
    let binding = InlineWritePath::new(g.app.clone(), g.registry.clone());
    g.wp = Arc::new(binding.with_reachability(Arc::new(Link(false))));
}

// ─── 1. the register waits for the tax service ─────────────────────────────────

/// A sale's answer is lost. The next sale is refused `NODE_WAITS_TAX_SERVICE` and leaves its key
/// free; the status says the same; the lost sale's own repeat stays `202`. The tax service answers,
/// the resolver settles the sale — and the refused request, sent again as it was, is the next one.
#[tokio::test]
async fn a_sale_over_a_lost_answer_is_told_that_the_register_waits() {
    let g = trading().await;
    assert!(stop_reasons(&g).await.is_empty());
    lose(&g, SELL).await;

    refused_over_the_stop(&g, "next", WAITS, WAITS_ROW).await;
    assert!(audit_rows(g.app.db(), STOP_ROW).await.is_empty());
    assert_eq!(stop_reasons(&g).await, ["WAITS_TAX_SERVICE"]);
    assert_eq!(told(&ask(&g, SELL, "lost").await), IN_PROGRESS);

    let_the_window_pass(g.app.db()).await;
    let settled = resolver_pass(&g).await;
    assert!(
        matches!(settled.outcome, HeldOutcome::Accepted { .. }),
        "{settled:?}"
    );
    assert!(stop_reasons(&g).await.is_empty());
    assert_eq!(told(&ask(&g, SELL, "lost").await), (200, "ACK"));
    assert_eq!(told(&ask(&g, SELL, "next").await), (200, "ACK"));
    g.tax.assert_nothing_registered_twice();
    prro::db::invariant_scan::assert_clean(g.app.db()).await;
}

/// The same while the link is down and the register may not work offline (no offline codes): the
/// automatic entry leaves the stop as it is, and the answer names the stop, not the link.
#[tokio::test]
async fn cut_off_and_without_offline_codes_it_still_waits() {
    let mut g = trading().await;
    lose(&g, SELL).await;
    cut_off(&mut g);
    refused_over_the_stop(&g, "next", WAITS, WAITS_ROW).await;
    assert_eq!(node_mode(g.app.db()).await, "STOP_MODE");
    assert_eq!(stop_reasons(&g).await, ["WAITS_TAX_SERVICE"]);
}

/// The same hold under a register that sells offline over it: it is not stopped, so neither reason
/// is said. Stopped after a sale was signed, the register refuses that sale with the new code too;
/// the sale has a document, so its request stays closed as with any stop (`422` on a repeat).
#[tokio::test]
async fn selling_offline_over_the_hold_it_does_not_wait_and_a_stop_after_the_signature_does() {
    let mut g = trading().await;
    let codes: Vec<String> = (0..10).map(|i| format!("WTS-{i}")).collect();
    prro::admin::seed_dps_offline_codes(g.app.db(), FN, &codes)
        .await
        .expect("seed codes");
    lose(&g, SELL).await;
    cut_off(&mut g);
    let pool = g.app.db();

    assert_eq!(
        told(&ask(&g, SELL, "offline").await),
        (200, "OFFLINE_LOCAL_ACK")
    );
    assert_eq!(node_mode(pool).await, "OFFLINE");
    assert_eq!(doc_state(pool, "lost").await, "SENDING", "the hold rests");
    assert!(stop_reasons(&g).await.is_empty(), "the register sells");

    exec(
        pool,
        "CREATE TRIGGER stop_after_the_signature AFTER UPDATE OF state ON fiscal_documents \
         WHEN NEW.state = 'SIGNED' AND NEW.doc_type = 'SELL' \
         BEGIN UPDATE node_state SET mode = 'STOP_MODE'; END",
    )
    .await;
    assert_eq!(told(&ask(&g, SELL, "signed").await), WAITS);
    exec(pool, "DROP TRIGGER stop_after_the_signature").await;
    assert_eq!(doc_state(pool, "signed").await, "ABORTED");
    assert_eq!(request_rows(pool, "signed").await, ["REJECTED"]);
    assert_eq!(
        told(&ask(&g, SELL, "signed").await),
        (422, "INBOX_REJECTED")
    );
    assert_eq!(stop_reasons(&g).await, ["WAITS_TAX_SERVICE"]);
}

// ─── 2–3. a person's stop ──────────────────────────────────────────────────────

/// The hold became a person's — the resolver's own attempts are spent, or the tax service shows a
/// document that is not this register's: the stop reads as before, in the answer and the status.
#[tokio::test]
async fn a_hold_that_needs_a_person_stays_a_stop() {
    for foreign in [false, true] {
        let g = trading().await;
        let pool = g.app.db();
        lose(&g, SELL).await;
        let_the_window_pass(pool).await;
        let kept = if foreign {
            g.tax.show_a_foreign_check();
            resolver_pass(&g).await
        } else {
            for _ in 0..2 {
                g.tax.drop_send_in(0);
                resolver_pass(&g).await;
                let_the_window_pass(pool).await;
                assert_eq!(stop_reasons(&g).await, ["WAITS_TAX_SERVICE"]);
            }
            resolver_pass(&g).await
        };
        assert!(
            match kept.outcome {
                HeldOutcome::Kept(KeepReason::Foreign { .. }) => foreign,
                HeldOutcome::Kept(KeepReason::ResendAttemptsSpent { used: 3 }) => !foreign,
                _ => false,
            },
            "foreign {foreign}: {kept:?}"
        );
        refused_over_the_stop(&g, "next", STOPPED, STOP_ROW).await;
        assert!(audit_rows(pool, WAITS_ROW).await.is_empty());
        assert_eq!(stop_reasons(&g).await, ["NODE_STOP_MODE"]);
        assert_eq!(told(&ask(&g, SELL, "lost").await), IN_PROGRESS);
    }
}

/// A sale's answer is lost, and the start rebuilt the register's state around that hold (NC-03):
/// the resolver leaves such a hold to a person, so the register does not say that it waits.
#[tokio::test]
async fn a_hold_the_start_rebuilt_stays_a_stop() {
    let g = trading().await;
    let pool = g.app.db();
    lose(&g, SELL).await;
    assert_eq!(stop_reasons(&g).await, ["WAITS_TAX_SERVICE"]);
    let rid = pending_reservation_hex(pool).await;
    sqlx::query(
        "INSERT INTO audit_log (entity_type, entity_id, event_type, severity, event_payload_json) \
         VALUES ('node_state', ?, 'BOOT_LEDGER_WITHOUT_NODE_STATE_RESERVATION_RESTORED', \
                 'CRITICAL', ?)",
    )
    .bind(FN)
    .bind(serde_json::json!({ "restored_reservation_id": rid }).to_string())
    .execute(pool)
    .await
    .unwrap();
    refused_over_the_stop(&g, "next", STOPPED, STOP_ROW).await;
    assert_eq!(stop_reasons(&g).await, ["NODE_STOP_MODE"]);
}

/// A stop with nothing held: set by hand, or by a code of the tax service the gateway does not
/// know.
#[tokio::test]
async fn a_stop_with_nothing_held_stays_a_stop() {
    for unknown_code in [false, true] {
        let g = trading().await;
        let pool = g.app.db();
        if unknown_code {
            g.tax.reject_send_with(0, -77);
            let answer = ask(&g, SELL, "unknown").await;
            assert_ne!(answer.0, 200, "{answer:?}");
        } else {
            exec(pool, "UPDATE node_state SET mode = 'STOP_MODE'").await;
        }
        assert_eq!(node_mode(pool).await, "STOP_MODE", "{unknown_code}");
        refused_over_the_stop(&g, "next", STOPPED, STOP_ROW).await;
        assert_eq!(stop_reasons(&g).await, ["NODE_STOP_MODE"]);
    }
}

// ─── 4. the shift's own documents ──────────────────────────────────────────────

/// The answer of an online SHIFT_OPEN / Z report is lost. Its own request says `202 IN_PROGRESS`,
/// first and repeated; any other request — a sale, the same document under a new key — is told that
/// the register waits. Settled by the resolver, the same key says the document is issued.
#[tokio::test]
async fn a_lost_answer_of_an_opening_or_a_z_says_in_progress_to_its_own_request_only() {
    for command in [OPEN, Z] {
        let g = trading().await;
        let pool = g.app.db();
        if command == OPEN {
            issue_online(&g, CASHIER_A, Z, "z", NO_GOODS).await;
        }
        lose(&g, command).await;
        let between = match command {
            OPEN => "OPENING",
            _ => "CLOSING",
        };
        assert_eq!(projection(pool).await.0, between);
        assert_eq!(told(&ask(&g, command, "lost").await), IN_PROGRESS);

        refused_over_the_stop(&g, "sale", WAITS, WAITS_ROW).await;
        assert_eq!(
            told(&ask(&g, command, "another").await),
            WAITS,
            "{command} under a new key"
        );
        assert!(request_rows(pool, "another").await.is_empty());
        assert_eq!(stop_reasons(&g).await, ["WAITS_TAX_SERVICE"]);

        let_the_window_pass(pool).await;
        let settled = resolver_pass(&g).await;
        assert!(
            matches!(settled.outcome, HeldOutcome::Accepted { .. }),
            "{command}: {settled:?}"
        );
        assert_eq!(told(&ask(&g, command, "lost").await), (200, "ACK"));
        assert!(stop_reasons(&g).await.is_empty());
        prro::db::invariant_scan::assert_clean(pool).await;
    }
}
