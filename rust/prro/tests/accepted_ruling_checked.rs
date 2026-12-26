//! A person's ruling on a held document is checked with the tax service BEFORE it is stored (bd
//! `PRRO_GATE-frt` part 2 for "accepted" on a document the drain holds; every ruling, on any held
//! document — bd `PRRO_GATE-dv7n`) — through the real entrance, the service's action runner,
//! reached by `prro admin resolve-operator-pending` over the running service's control channel and
//! by the maintenance page:
//! * after a definite refusal, a number the tax service does not confirm is refused (exit 65,
//!   one Warning row, nothing else changed, the register still stopped); the right one is accepted
//!   and delivery resumes (part 1); the same after a lost answer;
//! * the tax service cannot be asked → "ask later" (exit 75), nothing written above Info;
//! * the page says the refusal in plain words;
//! * the four rulings by the answer: none → refused; what stands before the document → a "not
//!   accepted" goes through; the document itself → a "not accepted" is refused; an answer that is
//!   behind → "later"; anything else, a definite refusal of the question included (a register taken
//!   off the books answers so for good) → a "not accepted" goes through with a Warning row,
//!   "accepted" is not confirmed.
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

/// An `Accepted` ruling on an ONLINE held document (a sale whose send crashed after the wire
/// marker) is asked about like the drain's (bd `PRRO_GATE-dv7n`): with the tax service unreachable
/// (the registry's channel goes to a closed local port) it waits — exit 75, the document still
/// held, no refusal row. (The name is from before the rule covered online documents; a test is not
/// renamed.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_ruling_on_an_online_held_document_is_not_asked() {
    use operator_actions_common as oac;
    let stand = oac::stand(true).await;
    oac::add_test_cashier(&stand);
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
    assert_eq!(report.exit_code, 75, "{report:?}");
    assert_eq!(oac::doc_state(&stand.pool).await, "SENDING");
    assert!(oac::rows(&stand.pool, NOT_CONFIRMED).await.is_empty());
}

// ─── every ruling, by the tax service's answer (bd `PRRO_GATE-dv7n`) ─────────────────────────────

const ACCEPTED: &str = "accepted";
const RULINGS: [&str; 4] = [
    ACCEPTED,
    "not-accepted",
    "not-accepted-offline",
    "not-accepted-offline-deliver-rest",
];
/// The two for an offline document the drain holds; the first two are ruled here on an online one.
const OFFLINE: [&str; 2] = [RULINGS[2], RULINGS[3]];

/// The entrance a ruling comes through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum By {
    CommandLine,
    Page,
}

/// A held document for `ruling` — `taken` by the tax service or not — its send's window passed:
/// an online sale (after a shift open and another sale), or the second sale of an offline backlog
/// of four. Returns the held document's request.
async fn held_for(ruling: &str, taken: bool) -> (Gateway, &'static str) {
    let g = gateway(Seam::Closed).await;
    let lose = |ahead| match taken {
        true => g.tax.lose_answer_in(ahead),
        false => g.tax.drop_send_in(ahead),
    };
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let held = if OFFLINE.contains(&ruling) {
        go_offline(&g, 10).await;
        for n in 1..=4 {
            let idem = format!("offline-sell-{n}");
            issue(&g, CASHIER_A, "SELL", &idem, CASH_SALE).await;
        }
        link_back(&g).await;
        lose(2); // the BEGIN, the first sale, the second ← lost
        stop(&g).await;
        "offline-sell-2"
    } else {
        issue_online(&g, CASHIER_A, "SELL", "online-sell-1", CASH_SALE).await;
        lose(0);
        drive(&g, CASHIER_A, "SELL", "online-sell-2", CASH_SALE).await;
        "online-sell-2"
    };
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture");
    assert_eq!(doc_state(pool, held).await, "SENDING", "fixture");
    let_the_window_pass(pool).await;
    (g, held)
}

