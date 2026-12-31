//! What a register does while the tax service says "this register is not registered" (`-13`; bd
//! `PRRO_GATE-6ax5`, the operator's decisions of 2026-12-28 … 12-31: the tax service's production
//! server said so to every register for hours). The register keeps its mode; online it issues nothing;
//! it may work OFFLINE — by a person's order, or by itself where the config says so — and returns
//! online once the tax service says "registered". Only a person ends it.
//!
//! The readings themselves: `tests/registration_check.rs`; nothing is sent meanwhile:
//! `tests/suspicion_never_sends.rs`; a document of the drain answered `-13`:
//! `tests/not_registered_drain.rs`.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod not_registered_common;

use std::sync::atomic::Ordering;

use drain_stop_common::*;
use not_registered_common::*;
use prro::operator_actions::ActionRequest;
use prro::runtime::supervisor::{
    auto_z_tick_for_testing, drain_tick_for_testing, probe_tick_for_testing,
};
use prro::services::offline_sync::{collector_wish, offline_hold};
use prro_telemetry_contract as contract;

const NOT_ENTERED: &str = "AUTO_GO_OFFLINE_NOT_ENTERED";
const BY_ITSELF: &str = "\n[offline]\nauto_enter_on_not_registered = true\n";

fn go_offline_for(for_s: u32) -> ActionRequest {
    ActionRequest::GoOffline {
        fiscal_number: FN.into(),
        reason: "the tax service says not registered".into(),
        for_s,
    }
}

fn go_online() -> ActionRequest {
    ActionRequest::GoOnline {
        fiscal_number: FN.into(),
        reason: "let us try".into(),
    }
}

fn deregister() -> ActionRequest {
    ActionRequest::Deregister {
        fiscal_number: FN.into(),
        i_am_sure: true,
    }
}

// ─── 1: no mode is moved ──────────────────────────────────────────────────────

/// The first "not registered" and the ones after it leave the register in its mode, whichever it is;
/// one Error row says that the suspicion began.
#[tokio::test]
async fn a_suspicion_moves_no_mode() {
    for mode in [
        "ONLINE",
        "GOING_OFFLINE",
        "OFFLINE",
        "GOING_ONLINE",
        "BLOCKED",
        "STOP_MODE",
        "CRYPTO_DEGRADED",
    ] {
        let mut s = register().await;
        s.put_in_mode(mode).await;
        let mark = audit_mark(s.pool()).await;
        s.suspected().await;
        s.asks_after(7_200).await;
        assert_eq!(s.mode().await, mode);
        let errors: Vec<String> = audit_since(s.pool(), mark)
            .await
            .into_iter()
            .filter(|(_, severity)| severity == "ERROR")
            .map(|(event, _)| event)
            .collect();
        let selling = !["BLOCKED", "STOP_MODE", "CRYPTO_DEGRADED"].contains(&mode);
        let said = match selling {
            true => "REGISTRATION_NOT_CONFIRMED",
            false => "REGISTRATION_NOT_CONFIRMED_OVER_STOP",
        };
        assert_eq!(errors, [said], "{mode}: once per suspicion");
    }
}

// ─── 3: what is issued ────────────────────────────────────────────────────────

/// An `OFFLINE` register works on as in any offline: the session's BEGIN, a sale, a return, service
/// cash, the Z, the next shift beside the closing one and its sale. Nothing is sent and no codes are
/// asked for. After "registered" everything is delivered in its order.
#[tokio::test]
async fn an_offline_register_works_on_under_a_suspicion() {
    let mut s = register().await;
    go_offline(&s.g, 20).await;
    s.suspected().await;
    let sent = s.sent();
    for (command, idem, payload) in [
        ("SELL", "s-1", CASH_SALE),
        ("SELL", "s-2", CASH_SALE),
        ("RETURN", "r-1", CASH_RETURN),
        ("SERVICE_IN", "in-1", SERVICE_IN),
        ("Z_REPORT", "z-1", NO_GOODS),
        ("SHIFT_OPEN", "open-2", NO_GOODS),
        ("SELL", "s-3", CASH_SALE),
    ] {
        issue(&s.g, CASHIER_A, command, idem, payload).await;
        s.clean().await;
    }
    s.minutes(3).await;
    assert_eq!(s.sent(), sent, "nothing is sent");
    assert_eq!(s.mode().await, "OFFLINE");
    assert_eq!(session_states(s.pool()).await, ["OPEN"]);

    s.confirmed().await;
    s.minutes(5).await;
    s.works_online_again().await;
    assert_eq!(doc_state(s.pool(), "s-3").await, "ACK");
}

