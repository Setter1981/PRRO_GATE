//! A lost answer to the offline session's END is a hold like any other document of the delivery:
//! nobody is asked, no shift goes to manual reconciliation, the tax service is asked. `lastChk`
//! shows the END → accepted with the tax service's id; `lastChk` shows the document before it (the
//! last of the backlog) → the same stored bytes are sent again; anything else → the hold stays.
//! After the acceptance — the gateway's own, «Передати ще раз»'s or a person's ruling — the next
//! drain tick closes the session over the issued END, and the END goes on to `ACK`.
//!
//! Driven through the real ingress core, write path, drain, held resolver, boot, action runner and
//! admin page over a stub tax service that keeps what it took and, as the real one, reports the
//! register NOT online while it holds its offline session. Every scenario runs over a shift in each
//! state the END can meet: opened offline, opened online, closed offline, and closed offline with
//! the next shift opened beside it (a detached shift). Made-up names.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::panic::AssertUnwindSafe;

use drain_stop_common::*;
use futures::FutureExt;
use prro::operator_actions::{self, ActionReport, ActionRequest, Entry};
use prro::services::reconciliation::held_resolution::{
    HeldOutcome, HeldResolution, KeepReason, HELD_AUTO_RESOLVED_EVENT, HELD_NEEDS_A_PERSON_EVENT,
    HELD_RESOLVER_ACTOR,
};
use prro::services::reconciliation::RuntimeView;
use prro::transports::dps::channel::DpsChannel;
use sqlx::SqlitePool;

/// The shift(s) of the session when its END is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    /// Opened offline, still open (`OPENED_LOCAL_PENDING_DRAIN`).
    OpenedOffline,
    /// Opened online before the outage (`OPENED`).
    OpenedOnline,
    /// Opened and closed offline (`CLOSING_LOCAL_PENDING_DRAIN`).
    ClosedOffline,
    /// Closed offline, and the next shift opened beside it: the first is detached.
    Detached,
}

const SHAPES: [Shape; 4] = [
    Shape::OpenedOffline,
    Shape::OpenedOnline,
    Shape::ClosedOffline,
    Shape::Detached,
];

impl Shape {
    /// The states of the register's shifts, oldest first, until the finalize.
    fn undelivered(self) -> Vec<&'static str> {
        match self {
            Self::OpenedOffline => vec![OLPD],
            Self::OpenedOnline => vec!["OPENED"],
            Self::ClosedOffline => vec![CLPD],
            Self::Detached => vec![CLPD, OLPD],
        }
    }
    /// The same after a clean delivery.
    fn delivered(self) -> Vec<&'static str> {
        match self {
            Self::OpenedOffline | Self::OpenedOnline => vec!["OPENED"],
            Self::ClosedOffline => vec!["CLOSED"],
            Self::Detached => vec!["CLOSED", "OPENED"],
        }
    }
    /// Who sells in the current shift.
    fn cashier(self) -> &'static str {
        match self {
            Self::Detached => CASHIER_B,
            _ => CASHIER_A,
        }
    }
}

/// What became of the END whose answer never came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    /// The tax service took it.
    Taken,
    /// The request was lost on its way.
    NotTaken,
    /// Answered `-3`: the tax service could not store it.
    NotStored,
}

/// Where the service goes down and starts again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Restart {
    Never,
    /// Inside the END's first call.
    InsideTheSend,
    /// While the hold rests.
    WhileHeld,
    /// Inside the resend's call, the tax service having taken it.
    InsideTheResend,
    /// The END accepted, the session not finalized yet.
    AfterTheAcceptance,
    /// The session closed, the END not confirmed yet.
    AfterTheFinalize,
}

// ─── drivers ─────────────────────────────────────────────────────────────────

/// A register whose offline session of `shape` waits for the drain, the link back: nothing of it
/// sent yet. Returns how many sends the drain makes before the END's.
async fn ready(shape: Shape) -> (Gateway, usize) {
    eprintln!("TRACE shape: {shape:?}");
    let g = gateway(match shape {
        Shape::Detached => Seam::Open,
        _ => Seam::Closed,
    })
    .await;
    g.tax.tell_the_session();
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
    assert_eq!(shift_states(g.app.db()).await, shape.undelivered());
    (g, before_the_end)
}

/// The END held: its gateway, its shape, the audit mark before the drain, the END's send number.
struct Held {
    g: Gateway,
    shape: Shape,
    mark: i64,
    end_send: usize,
}

impl Held {
    /// The number the stub gives an online document it took: that of the send.
    fn first_id(&self) -> String {
        format!("DPS-SFN-{}", self.end_send)
    }
    async fn restarted(self) -> Held {
        Held {
            g: self.g.restart().await,
            ..self
        }
    }
}

/// The drain delivers the backlog, and the END's answer is lost (`fate`), the service going down
/// where `restart` says: the END is held, no shift moved, nobody called.
async fn lose_the_end(shape: Shape, fate: Fate, restart: Restart) -> Held {
    eprintln!("TRACE the END's answer lost: {shape:?}, {fate:?}, {restart:?}");
    let (g, before_the_end) = ready(shape).await;
    let mark = audit_mark(g.app.db()).await;
    let end_send = g.tax.sends() + before_the_end;
    let held = if restart == Restart::InsideTheSend {
        g.tax.die_in_send(before_the_end, fate == Fate::Taken);
        let died = AssertUnwindSafe(drain_tick(&g)).catch_unwind().await;
        assert!(died.is_err(), "the service went down inside the END's call");
        g.restart().await
    } else {
        match fate {
            Fate::Taken => g.tax.lose_answer_in(before_the_end),
            Fate::NotTaken => g.tax.drop_send_in(before_the_end),
            Fate::NotStored => g.tax.reject_send_with(before_the_end, -3),
        }
        let ran = drain_tick(&g).await.expect("the drain tick");
        assert!(!ran.finalized());
        if restart == Restart::WhileHeld {
            g.restart().await
        } else {
            g
        }
    };
    let held = Held {
        g: held,
        shape,
        mark,
        end_send,
    };
    assert_eq!(held.g.tax.sends(), end_send + 1, "the END sent once");
    assert_held(&held).await;
    held
}