/// `resolution`, given to the service's action runner as it is (the command line stops an empty
/// number itself), on a held online sale the tax service took: refused in the ruling's own words
/// `words`, the tax service asked nothing, nothing changed.
async fn refused_without_a_question(
    resolution: prro::db::repositories::delivery_reservation::OperatorResolution,
    words: &str,
) {
    use prro::operator_actions::{report, OperatorAction};
    let (g, held) = held_for(ACCEPTED, true).await;
    let pool = g.app.db();
    let reservation_id: Vec<u8> = sqlx::query_scalar(
        "SELECT reservation_id FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    let action = OperatorAction::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id: reservation_id.try_into().expect("16 bytes"),
        resolution,
    };
    let (before, asked) = (ledger(pool).await, g.tax.last_chks());
    let result = runner(&g).execute(&action, None).await;
    assert_eq!(g.tax.last_chks(), asked, "the tax service asked nothing");
    let refused = report("resolve-operator-pending", &result);
    assert_ne!(refused.exit_code, 0, "{refused:?}");
    assert!(refused.stderr.join("\n").contains(words), "{refused:?}");
    assert_eq!(ledger(pool).await, before, "nothing changed");
    assert_eq!(doc_state(pool, held).await, "SENDING");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    assert!(audit_rows(pool, NOT_CONFIRMED).await.is_empty());
}

/// "Accepted" with an empty number: there is nothing to compare an answer with.
#[tokio::test]
async fn an_empty_accepted_number_is_refused_without_a_question() {
    use prro::db::repositories::delivery_reservation::OperatorResolution;
    let empty = OperatorResolution::Accepted {
        fiscal_number: String::new(),
    };
    refused_without_a_question(empty, "Accepted requires a non-empty fiscal number").await;
}

/// The operator's reseed says nothing about whether the document was taken.
#[tokio::test]
async fn a_reseed_ruling_asks_the_tax_service_nothing() {
    use prro::db::repositories::delivery_reservation::OperatorResolution;
    let reseed = OperatorResolution::MacReseed { seed: [0x5A; 32] };
    refused_without_a_question(reseed, "MacReseed is only valid for a MacReseedPending").await;
}

/// One ruling on the resting hold; an "accepted" one with `number`. `(exit code, what a person
/// reads)`; the page's exit code is 0 for "done" and its HTTP status otherwise.
async fn rule_by(g: &Gateway, by: By, ruling: &str, number: &str) -> (i32, String) {
    use admin_ui_common::{post, send};
    let rid = pending_reservation_hex(g.app.db()).await;
    let number = (ruling == ACCEPTED).then_some(number);
    let (code, said) = match by {
        By::CommandLine => {
            let channel = open_channel(g, runner(g)).await;
            let request = ActionRequest::ResolveOperatorPending {
                fiscal_number: FN.into(),
                reservation_id: rid,
                resolution: ruling.into(),
                accepted_fiscal_number: number.map(str::to_string),
                mac_seed: None,
            };
            let report = run_command(&g.config_path, request, None).await;
            channel.close().await;
            (
                report.exit_code,
                [report.stdout, report.stderr].concat().join("\n"),
            )
        }
        By::Page => {
            let router = admin_router(g, runner(g));
            let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
            let r = send(
                &router,
                post(
                    &format!("/kasa/{FN}/obsluhovuvannia/resolve-operator-pending"),
                    Some(&cookie),
                    &[
                        ("reservation_id", rid.as_str()),
                        ("resolution", ruling),
                        ("accepted_fiscal_number", number.unwrap_or_default()),
                        ("csrf", csrf.as_str()),
                        ("confirm", "1"),
                    ],
                ),
            )
            .await;
            let status = i32::from(r.status.as_u16());
            (if status < 400 { 0 } else { status }, r.body)
        }
    };
    eprintln!("TRACE {by:?} {ruling}: {code}");
    (code, said)
}