/// An `ONLINE` one is refused before anything is minted, and the same key is served after
/// "registered".
#[tokio::test]
async fn an_online_document_is_refused_before_it_is_made() {
    let mut s = register().await;
    s.codes(10).await;
    s.suspected().await;
    let before = s.minted().await;
    for idem in ["a", "a", "b"] {
        assert_eq!(s.sell(idem).await, told(503, "NODE_BLOCKED"));
    }
    let z = drive(&s.g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
    assert_eq!((z.status, z.code.as_str()), (503, "NODE_BLOCKED"));
    assert_eq!(s.minted().await, before);
    assert_eq!(s.mode().await, "ONLINE");
    assert!(audit_rows(s.pool(), NOT_ENTERED).await.is_empty());
    s.clean().await;

    s.confirmed().await;
    assert_eq!(s.sell("a").await, told(200, "ACK"));
    s.clean().await;
}

/// The automatic Z of an `OFFLINE` register's shift over 24 h is taken under a suspicion.
#[tokio::test]
async fn the_automatic_z_of_an_offline_register_runs() {
    let mut s = register().await;
    go_offline(&s.g, 20).await;
    issue(&s.g, CASHIER_A, "SELL", "s-1", CASH_SALE).await;
    s.suspected().await;
    let opened_at = (chrono::Utc::now() - chrono::Duration::hours(25)).to_rfc3339();
    s.sql(&format!(
        "UPDATE fiscal_documents SET business_ts = '{opened_at}' WHERE doc_type = 'SHIFT_OPEN'"
    ))
    .await;
    auto_z_tick_for_testing(&s.g.app, &s.g.registry, &[FN.to_string()]).await;
    let issued = "SELECT COUNT(*) FROM fiscal_documents \
                  WHERE doc_type = 'Z_REPORT' AND state = 'OFFLINE_LOCAL_ACK'";
    assert_eq!(s.count(issued).await, 1);
    assert_eq!(s.mode().await, "OFFLINE");
    s.clean().await;
}

// ─── 4: going offline ─────────────────────────────────────────────────────────

/// A person's order takes a suspected `ONLINE` register offline, its term included; it sells there.
#[tokio::test]
async fn a_person_takes_a_suspected_register_offline() {
    let mut s = register().await;
    s.codes(20).await;
    s.suspected().await;
    let report = s.press(go_offline_for(7_200)).await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    assert_eq!(s.mode().await, "OFFLINE");
    let ordered = audit_rows(s.pool(), "ADMIN_GO_OFFLINE").await;
    assert_eq!(ordered.len(), 1);
    assert_eq!(ordered[0].1["hold_for_s"], 7_200);
    assert_eq!(s.sell("a").await, told(200, "OFFLINE_LOCAL_ACK"));
    s.clean().await;
}

/// The collector's wish too.
#[tokio::test]
async fn the_collector_takes_a_suspected_register_offline() {
    let mut s = register().await;
    s.codes(20).await;
    s.suspected().await;
    let mut advice = contract::Advice::default();
    advice.forced_offline.push(contract::ForcedOffline {
        fiscal_number: FN.into(),
        for_s: 3_600,
        wish: "w1".into(),
    });
    let now = chrono::Utc::now();
    assert!(collector_wish::answer(&runner(&s.g), &advice, now).await);
    let said = collector_wish::for_report(s.pool()).await.unwrap();
    assert_eq!(said[0].code, "DONE", "{said:?}");
    assert_eq!(s.mode().await, "OFFLINE");
    assert_eq!(s.sell("a").await, told(200, "OFFLINE_LOCAL_ACK"));
    s.clean().await;
}

/// By itself, where the config says so: the request that finds the register `ONLINE` under a
/// suspicion is served offline. The entry's row names the cause, no hold is set, and "registered"
/// returns the register.
#[tokio::test]
async fn a_register_goes_offline_by_itself_only_where_the_config_says_so() {
    let mut s = register_with(BY_ITSELF).await;
    s.codes(20).await;
    issue_online(&s.g, CASHIER_A, "SELL", "healthy", CASH_SALE).await;
    s.suspected().await;
    assert_eq!(s.mode().await, "ONLINE", "the next document takes it");
    let sent = s.sent();
    assert_eq!(s.sell("a").await, told(200, "OFFLINE_LOCAL_ACK"));
    assert_eq!(s.mode().await, "OFFLINE");
    assert_eq!(s.sent(), sent);
    let entered = audit_rows(s.pool(), "AUTO_GO_OFFLINE").await;
    assert_eq!(entered.len(), 1);
    let reason = entered[0].1["reason"].as_str().unwrap();
    assert!(reason.contains("not registered"), "{reason}");
    let holds = format!(
        "SELECT COUNT(*) FROM gateway_meta WHERE key = '{}'",
        offline_hold::key(FN)
    );
    assert_eq!(s.count(&holds).await, 0);
    s.clean().await;

    s.confirmed().await;
    s.minutes(3).await;
    s.works_online_again().await;
}

/// Where the register may not work offline it stays `ONLINE` and refuses as before; one row per
/// suspicion and reason, however many requests come.
#[tokio::test]
async fn an_entry_refused_is_said_once_per_suspicion_and_reason() {
    let mut s = register_with(BY_ITSELF).await;
    s.suspected().await;
    let refused = |rows: &[(String, serde_json::Value)]| -> Vec<String> {
        assert!(rows.iter().all(|(_, row)| row["trigger"] == REASON));
        let why = rows.iter().map(|(_, row)| row["why"].as_str().unwrap());
        why.map(str::to_string).collect()
    };
    for idem in ["a", "b", "a"] {
        assert_eq!(s.sell(idem).await, told(503, "NODE_BLOCKED"));
    }
    let rows = audit_rows(s.pool(), NOT_ENTERED).await;
    assert_eq!(refused(&rows), ["NO_OFFLINE_CODES"]);
    assert_eq!(s.mode().await, "ONLINE");

    s.codes(20).await;
    s.sql("UPDATE fiscal_number_config SET offline_enabled = 0")
        .await;
    for idem in ["c", "d"] {
        assert_eq!(s.sell(idem).await, told(503, "NODE_BLOCKED"));
    }
    let rows = audit_rows(s.pool(), NOT_ENTERED).await;
    assert_eq!(refused(&rows), ["NO_OFFLINE_CODES", "OFFLINE_NOT_ENABLED"]);
    assert!(session_states(s.pool()).await.is_empty());

    s.confirmed().await;
    s.suspected().await;
    assert_eq!(s.sell("e").await, told(503, "NODE_BLOCKED"));
    assert_eq!(audit_rows(s.pool(), NOT_ENTERED).await.len(), 3);
    s.clean().await;
}

// ─── 5: returning online ──────────────────────────────────────────────────────

/// Neither the probe nor a person returns a suspected register: the probe asks nothing, the person
/// is refused by name and the hold stays. "Registered" drops the hold ordered while the suspicion
/// stood; the register returns and delivers.
#[tokio::test]
async fn a_suspected_register_returns_only_after_registered() {
    let mut s = register().await;
    s.codes(20).await;
    s.suspected().await;
    s.press(go_offline_for(100 * 3_600)).await;
    assert_eq!(s.sell("a").await, told(200, "OFFLINE_LOCAL_ACK"));

    let report = s.press(go_online()).await;
    assert_eq!(report.exit_code, 65, "{report:?}");
    let said = words(&report);
    assert!(said.contains(REASON), "{said}");
    assert!(said.contains("check-registration"), "{said}");
    s.minutes(3).await;
    assert_eq!(s.mode().await, "OFFLINE");
    assert_eq!(s.says.status_asked.load(Ordering::SeqCst), 0);
    assert!(audit_rows(s.pool(), offline_hold::REMOVED).await.is_empty());

    s.confirmed().await;
    let removed = audit_rows(s.pool(), offline_hold::REMOVED).await;
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].1["why"], "REGISTRATION_CONFIRMED");
    assert_eq!(s.mode().await, "OFFLINE", "dropping it moves nothing");
    s.minutes(3).await;
    s.works_online_again().await;
}