/// The hold as any document of the delivery rests: the END `SENDING`, the register stopped, the
/// session being delivered, every shift where it was; no shift escalated, no CRITICAL row.
async fn assert_held(h: &Held) {
    let pool = h.g.app.db();
    assert_eq!(end_state(pool).await, "SENDING", "the END held");
    assert_eq!(node_mode(pool).await, "STOP_MODE");
    assert_eq!(session_states(pool).await, vec!["DRAINING".to_string()]);
    assert_eq!(
        shift_states(pool).await,
        h.shape.undelivered(),
        "no shift moved"
    );
    assert_nobody_called(h).await;
}

/// No shift escalated and nothing CRITICAL recorded since the drain began.
async fn assert_nobody_called(h: &Held) {
    let pool = h.g.app.db();
    assert!(audit_rows(pool, HALTED).await.is_empty(), "no escalation");
    let critical: Vec<String> = audit_since(pool, h.mark)
        .await
        .into_iter()
        .filter(|(_, severity)| severity == "CRITICAL")
        .map(|(event, _)| event)
        .collect();
    assert!(critical.is_empty(), "nobody is called: {critical:?}");
}

/// One pass of the automatic held resolver, as the service's held-probe loop runs it.
async fn resolver_pass(g: &Gateway) -> HeldResolution {
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let resolution = g
        .app
        .resolve_held_for_fn(FN, &view)
        .await
        .expect("a resolver pass")
        .expect("something held");
    eprintln!("TRACE resolver: {resolution:?}");
    resolution
}

/// The END resent went with the first send's bytes.
fn assert_the_same_bytes(h: &Held) {
    let all = h.g.tax.envelopes.lock().unwrap();
    let (first, again) = (&all[h.end_send], &all[all.len() - 1]);
    assert_eq!(first.check_sign, again.check_sign, "the same bytes");
    assert_eq!(first.wire_hash(), again.wire_hash(), "the same envelope");
}

/// The END accepted and issued: `SENT` with the tax service's id, the register back to its
/// delivery; the session is not closed yet.
async fn assert_accepted(h: &Held, id: &str) {
    let pool = h.g.app.db();
    assert_eq!(end_state(pool).await, "SENT");
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT server_fiscal_no FROM fiscal_documents WHERE fiscal_number = ? \
           AND doc_type = 'OFFLINE_SESSION_END'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(stored.as_deref(), Some(id));
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(session_states(pool).await, vec!["DRAINING".to_string()]);
    assert_eq!(shift_states(pool).await, h.shape.undelivered());
}

/// The resolver settles the hold: an END the tax service took is accepted from `lastChk`, nothing
/// sent; one it does not have goes once more, the same bytes, and is accepted from the answer.
async fn settle(h: Held, fate: Fate, restart: Restart) -> Held {
    let mut h = h;
    let sends = h.g.tax.sends();
    let (id, sent) = match fate {
        Fate::Taken => (h.first_id(), 0),
        _ => (format!("DPS-SFN-{sends}"), 1),
    };
    let mut proof = match fate {
        Fate::Taken => "last_chk",
        _ => "resend_answer",
    };
    if fate != Fate::Taken {
        let_the_window_pass(h.g.app.db()).await;
    }
    if restart == Restart::InsideTheResend {
        assert_ne!(fate, Fate::Taken, "only such an END is sent again");
        h.g.tax.die_in_send(0, true);
        let died = AssertUnwindSafe(resolver_pass(&h.g)).catch_unwind().await;
        assert!(died.is_err(), "the service went down inside the resend");
        h = h.restarted().await;
        assert_held(&h).await;
        proof = "last_chk";
    }
    let r = resolver_pass(&h.g).await;
    assert_eq!(
        r.outcome,
        HeldOutcome::Accepted {
            server_fiscal_no: id.clone(),
            document_state: "SENT".into(),
        }
    );
    assert_eq!(h.g.tax.sends(), sends + sent, "{fate:?}: sends");
    if sent == 1 {
        assert_the_same_bytes(&h);
    }
    let pool = h.g.app.db();
    assert_accepted(&h, &id).await;
    // The gateway decided, not a person.
    let auto = audit_rows(pool, HELD_AUTO_RESOLVED_EVENT).await;
    assert_eq!(auto.len(), 1, "{auto:?}");
    assert_eq!(auto[0].1["proof"], proof, "{auto:?}");
    let actors: Vec<Option<String>> =
        sqlx::query_scalar("SELECT actor FROM audit_log WHERE event_type = 'OPERATOR_COMPLETION'")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(actors, vec![Some(HELD_RESOLVER_ACTOR.to_string())]);
    h
}

/// The delivery finishes by itself over the issued END: the next drain tick closes the session,
/// the register is online, every shift as a clean delivery leaves it; the END goes on to `ACK`; the
/// tax service's session is over; the register sells online.
async fn the_delivery_finishes(h: Held, restart: Restart) -> Held {
    let mut h = h;
    if restart == Restart::AfterTheAcceptance {
        h = h.restarted().await;
    }
    let sends = h.g.tax.sends();
    assert_eq!(tick(&h.g).await, (0, 0, true), "the next tick finalizes");
    assert_closed(&h).await;
    let finalized = audit_rows(h.g.app.db(), "OFFLINE_DRAIN_RECOVERED_FINALIZE").await;
    assert_eq!(finalized.len(), 1, "one finalize: {finalized:?}");
    assert!(audit_rows(h.g.app.db(), "OFFLINE_DRAIN_COMPLETED")
        .await
        .is_empty());
    if restart == Restart::AfterTheFinalize {
        h = h.restarted().await;
        assert_closed(&h).await;
    }
    converge(&h.g).await;
    assert_eq!(end_state(h.g.app.db()).await, "ACK");
    assert_eq!(h.g.tax.sends(), sends, "nothing more is sent");
    the_register_sells(&h).await;
    h
}