/// Refused — `exit` and `code` on the command line, 409 and `sentence` on the page — with nothing
/// changed; `row` — the one row above Info it leaves.
async fn assert_ruling_refused(
    g: &Gateway,
    (by, ruling, number): (By, &str, &str),
    (exit, code, sentence): (i32, &str, &str),
    row: Option<&str>,
) {
    let pool = g.app.db();
    let before = ledger(pool).await;
    let mark = audit_mark(pool).await;
    let sends = g.tax.sends();
    let (got, said) = rule_by(g, by, ruling, number).await;
    match by {
        By::CommandLine => {
            assert_eq!(got, exit, "{ruling}: {said}");
            assert!(said.contains(code), "{ruling}: {said}");
        }
        By::Page => {
            assert_eq!(got, 409, "{ruling}: {said}");
            assert!(said.contains(sentence), "{ruling}: {said}");
        }
    }
    assert_eq!(g.tax.sends(), sends, "{by:?} {ruling}: nothing sent");
    assert_eq!(ledger(pool).await, before, "{by:?} {ruling}: unchanged");
    let above_info: Vec<(String, String)> = audit_since(pool, mark)
        .await
        .into_iter()
        .filter(|(_, severity)| severity != "INFO")
        .collect();
    let expected: Vec<(String, String)> = row
        .map(|event| (event.to_string(), "WARNING".to_string()))
        .into_iter()
        .collect();
    assert_eq!(above_info, expected, "{by:?} {ruling}");
}

/// The refusal of a ruling the tax service could not be asked about.
fn unavailable(ruling: &str) -> (i32, &'static str, &'static str) {
    let code = match ruling {
        ACCEPTED => "ACCEPTED_CHECK_UNAVAILABLE",
        _ => "RULING_CHECK_UNAVAILABLE",
    };
    (
        75,
        code,
        "Рішення щодо документа спершу перевіряється в податковій",
    )
}

const BEHIND: (i32, &str, &str) = (75, "RULING_ANSWER_BEHIND", "її відповідь запізнюється");
const HELD_THERE: &str = "NOT_ACCEPTED_BUT_TAX_SERVICE_HOLDS_IT";
const UNPROVEN: &str = "NOT_ACCEPTED_RULING_UNPROVEN";

/// The tax service cannot be asked: every ruling, true or not, is refused "later" — nothing stored,
/// nothing provisional — through both entrances.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_link_down_no_ruling_is_stored() {
    for ruling in RULINGS {
        for (by, taken) in [(By::CommandLine, false), (By::Page, true)] {
            let (g, _) = held_for(ruling, taken).await;
            g.tax.last_chk_down(true);
            assert_ruling_refused(&g, (by, ruling, "DPS-SFN-2"), unavailable(ruling), None).await;
        }
    }
}

/// An answer that says nothing is no answer to a ruling. A definite refusal of the question itself is
/// one, and proves nothing: "not accepted" goes through unproven, the Warning naming the code —
/// otherwise a register the tax service has taken off its books could never be ruled on; "accepted"
/// is not confirmed by it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_that_says_nothing_stores_no_ruling() {
    for ruling in [ACCEPTED, "not-accepted-offline"] {
        let (g, _) = held_for(ruling, false).await;
        for how in [
            LastChkReply::CarrierStatus,
            LastChkReply::Coded(-3),
            LastChkReply::Coded(-4),
            LastChkReply::Undecodable,
            LastChkReply::Named("DPS-SOMEBODY-ELSES"), // cannot be opened, the number unknown
        ] {
            g.tax.answer_last_chk_in(0, how);
            let call = (By::CommandLine, ruling, "DPS-SFN-2");
            assert_ruling_refused(&g, call, unavailable(ruling), None).await;
        }
    }
    // The question refused with a definite code; the refusal of it is the tax service's Error row.
    for ruling in RULINGS {
        let (g, held) = held_for(ruling, false).await;
        let pool = g.app.db();
        let before = ledger(pool).await;
        g.tax.answer_last_chk_in(0, LastChkReply::Coded(-5));
        let (exit, said) = rule_by(&g, By::CommandLine, ruling, "DPS-SFN-2").await;
        // Once per document per run of the program, the document known by its content: a ledger made
        // in the same second as the last one holds the same document, and gets no row.
        let refused = audit_rows(pool, "TAX_SERVICE_REFUSED_QUESTION").await;
        assert!(refused.len() <= 1, "{ruling}: {refused:?}");
        assert!(ruling != RULINGS[0] || refused.len() == 1, "{ruling}");
        assert!(refused.iter().all(|row| row.1["code"] == -5), "{refused:?}");
        let unproven = audit_rows(pool, UNPROVEN).await;
        if ruling == ACCEPTED {
            assert_eq!(exit, 65, "{said}");
            assert!(said.contains("ACCEPTED_NOT_CONFIRMED"), "{said}");
            assert!(said.contains("code -5"), "why, for a person: {said}");
            assert_eq!(ledger(pool).await, before, "nothing changed");
            assert_eq!(audit_rows(pool, NOT_CONFIRMED).await.len(), 1);
            assert!(unproven.is_empty(), "{unproven:?}");
            continue;
        }
        assert_eq!(exit, 0, "{ruling}: {said}");
        assert_ne!(doc_state(pool, held).await, "SENDING", "{ruling}");
        assert_eq!(unproven.len(), 1, "{ruling}: {unproven:?}");
        assert_eq!(unproven[0].1["code"], -5, "{unproven:?}");
        prro::db::invariant_scan::assert_clean(pool).await;
    }
}

