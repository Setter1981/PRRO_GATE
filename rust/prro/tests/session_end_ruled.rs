//! The END of an offline session answered with a verdict the register cannot use (`-6`), then ruled
//! by a person (bd `PRRO_GATE-m76n`, `PRRO_GATE-pp16`). The answer stops the register and puts
//! every shift into manual reconciliation; the ruling — "accepted" or "not accepted" — returns the
//! shifts to their states before the stop and the delivery goes on: over the END taken the drain
//! finalizes, in place of the one ruled out another END is made — by a person's «Передати ще раз»
//! at once or by the drain an hour later.
//!
//! Driven through the real ingress core, write path, supervisor loops, action runner, boot and
//! admin page, over a shift in each state the END can meet. The ledger oracle is asked at every
//! step. Made-up names.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::time::Duration;

use drain_stop_common::*;
use prro::db::invariant_scan::assert_clean;
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::runtime::supervisor::{
    convergence_tick_for_testing, drain_tick_for_testing, probe_tick_for_testing,
    HeldProbeLoopForTesting,
};
use sqlx::SqlitePool;

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: i64 = 3600;
const REFUSED: &str = "OFFLINE_SESSION_END_REFUSED";
const SHIFT_STOPPED: &str = "SHIFT_REQUIRES_MANUAL_RECONCILIATION";
/// The number a person reads in the tax service's cabinet for the END it took.
const TAKEN_AS: &str = "DPS-SFN-OF-THE-END";

/// The shift(s) of the session when its END is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    OpenedOffline,
    OpenedOnline,
    ClosedOffline,
    /// Closed offline, and the next shift opened beside it.
    Detached,
}

const SHAPES: [Shape; 4] = [
    Shape::OpenedOffline,
    Shape::OpenedOnline,
    Shape::ClosedOffline,
    Shape::Detached,
];

impl Shape {
    /// The states of the register's shifts, oldest first, before the stop.
    fn undelivered(self) -> Vec<&'static str> {
        match self {
            Self::OpenedOffline => vec![OLPD],
            Self::OpenedOnline => vec!["OPENED"],
            Self::ClosedOffline => vec![CLPD],
            Self::Detached => vec![CLPD, OLPD],
        }
    }
    /// The same once the session is closed.
    fn delivered(self) -> Vec<&'static str> {
        match self {
            Self::OpenedOffline | Self::OpenedOnline => vec!["OPENED"],
            Self::ClosedOffline => vec!["CLOSED"],
            Self::Detached => vec!["CLOSED", "OPENED"],
        }
    }
    fn cashier(self) -> &'static str {
        match self {
            Self::Detached => CASHIER_B,
            _ => CASHIER_A,
        }
    }
}

// ─── drivers ─────────────────────────────────────────────────────────────────

/// The backlog of `shape` delivered and the END answered `-6`: the register stopped, every shift in
/// manual reconciliation, the END waiting for a person.
async fn end_answered_unusably(shape: Shape) -> Gateway {
    eprintln!("TRACE shape: {shape:?}");
    let g = gateway(match shape {
        Shape::Detached => Seam::Open,
        _ => Seam::Closed,
    })
    .await;
    g.tax.tell_the_session();
    g.tax.check_the_chain();
    if shape == Shape::OpenedOnline {
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open-1", NO_GOODS).await;
    }
    go_offline(&g, 16).await;
    if shape != Shape::OpenedOnline {
        issue(&g, CASHIER_A, "SHIFT_OPEN", "open-1", NO_GOODS).await;
    }
    issue(&g, CASHIER_A, "SELL", "sell-1", CASH_SALE).await;
    let before_the_end = match shape {
        // The BEGIN and the sale; with a shift opened in the session, its open.
        Shape::OpenedOnline => 2,
        Shape::OpenedOffline => 3,
        Shape::ClosedOffline => {
            issue(&g, CASHIER_A, "Z_REPORT", "z-1", NO_GOODS).await;
            4
        }
        Shape::Detached => {
            issue(&g, CASHIER_A, "Z_REPORT", "z-1", NO_GOODS).await;
            issue(&g, CASHIER_B, "SHIFT_OPEN", "open-2", NO_GOODS).await;
            issue(&g, CASHIER_B, "SELL", "sell-2", CASH_SALE).await;
            6
        }
    };
    link_back(&g).await;
    let pool = g.app.db();
    assert_eq!(shift_states(pool).await, shape.undelivered(), "fixture");
    g.tax.reject_send_with(before_the_end, -6);
    one_drain(&g).await;
    assert_eq!(ends(pool).await, ["SENDING"], "{shape:?}");
    assert_eq!(node_mode(pool).await, "STOP_MODE", "{shape:?}");
    assert_eq!(session_states(pool).await, ["DRAINING"], "{shape:?}");
    assert_eq!(
        shift_states(pool).await,
        vec![RMR; shape.undelivered().len()],
        "{shape:?}: every shift stopped"
    );
    let_the_window_pass(pool).await;
    g
}