/// The session closed over the issued END, one END in all, the tax service told.
async fn assert_closed(h: &Held) {
    let pool = h.g.app.db();
    assert_eq!(session_states(pool).await, vec!["CLOSED".to_string()]);
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(shift_states(pool).await, h.shape.delivered());
    assert_eq!(
        projection(pool).await.0,
        *h.shape.delivered().last().unwrap()
    );
    let ends: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? \
           AND doc_type = 'OFFLINE_SESSION_END'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(ends, 1, "one END");
    assert!(!h.g.tax.holds_an_offline_session());
    let status = h.g.tax.status_rro(&fn_sign()).await.unwrap();
    assert!(status.online, "the tax service holds no session any more");
}

/// The online convergence, as the supervisor runs it (seven ticks at the most).
async fn converge(g: &Gateway) {
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    for _ in 0..7 {
        g.app
            .converge_online_for_fn(FN, &view)
            .await
            .expect("a convergence tick");
    }
}

/// A sale goes through online (in a new shift, when the session closed the last one); the ledger
/// is clean, nothing was registered twice.
async fn the_register_sells(h: &Held) {
    let cashier = h.shape.cashier();
    if h.shape == Shape::ClosedOffline {
        issue_online(&h.g, cashier, "SHIFT_OPEN", "after-open", NO_GOODS).await;
    }
    issue_online(&h.g, cashier, "SELL", "after-sell", CASH_SALE).await;
    h.g.tax.assert_nothing_registered_twice();
    prro::db::invariant_scan::assert_clean(h.g.app.db()).await;
}

/// One press of «Передати ще раз» through the service's runner.
async fn press(g: &Gateway) -> ActionReport {
    run(
        g,
        ActionRequest::RetryDelivery {
            fiscal_number: FN.into(),
        },
        "retry-delivery",
    )
    .await
}

/// A person's ruling on the resting hold, through the service's runner.
async fn rule(g: &Gateway, resolution: &str, number: Option<String>) -> ActionReport {
    let reservation_id = pending_reservation_hex(g.app.db()).await;
    run(
        g,
        ActionRequest::ResolveOperatorPending {
            fiscal_number: FN.into(),
            reservation_id,
            resolution: resolution.into(),
            accepted_fiscal_number: number,
            mac_seed: None,
        },
        "resolve-operator-pending",
    )
    .await
}

async fn run(g: &Gateway, request: ActionRequest, command: &'static str) -> ActionReport {
    let result = runner(g)
        .run_in_service(request.parse().unwrap(), Entry::ControlChannel)
        .await;
    let report = operator_actions::report(command, &result);
    eprintln!("TRACE {command}: {report:?}");
    report
}

// ─── probes ──────────────────────────────────────────────────────────────────

/// The states of the register's shifts, oldest first.
async fn shift_states(pool: &SqlitePool) -> Vec<String> {
    shift_rows(pool)
        .await
        .into_iter()
        .map(|(_, state)| state)
        .collect()
}