/// A true "not accepted": the tax service's latest check is what stands before the held document —
/// each of the three goes through, by either entrance, and nothing calls it unproven.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_true_not_accepted_ruling_goes_through() {
    for ruling in &RULINGS[1..] {
        for by in [By::CommandLine, By::Page] {
            let (g, held) = held_for(ruling, false).await;
            let pool = g.app.db();
            let (code, said) = rule_by(&g, by, ruling, "").await;
            assert_eq!(code, 0, "{by:?} {ruling}: {said}");
            assert_ne!(doc_state(pool, held).await, "SENDING", "{by:?} {ruling}");
            assert_eq!(audit_rows(pool, "OPERATOR_COMPLETION").await.len(), 1);
            assert!(audit_rows(pool, UNPROVEN).await.is_empty(), "{ruling}");
            prro::db::invariant_scan::assert_clean(pool).await;
        }
    }
}

/// The register's very first document, not taken: "no document of this register", in either of its
/// shapes, is what stands before it — the ruling is true.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_not_accepted_ruling_on_the_first_document_is_true_when_none_is_held() {
    for coded in [true, false] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        g.tax.drop_send_in(0);
        drive(&g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
        assert_eq!(node_mode(pool).await, "STOP_MODE", "fixture");
        let_the_window_pass(pool).await;
        g.tax.show_no_document(coded);
        let (code, said) = rule_by(&g, By::CommandLine, "not-accepted", "").await;
        assert_eq!(code, 0, "coded {coded}: {said}");
        assert_ne!(doc_state(pool, "online-open").await, "SENDING");
        assert!(audit_rows(pool, UNPROVEN).await.is_empty());
    }
}

/// An untrue "not accepted": the tax service holds the document. Refused, its number named, one
/// Warning row, nothing changed; the "accepted" ruling with that number then goes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrue_not_accepted_ruling_is_refused() {
    let refusal = (65, HELD_THERE, "Податкова має цей документ");
    for ruling in &RULINGS[1..] {
        for by in [By::CommandLine, By::Page] {
            let (g, held) = held_for(ruling, true).await;
            let pool = g.app.db();
            let number = g.tax.last_id.lock().unwrap().clone().expect("taken");
            assert_ruling_refused(&g, (by, ruling, ""), refusal, Some(HELD_THERE)).await;
            let row = &audit_rows(pool, HELD_THERE).await[0].1;
            assert_eq!(row["tax_service_last"], number.as_str(), "{row}");

            let (code, said) = rule_by(&g, by, ACCEPTED, &number).await;
            assert_eq!(code, 0, "{by:?}: {said}");
            assert_ne!(doc_state(pool, held).await, "SENDING", "{by:?} {ruling}");
        }
    }
}

/// The tax service's latest check is a LATER document of ours — the next one, or the one after it —
/// not the held one (`offline-sell-2`). Signed on top of it, it proves the tax service holds it: "not
/// accepted" is refused and the ledger stays. Its number is the later document's — not told as the
/// held one's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_not_accepted_ruling_under_a_later_document_on_top_of_it_is_refused() {
    let refusal = (65, HELD_THERE, "пізніший документ каси");
    for ruling in OFFLINE {
        for (by, later) in [
            (By::CommandLine, "offline-sell-3"),
            (By::Page, "offline-sell-4"),
        ] {
            let (g, held) = held_for(ruling, false).await;
            let pool = g.app.db();
            let later = stored_signed(pool, later).await;
            g.tax.show_content_as_latest("DPS-LATER", &later);
            assert_ruling_refused(&g, (by, ruling, ""), refusal, Some(HELD_THERE)).await;
            assert_eq!(doc_state(pool, held).await, "SENDING");
            let (_, said) = rule_by(&g, by, ruling, "").await;
            assert!(!said.contains("DPS-LATER"), "{said}");
            assert!(audit_rows(pool, UNPROVEN).await.is_empty());
        }
    }
}

