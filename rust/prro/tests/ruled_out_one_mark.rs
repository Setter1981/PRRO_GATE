//! One mark for "a person ruled this document out" (`fiscal_documents::is_ruled_out`:
//! `REQUIRES_MANUAL_RECONCILIATION` with `chain_superseded_at`), written by every "not accepted"
//! ruling — online as offline — and read by everything that asks whether a document still waits for
//! a person.
//!
//! Driven through the real ingress core, write path, drain, boot and the admin page's actions over
//! the stub tax service of the drain-stop tests; made-up names. Every reader is asked twice: with
//! the ruling's mark, and with the mark cleared — what a ledger has whose online document was ruled
//! "not accepted" before the mark existed: such a document is UNDECIDED and keeps the old answer.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use drain_stop_common::*;
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::excise_stamp_marks::{self, HeldBy};
use prro::db::repositories::{
    chain_seed_transitions, fiscal_documents, node_state, register_views,
};
use prro::db::tx::with_immediate;
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::services::reconciliation::{boot_phase, ReconcileGuard};
use prro::services::register_health;
use sqlx::SqlitePool;

const RULED: &str = "не прийнято — рішення ухвалено";
const WAITS: &str = "не прийнято — потрібна людина";
const NEEDS_A_PERSON: &str = "DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION";

// ─── drivers ─────────────────────────────────────────────────────────────────