async fn end_state(pool: &SqlitePool) -> String {
    sqlx::query_scalar(
        "SELECT state FROM fiscal_documents WHERE fiscal_number = ? \
           AND doc_type = 'OFFLINE_SESSION_END'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .expect("the session's END")
}

// ─── 0. a clean delivery ──────────────────────────────────────────────────────

/// What every case below must come to: a delivery with nothing lost, over each shape.
#[tokio::test]
async fn a_clean_delivery_leaves_each_shape_as_the_cases_expect() {
    for shape in SHAPES {
        let (g, before_the_end) = ready(shape).await;
        let mark = audit_mark(g.app.db()).await;
        let end_send = g.tax.sends() + before_the_end;
        let (_, _, finalized) = tick(&g).await;
        assert!(finalized);
        assert_eq!(g.tax.sends(), end_send + 1, "the backlog and the END");
        let h = Held {
            g,
            shape,
            mark,
            end_send,
        };
        assert_eq!(end_state(h.g.app.db()).await, "ACK");
        assert_closed(&h).await;
        assert_nobody_called(&h).await;
        the_register_sells(&h).await;
    }
}

// ─── 1–3. the END's answer lost ───────────────────────────────────────────────

/// The whole way: lost, held, settled by the gateway, delivered — nobody called at any point.
async fn lost_and_delivered(shape: Shape, fate: Fate, restart: Restart) {
    let h = lose_the_end(shape, fate, restart).await;
    let h = settle(h, fate, restart).await;
    let h = the_delivery_finishes(h, restart).await;
    assert_nobody_called(&h).await;
}

/// Case 1. The tax service took the END: accepted from `lastChk`, nothing sent, the delivery
/// finishes by itself.
#[tokio::test]
async fn an_end_the_tax_service_took_is_accepted_and_the_delivery_finishes() {
    for shape in SHAPES {
        lost_and_delivered(shape, Fate::Taken, Restart::Never).await;
    }
}

/// Case 2. The tax service did not get the END, or could not store it (`-3`): `lastChk` shows the
/// backlog's last document, the same bytes are sent again, the delivery finishes by itself.
#[tokio::test]
async fn an_end_the_tax_service_does_not_have_is_sent_again_and_the_delivery_finishes() {
    for shape in SHAPES {
        lost_and_delivered(shape, Fate::NotTaken, Restart::Never).await;
    }
    lost_and_delivered(Shape::OpenedOffline, Fate::NotStored, Restart::Never).await;
}

/// Case 3. The END never left (the link refused before the request was written): held, nobody
/// called. While the tax service cannot be asked the register stays stopped — a session whose END
/// was minted is not interrupted — and nothing is sent. Once the link is back the END goes without
/// waiting out the window, and that first attempt is not one of the three.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_that_never_left_is_held_and_delivered_once_the_link_is_back() {
    use prro::services::offline_sync::drain_interrupt::{interrupt, Cause, NotInterrupted};
    let relay = accept_and_close_relay().await;
    for shape in SHAPES {
        let (g, before_the_end) = ready(shape).await;
        let mark = audit_mark(g.app.db()).await;
        let end_send = g.tax.sends() + before_the_end;
        g.tax.cut_link(before_the_end, Some(relay));
        let ran = drain_tick(&g).await.expect("the drain tick");
        assert!(!ran.finalized());
        g.tax.last_chk_down(true);
        let h = Held {
            g,
            shape,
            mark,
            end_send,
        };
        let pool = h.g.app.db();
        assert_eq!(h.g.tax.sends(), end_send, "the END never left");
        assert_held(&h).await;
        let evidence: (String, String) = sqlx::query_as(
            "SELECT submission_certainty, evidence_text FROM delivery_reservation \
             WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
        )
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(
            (evidence.0.as_str(), evidence.1.as_str()),
            ("SUBMITTED_UNKNOWN", "LocalHandshakeFailure"),
            "fixture"
        );

        let r = resolver_pass(&h.g).await;
        assert!(r.last_chk_not_asked, "{r:?}");
        assert!(
            matches!(
                r.outcome,
                HeldOutcome::Kept(KeepReason::Indeterminate { .. })
            ),
            "{r:?}"
        );
        assert_eq!(
            interrupt(pool, FN, Cause::HeldLastChkUnreachable)
                .await
                .unwrap(),
            Err(NotInterrupted::SessionEndMinted),
            "the known limit: stopped until the tax service answers"
        );
        assert_held(&h).await;

        h.g.tax.cut_link(0, None);
        h.g.tax.last_chk_down(false);
        for lost in 1..=2 {
            h.g.tax.drop_send_in(0);
            let r = resolver_pass(&h.g).await;
            assert!(
                matches!(
                    r.outcome,
                    HeldOutcome::Kept(KeepReason::ResendUnanswered { .. })
                ),
                "lost send {lost}: {r:?}"
            );
            let_the_window_pass(pool).await;
        }
        let r = resolver_pass(&h.g).await;
        let id = format!("DPS-SFN-{}", end_send + 2);
        assert_eq!(
            r.outcome,
            HeldOutcome::Accepted {
                server_fiscal_no: id.clone(),
                document_state: "SENT".into(),
            },
            "the attempt that never left is not counted"
        );
        assert_eq!(r.wire_attempts, 4);
        assert_accepted(&h, &id).await;
        let h = the_delivery_finishes(h, Restart::Never).await;
        assert_nobody_called(&h).await;
    }
}

// ─── 5. a restart at each point ───────────────────────────────────────────────

/// Case 5 (1). A restart does not change the end of an END the tax service took.
#[tokio::test]
async fn a_restart_does_not_change_the_end_of_an_end_taken() {
    for shape in SHAPES {
        for restart in [
            Restart::InsideTheSend,
            Restart::WhileHeld,
            Restart::AfterTheAcceptance,
            Restart::AfterTheFinalize,
        ] {
            lost_and_delivered(shape, Fate::Taken, restart).await;
        }
    }
}

/// Case 5 (2). Nor of one it did not take.
#[tokio::test]
async fn a_restart_does_not_change_the_end_of_an_end_not_taken() {
    for shape in SHAPES {
        for restart in [
            Restart::InsideTheSend,
            Restart::WhileHeld,
            Restart::InsideTheResend,
            Restart::AfterTheAcceptance,
            Restart::AfterTheFinalize,
        ] {
            lost_and_delivered(shape, Fate::NotTaken, restart).await;
        }
    }
}

// ─── the ticks over a resting hold ────────────────────────────────────────────

/// A drain tick over the resting END hold does nothing: the stopped register's tick is the usual
/// skip; with the register put to `GOING_ONLINE` by hand it is the skip every resting hold gets —
/// nothing sent, no shift escalated.
#[tokio::test]
async fn a_drain_tick_over_a_held_end_is_skipped_as_over_any_hold() {
    const HOLD_RESTS: &str = "OFFLINE_DRAIN_SKIPPED_HOLD_RESTS";
    for shape in SHAPES {
        let h = lose_the_end(shape, Fate::NotTaken, Restart::Never).await;
        let pool = h.g.app.db();
        let sends = h.g.tax.sends();
        assert_eq!(tick(&h.g).await, (0, 0, false));
        assert_held(&h).await;
        assert!(audit_rows(pool, HOLD_RESTS).await.is_empty());

        sqlx::query("UPDATE node_state SET mode = 'GOING_ONLINE' WHERE fiscal_number = ?")
            .bind(FN)
            .execute(pool)
            .await
            .unwrap();
        let before = ledger(pool).await;
        assert_eq!(tick(&h.g).await, (0, 0, false));
        assert_eq!(ledger(pool).await, before, "nothing changed");
        assert_eq!(audit_rows(pool, HOLD_RESTS).await.len(), 1);
        assert_nobody_called(&h).await;
        assert_eq!(h.g.tax.sends(), sends, "nothing sent");
    }
}

// ─── 6. a foreign tip ─────────────────────────────────────────────────────────