/// The same later document, chained past the held one (CRAFTED: its link moved to the document
/// before the held one): it says nothing of the held one — the ruling goes through unproven, one
/// Warning row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_not_accepted_ruling_under_a_later_document_chained_past_it_goes_through() {
    for ruling in OFFLINE {
        let (g, held) = held_for(ruling, false).await;
        let pool = g.app.db();
        let later = stored_signed(pool, "offline-sell-3").await;
        sqlx::query(
            "UPDATE fiscal_documents SET previous_hash = \
                 (SELECT h.previous_hash FROM fiscal_documents h \
                    JOIN ingress_inbox i ON i.request_id = h.request_id \
                   WHERE i.idempotency_key = ? AND h.fiscal_number = ?) \
              WHERE fiscal_number = ? AND request_id = \
                 (SELECT request_id FROM ingress_inbox WHERE idempotency_key = 'offline-sell-3')",
        )
        .bind(held)
        .bind(FN)
        .bind(FN)
        .execute(pool)
        .await
        .unwrap();
        g.tax.show_content_as_latest("DPS-LATER", &later);
        let (code, said) = rule_by(&g, By::CommandLine, ruling, "").await;
        assert_eq!(code, 0, "{ruling}: {said}");
        assert_ne!(doc_state(pool, held).await, "SENDING", "{ruling}");
        assert_eq!(audit_rows(pool, UNPROVEN).await.len(), 1, "{ruling}");
        assert!(audit_rows(pool, HELD_THERE).await.is_empty(), "{ruling}");
    }
}

/// The tax service's answer is behind (an older document of ours; "no document" of a register with
/// a history, in either shape): "not accepted" is refused "later"; "accepted" is not confirmed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ruling_waits_out_an_answer_that_is_behind() {
    for ruling in RULINGS {
        for (behind, by) in [
            ("older", By::CommandLine),
            ("not-found", By::Page),
            ("empty", By::CommandLine),
        ] {
            let (g, _) = held_for(ruling, false).await;
            match behind {
                "older" => g.tax.show_as_latest("DPS-SFN-0"),
                empty => g.tax.show_no_document(empty == "not-found"),
            }
            let call = (by, ruling, "DPS-SFN-2");
            if ruling == ACCEPTED {
                let refusal = (65, "ACCEPTED_NOT_CONFIRMED", "Податкова не підтверджує");
                assert_ruling_refused(&g, call, refusal, Some(NOT_CONFIRMED)).await;
            } else {
                assert_ruling_refused(&g, call, BEHIND, None).await;
            }
        }
    }
}

/// The open cell: an answer that neither proves nor disproves a "not accepted" (here: a check that
/// is nothing of ours) — the ruling goes through as before, one Warning row naming what the answer
/// was. "Accepted" is not confirmed by it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_not_accepted_ruling_over_a_foreign_check_goes_through_with_a_warning() {
    for ruling in RULINGS {
        let (g, held) = held_for(ruling, false).await;
        let pool = g.app.db();
        let foreign = g.tax.show_a_foreign_check();
        if ruling == ACCEPTED {
            let refusal = (65, "ACCEPTED_NOT_CONFIRMED", "");
            let call = (By::CommandLine, ruling, "DPS-SFN-2");
            assert_ruling_refused(&g, call, refusal, Some(NOT_CONFIRMED)).await;
            continue;
        }
        let (code, said) = rule_by(&g, By::CommandLine, ruling, "").await;
        assert_eq!(code, 0, "{ruling}: {said}");
        assert_ne!(doc_state(pool, held).await, "SENDING", "{ruling}");
        let unproven = audit_rows(pool, UNPROVEN).await;
        assert_eq!(unproven.len(), 1, "{ruling}: {unproven:?}");
        assert_eq!(unproven[0].1["reading"], "Foreign", "{unproven:?}");
        assert_eq!(unproven[0].1["tax_service_last"], foreign, "{unproven:?}");
    }
}

