//! An `Accepted` ruling on a document the offline drain holds is checked with the tax service
//! BEFORE it is stored (bd `PRRO_GATE-frt` part 2) — through the real entrance, the service's
//! action runner, reached by `prro admin resolve-operator-pending` over the running service's
//! control channel and by the maintenance page:
//! * after a definite refusal, a number the tax service does not confirm is refused (exit 65,
//!   one Warning row, nothing else changed, the register still stopped); the right one is accepted
//!   and delivery resumes (part 1); the same after a lost answer;
//! * the tax service cannot be asked → "ask later" (exit 75), nothing written above Info;
//! * an `Accepted` ruling on an ONLINE held document is not asked anything (the rule is only the
//!   drain's): with the tax service unreachable it works as before;
//! * the page says the refusal in plain words.
//!
//! The real ingress core, write path, drain and rulings over a stub tax service; made-up names.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use drain_stop_common::*;
use prro::operator_actions::{run_command, ActionReport, ActionRequest};

fn accepted(reservation_id: &str, number: &str) -> ActionRequest {
    ActionRequest::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id: reservation_id.into(),
        resolution: "accepted".into(),
        accepted_fiscal_number: Some(number.into()),
        mac_seed: None,
    }
}

async fn rule(g: &Gateway, reservation_id: &str, number: &str) -> ActionReport {
    let report = run_command(&g.config_path, accepted(reservation_id, number), None).await;
    eprintln!("TRACE ruling {number}: {report:?}");
    report
}

const NOT_CONFIRMED: &str = "ACCEPTED_RULING_NOT_CONFIRMED";

/// A wrong number after a definite refusal (the drain's send of a sale refused `-5`): refused
/// (exit 65, `ACCEPTED_NOT_CONFIRMED`, the tax service's last document and the typed number
/// named), one Warning row and the call's own Info row, nothing else changed — the document held,
/// the reservation pending, the register `STOP_MODE`. Then the right number (the tax service's
/// `lastChk` shows the document): accepted, the shifts return (part 1), the drain finishes.
/// (Replaces part 1's pin that a wrong number, stored unchecked, wedges the drain's replay.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_number_after_a_definite_refusal_is_refused_then_the_right_one_resumes() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    let shift = stopped_online_shift(&g, -5).await;
    let channel = open_channel(&g, runner(&g)).await;
    let rid = pending_reservation_hex(pool).await;
    let shown = g.tax.last_id.lock().unwrap().clone().expect("a last check");
    let before = ledger(pool).await;
    let mark = audit_mark(pool).await;
    let sends = g.tax.sends();

    let wrong = rule(&g, &rid, "DPS-TYPO-1").await;
    assert_eq!(wrong.exit_code, 65, "{wrong:?}");
    assert_eq!(g.tax.sends(), sends, "nothing is sent");
    let said = wrong.stderr.join("\n");
    assert!(said.contains("ACCEPTED_NOT_CONFIRMED"), "{said}");
    assert!(said.contains("\"DPS-TYPO-1\""), "the typed number: {said}");
    assert!(
        said.contains(&shown),
        "the tax service's last document: {said}"
    );
    assert_eq!(ledger(pool).await, before, "nothing changed");
    assert_eq!(
        audit_since(pool, mark).await,
        vec![
            (NOT_CONFIRMED.to_string(), "WARNING".to_string()),
            ("OPERATOR_ACTION".to_string(), "INFO".to_string()),
        ]
    );
    let row = &audit_rows(pool, NOT_CONFIRMED).await[0].1;
    assert_eq!(row["typed_fiscal_number"], "DPS-TYPO-1", "{row}");
    assert_eq!(row["tax_service_last"], shown.as_str(), "{row}");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    assert_eq!(doc_state(pool, "offline-sell-2").await, "SENDING");

    let id = g.tax.refused_id();
    g.tax.confirm(&id);
    let right = rule(&g, &rid, &id).await;
    assert_eq!(right.exit_code, 0, "{right:?}");
    assert!(
        right
            .stdout
            .iter()
            .any(|l| l.starts_with("ADMIN_RESUME_DELIVERY OK")),
        "part 1's resume follows: {right:?}"
    );
    channel.close().await;
    assert_eq!(projection(pool).await, ("OPENED".to_string(), Some(shift)));
    let (_, _, finalized) = tick(&g).await;
    assert!(finalized, "the drain finishes");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, vec!["CLOSED".to_string()]);
    prro::db::invariant_scan::assert_clean(pool).await;
}