/// With no hold at all the probe passes a suspected register by too, before any call.
#[tokio::test]
async fn the_probe_passes_a_suspected_register_by() {
    let mut s = register().await;
    go_offline(&s.g, 20).await;
    issue(&s.g, CASHIER_A, "SELL", "a", CASH_SALE).await;
    s.suspected().await;
    probe_tick_for_testing(&s.g.app, &s.g.registry, &[FN.to_string()]).await;
    assert_eq!(s.says.status_asked.load(Ordering::SeqCst), 0);
    assert_eq!(s.mode().await, "OFFLINE");

    s.confirmed().await;
    s.minutes(2).await;
    assert!(s.says.status_asked.load(Ordering::SeqCst) > 0);
    s.works_online_again().await;
}

/// A hold ordered BEFORE the suspicion has its own reason: "registered" does not touch it.
#[tokio::test]
async fn a_hold_ordered_before_the_suspicion_stays() {
    let mut s = register().await;
    s.codes(20).await;
    s.press(go_offline_for(100 * 3_600)).await;
    assert_eq!(s.sell("a").await, told(200, "OFFLINE_LOCAL_ACK"));
    s.suspected().await;
    s.confirmed().await;
    s.minutes(3).await;
    assert!(audit_rows(s.pool(), offline_hold::REMOVED).await.is_empty());
    assert_eq!(s.mode().await, "OFFLINE", "held to the end of its term");
    assert_eq!(s.sell("b").await, told(200, "OFFLINE_LOCAL_ACK"));
    s.clean().await;
}