/// "Accepted" is confirmed by the CONTENT of the check, under the number typed: a check that cannot
/// be opened proves nothing even under that number — "later"; our document shown under ANOTHER
/// number is not confirmed, both numbers named. Then the right content under the right number.
/// (The name is from before the content decided; a test is not renamed.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_ruling_is_confirmed_by_the_number_the_tax_service_shows() {
    for (fixture, by) in ACCEPTED_ON {
        let (g, held) = held_for(fixture, true).await;
        let number = g.tax.last_id.lock().unwrap().clone().expect("taken");
        let call = (by, ACCEPTED, number.as_str());
        g.tax.answer_last_chk_in(0, LastChkReply::Unopenable);
        assert_ruling_refused(&g, call, unavailable(ACCEPTED), None).await;
        // Nor does the number of another document of ours say anything without the content.
        let unopenable = LastChkReply::Named("DPS-SFN-0");
        g.tax.answer_last_chk_in(0, unopenable);
        let older = (by, ACCEPTED, "DPS-SFN-0");
        assert_ruling_refused(&g, older, unavailable(ACCEPTED), None).await;

        let signed = stored_signed(g.app.db(), held).await;
        g.tax.show_content_as_latest("DPS-OTHER-NUMBER", &signed);
        let page = format!("під №DPS-OTHER-NUMBER, а не під №{number}");
        for (by, named) in [(by, "DPS-OTHER-NUMBER"), (by, number.as_str())] {
            let refusal = (65, named, page.as_str());
            let call = (by, ACCEPTED, number.as_str());
            assert_ruling_refused(&g, call, refusal, Some(NOT_CONFIRMED)).await;
        }

        g.tax.show_content_as_latest(&number, &signed);
        let (code, said) = rule_by(&g, by, ACCEPTED, &number).await;
        assert_eq!(code, 0, "{by:?}: {said}");
        assert_ne!(doc_state(g.app.db(), held).await, "SENDING");
    }
}

/// An "accepted" is ruled here on an online document (the fixture of [`ACCEPTED`]) and on one the
/// drain holds, each through one entrance.
const ACCEPTED_ON: [(&str, By); 2] = [(ACCEPTED, By::CommandLine), (OFFLINE[0], By::Page)];

/// The tax service's latest check stands under the very number typed, opens, and is another
/// program's: it does not confirm OUR document under that number — whether the tax service took ours
/// or not. One Warning row beside the refusal's own says that the number and the content disagree,
/// the typed number naming the held document.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_check_under_the_typed_number_does_not_confirm_an_accepted_ruling() {
    const TYPED: &str = "DPS-SOMEBODY-ELSES";
    const DISAGREE: &str = "TAX_ANSWER_ID_CONTENT_DISAGREE";
    for (fixture, by) in ACCEPTED_ON {
        let (g, held) = held_for(fixture, false).await;
        let pool = g.app.db();
        assert_eq!(g.tax.show_a_foreign_check(), TYPED);
        let (before, mark) = (ledger(pool).await, audit_mark(pool).await);
        let (exit, said) = rule_by(&g, by, ACCEPTED, TYPED).await;
        match by {
            By::CommandLine => {
                assert_eq!(exit, 65, "{said}");
                assert!(said.contains("ACCEPTED_NOT_CONFIRMED"), "{said}");
            }
            By::Page => {
                assert_eq!(exit, 409, "{said}");
                assert!(said.contains("податкова має інший документ"), "{said}");
            }
        }
        assert!(said.contains(TYPED), "{said}");
        assert_eq!(ledger(pool).await, before, "{by:?}: nothing changed");
        assert_eq!(doc_state(pool, held).await, "SENDING");
        let warnings: Vec<String> = audit_since(pool, mark)
            .await
            .into_iter()
            .filter(|(_, severity)| severity == "WARNING")
            .map(|(event, _)| event)
            .collect();
        assert_eq!(warnings, [DISAGREE, NOT_CONFIRMED], "{by:?}");
        let row = &audit_rows(pool, DISAGREE).await[0].1;
        let refused = &audit_rows(pool, NOT_CONFIRMED).await[0].1;
        assert_eq!(row["kind"], "ID_OURS_CONTENT_UNKNOWN", "{row}");
        assert_eq!(row["id_names_document_lnd"], refused["lnd"], "{row}");
        assert_eq!(row["expected_server_fiscal_no"], TYPED, "{row}");
        assert_eq!(row["dps_last_chk_id"], TYPED, "{row}");
        assert_eq!(row["reading"], "foreign", "{row}");
    }
}

