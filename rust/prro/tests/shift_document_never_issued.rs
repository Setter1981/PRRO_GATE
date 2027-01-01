//! A shift's opening or closing document that the gateway minted and never issued (bd
//! `PRRO_GATE-yeue`): its signing failed (the cashier's key does not sign), or a start gave it up.
//! The document is `ABORTED`, and in the same transaction the shift is again exactly where it was
//! before the request — `services::shift::transition::undo_aborted_shift_document`. Before, offline
//! the shift went to manual reconciliation, which nothing ended; online it rested `CLOSING` /
//! `OPENING` until a start made it `ERROR`, its receipts without a Z.
//!
//! Real doors only: the ingress and the write path with a key that does not sign, the supervisor's
//! loops, a service start; a stub tax service that checks the `<MAC>` chain by the bytes it holds
//! (`tests/drain_stop_common`). A ledger an older version left is put back by hand, marked CRAFTED.
//! An offline `SHIFT_CLOSE` does not exist (refused before any document), so a `SHIFT_CLOSE` is
//! driven online. Made-up register and names; nothing leaves the machine.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use drain_stop_common::*;
use prro::db::invariant_scan::assert_clean;
use prro::db::models::ids::ShiftId;
use prro::db::repositories::cash_carry_settings::CashCarryMode;
use prro::operator_actions::{ActionRequest, Entry};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::supervisor::{
    convergence_tick_for_testing, drain_tick_for_testing, probe_tick_for_testing,
    HeldProbeLoopForTesting,
};
use prro::services::reconciliation::RuntimeView;
use prro::services::time_budget::FixedClock;
use prro::services::write_path::AutoZOutcome;
use serde_json::Value;
use sqlx::SqlitePool;

const OPEN: &str = "SHIFT_OPEN";
const SELL: &str = "SELL";
const Z: &str = "Z_REPORT";
const CLOSE: &str = "SHIFT_CLOSE";
const OPENED: &str = "OPENED";
const CLOSED: &str = "CLOSED";
const UNDONE: &str = "SHIFT_ABORTED_DOCUMENT_UNDONE";

// ─── the key that does not sign ──────────────────────────────────────────────

/// A cashier's key that signs nothing but the BEGIN of an offline session (so that the document the
/// session was begun for is reached).
mod broken_key {
    use super::*;
    use prro::crypto::errors::{CryptoError, SignKind};
    use prro::crypto::provider::{
        CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
    };
    use prro::crypto::session::SigningSession;
    use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
    use prro::runtime::ingress::seam::WritePathEntry;
    use prro::services::write_path::stage_sign::SigningContext;
    use prro::transports::dps::channel::DpsChannel;

    struct OnlyTheBegin;
    #[async_trait]
    impl CryptoProvider for OnlyTheBegin {
        async fn sign_cms_detached(
            &self,
            request: SignCmsRequest<'_>,
        ) -> Result<SignedCmsBytes, CryptoError> {
            let begin = br#"<C T="109">"#;
            let xml = request.canonical_xml;
            if xml.windows(begin.len()).any(|w| w == begin) {
                Ok(SignedCmsBytes(attached_cms(xml)))
            } else {
                Err(CryptoError::CmsSign {
                    reason: SignKind::BackendError,
                })
            }
        }
        async fn verify_dstu(
            &self,
            _: &[u8],
            _: &[u8],
            _: &[u8],
        ) -> Result<DstuVerifyResult, CryptoError> {
            unreachable!("not exercised")
        }
        async fn unwrap_envelope(
            &self,
            _: &[u8],
            _: &[u8],
            _: &SigningSession,
        ) -> Result<Vec<u8>, CryptoError> {
            unreachable!("not exercised")
        }
        async fn fetch_cert_by_ski(
            &self,
            _: &[String],
            _: &[u8; 32],
            _: Duration,
        ) -> Result<CertDer, CryptoError> {
            unreachable!("not exercised")
        }
    }

    /// The cashier's signing with that key.
    pub fn signing(operator_id: &str) -> SigningContext {
        let mut ctx = signing_ctx_for(operator_id);
        ctx.provider = Arc::new(OnlyTheBegin);
        ctx
    }

    struct Loader;
    #[async_trait]
    impl OperatorKeyLoader for Loader {
        async fn load(
            &self,
            operator_id: &str,
            _: &std::path::Path,
            _: &[u8],
        ) -> Result<SigningContext, KeyLoadFailure> {
            Ok(signing(operator_id))
        }
    }

    /// The register's write path with that key.
    pub async fn write_path(g: &Gateway) -> Arc<dyn WritePathEntry> {
        let dps: Arc<dyn DpsChannel> = g.tax.clone();
        let registry = BindingsRegistry::build_from_db(g.app.db_secure(), g.app.db(), dps, &Loader)
            .await
            .expect("build_from_db");
        Arc::new(InlineWritePath::new(g.app.clone(), Arc::new(registry)))
    }
}

/// The request `command` under the key `idem` while the cashier's key does not sign: `500
/// SIGN_FAILED`, its document `ABORTED`. The healthy key is back after it.
async fn fails_at_the_key(g: &mut Gateway, command: &str, idem: &str) {
    let healthy = g.wp.clone();
    g.wp = broken_key::write_path(g).await;
    let answer = drive(g, CASHIER_A, command, idem, NO_GOODS).await;
    g.wp = healthy;
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (500, "SIGN_FAILED"),
        "{command} {idem}: {answer:?}"
    );
    assert_eq!(doc_state(g.app.db(), idem).await, "ABORTED", "{command}");
}

// ─── what is looked at ───────────────────────────────────────────────────────

/// Where a register stands: its mode, its current shift, the next Z number, its offline sessions,
/// every shift row.
#[derive(Debug, PartialEq)]
struct Place {
    mode: String,
    shift: (String, Option<ShiftId>),
    next_z: i64,
    sessions: Vec<String>,
    rows: Vec<(String, String)>,
}