// ─── 6: caught on the way back ────────────────────────────────────────────────

/// The first "not registered" met the register `GOING_ONLINE`, its backlog not delivered: the drain's
/// tick sends nothing and puts it back `OFFLINE` in the same session, whatever the setting of the
/// automatic entry; it sells there.
#[tokio::test]
async fn a_register_on_its_way_back_goes_on_offline_in_its_own_session() {
    for extra in ["", BY_ITSELF] {
        let mut s = register_with(extra).await;
        go_offline(&s.g, 20).await;
        issue(&s.g, CASHIER_A, "SELL", "a", CASH_SALE).await;
        link_back(&s.g).await;
        s.suspected().await;
        let sent = s.sent();
        assert_eq!(s.sell("early").await.0, 503);
        drain_tick_for_testing(&s.g.app, &s.g.registry, &[FN.to_string()]).await;
        assert_eq!(s.mode().await, "OFFLINE");
        assert_eq!(session_states(s.pool()).await, ["OPEN"]);
        let rows = audit_rows(s.pool(), "OFFLINE_DRAIN_INTERRUPTED").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1["cause"], "not_registered");
        assert_eq!(rows[0].1["mode_from"], "GOING_ONLINE");
        assert_eq!(s.sell("b").await, told(200, "OFFLINE_LOCAL_ACK"));
        s.minutes(2).await;
        assert_eq!(s.sent(), sent);

        s.confirmed().await;
        s.minutes(4).await;
        s.works_online_again().await;
    }
}

// ─── 8: only a person ends it ─────────────────────────────────────────────────

/// Every refusal of a person's deregistration, then the action itself; the tax service's word alone —
/// the second `-13` two hours after the first — ends nothing.
#[tokio::test]
async fn only_a_person_finishes_a_register() {
    let mut s = register().await;
    let refused = |report: &prro::operator_actions::ActionReport, code: &str, exit: i32| {
        assert_eq!(report.exit_code, exit, "{report:?}");
        assert!(words(report).contains(code), "{report:?}");
    };
    let asked = |s: &Stand| s.says.info_asked.load(Ordering::SeqCst);

    let unasked = s.press(deregister()).await;
    refused(&unasked, "DEREGISTRATION_NOT_SUSPECTED", 65);
    assert_eq!(asked(&s), 0, "nothing to confirm: nothing asked");
    s.suspected().await;
    let before = asked(&s);
    let early = s.press(deregister()).await;
    refused(&early, "DEREGISTRATION_TOO_EARLY", 65);
    assert_eq!(asked(&s), before);

    s.asks_after(7_200).await;
    assert_eq!(s.mode().await, "ONLINE", "the second answer ends nothing");

    s.answers(Info::NoLink);
    let nobody = s.press(deregister()).await;
    refused(&nobody, "DEREGISTRATION_CHECK_UNAVAILABLE", 75);
    s.answers(Info::Code(-14));
    let other = s.press(deregister()).await;
    refused(&other, "DEREGISTRATION_CHECK_UNAVAILABLE", 75);
    assert!(s.shows_the_reason().await, "the suspicion stands");

    s.answers(Info::Holds);
    let holds = s.press(deregister()).await;
    refused(&holds, "REGISTER_IS_REGISTERED", 65);
    assert_eq!(s.mode().await, "ONLINE");
    assert!(!s.shows_the_reason().await, "a reading like any other");
    assert_eq!(s.sell("a").await, told(200, "ACK"));

    s.suspected().await;
    refused(&s.press(deregister()).await, "DEREGISTRATION_TOO_EARLY", 65);
    s.readings_age(3_601).await;
    let rows = audit_rows(s.pool(), "REGISTER_DEREGISTERED").await;
    assert!(rows.is_empty(), "{rows:?}");
    let done = s.press(deregister()).await;
    assert_eq!(done.exit_code, 0, "{done:?}");
    assert_eq!(s.mode().await, "DEREGISTERED");
    let actor: Option<String> = sqlx::query_scalar(
        "SELECT actor FROM audit_log WHERE event_type = 'REGISTER_DEREGISTERED'",
    )
    .fetch_one(s.pool())
    .await
    .unwrap();
    assert_eq!(actor.as_deref(), Some(prro::admin_ui::AUDIT_ACTOR));
    let again = s.press(deregister()).await;
    refused(&again, "REGISTER_DEREGISTERED", 65);
    s.clean().await;
}