/// The same, and the check under the typed number is a code request of OURS: the row says so, not
/// that the content is nothing we know.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn our_code_request_under_the_typed_number_is_named_as_one() {
    use sha2::{Digest, Sha256};
    const TYPED: &str = "DPS-OUR-REQUEST";
    const REQUEST: &[u8] = b"<RQ V=\"1\"><C T=\"112\"/></RQ>";
    let (g, held) = held_for(ACCEPTED, false).await;
    let pool = g.app.db();
    // Granted before the register's first document.
    sqlx::query(
        "INSERT INTO chain_seed_transitions (fiscal_number, lnd_at_write, new_seed, source) \
         VALUES (?, 1, ?, 'T112')",
    )
    .bind(FN)
    .bind(&Sha256::digest(REQUEST)[..])
    .execute(pool)
    .await
    .unwrap();
    g.tax.show_content_as_latest(TYPED, &attached_cms(REQUEST));

    let (exit, said) = rule_by(&g, By::CommandLine, ACCEPTED, TYPED).await;
    assert_eq!(exit, 65, "{said}");
    assert!(said.contains("ACCEPTED_NOT_CONFIRMED"), "{said}");
    assert_eq!(doc_state(pool, held).await, "SENDING");

    let rows = audit_rows(pool, "TAX_ANSWER_ID_CONTENT_DISAGREE").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0].1;
    assert_eq!(row["reading"], "own_request", "{row}");
    assert_eq!(row["content_is"], "code_request", "{row}");
    assert_eq!(row["kind"], "ID_OURS_CONTENT_OTHER", "{row}");
}

/// What the ledger refuses by itself is refused before the question: a "not accepted" ruling while
/// an operator's resend is inside its window, and a ruling already carried out pressed again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_ledgers_own_refusals_come_before_the_question() {
    let ruling = "not-accepted-offline";
    let (g, _) = held_for(ruling, false).await;
    let pool = g.app.db();
    g.tax.drop_send_in(0);
    let press = ActionRequest::RetryDelivery {
        fiscal_number: FN.into(),
    };
    let channel = open_channel(&g, runner(&g)).await;
    let report = run_command(&g.config_path, press, None).await;
    channel.close().await;
    assert_eq!(report.exit_code, 75, "fixture: sent, no answer: {report:?}");
    let (asked, before) = (g.tax.last_chks(), ledger(pool).await);
    let (code, said) = rule_by(&g, By::CommandLine, ruling, "").await;
    assert_eq!(code, 65, "{said}");
    assert!(said.contains("still inside its window"), "{said}");
    assert_eq!(g.tax.last_chks(), asked, "nothing is asked");
    assert_eq!(ledger(pool).await, before, "nothing changed");

    let_the_window_pass(pool).await;
    let rid = pending_reservation_hex(pool).await;
    let again = ActionRequest::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id: rid,
        resolution: ruling.into(),
        accepted_fiscal_number: None,
        mac_seed: None,
    };
    let (code, said) = rule_by(&g, By::CommandLine, ruling, "").await;
    assert_eq!(code, 0, "{said}");
    let (asked, before) = (g.tax.last_chks(), ledger(pool).await);
    let channel = open_channel(&g, runner(&g)).await;
    let twice = run_command(&g.config_path, again, None).await;
    channel.close().await;
    assert_ne!(twice.exit_code, 0, "{twice:?}");
    assert_eq!(g.tax.last_chks(), asked, "nothing is asked");
    assert_eq!(ledger(pool).await, before, "pressed twice, ruled once");
    assert_eq!(audit_rows(pool, "OPERATOR_COMPLETION").await.len(), 1);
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