async fn place(pool: &SqlitePool) -> Place {
    Place {
        mode: node_mode(pool).await,
        shift: projection(pool).await,
        next_z: sqlx::query_scalar(
            "SELECT next_z_report_number FROM node_state WHERE fiscal_number = ?",
        )
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap(),
        sessions: session_states(pool).await,
        rows: shift_rows(pool).await,
    }
}

/// The Z number on the row of the document of request `idem`.
async fn z_number(pool: &SqlitePool, idem: &str) -> Option<i64> {
    sqlx::query_scalar(
        "SELECT fd.z_report_number FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The newest row of the undo, and that there are `of` of them.
async fn undone(pool: &SqlitePool, of: usize) -> Value {
    let mut rows = audit_rows(pool, UNDONE).await;
    assert_eq!(rows.len(), of, "{rows:?}");
    let (entity, row) = rows.pop().expect("a row of the undo");
    assert_eq!(row["shift_id"], entity.as_str());
    row
}

/// The one undo of the close `idem`: from `from` back to `to`, its Z number `z` given back and off
/// the aborted row; nothing was escalated.
async fn the_close_was_taken_back(pool: &SqlitePool, idem: &str, from: &str, to: &str, z: i64) {
    let row = undone(pool, 1).await;
    assert_eq!(row["observed_shift_state_pre"], from, "{row}");
    assert_eq!(row["node_shift_state_post"], to, "{row}");
    assert_eq!(row["z_report_number"], z, "{row}");
    assert_eq!(row["z_number_given_back"], true, "{row}");
    assert_eq!(row["undone_at"], "refused_before_issuance", "{row}");
    assert_eq!(z_number(pool, idem).await, None, "off the aborted row");
    nothing_escalated(pool).await;
}

async fn nothing_escalated(pool: &SqlitePool) {
    let escalated: Vec<String> = sqlx::query_scalar(
        "SELECT event_type FROM audit_log WHERE event_type LIKE '%ESCALATE_MANUAL'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(escalated.is_empty(), "{escalated:?}");
}

// ─── drivers ─────────────────────────────────────────────────────────────────

/// A shift opened online with one sale; the tax service checks its chain and refuses a copy of what
/// it holds.
async fn trading() -> Gateway {
    let g = gateway(Seam::Closed).await;
    g.tax.check_the_chain();
    g.tax.refuse_copies();
    issue_online(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
    issue_online(&g, CASHIER_A, SELL, "sell-1", CASH_SALE).await;
    g
}

/// The same, then the link is lost and two sales are issued offline.
async fn trading_offline() -> Gateway {
    let g = trading().await;
    go_offline(&g, 20).await;
    issue(&g, CASHIER_A, SELL, "off-1", CASH_SALE).await;
    issue(&g, CASHIER_A, SELL, "off-2", CASH_SALE).await;
    g
}

/// The shift closed online (Z number 1), the link lost: no active shift, `OFFLINE`.
async fn offline_between_shifts() -> Gateway {
    let g = trading().await;
    issue_online(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    go_offline(&g, 20).await;
    g
}

/// The same, then the next shift opened offline, a sale in it.
async fn opened_offline() -> Gateway {
    let g = offline_between_shifts().await;
    issue(&g, CASHIER_A, OPEN, "open-2", NO_GOODS).await;
    issue(&g, CASHIER_A, SELL, "off-1", CASH_SALE).await;
    g
}

/// The shift closed offline, its Z waits for the drain.
async fn closing_offline() -> Gateway {
    let g = trading_offline().await;
    issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    g
}

/// One pass of the supervisor's held-probe loop, from a fresh loop state.
async fn held_pass(g: &Gateway) {
    let mut held_loop = HeldProbeLoopForTesting::default();
    held_loop.tick(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// One round of the supervisor's loops, a drain that is due among them.
async fn round(g: &Gateway) {
    let fns = [FN.to_string()];
    let due = Duration::from_secs(3600);
    held_pass(g).await;
    g.app.advance_drain_backoff_for_testing(FN, due).await;
    probe_tick_for_testing(&g.app, &g.registry, &fns).await;
    g.app.advance_drain_backoff_for_testing(FN, due).await;
    drain_tick_for_testing(&g.app, &g.registry, &fns).await;
    convergence_tick_for_testing(&g.app, &g.registry, &fns).await;
    assert_clean(g.app.db()).await;
}

/// The link is back for good and nobody does anything: the register is `ONLINE`, its session
/// closed, every document issued is accepted, in order, each once.
async fn all_is_delivered(g: &Gateway) {
    let pool = g.app.db();
    g.tax.last_chk_down(false);
    let_the_window_pass(pool).await;
    for _ in 0..4 {
        round(g).await;
    }
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert!(session_states(pool).await.iter().all(|s| s == CLOSED));
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT doc_type, state, server_fiscal_no FROM fiscal_documents \
         WHERE fiscal_number = ? AND state <> 'ABORTED' ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    for (doc_type, state, _) in &rows {
        assert_eq!(state, "ACK", "{doc_type}: {rows:?}");
    }
    let numbers: Vec<String> = rows.into_iter().map(|r| r.2.unwrap()).collect();
    assert_eq!(numbers, g.tax.accepted(), "in order");
    g.tax.assert_nothing_registered_twice();
}

// ─── offline ─────────────────────────────────────────────────────────────────

/// T1. Offline, a Z whose signing fails: the register stands exactly where it stood. With the key
/// healthy again the Z is issued with the SAME number, and when the link returns everything is
/// delivered and the shift is closed.
#[tokio::test]
async fn an_offline_z_that_was_not_signed_leaves_the_shift_open_and_the_next_z_takes_its_number() {
    let mut g = trading_offline().await;
    let pool = g.app.db().clone();
    let shift = current(&pool).await;
    let before = place(&pool).await;
    assert_eq!(before.shift.0, OPENED, "fixture");
    fails_at_the_key(&mut g, Z, "z-failed").await;
    assert_eq!(place(&pool).await, before);
    the_close_was_taken_back(&pool, "z-failed", CLPD, OPENED, before.next_z).await;
    assert_clean(&pool).await;

    issue(&g, CASHIER_A, SELL, "off-3", CASH_SALE).await;
    issue(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    assert_eq!(z_number(&pool, "z").await, Some(before.next_z));
    assert_clean(&pool).await;
    all_is_delivered(&g).await;
    assert_eq!(row_state(&pool, shift).await, CLOSED);
}

/// T2. The shift was opened offline and its opening is not delivered yet: back to
/// `OPENED_LOCAL_PENDING_DRAIN`, twice in a row, and the Z after it is issued and delivered.
#[tokio::test]
async fn a_shift_opened_offline_goes_back_to_waiting_for_its_opening() {
    let mut g = opened_offline().await;
    let pool = g.app.db().clone();
    let shift = current(&pool).await;
    let before = place(&pool).await;
    assert_eq!(before.shift.0, OLPD, "fixture");
    fails_at_the_key(&mut g, Z, "z-failed").await;
    assert_eq!(place(&pool).await, before);
    the_close_was_taken_back(&pool, "z-failed", CLPD, OLPD, before.next_z).await;
    fails_at_the_key(&mut g, Z, "z-failed-again").await;
    assert_eq!(place(&pool).await, before);
    undone(&pool, 2).await;
    assert_clean(&pool).await;

    issue(&g, CASHIER_A, Z, "z", NO_GOODS).await;
    assert_eq!(z_number(&pool, "z").await, Some(before.next_z));
    all_is_delivered(&g).await;
    assert_eq!(row_state(&pool, shift).await, CLOSED);
}

/// The same shift once its opening IS delivered (the session closed), in a second outage: it was
/// `OPENED`, and is again.
#[tokio::test]
async fn a_shift_opened_offline_and_delivered_goes_back_to_opened() {
    let mut g = opened_offline().await;
    let pool = g.app.db().clone();
    all_is_delivered(&g).await;
    prro::admin::go_offline(&pool, FN, "the link is lost again")
        .await
        .expect("GO_OFFLINE");
    issue(&g, CASHIER_A, SELL, "off-2", CASH_SALE).await;
    let before = place(&pool).await;
    assert_eq!(before.shift.0, OPENED, "fixture");
    fails_at_the_key(&mut g, Z, "z-failed").await;
    assert_eq!(place(&pool).await, before);
    the_close_was_taken_back(&pool, "z-failed", CLPD, OPENED, before.next_z).await;
    assert_clean(&pool).await;
    all_is_delivered(&g).await;
}

/// T2. Offline, an opening whose signing fails: no active shift, as before it; the never-opened row
/// is `ERROR`. The next request opens the shift, and everything is delivered.
#[tokio::test]
async fn an_offline_opening_that_was_not_signed_leaves_no_shift_and_the_next_one_opens() {
    let mut g = offline_between_shifts().await;
    let pool = g.app.db().clone();
    let before = place(&pool).await;
    assert_eq!(before.shift.0, CLOSED, "fixture");
    fails_at_the_key(&mut g, OPEN, "open-failed").await;
    let after = place(&pool).await;
    assert_eq!(after.mode, before.mode);
    assert_eq!(after.shift, (CLOSED.to_string(), None), "no active shift");
    assert_eq!(after.next_z, before.next_z);
    assert_eq!(after.sessions, vec!["OPEN"]);
    assert_eq!(after.rows[..1], before.rows[..]);
    assert_eq!(after.rows[1].1, "ERROR");
    assert_eq!(after.rows.len(), 2);
    let row = undone(&pool, 1).await;
    assert_eq!(row["shift_id"], after.rows[1].0.as_str());
    assert_eq!(row["observed_shift_state_pre"], OLPD);
    assert_eq!(row["node_shift_state_post"], CLOSED);
    assert_eq!(row["z_report_number"], Value::Null);
    nothing_escalated(&pool).await;
    assert_clean(&pool).await;

    issue(&g, CASHIER_A, OPEN, "open-2", NO_GOODS).await;
    issue(&g, CASHIER_A, SELL, "off-1", CASH_SALE).await;
    all_is_delivered(&g).await;
    assert_eq!(projection(&pool).await.0, OPENED);
}

/// T2. The opening of the next shift beside one closing offline, its signing fails, twice: the
/// closing shift is the register's current one again, its row and its Z as they were; the next
/// request opens the shift beside it, and both are delivered.
#[tokio::test]
async fn an_opening_beside_a_closing_shift_that_was_not_signed_gives_the_closing_one_back() {
    let mut g = closing_offline().await;
    let pool = g.app.db().clone();
    let closing = current(&pool).await;
    let before = place(&pool).await;
    assert_eq!(before.shift, (CLPD.to_string(), Some(closing)), "fixture");
    for (nth, idem) in ["open-failed", "open-failed-again"].iter().enumerate() {
        fails_at_the_key(&mut g, OPEN, idem).await;
        let after = place(&pool).await;
        assert_eq!(after.mode, before.mode);
        assert_eq!(after.shift, before.shift, "{idem}");
        assert_eq!(after.next_z, before.next_z);
        assert_eq!(after.sessions, before.sessions);
        assert_eq!(after.rows[0], before.rows[0], "{idem}");
        assert!(after.rows[1..].iter().all(|(_, state)| state == "ERROR"));
        assert_eq!(after.rows.len(), nth + 2);
        assert_eq!(doc_state(&pool, "z-1").await, "OFFLINE_LOCAL_ACK");
        let row = undone(&pool, nth + 1).await;
        assert_eq!(row["observed_shift_state_pre"], OLPD);
        assert_eq!(row["node_shift_state_post"], CLPD);
        nothing_escalated(&pool).await;
        assert_clean(&pool).await;
    }

    issue(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    issue(&g, CASHIER_B, SELL, "sell-2", CASH_SALE).await;
    assert_eq!(row_state(&pool, closing).await, CLPD);
    assert_clean(&pool).await;
    all_is_delivered(&g).await;
    assert_eq!(row_state(&pool, closing).await, CLOSED);
    assert_eq!(projection(&pool).await.0, OPENED);
}

// ─── online ──────────────────────────────────────────────────────────────────

/// T3, and T2's `SHIFT_CLOSE`. Online, a closing document whose signing fails: the shift is open,
/// sells, and the next closing document takes the same number.
#[tokio::test]
async fn an_online_close_that_was_not_signed_leaves_the_shift_open_and_the_next_takes_its_number() {
    for command in [Z, CLOSE] {
        let mut g = trading().await;
        let pool = g.app.db().clone();
        let shift = current(&pool).await;
        let before = place(&pool).await;
        fails_at_the_key(&mut g, command, "failed").await;
        assert_eq!(place(&pool).await, before, "{command}");
        the_close_was_taken_back(&pool, "failed", "CLOSING", OPENED, before.next_z).await;
        assert_clean(&pool).await;

        issue_online(&g, CASHIER_A, SELL, "sell-2", CASH_SALE).await;
        issue_online(&g, CASHIER_A, command, "close", NO_GOODS).await;
        assert_eq!(
            z_number(&pool, "close").await,
            Some(before.next_z),
            "{command}"
        );
        assert_eq!(row_state(&pool, shift).await, CLOSED, "{command}");
        assert_clean(&pool).await;
    }
}

/// T3. Online, an opening whose signing fails: no active shift; the next request opens it.
#[tokio::test]
async fn an_online_opening_that_was_not_signed_leaves_no_shift_and_the_next_one_opens() {
    let mut g = trading().await;
    issue_online(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    let pool = g.app.db().clone();
    let before = place(&pool).await;
    fails_at_the_key(&mut g, OPEN, "open-failed").await;
    let after = place(&pool).await;
    assert_eq!(after.shift, (CLOSED.to_string(), None), "no active shift");
    assert_eq!((after.mode, after.next_z), (before.mode, before.next_z));
    assert_eq!(after.rows[1].1, "ERROR");
    let row = undone(&pool, 1).await;
    assert_eq!(row["observed_shift_state_pre"], "OPENING");
    assert_eq!(row["node_shift_state_post"], CLOSED);
    assert_clean(&pool).await;

    issue_online(&g, CASHIER_A, OPEN, "open-2", NO_GOODS).await;
    issue_online(&g, CASHIER_A, SELL, "sell-2", CASH_SALE).await;
    assert_clean(&pool).await;
}

/// D6. What the cash program is told after the undo: the same key again — refused for good, `422`,
/// nothing minted, nothing moved; a new key — the document is issued.
#[tokio::test]
async fn a_repeat_with_the_same_key_is_refused_for_good_and_a_new_key_is_issued() {
    for offline in [false, true] {
        let mut g = if offline {
            trading_offline().await
        } else {
            trading().await
        };
        let pool = g.app.db().clone();
        let before = place(&pool).await;
        fails_at_the_key(&mut g, Z, "z").await;
        let again = drive(&g, CASHIER_A, Z, "z", NO_GOODS).await;
        assert_eq!(
            (again.status, again.code.as_str()),
            (422, "INBOX_REJECTED"),
            "{again:?}"
        );
        assert_eq!(place(&pool).await, before);
        undone(&pool, 1).await;
        let new_key = drive(&g, CASHIER_A, Z, "z-new-key", NO_GOODS).await;
        assert_eq!(new_key.status, 200, "{new_key:?}");
        assert_eq!(z_number(&pool, "z-new-key").await, Some(before.next_z));
        assert_clean(&pool).await;
    }
}

// ─── over a hold ─────────────────────────────────────────────────────────────

/// An online sale's answer is lost (`taken`: the tax service has it) and the link with it; the
/// register sells offline over the sale.
async fn selling_over_an_online_hold(taken: bool) -> Gateway {
    let g = trading().await;
    let codes: Vec<String> = (0..20).map(|i| format!("NEVER-{i}")).collect();
    prro::admin::seed_dps_offline_codes(g.app.db(), FN, &codes)
        .await
        .expect("seed codes");
    if taken {
        g.tax.lose_answer_in(0);
    } else {
        g.tax.drop_send_in(0);
    }
    let lost = drive(&g, CASHIER_A, SELL, "disputed", CASH_SALE).await;
    assert_eq!(lost.status, 202, "fixture: {lost:?}");
    sells_over(g).await
}

/// The drain of three offline sales loses the answer to the second one, and the link is gone again:
/// the register sells offline over that sale.
async fn selling_over_a_drains_hold(taken: bool) -> Gateway {
    let g = trading().await;
    go_offline(&g, 20).await;
    for idem in ["off-1", "disputed", "off-2"] {
        issue(&g, CASHIER_A, SELL, idem, CASH_SALE).await;
    }
    link_back(&g).await;
    if taken {
        g.tax.lose_answer_in(2); // the BEGIN, the first sale, the second
    } else {
        g.tax.drop_send_in(2);
    }
    stop(&g).await;
    sells_over(g).await
}

async fn sells_over(g: Gateway) -> Gateway {
    g.tax.last_chk_down(true);
    held_pass(&g).await;
    assert_eq!(node_mode(g.app.db()).await, "OFFLINE", "fixture");
    assert_eq!(doc_state(g.app.db(), "disputed").await, "SENDING");
    issue(&g, CASHIER_A, SELL, "over-1", CASH_SALE).await;
    assert_clean(g.app.db()).await;
    g
}

/// T4. A Z that was not signed while the register sells offline over a document without an answer:
/// it goes on selling over it, and when the link returns the document is settled and the session
/// delivered without a person. Over an online document the Z is asked again before the link is back,
/// and takes the same number.
#[tokio::test]
async fn over_a_hold_the_register_goes_on_selling_and_everything_is_settled_without_a_person() {
    for online in [true, false] {
        for taken in [true, false] {
            let case = format!("online {online}, taken {taken}");
            let mut g = if online {
                selling_over_an_online_hold(taken).await
            } else {
                selling_over_a_drains_hold(taken).await
            };
            let pool = g.app.db().clone();
            let shift = current(&pool).await;
            let before = place(&pool).await;
            fails_at_the_key(&mut g, Z, "z-failed").await;
            assert_eq!(place(&pool).await, before, "{case}");
            the_close_was_taken_back(&pool, "z-failed", CLPD, OPENED, before.next_z).await;
            assert_clean(&pool).await;

            held_pass(&g).await;
            assert_eq!(node_mode(&pool).await, "OFFLINE", "{case}");
            issue(&g, CASHIER_A, SELL, "over-2", CASH_SALE).await;
            if online {
                issue(&g, CASHIER_A, Z, "z", NO_GOODS).await;
                assert_eq!(z_number(&pool, "z").await, Some(before.next_z), "{case}");
            }
            all_is_delivered(&g).await;
            let ended = if online { CLOSED } else { OPENED };
            assert_eq!(row_state(&pool, shift).await, ended, "{case}");
            nothing_escalated(&pool).await;
        }
    }
}

/// The cash handed on to the next shift is judged by the opening that was issued, never by the one
/// taken back before it. The shift was closed over a sale without an answer, the drawer is carried;
/// the sale is then refused and ruled "not accepted". With the next shift opened before the ruling
/// the stored drawer has that sale's cash, and the oracle knows why, ONCE; opened after the
/// delivery, the drawer was stored without it, and there is nothing to accept.
#[tokio::test]
async fn the_drawer_handed_on_is_judged_by_the_opening_that_was_issued() {
    for opened_before in [true, false] {
        the_drawer_after_an_opening_taken_back(opened_before).await;
    }
}

async fn the_drawer_after_an_opening_taken_back(opened_before: bool) {
    let mut g = selling_over_an_online_hold(false).await;
    let pool = g.app.db().clone();
    prro::admin_w4_z0::set_cash_carry_by(&pool, FN, CashCarryMode::Carry, None)
        .await
        .expect("the cash mode");
    issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    fails_at_the_key(&mut g, OPEN, "open-failed").await;
    if opened_before {
        issue(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    }
    assert_clean(&pool).await;

    g.tax.last_chk_down(false);
    let_the_window_pass(&pool).await;
    g.tax.reject_send_in(0);
    held_pass(&g).await;
    assert_eq!(node_mode(&pool).await, "STOP_MODE", "fixture: refused");
    let_the_window_pass(&pool).await;
    let action = ActionRequest::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id: pending_reservation_hex(&pool).await,
        resolution: "not-accepted".into(),
        accepted_fiscal_number: None,
        mac_seed: None,
    }
    .parse()
    .expect("well formed");
    let ruled = runner(&g)
        .run_in_service(action, Entry::ControlChannel)
        .await;
    assert!(ruled.is_ok(), "{ruled:?}");
    assert_eq!(doc_state(&pool, "disputed").await, RMR, "fixture: ruled");
    assert_clean(&pool).await;
    for _ in 0..4 {
        round(&g).await;
    }
    assert_eq!(node_mode(&pool).await, "ONLINE");
    if !opened_before {
        issue_online(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    }
    issue_online(&g, CASHIER_B, SELL, "sell-2", CASH_SALE).await;
    assert_clean(&pool).await;
}

// ─── the automatic Z ─────────────────────────────────────────────────────────

/// T6. The automatic Z of a shift over its limit: the attempt whose signing failed is over, and the
/// next tick makes the next attempt, which is issued with the same number and closes the shift —
/// online and offline alike.
#[tokio::test]
async fn the_automatic_z_makes_its_next_attempt_after_one_that_was_not_signed() {
    for offline in [false, true] {
        the_automatic_zs_second_attempt(offline).await;
    }
}

async fn the_automatic_zs_second_attempt(offline: bool) {
    let (g, issued, closing) = if offline {
        (trading_offline().await, "OFFLINE_LOCAL_ACK", CLPD)
    } else {
        (trading().await, "ACK", CLOSED)
    };
    let pool = g.app.db();
    let before = place(pool).await;
    let over = chrono::Utc::now() + chrono::Duration::hours(24);
    let sign = fn_sign();

    let broken = broken_key::signing(CASHIER_A);
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &broken,
        fn_sign: &sign,
    };
    let first = g
        .app
        .auto_z_close_over_limit_for_fn(FN, &FixedClock::new(over), &view)
        .await
        .expect("a tick");
    assert!(matches!(first, AutoZOutcome::Escalated { .. }), "{first:?}");
    assert_eq!(place(pool).await, before);
    undone(pool, 1).await;
    assert_clean(pool).await;

    let healthy = signing_ctx_for(CASHIER_A);
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &healthy,
        fn_sign: &sign,
    };
    let second = g
        .app
        .auto_z_close_over_limit_for_fn(FN, &FixedClock::new(over), &view)
        .await
        .expect("a tick");
    assert_eq!(second, AutoZOutcome::Issued);
    let attempts: Vec<(String, String, Option<i64>)> = sqlx::query_as(
        "SELECT i.idempotency_key, fd.state, fd.z_report_number FROM ingress_inbox i \
         JOIN fiscal_documents fd ON fd.request_id = i.request_id \
         WHERE i.idempotency_key LIKE 'autoz-%' ORDER BY i.rowid",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(attempts.len(), 2, "{attempts:?}");
    let first_key = attempts[0].0.clone();
    assert_eq!(attempts[0], (first_key.clone(), "ABORTED".into(), None));
    assert_eq!(
        attempts[1],
        (format!("{first_key}#2"), issued.into(), Some(before.next_z))
    );
    assert_eq!(projection(pool).await.0, closing);
    assert_clean(pool).await;
    all_is_delivered(&g).await;
    assert_eq!(projection(pool).await.0, CLOSED);
}

// ─── the start: a ledger an older version left ───────────────────────────────

async fn run(pool: &SqlitePool, sql: &str) {
    let ran = sqlx::query(sql).execute(pool).await.unwrap();
    assert_eq!(ran.rows_affected(), 1, "{sql}");
}

/// CRAFTED. What a version before this one left over the aborted shift document of the newest undo:
/// its shift the register's current one and in `state`, a Z's number still on the aborted row and
/// the counter past it. The undo's row.
async fn left_by_an_older_version(pool: &SqlitePool, state: &str) -> Value {
    let today = audit_rows(pool, UNDONE).await.pop().expect("undone").1;
    let shift = today["shift_id"].as_str().unwrap();
    run(
        pool,
        &format!("UPDATE shifts SET state = '{state}' WHERE lower(hex(shift_id)) = '{shift}'"),
    )
    .await;
    run(
        pool,
        &format!(
            "UPDATE node_state SET shift_state = '{state}', current_shift_id = \
             (SELECT shift_id FROM shifts WHERE lower(hex(shift_id)) = '{shift}')"
        ),
    )
    .await;
    if let Some(z) = today["z_report_number"].as_i64() {
        run(
            pool,
            &format!(
                "UPDATE fiscal_documents SET z_report_number = {z} \
                 WHERE lower(hex(document_id)) = '{}'",
                today["document_id"].as_str().unwrap()
            ),
        )
        .await;
        run(
            pool,
            &format!("UPDATE node_state SET next_z_report_number = {}", z + 1),
        )
        .await;
    }
    today
}

/// CRAFTED. The row `event` of an escalation of `shift` (hex) from `state` over `document` (hex).
async fn escalation_row(pool: &SqlitePool, event: &str, shift: &str, state: &str, document: &str) {
    run(
        pool,
        &format!(
            "INSERT INTO audit_log(entity_type, entity_id, event_type, severity, \
                                   event_payload_json) \
             VALUES ('shift', '{shift}', '{event}', 'CRITICAL', \
                     json_object('document_id', '{document}', 'current_shift_state', '{state}'))"
        ),
    )
    .await;
}

/// CRAFTED. The shift of the newest undo in manual reconciliation, put there by `event` over the
/// aborted document.
async fn escalated_by_an_older_version(pool: &SqlitePool, event: &str) -> Value {
    let today = left_by_an_older_version(pool, RMR).await;
    let (shift, document) = (&today["shift_id"], &today["document_id"]);
    let state = today["observed_shift_state_pre"].as_str().unwrap();
    escalation_row(
        pool,
        event,
        shift.as_str().unwrap(),
        state,
        document.as_str().unwrap(),
    )
    .await;
    today
}

/// CRAFTED. The shift closing offline beside which the never-opened one was opened went to manual
/// reconciliation with it: its row, and the escalation `event` over `document` (hex).
async fn the_closing_shift_too(pool: &SqlitePool, closing: ShiftId, event: &str, document: &str) {
    let closing = hex(closing);
    run(
        pool,
        &format!("UPDATE shifts SET state = '{RMR}' WHERE lower(hex(shift_id)) = '{closing}'"),
    )
    .await;
    escalation_row(pool, event, &closing, CLPD, document).await;
}

const INLINE: &str = "INLINE_OFFLINE_LIFECYCLE_ABORT_ESCALATE_MANUAL";
const BOOT: &str = "BOOT_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL";
const DRAIN: &str = "OFFLINE_DRAIN_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL";

/// Where an older version left the shift of an aborted document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Left {
    /// An online Z: `CLOSING`.
    Closing,
    /// An online opening: `OPENING`.
    Opening,
    /// An offline Z of a shift opened online: manual reconciliation.
    OfflineZ,
    /// An offline Z of a shift opened offline: the same.
    OfflineZOfOfflineOpened,
    /// An offline opening: the same.
    OfflineOpening,
    /// An offline opening beside a closing shift: both shifts there.
    OfflineOpeningBeside,
}

const LEFT: [Left; 6] = [
    Left::Closing,
    Left::Opening,
    Left::OfflineZ,
    Left::OfflineZOfOfflineOpened,
    Left::OfflineOpening,
    Left::OfflineOpeningBeside,
];

impl Left {
    /// The register before the document.
    async fn register(self) -> Gateway {
        match self {
            Left::Closing => trading().await,
            Left::Opening => {
                let g = trading().await;
                issue_online(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
                g
            }
            Left::OfflineZ => trading_offline().await,
            Left::OfflineZOfOfflineOpened => opened_offline().await,
            Left::OfflineOpening => offline_between_shifts().await,
            Left::OfflineOpeningBeside => closing_offline().await,
        }
    }

    fn command(self) -> &'static str {
        match self {
            Left::Closing | Left::OfflineZ | Left::OfflineZOfOfflineOpened => Z,
            _ => OPEN,
        }
    }
}

/// The start healed the ledger `left` of the undo `row`: the register stands where `this_version`
/// does, and goes on from there.
async fn healed_by_the_start(g: &Gateway, left: Left, this_version: &Place, row: &Value) {
    let pool = g.app.db();
    assert_eq!(&place(pool).await, this_version, "{left:?}");
    let healed = undone(pool, 2).await;
    assert_eq!(healed["undone_at"], "boot", "{left:?}");
    for same in [
        "document_id",
        "node_shift_state_post",
        "z_report_number",
        "z_number_given_back",
    ] {
        assert_eq!(healed[same], row[same], "{left:?}: {same}");
    }
    assert_eq!(z_number(pool, "failed").await, None);
    assert_clean(pool).await;

    let again = drive(g, CASHIER_A, left.command(), "again", NO_GOODS).await;
    assert_eq!(again.status, 200, "{left:?}: {again:?}");
    all_is_delivered(g).await;
}

/// T5. A start heals every resting state an older version left: the register stands where this
/// version would have left it at once, and goes on from there.
#[tokio::test]
async fn a_start_heals_every_shift_an_older_version_left_over_an_aborted_document() {
    for left in LEFT {
        let mut g = left.register().await;
        let command = left.command();
        let pool = g.app.db().clone();
        let before = projection(&pool).await.1;
        fails_at_the_key(&mut g, command, "failed").await;
        let this_version = place(&pool).await;
        let row = match left {
            Left::Closing => left_by_an_older_version(&pool, "CLOSING").await,
            Left::Opening => left_by_an_older_version(&pool, "OPENING").await,
            Left::OfflineZ => escalated_by_an_older_version(&pool, INLINE).await,
            Left::OfflineZOfOfflineOpened => escalated_by_an_older_version(&pool, BOOT).await,
            Left::OfflineOpening => escalated_by_an_older_version(&pool, DRAIN).await,
            Left::OfflineOpeningBeside => {
                let row = escalated_by_an_older_version(&pool, INLINE).await;
                let document = row["document_id"].as_str().unwrap();
                the_closing_shift_too(&pool, before.unwrap(), INLINE, document).await;
                row
            }
        };
        assert_ne!(place(&pool).await, this_version, "fixture {left:?}");

        let g = g.restart().await;
        healed_by_the_start(&g, left, &this_version, &row).await;
    }
}

/// An older version's process died between the abort of an offline shift document and its
/// escalation: the shift waits for the delivery of a document that was never issued. ONE start
/// heals it and calls nobody.
#[tokio::test]
async fn one_start_heals_a_shift_waiting_for_the_delivery_of_an_aborted_document() {
    for left in [
        Left::OfflineZ,
        Left::OfflineZOfOfflineOpened,
        Left::OfflineOpening,
        Left::OfflineOpeningBeside,
    ] {
        let mut g = left.register().await;
        let pool = g.app.db().clone();
        fails_at_the_key(&mut g, left.command(), "failed").await;
        let this_version = place(&pool).await;
        let waits = undone(&pool, 1).await["observed_shift_state_pre"].clone();
        let row = left_by_an_older_version(&pool, waits.as_str().unwrap()).await;
        assert_ne!(place(&pool).await, this_version, "fixture {left:?}");

        let g = g.restart().await;
        nothing_escalated(g.app.db()).await;
        healed_by_the_start(&g, left, &this_version, &row).await;
        nothing_escalated(g.app.db()).await;
    }
}

/// What is left for the start's sweep: a close never issued over an opening that is dead too. The
/// shift was never open, so there is nothing to go back to: a person's, as before. CRAFTED — no way
/// to such a ledger is known.
#[tokio::test]
async fn a_start_still_calls_a_person_where_the_opening_is_dead_too() {
    let mut g = opened_offline().await;
    let pool = g.app.db().clone();
    fails_at_the_key(&mut g, Z, "failed").await;
    let row = left_by_an_older_version(&pool, CLPD).await;
    run(
        &pool,
        "UPDATE fiscal_documents SET state = 'CANCELLED' \
         WHERE doc_type = 'SHIFT_OPEN' AND state = 'OFFLINE_LOCAL_ACK'",
    )
    .await;

    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(projection(pool).await.0, RMR);
    undone(pool, 1).await;
    let called = audit_rows(pool, BOOT).await;
    assert_eq!(called.len(), 1, "{called:?}");
    assert_eq!(called[0].1["document_id"], row["document_id"]);
}

/// T5. The same over a document without an answer: out of manual reconciliation the register sells
/// over that hold again, so the start gives it its stop, as it does every such register, and sends
/// nothing; the next pass that cannot ask sells offline, and when the link is back everything is
/// settled.
#[tokio::test]
async fn a_start_heals_the_shift_over_a_hold_and_leaves_the_held_document_alone() {
    for online in [true, false] {
        let mut g = if online {
            selling_over_an_online_hold(false).await
        } else {
            selling_over_a_drains_hold(false).await
        };
        let pool = g.app.db().clone();
        fails_at_the_key(&mut g, Z, "failed").await;
        let this_version = place(&pool).await;
        escalated_by_an_older_version(&pool, INLINE).await;
        let sends = g.tax.sends();

        let g = g.restart().await;
        let pool = g.app.db();
        assert_eq!(g.tax.sends(), sends, "a start sends nothing");
        let healed = place(pool).await;
        assert_eq!(healed.shift, this_version.shift);
        assert_eq!(healed.next_z, this_version.next_z);
        assert_eq!(healed.sessions, this_version.sessions);
        assert_eq!(healed.mode, "STOP_MODE");
        assert_eq!(doc_state(pool, "disputed").await, "SENDING");
        assert_eq!(undone(pool, 2).await["undone_at"], "boot");
        assert_clean(pool).await;

        held_pass(&g).await;
        assert_eq!(node_mode(pool).await, "OFFLINE", "online {online}");
        issue(&g, CASHIER_A, SELL, "over-2", CASH_SALE).await;
        all_is_delivered(&g).await;
    }
}

/// T5. Any other cause is a person's: a later escalation of the same shift, an escalation over
/// another document, a shift beside it stopped for something else. The start changes nothing.
#[tokio::test]
async fn a_start_leaves_a_shift_another_cause_stopped() {
    const ANOTHER: &str = "OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL";
    for cause in ["a later one", "another document", "the shift beside"] {
        let beside = cause == "the shift beside";
        let mut g = if beside {
            closing_offline().await
        } else {
            trading_offline().await
        };
        let pool = g.app.db().clone();
        let before = projection(&pool).await.1;
        fails_at_the_key(&mut g, if beside { OPEN } else { Z }, "failed").await;
        let row = escalated_by_an_older_version(&pool, INLINE).await;
        let shift = row["shift_id"].as_str().unwrap();
        let document = row["document_id"].as_str().unwrap();
        match cause {
            "a later one" => escalation_row(&pool, ANOTHER, shift, CLPD, document).await,
            "another document" => {
                escalation_row(&pool, INLINE, shift, CLPD, &"00".repeat(16)).await;
            }
            _ => the_closing_shift_too(&pool, before.unwrap(), ANOTHER, document).await,
        }
        let left = place(&pool).await;

        let g = g.restart().await;
        assert_eq!(place(g.app.db()).await, left, "{cause}");
        undone(g.app.db(), 1).await;
    }
}

/// CRAFTED. The process died with the shift document of the newest undo `SIGNED` and not issued:
/// the document so, its shift in the state `stage_acquire` had moved it to.
async fn died_before_it_was_issued(pool: &SqlitePool) {
    let today = audit_rows(pool, UNDONE).await.pop().expect("undone").1;
    left_by_an_older_version(pool, today["observed_shift_state_pre"].as_str().unwrap()).await;
    run(
        pool,
        &format!(
            "UPDATE fiscal_documents SET state = 'SIGNED', offline_fiscal_no = NULL, \
                    offline_dps_code = NULL WHERE lower(hex(document_id)) = '{}'",
            today["document_id"].as_str().unwrap()
        ),
    )
    .await;
}

/// A start that meets a signed offline Z without its offline code gives it up (it can never be
/// delivered), and the shift is open again in the same transaction.
#[tokio::test]
async fn a_start_that_gives_up_a_signed_offline_z_without_its_code_opens_the_shift_again() {
    let mut g = trading_offline().await;
    let pool = g.app.db().clone();
    fails_at_the_key(&mut g, Z, "failed").await;
    let this_version = place(&pool).await;
    died_before_it_was_issued(&pool).await;

    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(doc_state(pool, "failed").await, "ABORTED");
    assert_eq!(undone(pool, 2).await["undone_at"], "offline_ack");
    assert_eq!(place(pool).await, this_version);
    assert_clean(pool).await;
    issue(&g, CASHIER_A, Z, "again", NO_GOODS).await;
    all_is_delivered(&g).await;
}

/// A start gives up a signed Z whose move of the shift cannot be undone: the shift stays where it
/// is, but the number of the Z never issued is not lost — the counter is back in the abort's own
/// transaction, and the shift's next Z carries it. CRAFTED, no real way to it is known: the shift's
/// opening is dead under its Z, and is made alive again by hand for the next start to heal the shift.
#[tokio::test]
async fn a_z_given_up_gives_its_number_back_even_where_the_shift_stays() {
    const OPENING: &str = "UPDATE fiscal_documents SET state = ";
    let mut g = opened_offline().await;
    let pool = g.app.db().clone();
    fails_at_the_key(&mut g, Z, "failed").await;
    let this_version = place(&pool).await;
    died_before_it_was_issued(&pool).await;
    assert_eq!(place(&pool).await.next_z, this_version.next_z + 1);
    run(
        &pool,
        &format!(
            "{OPENING}'CANCELLED' WHERE doc_type = 'SHIFT_OPEN' AND state = 'OFFLINE_LOCAL_ACK'"
        ),
    )
    .await;

    let g = g.restart().await;
    let pool = g.app.db().clone();
    assert_eq!(doc_state(&pool, "failed").await, "ABORTED");
    assert_eq!(projection(&pool).await.0, CLPD, "the shift stays");
    undone(&pool, 1).await;
    assert_eq!(place(&pool).await.next_z, this_version.next_z);
    assert_eq!(z_number(&pool, "failed").await, None, "off the aborted row");

    run(
        &pool,
        &format!(
            "{OPENING}'OFFLINE_LOCAL_ACK' WHERE doc_type = 'SHIFT_OPEN' AND state = 'CANCELLED'"
        ),
    )
    .await;
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(place(pool).await, this_version);
    issue(&g, CASHIER_A, Z, "again", NO_GOODS).await;
    assert_eq!(z_number(pool, "again").await, Some(this_version.next_z));
    all_is_delivered(&g).await;
}

/// A start whose own pass stops the register over an earlier document gives up the signed Z behind
/// it, and the shift is not left `CLOSING`.
#[tokio::test]
async fn a_start_that_stops_over_an_earlier_document_gives_up_the_signed_z_and_its_move() {
    let mut g = trading().await;
    let pool = g.app.db().clone();
    fails_at_the_key(&mut g, Z, "failed").await;
    died_before_it_was_issued(&pool).await;
    run(
        &pool,
        "UPDATE fiscal_documents SET state = 'ERROR_RETRYABLE' WHERE doc_type = 'SELL'",
    )
    .await;
    sqlx::query(
        "UPDATE transport_trace SET retry_class = 'TransientRetry' WHERE document_id = \
         (SELECT document_id FROM fiscal_documents WHERE doc_type = 'SELL')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let g = g.restart().await;
    let pool = g.app.db();
    let given_up = audit_rows(pool, "BOOT_DOC_ABORTED").await;
    assert_eq!(given_up.len(), 1, "{given_up:?}");
    assert_eq!(given_up[0].1["reason"], "NodeStopMode", "{given_up:?}");
    assert_eq!(doc_state(pool, "failed").await, "ABORTED");
    assert_eq!(undone(pool, 2).await["undone_at"], "boot_dispatch");
    assert_eq!(projection(pool).await.0, OPENED);
}