/// Case 6. `lastChk` shows a document that is neither the END nor the one before it, or cannot be
/// read: the hold is kept, nothing is sent — by the resolver or by «Передати ще раз» — and the hold
/// itself escalates nothing. The foreign document marks it for a person (once); an answer that
/// cannot be read is no verdict and marks nothing.
#[tokio::test]
async fn a_foreign_tip_or_an_unreadable_answer_keeps_a_held_end_for_a_person() {
    for shape in SHAPES {
        for readable in [true, false] {
            let h = lose_the_end(shape, Fate::NotTaken, Restart::Never).await;
            let pool = h.g.app.db();
            let_the_window_pass(pool).await;
            let foreign = h.g.tax.show_a_foreign_check();
            h.g.tax.last_chk_without_receipt(!readable);
            let sends = h.g.tax.sends();
            for _ in 0..2 {
                let actual_id = foreign.to_string();
                assert_eq!(
                    resolver_pass(&h.g).await.outcome,
                    HeldOutcome::Kept(match readable {
                        true => KeepReason::Foreign { actual_id },
                        false => KeepReason::Unreadable { actual_id },
                    })
                );
            }
            let marked = audit_rows(pool, HELD_NEEDS_A_PERSON_EVENT).await;
            // The rule now: only what the tax service SAID marks a hold; once.
            assert_eq!(marked.len(), usize::from(readable), "{marked:?}");
            if let Some((entity, _)) = marked.first() {
                assert_eq!(*entity, pending_reservation_hex(pool).await);
            }
            assert_held(&h).await;
            let report = press(&h.g).await;
            // An answer that cannot be read is no answer for a person either: "later" (G2).
            let exit = if readable { 65 } else { 75 };
            assert_eq!(report.exit_code, exit, "{report:?}");
            assert_eq!(h.g.tax.sends(), sends, "nothing sent");
            assert_held(&h).await;
        }
    }
}

/// `lastChk` is behind — an older document of ours, or "no document" in either of its shapes: the
/// held END waits, nothing is sent, nobody is called, the pass learnt nothing; «Передати ще раз» is
/// refused "the answer is behind". The next answer settles it and the delivery finishes (G4, G7).
#[tokio::test]
async fn an_answer_behind_leaves_a_held_end_waiting_and_calls_nobody() {
    for shape in SHAPES {
        for behind in ["older", "not-found", "empty"] {
            let h = lose_the_end(shape, Fate::NotTaken, Restart::Never).await;
            let pool = h.g.app.db();
            let_the_window_pass(pool).await;
            let latest = h.g.tax.accepted().last().unwrap().clone();
            match behind {
                "older" => h.g.tax.show_as_latest(&h.g.tax.accepted()[0].clone()),
                empty => h.g.tax.show_no_document(empty == "not-found"),
            }
            let sends = h.g.tax.sends();
            let r = resolver_pass(&h.g).await;
            assert!(
                matches!(
                    r.outcome,
                    HeldOutcome::Kept(KeepReason::AnswerBehind { .. } | KeepReason::NoChecks)
                ),
                "{behind}: {r:?}"
            );
            assert!(r.last_chk_not_asked, "{behind}: no answer for the drain");
            assert!(
                audit_rows(pool, HELD_NEEDS_A_PERSON_EVENT).await.is_empty(),
                "{behind}: nobody is called"
            );
            let report = press(&h.g).await;
            assert_eq!(report.exit_code, 75, "{behind}: {report:?}");
            assert!(
                report
                    .stderr
                    .join("\n")
                    .contains("DELIVERY_RETRY_ANSWER_BEHIND"),
                "{behind}: {report:?}"
            );
            assert_eq!(h.g.tax.sends(), sends, "{behind}: nothing sent");
            assert_held(&h).await;

            h.g.tax.last_chk_holds_none_no_more();
            h.g.tax.show_as_latest(&latest);
            let h = settle(h, Fate::NotTaken, Restart::Never).await;
            the_delivery_finishes(h, Restart::Never).await;
        }
    }
}

/// The supervisor's held-probe tick over a held END, `lastChk` answering with something that says
/// nothing (each kind): the END rests as while the tax service cannot be asked — stopped (its
/// session is not interrupted), nothing sent, no mark, nobody called; the next true answer settles
/// it and the delivery finishes by itself.
#[tokio::test]
async fn a_held_end_rests_through_every_answer_that_says_nothing() {
    use prro::runtime::supervisor::HeldProbeLoopForTesting;
    for shape in SHAPES {
        for (how, fate) in SAYS_NOTHING
            .into_iter()
            .zip([Fate::Taken, Fate::NotTaken].into_iter().cycle())
        {
            eprintln!("TRACE lastChk: {how:?}");
            let h = lose_the_end(shape, fate, Restart::Never).await;
            let pool = h.g.app.db();
            let_the_window_pass(pool).await;
            h.g.tax.answer_last_chk_in(0, how);
            let (sends, asked) = (h.g.tax.sends(), h.g.tax.last_chks());
            let mut held_loop = HeldProbeLoopForTesting::default();
            held_loop
                .tick(&h.g.app, &h.g.registry, &[FN.to_string()])
                .await;
            assert_eq!(
                (h.g.tax.sends(), h.g.tax.last_chks()),
                (sends, asked + 1),
                "{how:?}: asked once, nothing sent"
            );
            assert_held(&h).await;
            let marked = audit_rows(pool, HELD_NEEDS_A_PERSON_EVENT).await;
            assert!(marked.is_empty(), "{how:?}: {marked:?}");

            let h = settle(h, fate, Restart::Never).await;
            let h = the_delivery_finishes(h, Restart::Never).await;
            assert_nobody_called(&h).await;
        }
    }
}

// ─── 7. what still stops the register for a person ────────────────────────────