/// The tax service took the END after all: `lastChk` shows it.
fn the_end_was_taken(g: &Gateway) {
    let sent = {
        let all = g.tax.envelopes.lock().unwrap();
        all.last().unwrap().check_sign.clone()
    };
    g.tax.hold(TAKEN_AS, &sent);
}

async fn one_drain(g: &Gateway) {
    g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// `n` minutes of every supervisor loop.
async fn minutes(g: &Gateway, n: usize) {
    let fns = [FN.to_string()];
    let mut held = HeldProbeLoopForTesting::default();
    for _ in 0..n {
        held.advance(MINUTE);
        let_the_window_pass(g.app.db()).await;
        probe_tick_for_testing(&g.app, &g.registry, &fns).await;
        one_drain(g).await;
        held.tick(&g.app, &g.registry, &fns).await;
        convergence_tick_for_testing(&g.app, &g.registry, &fns).await;
    }
}

async fn run(g: &Gateway, request: ActionRequest) -> ActionReport {
    let command = request.command();
    let result = runner(g)
        .run_in_service(request.parse().unwrap(), Entry::AdminPage)
        .await;
    let report = operator_actions::report(command, &result);
    eprintln!("TRACE {command}: {report:?}");
    report
}

async fn rule(g: &Gateway, resolution: &str, number: Option<&str>) {
    let report = run(
        g,
        ActionRequest::ResolveOperatorPending {
            fiscal_number: FN.into(),
            reservation_id: pending_reservation_hex(g.app.db()).await,
            resolution: resolution.into(),
            accepted_fiscal_number: number.map(String::from),
            mac_seed: None,
        },
    )
    .await;
    assert_eq!(report.exit_code, 0, "{resolution}: {report:?}");
}

/// «Передати ще раз».
async fn press(g: &Gateway) -> ActionReport {
    let fiscal_number = FN.into();
    run(g, ActionRequest::RetryDelivery { fiscal_number }).await
}

/// «Продовжити передачу».
async fn resume(g: &Gateway) -> ActionReport {
    let fiscal_number = FN.into();
    run(g, ActionRequest::ResumeDelivery { fiscal_number }).await
}

/// The ruling's own transaction and no post-step after it: the process died between the two.
async fn rule_and_die(g: Gateway, accepted: bool) -> Gateway {
    use prro::db::repositories::delivery_reservation::OperatorResolution;
    use prro::services::reconciliation::operator_completion::complete_operator_resolution;
    let reservation: Vec<u8> = sqlx::query_scalar(
        "SELECT reservation_id FROM delivery_reservation WHERE apply_state = 'PENDING_APPLY'",
    )
    .fetch_one(g.app.db())
    .await
    .unwrap();
    let reservation = <[u8; 16]>::try_from(reservation).unwrap();
    prro::db::tx::with_immediate(g.app.db(), move |tx| {
        Box::pin(async move {
            let ruling = if accepted {
                OperatorResolution::Accepted {
                    fiscal_number: TAKEN_AS.into(),
                }
            } else {
                OperatorResolution::NotAccepted
            };
            complete_operator_resolution(tx, reservation, ruling)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .unwrap();
    g.restart().await
}

// ─── probes ──────────────────────────────────────────────────────────────────

/// The states of the register's shifts, oldest first.
async fn shift_states(pool: &SqlitePool) -> Vec<String> {
    shift_rows(pool).await.into_iter().map(|r| r.1).collect()
}

/// The states of the session's ENDs, oldest first.
async fn ends(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT state FROM fiscal_documents WHERE fiscal_number = ? \
           AND doc_type = 'OFFLINE_SESSION_END' ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The status's reasons, without the three the fixture always has, and the code of the refused END.
async fn shown(g: &Gateway) -> (Vec<String>, Option<i64>) {
    let status = prro::runtime::ingress::server::build_status(g.app.db(), FN, None)
        .await
        .unwrap();
    let fixture = ["NO_SIGNING_KEY", "NO_OFFLINE_CODES", "HEADER_INCOMPLETE"];
    let reasons = status.attention.into_iter();
    (
        reasons.filter(|r| !fixture.contains(&r.as_str())).collect(),
        status.offline_session.and_then(|s| s.end_refused_code),
    )
}

async fn page(g: &Gateway) -> String {
    use admin_ui_common::{get, send, visible_text};
    let router = admin_router(g, runner(g));
    let (cookie, _csrf) = operator_actions_common::sign_in(&router).await;
    let request = get(&format!("/kasa/{FN}/obsluhovuvannia"), Some(&cookie));
    let r = send(&router, request).await;
    assert_eq!(r.status.as_u16(), 200);
    visible_text(&r.body)
}

/// The ruling is in and the stop is over: the register waits for the drain, its shifts as they were
/// before the stop, the resume recorded once.
async fn assert_the_shifts_are_back(g: &Gateway, shape: Shape) {
    let pool = g.app.db();
    assert_eq!(shift_states(pool).await, shape.undelivered(), "{shape:?}");
    assert_eq!(
        projection(pool).await.0,
        *shape.undelivered().last().unwrap(),
        "{shape:?}"
    );
    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "{shape:?}");
    assert_eq!(session_states(pool).await, ["DRAINING"], "{shape:?}");
    assert_eq!(audit_rows(pool, RESUMED).await.len(), 1, "{shape:?}");
    let refused = audit_rows(pool, "DELIVERY_RESUME_REFUSED").await;
    assert!(refused.is_empty(), "{shape:?}: {refused:?}");
    assert_clean(pool).await;
}

/// The session closed, the register online, the shifts as a clean delivery leaves them; it sells.
async fn assert_it_works(g: &Gateway, shape: Shape) {
    let pool = g.app.db();
    assert_eq!(session_states(pool).await, ["CLOSED"], "{shape:?}");
    assert_eq!(node_mode(pool).await, "ONLINE", "{shape:?}");
    assert_eq!(shift_states(pool).await, shape.delivered(), "{shape:?}");
    assert!(!g.tax.holds_an_offline_session(), "{shape:?}");
    assert_eq!(shown(g).await, (vec![], None), "{shape:?}");
    if shape == Shape::ClosedOffline {
        issue_online(g, shape.cashier(), "SHIFT_OPEN", "after-open", NO_GOODS).await;
    }
    issue_online(g, shape.cashier(), "SELL", "after-sell", CASH_SALE).await;
    assert_eq!(doc_state(pool, "after-sell").await, "ACK", "{shape:?}");
    g.tax.assert_nothing_registered_twice();
    assert_clean(pool).await;
}

// ─── ruled "accepted" (bd `PRRO_GATE-m76n`) ───────────────────────────────────

/// The tax service took the END behind its unusable answer; a person rules it accepted. The shifts
/// return with the ruling, the next drain tick closes the session over the END already issued —
/// nothing more is sent — and the END goes on to `ACK`. A restart after the ruling changes nothing.
#[tokio::test]
async fn an_end_ruled_accepted_is_finalized_over_and_the_register_sells() {
    for shape in SHAPES {
        for restart in [false, true] {
            let mut g = end_answered_unusably(shape).await;
            the_end_was_taken(&g);
            rule(&g, "accepted", Some(TAKEN_AS)).await;
            assert_eq!(ends(g.app.db()).await, ["SENT"], "{shape:?}");
            assert_the_shifts_are_back(&g, shape).await;
            if restart {
                g = g.restart().await;
            }
            let sends = g.tax.sends();
            one_drain(&g).await;
            assert_eq!(session_states(g.app.db()).await, ["CLOSED"], "{shape:?}");
            minutes(&g, 3).await;
            assert_eq!(ends(g.app.db()).await, ["ACK"], "{shape:?}");
            assert_eq!(g.tax.sends(), sends, "{shape:?}: nothing more is sent");
            assert_it_works(&g, shape).await;
        }
    }
}

/// The post-step of an "accepted" ruling lost with the process: «Продовжити передачу» does it.
#[tokio::test]
async fn an_accepted_end_whose_post_step_was_lost_is_resumed_by_a_person() {
    for shape in SHAPES {
        let g = end_answered_unusably(shape).await;
        the_end_was_taken(&g);
        let g = rule_and_die(g, true).await;
        assert_eq!(
            shift_states(g.app.db()).await,
            vec![RMR; shape.undelivered().len()],
            "fixture"
        );
        assert_eq!(resume(&g).await.exit_code, 0, "{shape:?}");
        assert_the_shifts_are_back(&g, shape).await;
        minutes(&g, 3).await;
        assert_it_works(&g, shape).await;
    }
}

// ─── ruled "not accepted" (bd `PRRO_GATE-pp16`) ───────────────────────────────

/// A person rules the END "not accepted". The shifts return with the ruling; the status and the
/// page show the END as refused with its code and nothing else; «Передати ще раз» makes the next
/// END at once, and it closes the session.
#[tokio::test]
async fn an_end_ruled_out_is_made_again_at_once_by_a_person() {
    for shape in SHAPES {
        let g = end_answered_unusably(shape).await;
        rule(&g, "not-accepted", None).await;
        assert_eq!(ends(g.app.db()).await, [RMR], "{shape:?}");
        assert_the_shifts_are_back(&g, shape).await;
        assert_eq!(
            shown(&g).await,
            (vec![REFUSED.to_string()], Some(-6)),
            "{shape:?}"
        );
        let on_page = page(&g).await;
        assert!(on_page.contains("(код -6)"), "{on_page}");
        assert!(on_page.contains("Передати ще раз…"), "{on_page}");
        assert!(
            on_page.contains("не частіше ніж раз на годину"),
            "{on_page}"
        );

        let sends = g.tax.sends();
        let report = press(&g).await;
        assert_eq!(report.exit_code, 0, "{shape:?}: {report:?}");
        assert_eq!(g.tax.sends(), sends + 1, "{shape:?}");
        assert_eq!(ends(g.app.db()).await, [RMR, "ACK"], "{shape:?}");
        assert_it_works(&g, shape).await;
    }
}

/// Nobody presses anything: the drain makes the next END an hour after the ruling and not a minute
/// before; a restart in between changes nothing.
#[tokio::test]
async fn an_end_ruled_out_is_made_again_by_the_drain_an_hour_later() {
    for shape in SHAPES {
        let g = end_answered_unusably(shape).await;
        rule(&g, "not-accepted", None).await;
        let sends = g.tax.sends();
        end_refused_ago(g.app.db(), HOUR - 60).await;
        one_drain(&g).await;
        let g = g.restart().await;
        one_drain(&g).await;
        assert_eq!(ends(g.app.db()).await, [RMR], "{shape:?}: too early");
        assert_eq!(g.tax.sends(), sends, "{shape:?}: too early");
        assert_the_shifts_are_back(&g, shape).await;

        end_refused_ago(g.app.db(), HOUR).await;
        one_drain(&g).await;
        assert_eq!(ends(g.app.db()).await, [RMR, "ACK"], "{shape:?}");
        assert_it_works(&g, shape).await;
    }
}

/// The next END answered the same way and ruled the same way: a stop of its own, resumed on its own
/// evidence, and the third END closes the session.
#[tokio::test]
async fn the_next_end_may_be_answered_and_ruled_the_same_way() {
    for shape in SHAPES {
        let g = end_answered_unusably(shape).await;
        let pool = g.app.db();
        rule(&g, "not-accepted", None).await;
        g.tax.reject_send_with(0, -6);
        assert_ne!(press(&g).await.exit_code, 0, "{shape:?}");
        assert_eq!(node_mode(pool).await, "STOP_MODE", "{shape:?}");
        assert_eq!(ends(pool).await, [RMR, "SENDING"], "{shape:?}");
        let_the_window_pass(pool).await;
        rule(&g, "not-accepted", None).await;
        assert_eq!(shift_states(pool).await, shape.undelivered(), "{shape:?}");
        assert_eq!(audit_rows(pool, RESUMED).await.len(), 2, "{shape:?}");
        assert_eq!(press(&g).await.exit_code, 0, "{shape:?}");
        assert_eq!(ends(pool).await, [RMR, RMR, "ACK"], "{shape:?}");
        assert_it_works(&g, shape).await;
    }
}

/// The post-step of the ruling lost with the process: over the shift still in manual reconciliation
/// no END can be made, so the page neither offers «Передати ще раз» nor promises an hourly try, and
/// a press is refused by name with nothing changed. The drain's next pass returns the shifts, and
/// then the button is there and works.
#[tokio::test]
async fn the_page_offers_the_next_end_only_where_a_press_would_make_it() {
    for shape in SHAPES {
        let g = rule_and_die(end_answered_unusably(shape).await, false).await;
        let pool = g.app.db();
        assert_eq!(node_mode(pool).await, "GOING_ONLINE", "fixture");
        let reasons = [SHIFT_STOPPED, REFUSED].map(String::from).to_vec();
        assert_eq!(shown(&g).await, (reasons, Some(-6)), "{shape:?}");
        let on_page = page(&g).await;
        assert!(on_page.contains("(код -6)"), "{on_page}");
        assert!(!on_page.contains("Передати ще раз…"), "{on_page}");
        assert!(!on_page.contains("раз на годину"), "{on_page}");
        let before = (ledger(pool).await, g.tax.sends());
        let report = press(&g).await;
        assert_eq!(report.exit_code, 65, "{shape:?}: {report:?}");
        let said = report.stderr.join("\n");
        assert!(said.contains("DELIVERY_RETRY_NOT_PERMITTED"), "{said}");
        assert_eq!((ledger(pool).await, g.tax.sends()), before, "{shape:?}");

        one_drain(&g).await;
        assert_the_shifts_are_back(&g, shape).await;
        assert!(page(&g).await.contains("Передати ще раз…"), "{shape:?}");
        assert_eq!(press(&g).await.exit_code, 0, "{shape:?}");
        assert_it_works(&g, shape).await;
    }
}

// ─── an END nobody has decided ────────────────────────────────────────────────

/// CRAFTED: an END that stands and is not issued, or is in manual reconciliation with nobody's
/// ruling on it, with no hold on the wire: the delivery is not resumed over it.
#[tokio::test]
async fn the_delivery_is_not_resumed_over_an_end_nobody_decided() {
    const UNDECIDED: [(&str, &str); 3] = [
        (
            "signed, never sent",
            "state = 'SIGNED', server_fiscal_no = NULL",
        ),
        (
            "sent, not issued",
            "state = 'SENDING', server_fiscal_no = NULL",
        ),
        ("undecided", "state = 'REQUIRES_MANUAL_RECONCILIATION'"),
    ];
    for shape in SHAPES {
        let g = end_answered_unusably(shape).await;
        the_end_was_taken(&g);
        let g = rule_and_die(g, true).await;
        let pool = g.app.db();
        for (what, set) in UNDECIDED {
            let crafted =
                format!("UPDATE fiscal_documents SET {set} WHERE doc_type = 'OFFLINE_SESSION_END'");
            sqlx::query(&crafted).execute(pool).await.unwrap();
            let before = ledger(pool).await;
            let report = resume(&g).await;
            assert_ne!(report.exit_code, 0, "{shape:?}, {what}: {report:?}");
            let said = report.stderr.join("\n");
            assert!(
                said.contains("DELIVERY_RESUME_DOCUMENT_NOT_DELIVERABLE"),
                "{shape:?}, {what}: {said}"
            );
            assert_eq!(ledger(pool).await, before, "{shape:?}, {what}");
        }
    }
}