/// Without "I am sure" the command is not a command.
#[test]
fn deregister_without_i_am_sure_is_refused() {
    let unsure = ActionRequest::Deregister {
        fiscal_number: FN.into(),
        i_am_sure: false,
    };
    assert!(unsure.parse().is_err());
}

// ─── 9: a register version 0.2.5 blocked ──────────────────────────────────────

/// What version 0.2.5 did at the first "not registered": `BLOCKED`, under the suspicion's own row.
async fn blocked_by_older_version(s: &Stand) {
    s.put_in_mode("BLOCKED").await;
    s.sql(
        "UPDATE audit_log SET event_payload_json = \
             json_set(event_payload_json, '$.mode_after', 'BLOCKED') \
         WHERE event_type = 'REGISTRATION_NOT_CONFIRMED'",
    )
    .await;
}

/// The start lets it out, the suspicion stays; and the register may be taken offline.
#[tokio::test]
async fn a_start_lets_out_a_register_an_older_version_blocked() {
    let mut s = register().await;
    s.codes(20).await;
    s.suspected().await;
    blocked_by_older_version(&s).await;
    let mut s = behind(s.g.restart().await).await;
    assert_eq!(s.mode().await, "ONLINE");
    assert!(s.shows_the_reason().await);
    let event = "REGISTRATION_BLOCK_OF_OLDER_VERSION_LIFTED";
    let rows = audit_rows(s.pool(), event).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1["mode_after"], "ONLINE");
    assert_eq!(s.sell("a").await, told(503, "NODE_BLOCKED"));
    s.press(go_offline_for(3_600)).await;
    assert_eq!(s.sell("a").await, told(200, "OFFLINE_LOCAL_ACK"));

    // The next start says nothing more.
    s = behind(s.g.restart().await).await;
    assert_eq!(audit_rows(s.pool(), event).await.len(), 1);
    assert_eq!(s.mode().await, "OFFLINE");
    s.confirmed().await;
    s.minutes(3).await;
    s.works_online_again().await;
}

/// Blocked while it was selling offline: it goes on there; blocked over a document whose answer was
/// lost: to the stop that document belongs to.
#[tokio::test]
async fn a_start_lets_out_to_where_the_register_belongs() {
    let mut offline = register().await;
    go_offline(&offline.g, 20).await;
    issue(&offline.g, CASHIER_A, "SELL", "a", CASH_SALE).await;
    offline.suspected().await;
    blocked_by_older_version(&offline).await;
    let mut offline = behind(offline.g.restart().await).await;
    offline.minutes(1).await;
    assert_eq!(offline.mode().await, "OFFLINE");
    assert_eq!(offline.sell("b").await, told(200, "OFFLINE_LOCAL_ACK"));

    let mut held = register().await;
    held.suspected().await;
    held.answers(Info::Holds);
    held.asks_after(600).await;
    held.g.tax.drop_send_in(0);
    held.g.tax.last_chk_down(true);
    drive(&held.g, CASHIER_A, "SELL", "held", CASH_SALE).await;
    assert_eq!(held.mode().await, "STOP_MODE", "fixture");
    held.g.tax.last_chk_down(false);
    held.answers(Info::Code(-13));
    held.asks_after(21_600).await;
    held.put_in_mode("BLOCKED").await;
    // 0.2.5 kept a stop; a register it blocked and then found holding: the block's row is newest.
    prro::db::repositories::audit_log::append(
        held.pool(),
        "node_state",
        FN,
        REASON,
        prro::db::models::enums::Severity::Error,
        None,
        Some(r#"{"mode_before":"OFFLINE","mode_after":"BLOCKED"}"#),
    )
    .await
    .unwrap();
    let mut held = behind(held.g.restart().await).await;
    assert_eq!(held.mode().await, "STOP_MODE");
    assert_eq!(doc_state(held.pool(), "held").await, "SENDING");

    for s in [&mut offline, &mut held] {
        s.confirmed().await;
        s.minutes(4).await;
        s.works_online_again().await;
    }
}