async fn clean(pool: &SqlitePool) {
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// One action of the admin page through the service's runner.
async fn press(g: &Gateway, action: ActionRequest) -> ActionReport {
    let command = action.command();
    let result = runner(g)
        .run_in_service(action.parse().unwrap(), Entry::AdminPage)
        .await;
    let report = operator_actions::report(command, &result);
    eprintln!("TRACE {command}: {report:?}");
    report
}

/// The person's ruling on the resting hold, pressed on the admin page; the oracle is clean after it.
async fn rule(g: &Gateway, resolution: &str) {
    resolve(g, resolution).await;
    clean(g.app.db()).await;
}

/// The ruling alone.
async fn resolve(g: &Gateway, resolution: &str) {
    let_the_window_pass(g.app.db()).await;
    let report = press(
        g,
        ActionRequest::ResolveOperatorPending {
            fiscal_number: FN.into(),
            reservation_id: pending_reservation_hex(g.app.db()).await,
            resolution: resolution.into(),
            accepted_fiscal_number: None,
            mac_seed: None,
        },
    )
    .await;
    assert_eq!(report.exit_code, 0, "{report:?}");
}

/// Issue `command` online; its send is lost on the way: the document held, the register stopped.
async fn lose_online(g: &Gateway, command: &str, idem: &str, payload: &str) {
    let pool = g.app.db();
    g.tax.drop_send_in(0);
    let answer = drive(g, CASHIER_A, command, idem, payload).await;
    assert_eq!(answer.status, 202, "held: {answer:?}");
    assert_eq!(doc_state(pool, idem).await, "SENDING", "held");
    assert_eq!(node_mode(pool).await, "STOP_MODE", "held");
}

/// …and the person says, truthfully, that the tax service does not have it: the register is back
/// ONLINE, the document ruled out.
async fn lose_and_rule_out_online(g: &Gateway, command: &str, idem: &str, payload: &str) {
    lose_online(g, command, idem, payload).await;
    rule(g, "not-accepted").await;
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_ruled_out(pool, idem).await;
}

/// `(state, the mark is set)` of the document of request `idem`.
async fn standing(pool: &SqlitePool, idem: &str) -> (String, bool) {
    sqlx::query_as(
        "SELECT fd.state, fd.chain_superseded_at IS NOT NULL FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn assert_ruled_out(pool: &SqlitePool, idem: &str) {
    let (state, marked) = standing(pool, idem).await;
    assert_eq!((state.as_str(), marked), (RMR, true), "{idem}");
    assert!(fiscal_documents::is_ruled_out(&state, marked));
    assert!(!fiscal_documents::is_undecided(&state, marked));
}

/// The register's ledger as an earlier version left it: a document ruled "not accepted" carries no
/// mark. (The oracle's chain walk is not asked after this for an OFFLINE document.)
async fn without_the_mark(pool: &SqlitePool) {
    let cleared = sqlx::query(
        "UPDATE fiscal_documents SET chain_superseded_at = NULL \
         WHERE fiscal_number = ? AND state = 'REQUIRES_MANUAL_RECONCILIATION'",
    )
    .bind(FN)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert!(cleared > 0, "fixture: a ruled-out document");
}

/// The cached role of cashier A: senior.
async fn a_is_senior(g: &Gateway) {
    use prro::db::repositories::cashier_roles::{replace_for_register, CashierRole};
    replace_for_register(
        g.app.db(),
        FN,
        &[CashierRole {
            fiscal_number: FN.into(),
            cashier_id: CASHIER_A.into(),
            senior: true,
            dps_status: Some(1),
            matched_by: "SKI".into(),
            refreshed_at: "2026-12-09T20:00:00Z".into(),
        }],
    )
    .await
    .unwrap();
}

async fn z_number(pool: &SqlitePool, idem: &str) -> i64 {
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

async fn id_hex(pool: &SqlitePool, idem: &str) -> String {
    sqlx::query_scalar(
        "SELECT lower(hex(fd.document_id)) FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The register's counter: the number the next Z takes.
async fn next_z(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT next_z_report_number FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A day behind the register: a shift opened, one sale, its Z (number 1), all accepted.
async fn a_day(g: &Gateway) {
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "day-open", NO_GOODS).await;
    issue_online(g, CASHIER_A, "SELL", "day-sell", CASH_SALE).await;
    issue_online(g, CASHIER_A, "Z_REPORT", "day-z", NO_GOODS).await;
}

/// The link lost in the shift, one offline sale and the shift's offline Z; the link back, and the
/// drain's first send — the session's BEGIN — `refused` by the tax service, or lost; ruled "not
/// accepted": the sale and the Z behind it are cancelled.
async fn the_rest_of_the_shift_offline_and_ruled_out(g: &Gateway, refused: bool) {
    let pool = g.app.db();
    the_rest_of_the_shift_offline(g, refused).await;
    rule(g, "not-accepted-offline").await;
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(doc_state(pool, "offline-sell").await, "CANCELLED");
    assert_eq!(doc_state(pool, "offline-z").await, "CANCELLED");
}

/// …up to the ruling: the drain stopped on the BEGIN.
async fn the_rest_of_the_shift_offline(g: &Gateway, refused: bool) {
    go_offline(g, 10).await;
    issue(g, CASHIER_A, "SELL", "offline-sell", CASH_SALE).await;
    issue(g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
    link_back(g).await;
    if refused {
        g.tax.reject_send_with(0, -5);
    } else {
        g.tax.drop_send_in(0);
    }
    stop(g).await;
}

/// The senior cashier's Z closed the shift: the register ONLINE, the dead session aborted, the next
/// shift opens and nothing was registered twice.
async fn the_senior_z_closes_the_shift(g: &Gateway) {
    the_senior_z_closes_the_shift_over(g, "ABORTED").await;
}

/// …the dead session left `session`: `CLOSED` when the drain finished it before the Z.
async fn the_senior_z_closes_the_shift_over(g: &Gateway, session: &str) {
    let pool = g.app.db();
    a_is_senior(g).await;
    issue_online(g, CASHIER_A, "Z_REPORT", "senior-z", NO_GOODS).await;
    assert_eq!(projection(pool).await.0, "CLOSED");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec![session]);
    clean(pool).await;
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "next-open", NO_GOODS).await;
    issue_online(g, CASHIER_A, "SELL", "next-sell", CASH_SALE).await;
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

/// The senior cashier's Z is refused with `code` and nothing changes.
async fn the_senior_z_is_refused(g: &Gateway, code: &str) {
    a_is_senior(g).await;
    let before = ledger(g.app.db()).await;
    let z = drive(g, CASHIER_A, "Z_REPORT", "senior-z", NO_GOODS).await;
    assert!(format!("{z:?}").contains(code), "{z:?}");
    assert_eq!(ledger(g.app.db()).await, before, "nothing changed");
}

// ─── bd PRRO_GATE-p08e: the register that no action returned ────────────────

/// The shift of p08e: an online sale of it held and truthfully ruled "not accepted", then the link
/// lost, the day finished offline, and the session's BEGIN — refused or lost — ruled "not accepted":
/// the shift rests in manual reconciliation.
async fn p08e(refused: bool) -> Gateway {
    let g = gateway(Seam::Closed).await;
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    lose_and_rule_out_online(&g, "SELL", "online-sell", CASH_SALE).await;
    the_rest_of_the_shift_offline_and_ruled_out(&g, refused).await;
    assert_eq!(projection(g.app.db()).await.0, RMR);
    g
}

/// The same shift with its own ONLINE Z held and ruled out instead of a sale (the shift open again
/// after it). The BEGIN is refused, so the drain itself sends the shift to manual reconciliation.
async fn with_a_dead_online_z() -> Gateway {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    lose_and_rule_out_online(&g, "Z_REPORT", "online-z", NO_GOODS).await;
    assert_eq!(
        projection(pool).await.0,
        "OPENED",
        "the shift is open again"
    );
    the_rest_of_the_shift_offline_and_ruled_out(&g, true).await;
    assert_eq!(projection(pool).await.0, RMR);
    g
}

/// p08e, end to end: every ruling through the page's action, and the senior cashier's Z — refused
/// `SHIFT_RELEASE_DOCUMENT_NOT_RULED_OUT` for ever before — closes the shift. The release names the
/// online receipt with the offline one: neither is at the tax service.
#[tokio::test]
async fn p08e_a_shift_with_an_online_document_ruled_out_is_released_by_the_senior_z() {
    for refused in [false, true] {
        let g = p08e(refused).await;
        let pool = g.app.db();
        the_senior_z_closes_the_shift(&g).await;
        let released = audit_rows(pool, "SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION").await;
        assert_eq!(released.len(), 1, "{released:?}");
        let named: Vec<(String, String)> = released[0].1["ruled_out_receipts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["doc_type"].as_str().unwrap().to_string(),
                    r["state"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let row = |doc_type: &str, state: &str| (doc_type.to_string(), state.to_string());
        assert!(named.contains(&row("SELL", RMR)), "{named:?}");
        assert!(named.contains(&row("SELL", "CANCELLED")), "{named:?}");
    }
}

/// Reader 1 over an unmarked document: undecided, and the release refuses it by name as before.
#[tokio::test]
async fn an_undecided_document_of_the_shift_still_refuses_the_release() {
    let g = p08e(false).await;
    without_the_mark(g.app.db()).await;
    the_senior_z_is_refused(&g, "SHIFT_RELEASE_DOCUMENT_NOT_RULED_OUT").await;
}

/// Reader 2: the shift's own ONLINE Z was held and ruled out (the shift open again), and the day
/// ended as in p08e: the ruled-out Z is not "the shift's closing document", and the number both dead
/// Zs carried is the senior cashier's Z's — no gap.
#[tokio::test]
async fn a_ruled_out_online_z_is_not_the_shifts_closing_document() {
    let g = with_a_dead_online_z().await;
    let pool = g.app.db();
    the_senior_z_closes_the_shift(&g).await;
    for z in ["online-z", "offline-z", "senior-z"] {
        assert_eq!(z_number(pool, z).await, 1, "{z}");
    }
    assert_eq!(next_z(pool).await, 2);
}

/// …and an unmarked one still is: refused by name as before.
#[tokio::test]
async fn an_undecided_z_is_still_the_shifts_closing_document() {
    let g = with_a_dead_online_z().await;
    without_the_mark(g.app.db()).await;
    the_senior_z_is_refused(&g, "SHIFT_RELEASE_CLOSE_DOCUMENT_PRESENT").await;
}

/// Shifts recorded CLOSED though no Z of them is accepted by the tax service.
async fn closed_without_a_z(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM shifts s WHERE s.state = 'CLOSED' AND NOT EXISTS \
           (SELECT 1 FROM fiscal_documents fd WHERE fd.shift_id = s.shift_id \
            AND fd.doc_type = 'Z_REPORT' AND fd.state = 'ACK')",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// bd PRRO_GATE-4j3w: the same day with the BEGIN's answer LOST — nothing sent the shift to manual
/// reconciliation before the ruling. The check that does it after the ruling ("every closing
/// document of the shift is dead", `backlog_drain::dead_anchor_of`) took the ruled-out online Z for
/// a live one, and the drain closed the shift though no Z of it was at the tax service. Now the
/// shift goes to manual reconciliation, no later pass closes it, and the senior cashier's Z does.
#[tokio::test]
async fn pins_a_dead_online_z_lets_the_drain_close_a_shift_without_a_z() {
    let g = gateway(Seam::Closed).await;
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    lose_and_rule_out_online(&g, "Z_REPORT", "online-z", NO_GOODS).await;
    the_rest_of_the_shift_offline_and_ruled_out(&g, false).await;
    assert_eq!(projection(g.app.db()).await.0, RMR);
    let _ = drain_tick(&g).await;
    let g = g.restart().await;
    let pool = g.app.db();
    let _ = drain_tick(&g).await;
    assert_eq!(projection(pool).await.0, RMR);
    // The offline session is finished beside the shift, which no drain closes.
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(closed_without_a_z(pool).await, 0);
    clean(pool).await;
    the_senior_z_closes_the_shift_over(&g, "CLOSED").await;
    assert_eq!(closed_without_a_z(pool).await, 0);
}

/// …and its twin: the earlier online Z rests in manual reconciliation with the tax service's number
/// and NO mark — issued, unconfirmed, nobody ruled on it. It may be at the tax service: a live
/// closing document, and the shift goes the way it went before.
#[tokio::test]
async fn an_issued_unconfirmed_z_is_a_live_closing_document() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    lose_and_rule_out_online(&g, "Z_REPORT", "online-z", NO_GOODS).await;
    the_rest_of_the_shift_offline(&g, false).await;
    // (Its Z number moves out of the live offline Z's way.)
    sqlx::query(
        "UPDATE fiscal_documents SET chain_superseded_at = NULL, server_fiscal_no = 'SFN-Z', \
             z_report_number = 100 \
         WHERE state = 'REQUIRES_MANUAL_RECONCILIATION' AND doc_type = 'Z_REPORT'",
    )
    .execute(pool)
    .await
    .unwrap();
    resolve(&g, "not-accepted-offline").await;
    assert_eq!(doc_state(pool, "offline-z").await, "CANCELLED");
    assert_eq!(projection(pool).await.0, CLPD, "not an orphan");
    let ran = drain_tick(&g).await;
    assert_eq!(projection(pool).await.0, "CLOSED", "{ran:?}");
}

// ─── the mark does not move the chain ────────────────────────────────────────

/// Every reader of the chain at once: the active tip, the delivered tip, what the tax service last
/// took before a document chained on the node's seed (the next one) and before the held one, and
/// the node's seed itself.
async fn chain_readers(pool: &SqlitePool, held: &str) -> Vec<String> {
    let seed: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT last_known_unsigned_xml_sha256 FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    let previous: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT fd.previous_hash FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(held)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(previous, seed, "an unissued document stands on the seed");
    let active = fiscal_documents::active_chain_tip_unsigned_xml_sha256(pool, FN)
        .await
        .unwrap();
    assert_eq!(active, seed, "the seed is the projected tip");
    let delivered = fiscal_documents::delivered_chain_tip_unsigned_xml_sha256(pool, FN)
        .await
        .unwrap();
    let before_next = fiscal_documents::last_taken_before(pool, FN, seed.clone())
        .await
        .unwrap();
    vec![
        format!("active {active:02x?}"),
        format!("delivered {delivered:02x?}"),
        format!("last taken {before_next:02x?}"),
        format!("seed {seed:02x?}"),
    ]
}

/// `command` held and ruled "not accepted": no reader of the chain changes its answer, the oracle is
/// clean, a restart (its seed reconstruction, its check of the tip) leaves the register ONLINE on
/// the same seed, and the next document `next` goes to the tax service, which checks the chain.
async fn the_ruling_moves_no_chain(g: Gateway, held: (&str, &str), next: (&str, &str)) -> Gateway {
    let pool = g.app.db();
    lose_online(&g, held.0, "held", held.1).await;
    let before = chain_readers(pool, "held").await;
    rule(&g, "not-accepted").await;
    assert_ruled_out(pool, "held").await;
    assert_eq!(chain_readers(pool, "held").await, before, "{}", held.0);
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(chain_readers(pool, "held").await, before, "after a restart");
    assert_eq!(node_mode(pool).await, "ONLINE", "after a restart");
    clean(pool).await;
    issue_online(&g, CASHIER_A, next.0, "next", next.1).await;
    clean(pool).await;
    g.tax.assert_nothing_registered_twice();
    g
}

/// The register's very first document: the chain is empty before and after.
#[tokio::test]
async fn the_mark_moves_no_chain_reader_on_an_empty_chain() {
    let g = gateway(Seam::Closed).await;
    g.tax.check_the_chain();
    g.tax.say_no_document();
    let open = ("SHIFT_OPEN", NO_GOODS);
    the_ruling_moves_no_chain(g, open, open).await;
}

/// A sale, a Z and a shift open over a history.
#[tokio::test]
async fn the_mark_moves_no_chain_reader_over_a_history() {
    for (held, next) in [
        (("SELL", CASH_SALE), ("SELL", CASH_SALE)),
        (("Z_REPORT", NO_GOODS), ("SELL", CASH_SALE)),
        (("SHIFT_OPEN", NO_GOODS), ("SHIFT_OPEN", NO_GOODS)),
    ] {
        let g = gateway(Seam::Closed).await;
        g.tax.check_the_chain();
        a_day(&g).await;
        if held.0 != "SHIFT_OPEN" {
            issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
        }
        the_ruling_moves_no_chain(g, held, next).await;
    }
}

/// The seed is a granted code request's (a non-document seed with its witness): the witness is the
/// tip before and after.
#[tokio::test]
async fn the_mark_moves_no_chain_reader_over_a_code_requests_seed() {
    let g = gateway(Seam::Closed).await;
    a_day(&g).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    // What the replenish writes in one transaction when the request is granted.
    let request = b"<test: a code request>".to_vec();
    let signed = attached(&request);
    let seed = content_hash(&signed);
    with_immediate(g.app.db(), move |tx| {
        Box::pin(async move {
            let next_lnd: i64 =
                sqlx::query_scalar("SELECT next_lnd FROM node_state WHERE fiscal_number = ?")
                    .bind(FN)
                    .fetch_one(&mut **tx)
                    .await?;
            node_state::update_last_known_xml_sha_tx(tx, FN, &seed).await?;
            chain_seed_transitions::insert_seed_transition_tx(
                tx,
                FN,
                next_lnd,
                &seed,
                chain_seed_transitions::SOURCE_T112,
            )
            .await?;
            Ok::<_, anyhow::Error>(())
        })
    })
    .await
    .unwrap();
    g.tax.show_content_as_latest("T112-1", &signed);
    g.tax.check_the_chain();
    let sale = ("SELL", CASH_SALE);
    the_ruling_moves_no_chain(g, sale, sale).await;
}

/// A CMS around `content`, as the tax service returns the latest check.
fn attached(content: &[u8]) -> Vec<u8> {
    struct NoKey;
    impl prro_crypto::cms::RawSigner for NoKey {
        fn sign_digest(&self, _: &[u8]) -> Result<Vec<u8>, prro_crypto::cms::SignerError> {
            Ok(vec![0u8; 64])
        }
    }
    prro_crypto::cms::CmsSigner {
        cert_der: include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer"),
        signer: &NoKey,
        profile: prro_crypto::cms::CmsProfile::Dstu4145WithGost34311Pb,
    }
    .sign_with(
        content,
        prro_crypto::cms::CmsBuildOptions {
            attached: true,
            signing_time: Some(std::time::SystemTime::now()),
        },
    )
    .expect("a CMS")
    .cms_der
}

/// Two online documents ruled out one after the other: each stands on the same seed.
#[tokio::test]
async fn two_online_documents_ruled_out_in_a_row_stand_on_the_same_seed() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    lose_and_rule_out_online(&g, "SELL", "first", CASH_SALE).await;
    let before = chain_readers(pool, "first").await;
    lose_and_rule_out_online(&g, "SELL", "second", CASH_SALE).await;
    assert_eq!(chain_readers(pool, "second").await, before);
    let g = g.restart().await;
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE");
    issue_online(&g, CASHIER_A, "SELL", "next", CASH_SALE).await;
    clean(pool).await;
}

// ─── the ledger oracle ───────────────────────────────────────────────────────

/// CRAFTED: the register's shift put into `state`, the row and its mirror.
async fn set_shift(pool: &SqlitePool, state: &str) {
    for sql in [
        "UPDATE shifts SET state = ?",
        "UPDATE node_state SET shift_state = ?",
    ] {
        sqlx::query(sql).bind(state).execute(pool).await.unwrap();
    }
}

/// A shift whose one closing document is a Z ruled out online.
async fn shift_with_only_a_dead_z() -> Gateway {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    lose_and_rule_out_online(&g, "Z_REPORT", "dead-z", NO_GOODS).await;
    g
}

/// The oracle judges the shift's closing document as the drain does (bd PRRO_GATE-4j3w): a shift
/// CLOSED, or closed offline and waiting for its delivery, over nothing but a ruled-out Z is
/// reported; over an undecided Z it is not — the tax service may have that one.
#[tokio::test]
async fn the_oracle_reports_a_shift_closed_over_a_dead_z() {
    use prro::db::invariant_scan::{scan, Violation};
    let g = shift_with_only_a_dead_z().await;
    let pool = g.app.db();
    let shift_id_hex = hex(current(pool).await);
    let fiscal_number = FN.to_string();
    set_shift(pool, "CLOSED").await;
    assert_eq!(
        scan(pool).await.unwrap(),
        vec![Violation::ClosedShiftWithDeadClosingDocuments {
            fiscal_number: fiscal_number.clone(),
            shift_id_hex: shift_id_hex.clone(),
        }]
    );
    set_shift(pool, CLPD).await;
    assert_eq!(
        scan(pool).await.unwrap(),
        vec![Violation::OrphanedPendingDrainShift {
            fiscal_number,
            shift_id_hex,
            state: CLPD.into(),
        }]
    );
    without_the_mark(pool).await;
    for state in ["CLOSED", CLPD] {
        set_shift(pool, state).await;
        assert_eq!(scan(pool).await.unwrap(), vec![], "{state}, undecided");
    }
}

/// …and it reports neither a shift closed by an accepted Z beside a ruled-out earlier one, nor a
/// shift in manual reconciliation over an undecided Z.
#[tokio::test]
async fn the_oracle_is_clean_over_a_live_z_beside_a_dead_one() {
    let g = shift_with_only_a_dead_z().await;
    issue_online(&g, CASHIER_A, "Z_REPORT", "live-z", NO_GOODS).await;
    assert_eq!(projection(g.app.db()).await.0, "CLOSED");
    clean(g.app.db()).await;

    let g = shift_with_only_a_dead_z().await;
    without_the_mark(g.app.db()).await;
    set_shift(g.app.db(), RMR).await;
    clean(g.app.db()).await;
}

// ─── the Z number ────────────────────────────────────────────────────────────

/// An online Z held and ruled out gives its number back in the ruling's transaction, the ruling's
/// row says so, and the shift's next Z carries it: each number once, no gap (bd PRRO_GATE-p08e; an
/// offline one does since migration 057).
#[tokio::test]
async fn a_ruled_out_online_z_gives_its_number_back_and_the_next_z_carries_it() {
    use prro::services::period_report::period_report;
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    a_day(&g).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    lose_online(&g, "Z_REPORT", "dead-z", NO_GOODS).await;
    assert_eq!(z_number(pool, "dead-z").await, 2);
    assert_eq!(next_z(pool).await, 3, "taken by the held Z");
    rule(&g, "not-accepted").await;
    assert_eq!(next_z(pool).await, 2, "given back");
    let ruling = audit_rows(pool, "OPERATOR_COMPLETION").await;
    assert_eq!(ruling.len(), 1, "{ruling:?}");
    assert_eq!(
        ruling[0].1["z_numbers_given_back"],
        serde_json::json!([
            {"document_id": id_hex(pool, "dead-z").await, "z_report_number": 2}
        ])
    );
    assert!(audit_rows(pool, "RULED_OUT_Z_NUMBER_LEFT_AS_GAP")
        .await
        .is_empty());

    let g = g.restart().await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SELL", "again-sell", CASH_SALE).await;
    issue_online(&g, CASHIER_A, "Z_REPORT", "live-z", NO_GOODS).await;
    assert_eq!(z_number(pool, "live-z").await, 2, "no gap");
    assert_eq!(z_number(pool, "dead-z").await, 2, "its record");
    assert_eq!(next_z(pool).await, 3);
    let today = chrono::Utc::now().date_naive();
    let month = chrono::Duration::days(30);
    let report = period_report(pool, FN, today - month, today + month)
        .await
        .unwrap();
    let numbers: Vec<i64> = report
        .z_reports
        .iter()
        .map(|z| z.z_report_number.unwrap())
        .collect();
    assert_eq!(numbers, vec![1, 2], "each once");
    clean(pool).await;
}

/// The gateway's own Z (`write_path::internal_attempts::never_owed` reads the same mark): an
/// automatic Z lost online and ruled out can no longer be the shift's Z, so the next tick makes
/// attempt 2, with the number given back, and the shift is closed. Without the mark the first
/// attempt would stand for ever and the shift never get its automatic Z.
#[tokio::test]
async fn an_automatic_z_ruled_out_online_is_made_again() {
    use prro::services::reconciliation::RuntimeView;
    use prro::services::{time_budget::FixedClock, write_path::AutoZOutcome};
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    a_day(&g).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "sell", CASH_SALE).await;
    let due = FixedClock::new(chrono::Utc::now() + chrono::Duration::hours(24));
    let (ctx, sign) = (signing_ctx_for(CASHIER_A), fn_sign());
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let z_tick = || async {
        g.app
            .auto_z_close_over_limit_for_fn(FN, &due, &view)
            .await
            .expect("a tick")
    };
    // `(which attempt, its document's state, its Z number)`, oldest first.
    let attempts = || async {
        sqlx::query_as::<_, (String, String, i64)>(
            "SELECT substr(i.idempotency_key, instr(i.idempotency_key || '#', '#')), \
                    fd.state, fd.z_report_number \
             FROM ingress_inbox i JOIN fiscal_documents fd ON fd.request_id = i.request_id \
             WHERE i.idempotency_key LIKE 'autoz-%' ORDER BY i.rowid",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    };
    let attempt = |which: &str, state: &str| (which.to_string(), state.to_string(), 2);

    g.tax.drop_send_in(0);
    z_tick().await;
    assert_eq!(node_mode(pool).await, "STOP_MODE", "held");
    assert_eq!(attempts().await, vec![attempt("", "SENDING")]);
    rule(&g, "not-accepted").await;
    assert_eq!(projection(pool).await.0, "OPENED");
    assert_eq!(next_z(pool).await, 2, "given back");

    assert_eq!(z_tick().await, AutoZOutcome::Issued);
    assert_eq!(
        attempts().await,
        vec![attempt("", RMR), attempt("#2", "ACK")]
    );
    assert_eq!(projection(pool).await.0, "CLOSED");
    assert_eq!(next_z(pool).await, 3);
    g.tax.assert_nothing_registered_twice();
    clean(pool).await;
}

// ─── reader 8: the shift's page ──────────────────────────────────────────────

/// The open shift whose online Z was ruled out shows neither a Z number nor a closing time; with an
/// undecided Z it shows them, as before.
#[tokio::test]
async fn the_shift_shows_no_ruled_out_z() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    lose_and_rule_out_online(&g, "Z_REPORT", "dead-z", NO_GOODS).await;
    let shift = current(pool).await;
    let shown = || async {
        let s = register_views::shift(pool, FN, shift.as_bytes())
            .await
            .unwrap()
            .unwrap();
        let listed = register_views::shifts_page(pool, FN, 10, 0).await.unwrap();
        assert_eq!(listed[0].z_report_number, s.z_report_number);
        (s.z_report_number, s.closed_at.is_some())
    };
    assert_eq!(shown().await, (None, false));
    without_the_mark(pool).await;
    assert_eq!(shown().await, (Some(1), true));
}

// ─── readers 6 and 7: who is waited for ──────────────────────────────────────

/// The visible text of the admin page at `path`.
async fn page(g: &Gateway, path: &str) -> String {
    let (status, shown) = answer(g, path).await;
    assert_eq!(status, 200, "{path}");
    shown
}

/// The admin page's answer at `path`: its status and its visible text.
async fn answer(g: &Gateway, path: &str) -> (u16, String) {
    use admin_ui_common::{get, send, visible_text};
    let router = admin_router(g, runner(g));
    let (cookie, _csrf) = operator_actions_common::sign_in(&router).await;
    let r = send(&router, get(path, Some(&cookie))).await;
    (r.status.as_u16(), visible_text(&r.body))
}

/// Why a document has no reply of the tax service, on its page and where the reply would be
/// downloaded: a ruled-out one says what its badge says, only an undecided one waits for a person.
#[tokio::test]
async fn a_ruled_out_documents_page_waits_for_nobody() {
    let settled = "не прийнято — рішення ухвалено, квитанції не буде";
    let waits = "документ чекає ручної звірки — квитанції немає";
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    lose_and_rule_out_online(&g, "SELL", "dead-sell", CASH_SALE).await;
    let receipt = format!("/kasa/{FN}/chek/{}", id_hex(pool, "dead-sell").await);
    let reply = format!("{receipt}/kvytantsiia");
    for (badge, says, never) in [(RULED, settled, waits), (WAITS, waits, settled)] {
        let shown = page(&g, &receipt).await;
        assert!(shown.contains(badge), "{shown}");
        let (status, missing) = answer(&g, &reply).await;
        assert_eq!(status, 404, "no reply is held: {missing}");
        for text in [shown, missing] {
            assert!(text.contains(says) && !text.contains(never), "{text}");
        }
        if badge == RULED {
            without_the_mark(pool).await;
        }
    }
}

/// A ruled-out document is counted apart, raises no attention and wears the badge of a decision
/// taken; an undecided one is counted, raises the attention and waits for a person, as before.
#[tokio::test]
async fn only_an_undecided_document_waits_for_a_person() {
    use prro::db::models::enums::{NodeMode, ShiftState};
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    lose_and_rule_out_online(&g, "SELL", "dead-sell", CASH_SALE).await;
    let shift_page = format!("/kasa/{FN}/zmina/{}", hex(current(pool).await));
    let clock = prro::services::time_budget::SystemClock;
    let asked = || async {
        let counters = register_health::counters(pool, &clock, FN).await.unwrap();
        let reasons = register_health::attention(
            NodeMode::Online,
            ShiftState::Opened,
            true,
            false,
            &counters,
        );
        (
            counters.manual_reconciliation,
            counters.ruled_out,
            reasons.contains(&NEEDS_A_PERSON),
        )
    };

    assert_eq!(asked().await, (0, 1, false), "ruled out");
    let shown = page(&g, &shift_page).await;
    assert!(shown.contains(RULED) && !shown.contains(WAITS), "{shown}");
    let diagnostics = page(&g, "/diahnostyka").await;
    assert!(
        diagnostics.contains("Документи на ручній звірці: 0"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("вже вирішено «не прийнято» (нічого не потребують): 1"),
        "{diagnostics}"
    );
    assert!(!diagnostics.contains(NEEDS_A_PERSON), "{diagnostics}");

    without_the_mark(pool).await;
    assert_eq!(asked().await, (1, 0, true), "undecided");
    let shown = page(&g, &shift_page).await;
    assert!(shown.contains(WAITS) && !shown.contains(RULED), "{shown}");
    let diagnostics = page(&g, "/diahnostyka").await;
    assert!(
        diagnostics.contains("Документи на ручній звірці: 1"),
        "{diagnostics}"
    );
    assert!(!diagnostics.contains("вже вирішено"), "{diagnostics}");
    assert!(diagnostics.contains(NEEDS_A_PERSON), "{diagnostics}");
}

// ─── readers 3 and 4: the adoption and the check before a deregistration ─────

/// Readers 3 and 4. A shift with an online sale and an OFFLINE Z, both ruled out, closed online by
/// the same Z made again: neither the adoption nor the check before a deregistration has anything to
/// wait for. With the marks cleared the documents are undecided and both refuse, as before.
#[tokio::test]
async fn a_ruled_out_document_holds_neither_the_adoption_nor_the_deregistration() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    lose_and_rule_out_online(&g, "SELL", "online-sell", CASH_SALE).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell", CASH_SALE).await;
    issue(&g, CASHIER_A, "Z_REPORT", "offline-z", NO_GOODS).await;
    link_back(&g).await;
    g.tax.drop_send_in(2); // the BEGIN, the sale, the Z ← lost
    stop(&g).await;
    rule(&g, "not-accepted-offline").await;
    assert_ruled_out(pool, "offline-z").await;
    assert!(tick(&g).await.2, "the drain ends the session");
    assert_eq!(node_mode(pool).await, "ONLINE");
    issue_online(&g, CASHIER_A, "Z_REPORT", "live-z", NO_GOODS).await;
    assert_eq!(projection(pool).await.0, "CLOSED");
    clean(pool).await;

    let asked = || async {
        let adopt = press(
            &g,
            ActionRequest::AdoptRegister {
                fiscal_number: FN.into(),
                next_z_number: None,
                dry_run: true,
                resume_after_other_program: true,
            },
        )
        .await;
        let leave = press(
            &g,
            ActionRequest::CheckBeforeDeregistration {
                fiscal_number: FN.into(),
            },
        )
        .await;
        let lines = |r: ActionReport| [r.stdout.join("\n"), r.stderr.join("\n")].join("\n");
        (lines(adopt), lines(leave))
    };

    let (adopt, leave) = asked().await;
    assert!(
        adopt.contains("manual reconciliation (here): ok — none"),
        "{adopt}"
    );
    assert!(
        leave.contains("manual reconciliation: ok — none"),
        "{leave}"
    );
    assert!(
        leave.contains("Z reports: ok — 1 here, every one delivered"),
        "{leave}"
    );

    // An undecided Z keeps its number to itself; here the live Z has it.
    sqlx::query("UPDATE fiscal_documents SET z_report_number = NULL WHERE state = ?")
        .bind(RMR)
        .execute(pool)
        .await
        .unwrap();
    without_the_mark(pool).await;
    let (adopt, leave) = asked().await;
    assert!(adopt.contains("ADOPT_MANUAL_RECONCILIATION"), "{adopt}");
    assert!(leave.contains("DEREG_MANUAL_RECONCILIATION"), "{leave}");
    assert!(leave.contains("DEREG_Z_UNDELIVERED"), "{leave}");
}

// ─── reader 5: the start's two recoveries ────────────────────────────────────

async fn boot(pool: &SqlitePool) {
    let outcome = boot_phase::run_boot_reconciliation(
        &ReconcileGuard::for_integration_test_only(),
        pool,
        FN,
        None,
    )
    .await
    .expect("boot reconciliation");
    eprintln!("TRACE boot -> {outcome:?}");
}

/// The shift had a sale ruled out; its Z is then refused by the tax service, and the process dies
/// between the refusal and the shift's reopening (`tests/z_reject_reopens_shift.rs`): the start
/// reopens the shift — beside a ruled-out sale and beside an undecided one alike: another document
/// does not change that the Z was refused.
#[tokio::test]
async fn the_start_reopens_a_shift_with_a_ruled_out_sale_after_a_refused_z() {
    for ruled_out in [true, false] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
        lose_and_rule_out_online(&g, "SELL", "dead-sell", CASH_SALE).await;
        g.tax.reject_send_with(0, -16);
        let z = drive(&g, CASHIER_A, "Z_REPORT", "refused-z", NO_GOODS).await;
        assert_eq!((z.status, z.code.as_str()), (422, "FISCAL_REJECTED"));
        for sql in [
            "UPDATE shifts SET state = 'CLOSING' WHERE fiscal_number = ? AND state = 'OPENED'",
            "UPDATE node_state SET shift_state = 'CLOSING', \
             next_z_report_number = next_z_report_number + 1 WHERE fiscal_number = ?",
            "DELETE FROM audit_log WHERE event_type = 'INLINE_Z_REFUSED_SHIFT_REOPENED' \
             AND ? IS NOT NULL",
        ] {
            let changed = sqlx::query(sql).bind(FN).execute(pool).await.unwrap();
            assert_eq!(changed.rows_affected(), 1, "fixture: {sql}");
        }
        if !ruled_out {
            without_the_mark(pool).await;
        }
        boot(pool).await;
        let reopened = audit_rows(pool, "SHIFT_BOOT_REFUSED_CLOSE_REOPENED").await;
        assert_eq!(reopened.len(), 1, "ruled out: {ruled_out}: {reopened:?}");
        assert_eq!(projection(pool).await.0, "OPENED", "ruled out: {ruled_out}");
        if ruled_out {
            clean(pool).await;
            issue_online(&g, CASHIER_A, "SELL", "after", CASH_SALE).await;
            issue_online(&g, CASHIER_A, "Z_REPORT", "live-z", NO_GOODS).await;
            clean(pool).await;
        }
    }
}

/// A register with a sale ruled out in an earlier shift whose shift open was refused by the tax
/// service and escalated the way an older version did (`tests/shift_open_reject_dead_end.rs`): the
/// start recovers it, over a ruled-out sale and over an undecided one alike.
#[tokio::test]
async fn the_start_recovers_a_refused_open_over_a_ruled_out_sale() {
    for ruled_out in [true, false] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
        lose_and_rule_out_online(&g, "SELL", "dead-sell", CASH_SALE).await;
        issue_online(&g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
        g.tax.reject_send_with(0, -5);
        let open = drive(&g, CASHIER_A, "SHIFT_OPEN", "refused-open", NO_GOODS).await;
        assert_eq!((open.status, open.code.as_str()), (422, "FISCAL_REJECTED"));
        let refused = "(SELECT fd.shift_id FROM fiscal_documents fd \
                        JOIN ingress_inbox i ON i.request_id = fd.request_id \
                        WHERE i.idempotency_key = 'refused-open')";
        for sql in [
            format!(
                "UPDATE shifts SET state = 'REQUIRES_MANUAL_RECONCILIATION' \
                 WHERE fiscal_number = ? AND shift_id = {refused}"
            ),
            format!(
                "UPDATE node_state SET shift_state = 'REQUIRES_MANUAL_RECONCILIATION', \
                 current_shift_id = {refused} WHERE fiscal_number = ?"
            ),
            format!(
                "INSERT INTO audit_log \
                   (entity_type, entity_id, event_type, severity, event_payload_json) \
                 SELECT 'shift', lower(hex(shift_id)), 'INLINE_Z_SHIFT_REJECT_ESCALATE_MANUAL', \
                   'CRITICAL', json_object('fiscal_number', fiscal_number, \
                     'document_id', lower(hex(document_id)), 'current_shift_state', 'OPENING') \
                 FROM fiscal_documents WHERE fiscal_number = ? AND shift_id = {refused}"
            ),
        ] {
            let changed = sqlx::query(&sql).bind(FN).execute(pool).await.unwrap();
            assert_eq!(changed.rows_affected(), 1, "fixture: {sql}");
        }
        if !ruled_out {
            without_the_mark(pool).await;
        }
        boot(pool).await;
        let recovered = audit_rows(pool, "SHIFT_BOOT_REFUSED_OPEN_RECOVERED").await;
        assert_eq!(recovered.len(), 1, "ruled out: {ruled_out}: {recovered:?}");
        assert_eq!(projection(pool).await.0, "CLOSED", "ruled out: {ruled_out}");
        if ruled_out {
            clean(pool).await;
            issue_online(&g, CASHIER_A, "SHIFT_OPEN", "reopen", NO_GOODS).await;
            clean(pool).await;
        }
    }
}

// ─── reader 9: the excise stamps ─────────────────────────────────────────────

const STAMP: &str = "ABCD000001";
const STAMPED_SALE: &str = r#"{"direction":"SALE","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1,"excise_stamps":["ABCD000001"]}],"payments":[{"type":"CASH","amount_kopecks":1500}],"totals":{"sale_kopecks":1500,"return_kopecks":0}}"#;

async fn holder(pool: &SqlitePool) -> Option<HeldBy> {
    with_immediate(pool, |tx| {
        Box::pin(async move {
            excise_stamp_marks::holding_mark_tx(tx, FiscalMode::Test, STAMP)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .unwrap()
}

/// An online sale held holds its stamp; ruled out it does not, and the receipt rung again is no
/// resale. An undecided one holds it, as before.
#[tokio::test]
async fn an_online_sale_ruled_out_frees_its_stamps() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    lose_online(&g, "SELL", "dead-sell", STAMPED_SALE).await;
    assert_eq!(holder(pool).await.map(|h| h.holders), Some(1), "held");
    rule(&g, "not-accepted").await;
    assert_eq!(holder(pool).await, None, "ruled out");

    issue_online(&g, CASHIER_A, "SELL", "again-sell", STAMPED_SALE).await;
    assert!(audit_rows(pool, "EXCISE_STAMP_RESALE_OBSERVED")
        .await
        .is_empty());
    assert_eq!(holder(pool).await.map(|h| h.holders), Some(1));
    clean(pool).await;

    without_the_mark(pool).await;
    assert_eq!(holder(pool).await.map(|h| h.holders), Some(2), "undecided");
}

// ─── the definition ──────────────────────────────────────────────────────────

/// Ruled out and undecided split manual reconciliation by the mark alone, and are no other state.
#[test]
fn ruled_out_and_undecided_split_manual_reconciliation_by_the_mark() {
    use fiscal_documents::{is_ruled_out, is_undecided};
    for state in [
        "PREPARED",
        "SIGNED",
        "ENCRYPTED",
        "SENDING",
        "SENT",
        "KVT1",
        "KVT2",
        "ACK",
        "OFFLINE_LOCAL_ACK",
        "ERROR_RETRYABLE",
        "REJECTED",
        "CANCELLED",
        "ABORTED",
    ] {
        for marked in [false, true] {
            assert!(!is_ruled_out(state, marked), "{state} {marked}");
            assert!(!is_undecided(state, marked), "{state} {marked}");
        }
    }
    assert!(is_ruled_out(RMR, true) && !is_undecided(RMR, true));
    assert!(is_undecided(RMR, false) && !is_ruled_out(RMR, false));
}

// ─── the automatic Z over a ledger of an earlier version ─────────────────────

/// An automatic Z ruled "not accepted" by a version without the mark is undecided, its shift open
/// again: the first attempt stands. Every later tick says the shift waits for a person — never that
/// its Z was issued — and makes no second Z.
#[tokio::test]
async fn an_automatic_z_ruled_out_before_the_mark_existed_is_not_told_as_issued() {
    use prro::services::reconciliation::RuntimeView;
    use prro::services::{time_budget::FixedClock, write_path::AutoZOutcome};
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "sell", CASH_SALE).await;
    let due = FixedClock::new(chrono::Utc::now() + chrono::Duration::hours(24));
    let (ctx, sign) = (signing_ctx_for(CASHIER_A), fn_sign());
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let z_tick = || async {
        g.app
            .auto_z_close_over_limit_for_fn(FN, &due, &view)
            .await
            .expect("a tick")
    };
    g.tax.drop_send_in(0);
    z_tick().await;
    rule(&g, "not-accepted").await;
    without_the_mark(pool).await;
    assert_eq!(projection(pool).await.0, "OPENED");

    assert_eq!(
        z_tick().await,
        AutoZOutcome::Escalated {
            code: "AWAITS_OPERATOR_RULING".into()
        },
        "the shift is open and its Z waits for a person"
    );
    assert_eq!(projection(pool).await.0, "OPENED");
    let made: Vec<String> = sqlx::query_scalar(
        "SELECT state FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'Z_REPORT'",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(made, vec![RMR], "no second Z");
}