/// A definite refusal of the END before it had a number (`-5`; `session_end_refused.rs` is about
/// it): no shift moves, whatever shifts the session holds, and one press on the command line makes
/// the next END, which delivers them all.
#[tokio::test]
async fn a_refused_end_moves_no_shift_and_the_next_one_delivers_them() {
    for shape in SHAPES {
        let (g, before_the_end) = ready(shape).await;
        let pool = g.app.db();
        g.tax.reject_send_with(before_the_end, -5);
        assert!(!drain_tick(&g).await.unwrap().finalized());
        assert_eq!(end_state(pool).await, "REJECTED");
        assert_eq!(shift_states(pool).await, shape.undelivered(), "{shape:?}");
        assert_eq!(node_mode(pool).await, "GOING_ONLINE");
        assert!(audit_rows(pool, HALTED).await.is_empty());

        let report = press(&g).await;
        assert_eq!(report.exit_code, 0, "{shape:?}: {report:?}");
        assert_eq!(shift_states(pool).await, shape.delivered(), "{shape:?}");
        assert_eq!(session_states(pool).await, vec!["CLOSED".to_string()]);
        assert_eq!(node_mode(pool).await, "ONLINE");
        prro::db::invariant_scan::assert_clean(pool).await;
    }
}

/// Case 7. An answer to the END that needs a person — a refusal the register cannot act on, one
/// whose verdict cannot be read, or another document's id (our own defect suspected; recorded as a
/// lost answer): every shift of the register goes to manual reconciliation in that tick, one
/// CRITICAL row each, as before; neither the resolver nor «Передати ще раз» sends anything there.
#[tokio::test]
async fn an_end_whose_answer_needs_a_person_escalates_every_shift() {
    const ANOTHER_ID: i32 = 0;
    for shape in SHAPES {
        for code in [-6, -12, -4, ANOTHER_ID] {
            let (g, before_the_end) = ready(shape).await;
            let pool = g.app.db();
            match code {
                ANOTHER_ID => g.tax.answer_another_id_in(before_the_end),
                code => g.tax.reject_send_with(before_the_end, code),
            }
            let ran = drain_tick(&g).await.expect("the drain tick");
            assert!(!ran.finalized());
            assert_eq!(
                shift_states(pool).await,
                vec![RMR; shape.undelivered().len()],
                "{shape:?} {code}: every shift"
            );
            assert_eq!(projection(pool).await.0, RMR);
            let halted = audit_rows(pool, HALTED).await;
            assert_eq!(halted.len(), shape.undelivered().len(), "{halted:?}");
            for (_, row) in &halted {
                assert_eq!(row["failure_class"], "session_end_not_sent", "{row}");
            }
            assert_eq!(session_states(pool).await, vec!["DRAINING".to_string()]);
            assert_eq!(end_state(pool).await, "SENDING", "{shape:?} {code}");

            let_the_window_pass(pool).await;
            let (sends, before) = (g.tax.sends(), ledger(pool).await);
            if code == ANOTHER_ID {
                let r = resolver_pass(&g).await;
                assert!(
                    matches!(r.outcome, HeldOutcome::NotEligible { .. }),
                    "{r:?}"
                );
            }
            assert_eq!(press(&g).await.exit_code, 64, "{shape:?} {code}");
            assert_eq!(tick(&g).await, (0, 0, false));
            assert_eq!(g.tax.sends(), sends, "nothing sent");
            assert_eq!(ledger(pool).await, before, "nothing changed");
        }
    }
}

// ─── 8–9. a person's ruling ───────────────────────────────────────────────────

/// Case 8. A person rules a held END "accepted" with the tax service's number: the delivery
/// finishes by itself, exactly as after the gateway's own acceptance. The number alone confirms
/// nothing: under it a check that cannot be opened is "later", another program's is refused.
#[tokio::test]
async fn an_accepted_ruling_on_a_held_end_finishes_the_delivery() {
    for shape in SHAPES {
        let h = lose_the_end(shape, Fate::Taken, Restart::Never).await;
        let id = h.first_id();
        let before = ledger(h.g.app.db()).await;
        h.g.tax.answer_last_chk_in(0, LastChkReply::Unopenable);
        let report = rule(&h.g, "accepted", Some(id.clone())).await;
        assert_eq!(report.exit_code, 75, "{report:?}");
        let another = attached_cms(b"<CHECK>of another program</CHECK>");
        h.g.tax.show_content_as_latest(&id, &another);
        let report = rule(&h.g, "accepted", Some(id.clone())).await;
        assert_eq!(report.exit_code, 65, "{report:?}");
        assert_eq!(ledger(h.g.app.db()).await, before, "nothing changed");
        h.g.tax.show_as_latest(&id);
        let report = rule(&h.g, "accepted", Some(id.clone())).await;
        assert_eq!(report.exit_code, 0, "{report:?}");
        assert_accepted(&h, &id).await;
        let h = the_delivery_finishes(h, Restart::Never).await;
        assert!(audit_rows(h.g.app.db(), HALTED).await.is_empty());
    }
}

/// Case 9. A person's "not accepted" of a held END is refused by its name, pointing to «Передати
/// ще раз» — on the command line and on the page — and changes nothing; the END is then delivered.
#[tokio::test]
async fn a_not_accepted_ruling_on_a_held_end_is_refused_and_changes_nothing() {
    use admin_ui_common::{post, send};
    for shape in SHAPES {
        let h = lose_the_end(shape, Fate::NotTaken, Restart::Never).await;
        let pool = h.g.app.db();
        let before = ledger(pool).await;
        let report = rule(&h.g, "not-accepted", None).await;
        assert_eq!(report.exit_code, 65, "{report:?}");
        let said = report.stderr.join("\n");
        assert!(said.contains("SESSION_END_ONLY_DELIVERED"), "{said}");
        assert!(said.contains("retry-delivery"), "{said}");
        assert_eq!(ledger(pool).await, before, "nothing changed");

        let router = admin_router(&h.g, runner(&h.g));
        let (cookie, csrf) = operator_actions_common::sign_in(&router).await;
        let reservation = pending_reservation_hex(pool).await;
        let r = send(
            &router,
            post(
                &format!("/kasa/{FN}/obsluhovuvannia/resolve-operator-pending"),
                Some(&cookie),
                &[
                    ("reservation_id", reservation.as_str()),
                    ("resolution", "not-accepted"),
                    ("csrf", csrf.as_str()),
                    ("confirm", "1"),
                ],
            ),
        )
        .await;
        assert_eq!(r.status.as_u16(), 409, "{}", r.body);
        assert!(
            r.body.contains(
                "Завершення офлайн-сесії не можна записати як не прийняте: його можна лише \
                 доставити. Натисніть «Передати ще раз». Нічого не змінено."
            ),
            "{}",
            r.body
        );
        assert_eq!(ledger(pool).await, before, "nothing changed");
        assert_held(&h).await;

        let h = settle(h, Fate::NotTaken, Restart::Never).await;
        the_delivery_finishes(h, Restart::Never).await;
    }
}