/// The same after a lost answer in the drain (the tax service took the sale, its answer lost —
/// no shift escalated): a wrong number refused, nothing changed; the taken one accepted; the
/// drain finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_lost_answer_a_wrong_number_is_refused_and_the_taken_one_accepted() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let shift = current(pool).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, "SELL", "offline-sell-2", CASH_SALE).await;
    link_back(&g).await;
    g.tax.lose_answer_in(1); // the BEGIN, the first sale ← taken, its answer lost
    stop(&g).await;
    assert_eq!(
        row_state(pool, shift).await,
        "OPENED",
        "fixture: no escalation"
    );
    let taken = g.tax.last_id.lock().unwrap().clone().expect("taken");
    let channel = open_channel(&g, runner(&g)).await;
    let rid = pending_reservation_hex(pool).await;
    let before = ledger(pool).await;

    let wrong = rule(&g, &rid, "DPS-TYPO-2").await;
    assert_eq!(wrong.exit_code, 65, "{wrong:?}");
    assert!(
        wrong.stderr.join("\n").contains(&taken),
        "the tax service's last document is the taken one: {wrong:?}"
    );
    assert_eq!(ledger(pool).await, before, "nothing changed");
    assert_eq!(audit_rows(pool, NOT_CONFIRMED).await.len(), 1);

    let right = rule(&g, &rid, &taken).await;
    assert_eq!(right.exit_code, 0, "{right:?}");
    channel.close().await;
    let (_, _, finalized) = tick(&g).await;
    assert!(finalized, "the drain finishes");
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(row_state(pool, shift).await, "OPENED");
}

/// The tax service cannot be asked (`lastChk` has no link): the ruling waits — exit 75,
/// `ACCEPTED_CHECK_UNAVAILABLE`, nothing changed, nothing recorded above Info (only the call's own
/// Info row).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn when_the_tax_service_cannot_be_asked_the_ruling_waits() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -5).await;
    let channel = open_channel(&g, runner(&g)).await;
    let rid = pending_reservation_hex(pool).await;
    let id = g.tax.refused_id();
    g.tax.confirm(&id);
    g.tax.last_chk_down(true);
    let before = ledger(pool).await;
    let mark = audit_mark(pool).await;

    let waits = rule(&g, &rid, &id).await;
    assert_eq!(waits.exit_code, 75, "{waits:?}");
    assert!(
        waits
            .stderr
            .join("\n")
            .contains("ACCEPTED_CHECK_UNAVAILABLE"),
        "{waits:?}"
    );
    assert_eq!(ledger(pool).await, before, "nothing changed");
    assert_eq!(
        audit_since(pool, mark).await,
        vec![("OPERATOR_ACTION".to_string(), "INFO".to_string())],
        "nothing above Info"
    );
    assert_eq!(node_mode(pool).await, "STOP_MODE");

    g.tax.last_chk_down(false);
    let later = rule(&g, &rid, &id).await;
    assert_eq!(
        later.exit_code, 0,
        "the link back, the ruling passes: {later:?}"
    );
    channel.close().await;
}

/// The rule is only the drain's: an `Accepted` ruling on an ONLINE held document (a sale whose
/// send crashed after the wire marker) is asked nothing — with the tax service unreachable (the
/// registry's channel goes to a closed local port) it is carried out exactly as before, exit 0,
/// the document `SENT`, no refusal row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_ruling_on_an_online_held_document_is_not_asked() {
    use operator_actions_common as oac;
    let stand = oac::stand(true).await;
    oac::seed_pending(&stand.pool).await;
    let service = oac::Service::start(&stand, true).await;
    let report = run_command(
        &stand.config_path,
        ActionRequest::ResolveOperatorPending {
            fiscal_number: oac::FN.into(),
            reservation_id: oac::RES_HEX.into(),
            resolution: "accepted".into(),
            accepted_fiscal_number: Some("DPS-ONLINE-1".into()),
            mac_seed: None,
        },
        None,
    )
    .await;
    service.stop().await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(oac::doc_state(&stand.pool).await, "SENT");
    assert!(oac::rows(&stand.pool, NOT_CONFIRMED).await.is_empty());
}

/// The maintenance page says the refusal in plain words (409), and changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_says_a_number_the_tax_service_does_not_confirm_in_plain_words() {
    use admin_ui_common::{post, send};
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    stopped_online_shift(&g, -5).await;
    let shown = g.tax.last_id.lock().unwrap().clone().expect("a last check");
    let rid = pending_reservation_hex(pool).await;
    let router = admin_router(&g, runner(&g));
    let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
    let before = ledger(pool).await;

    let r = send(
        &router,
        post(
            &format!("/kasa/{FN}/obsluhovuvannia/resolve-operator-pending"),
            Some(&cookie),
            &[
                ("reservation_id", rid.as_str()),
                ("resolution", "accepted"),
                ("accepted_fiscal_number", "DPS-TYPO-3"),
                ("csrf", csrf.as_str()),
                ("confirm", "1"),
            ],
        ),
    )
    .await;
    assert_eq!(r.status.as_u16(), 409, "{}", r.body);
    let sentence = format!(
        "Податкова не підтверджує цей номер: останній документ каси в неї — №{shown}. \
         Перевірте номер у кабінеті платника."
    );
    assert!(r.body.contains(&sentence), "{}", r.body);
    assert_eq!(ledger(pool).await, before, "nothing changed");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
}