/// Case 9a, a KNOWN LIMIT (bd `PRRO_GATE-m76n`), pinned as it is today and to be turned when it is
/// fixed (the fuzzer, `harness_refused_end_outage`; the twin of `session_end_refused`'s END a
/// person ruled out). The tax service took the END and answered with a verdict that cannot be used: the shifts are in
/// manual reconciliation. A person rules it accepted, the tax service confirming: the END rests
/// `SENT`. Nothing moves the register from there: "resume delivery" passes over an END in `ACK`
/// only, the drain does nothing over a shift in manual reconciliation, and the online convergence,
/// which would confirm the END, works on a register that is `ONLINE`.
#[tokio::test]
async fn an_end_taken_behind_an_unusable_answer_and_ruled_accepted_rests_for_ever() {
    for shape in SHAPES {
        let (g, before_the_end) = ready(shape).await;
        let pool = g.app.db();
        g.tax.reject_send_with(before_the_end, -6);
        let ran = drain_tick(&g).await.expect("the drain tick");
        assert!(!ran.finalized());
        let id = "DPS-SFN-OF-THE-END";
        let sent = {
            let all = g.tax.envelopes.lock().unwrap();
            all.last().unwrap().check_sign.clone()
        };
        g.tax.hold(id, &sent);
        let report = rule(&g, "accepted", Some(id.into())).await;
        assert_eq!(report.exit_code, 0, "{shape:?}: {report:?}");

        let rests = || async {
            assert_eq!(end_state(pool).await, "SENT", "{shape:?}");
            assert_eq!(node_mode(pool).await, "GOING_ONLINE", "{shape:?}");
            assert_eq!(session_states(pool).await, vec!["DRAINING".to_string()]);
            assert_eq!(
                shift_states(pool).await,
                vec![RMR; shape.undelivered().len()],
                "{shape:?}"
            );
            prro::db::invariant_scan::assert_clean(pool).await;
        };
        rests().await;
        let sends = g.tax.sends();
        converge(&g).await;
        assert_eq!(tick(&g).await, (0, 0, false), "{shape:?}");
        minutes(&g, 10).await;
        rests().await;

        // Everything a person has for it, then a restart and the loops once more.
        let answers = pressed_over_a_dead_end(&g, shape.cashier(), "z-of-the-senior").await;
        let said: Vec<(&str, i32, &str)> = (answers.iter())
            .map(|(action, exit, named)| (action.as_str(), *exit, named.as_str()))
            .collect();
        let (z, pressed) = said.split_last().unwrap();
        assert_eq!(pressed, NO_WAY_OUT, "\nTRACE {shape:?}: {answers:?}");
        // The shift is not released: no ruling on a document of its own, or its own Z is there.
        assert!(
            z.1 == 422 && z.2.starts_with("SHIFT_RELEASE_"),
            "\nTRACE {shape:?}: {z:?}"
        );
        rests().await;
        let g = g.restart().await;
        minutes(&g, 10).await;
        let again = pressed_over_a_dead_end(&g, shape.cashier(), "z-after-a-restart").await;
        assert_eq!(again, answers, "{shape:?}: the same after a restart");
        let pool = g.app.db();
        assert_eq!(end_state(pool).await, "SENT", "{shape:?}");
        assert_eq!(node_mode(pool).await, "GOING_ONLINE", "{shape:?}");
        assert_eq!(session_states(pool).await, vec!["DRAINING".to_string()]);
        assert_eq!(
            shift_states(pool).await,
            vec![RMR; shape.undelivered().len()],
            "{shape:?}"
        );
        assert_eq!(g.tax.sends(), sends, "{shape:?}: nothing sent");
    }
}

/// `n` minutes of every supervisor loop.
async fn minutes(g: &Gateway, n: usize) {
    use prro::runtime::supervisor::{
        convergence_tick_for_testing, drain_tick_for_testing, probe_tick_for_testing,
        HeldProbeLoopForTesting,
    };
    const MINUTE: std::time::Duration = std::time::Duration::from_secs(60);
    let fns = [FN.to_string()];
    let mut held = HeldProbeLoopForTesting::default();
    for _ in 0..n {
        held.advance(MINUTE);
        let_the_window_pass(g.app.db()).await;
        probe_tick_for_testing(&g.app, &g.registry, &fns).await;
        g.app.advance_drain_backoff_for_testing(FN, MINUTE).await;
        drain_tick_for_testing(&g.app, &g.registry, &fns).await;
        held.tick(&g.app, &g.registry, &fns).await;
        convergence_tick_for_testing(&g.app, &g.registry, &fns).await;
    }
}

/// What each action answers: its exit code and the first code it names.
const NO_WAY_OUT: &[(&str, i32, &str)] = &[
    (
        "resume-delivery",
        64,
        "DELIVERY_RESUME_DOCUMENT_NOT_DELIVERABLE",
    ),
    ("retry-delivery", 64, "DELIVERY_RETRY_NOT_A_DRAIN_HOLD"),
    ("recheck-document", 64, "RECHECK_NOT_A_PROBE_ESCALATION"),
    // Exit 0: nothing is held.
    ("check-held", 0, ""),
    // These four: the mode is not one they work in.
    ("recheck-tip", 64, "GOING_ONLINE"),
    ("reset-stop-mode", 64, "GOING_ONLINE"),
    ("go-online", 64, "GOING_ONLINE"),
    ("go-offline", 64, "GOING_ONLINE"),
];

/// What a person can press over an END that rests `SENT` with the shifts in manual
/// reconciliation, and the senior cashier's Z: each one's exit code and the code it named.
async fn pressed_over_a_dead_end(
    g: &Gateway,
    cashier: &str,
    z_key: &str,
) -> Vec<(String, i32, String)> {
    use prro::db::repositories::cashier_roles::{replace_for_register, CashierRole};
    let pool = g.app.db();
    let fiscal_number = || FN.to_string();
    let reason = || "test".to_string();
    let document_id: String = sqlx::query_scalar(
        "SELECT lower(hex(document_id)) FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_END'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    let mut answers = Vec::new();
    for request in [
        ActionRequest::ResumeDelivery {
            fiscal_number: fiscal_number(),
        },
        ActionRequest::RetryDelivery {
            fiscal_number: fiscal_number(),
        },
        ActionRequest::RecheckDocument {
            fiscal_number: fiscal_number(),
            document_id,
        },
        ActionRequest::CheckHeld {
            fiscal_number: fiscal_number(),
        },
        ActionRequest::RecheckTip {
            fiscal_number: fiscal_number(),
        },
        ActionRequest::ResetStopMode {
            fiscal_number: fiscal_number(),
            reason: reason(),
        },
        ActionRequest::GoOnline {
            fiscal_number: fiscal_number(),
            reason: reason(),
        },
        ActionRequest::GoOffline {
            fiscal_number: fiscal_number(),
            reason: reason(),
            for_s: 3600,
        },
    ] {
        let command = request.command();
        let report = run(g, request, command).await;
        let said = report.stderr.join(" ");
        let named = said
            .split(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
            .find(|word| word.trim_matches('_').contains('_'))
            .unwrap_or("")
            .to_string();
        answers.push((command.to_string(), report.exit_code, named));
    }
    let senior = CashierRole {
        fiscal_number: fiscal_number(),
        cashier_id: cashier.into(),
        senior: true,
        dps_status: Some(1),
        matched_by: "SKI".into(),
        refreshed_at: "2026-12-09T20:00:00Z".into(),
    };
    replace_for_register(pool, FN, &[senior]).await.unwrap();
    let z = drive(g, cashier, "Z_REPORT", z_key, NO_GOODS).await;
    answers.push(("the senior's Z".into(), i32::from(z.status), z.code));
    answers
}

// ─── 10. «Передати ще раз» ─────────────────────────────────────────────────────

/// Case 10. «Передати ще раз» on a held END: one the tax service took is accepted, nothing sent;
/// one it does not have is sent — past the resolver's three attempts too — and accepted; the
/// delivery finishes by itself. The page offers the action.
#[tokio::test]
async fn the_operators_resend_of_a_held_end_finishes_the_delivery() {
    use admin_ui_common::{get, send};
    for shape in SHAPES {
        // Taken: asked first, nothing sent.
        let h = lose_the_end(shape, Fate::Taken, Restart::Never).await;
        let sends = h.g.tax.sends();
        let report = press(&h.g).await;
        assert_eq!(report.exit_code, 0, "{report:?}");
        assert!(
            report.stdout[0].contains(" sent=no_the_tax_service_already_had_it ")
                && report.stdout[0].contains(" doc_type=OFFLINE_SESSION_END "),
            "{report:?}"
        );
        assert_eq!(h.g.tax.sends(), sends, "nothing sent");
        assert_accepted(&h, &h.first_id()).await;
        the_delivery_finishes(h, Restart::Never).await;

        // Not taken, the resolver's attempts spent.
        let h = lose_the_end(shape, Fate::NotTaken, Restart::Never).await;
        let pool = h.g.app.db();
        let_the_window_pass(pool).await;
        for _ in 0..2 {
            h.g.tax.drop_send_in(0);
            resolver_pass(&h.g).await;
            let_the_window_pass(pool).await;
        }
        assert_eq!(
            resolver_pass(&h.g).await.outcome,
            HeldOutcome::Kept(KeepReason::ResendAttemptsSpent { used: 3 })
        );
        assert_held(&h).await;
        let router = admin_router(&h.g, runner(&h.g));
        let (cookie, _) = operator_actions_common::sign_in(&router).await;
        let page = send(
            &router,
            get(&format!("/kasa/{FN}/obsluhovuvannia"), Some(&cookie)),
        )
        .await;
        assert!(
            page.body.contains("/obsluhovuvannia/retry-delivery\""),
            "{}",
            page.body
        );
        let sends = h.g.tax.sends();
        let report = press(&h.g).await;
        assert_eq!(report.exit_code, 0, "{report:?}");
        assert!(
            report.stdout[0].contains(" sent=wire_attempt_4 "),
            "{report:?}"
        );
        assert_eq!(h.g.tax.sends(), sends + 1);
        assert_the_same_bytes(&h);
        assert_accepted(&h, &format!("DPS-SFN-{sends}")).await;
        the_delivery_finishes(h, Restart::Never).await;
    }
}

/// The register sells right after the finalize, before the END is confirmed: the convergence takes
/// the overtaken END to `ACK` all the same.
#[tokio::test]
async fn a_sale_before_the_ends_confirmation_does_not_strand_it() {
    let h = lose_the_end(Shape::OpenedOffline, Fate::Taken, Restart::Never).await;
    let h = settle(h, Fate::Taken, Restart::Never).await;
    assert_eq!(tick(&h.g).await, (0, 0, true));
    issue_online(&h.g, CASHIER_A, "SELL", "overtaking-sell", CASH_SALE).await;
    converge(&h.g).await;
    assert_eq!(end_state(h.g.app.db()).await, "ACK");
    the_register_sells(&h).await;
}
