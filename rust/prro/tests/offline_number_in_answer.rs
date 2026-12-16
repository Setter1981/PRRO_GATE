//! bd PRRO_GATE-bum (part 1) — a receipt issued OFFLINE is answered with its fiscal number.
//!
//! The answer to the register software used to carry `fiscal_id: null` for an offline receipt
//! although it has a fiscal number: the offline fiscal number — the code the tax service issued
//! in advance, stamped at sign into the signed `<MAC ID='…'>` and sent as `id_offline`
//! (`fiscal_documents.offline_dps_code`; NOT `offline_fiscal_no`, our ordinal of the code).
//! Now the answer carries it in `fiscal_id`, the receipt's business time in `fiscal_ts`, and
//! `issued_offline: true` — the first answer, a replay before the drain and a replay after it
//! alike. An online receipt is answered as before, and `GET /v1/status` still surfaces only
//! numbers the tax service confirmed.
//!
//! Everything runs through the ONE production write path (`handle_command` → inline) on the
//! console stand; its tax service is a stub that gives every accepted document a fresh number
//! of its own (so a drained offline receipt's tax-service id DIFFERS from its offline number
//! here — the answer must keep the offline number). Nothing contacts a real server.

mod admin_ui_common;
mod common;
mod console_stand;

use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::{DocumentId, DriverId};
use prro::db::repositories::fiscal_documents::{fetch_send_inputs_tx, return_reference_of};
use prro::db::tx::with_immediate;
use prro::runtime::ingress::dto::{CanonicalCommand, CanonicalResponse};
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::runtime::RuntimeView;
use prro::services::write_path::stage_send::build_send_envelope;
use prro::transports::dps::dto::CheckSignBlob;
use serde_json::{json, Value};

const TOTAL: u64 = 10_000;

fn goods_payload(direction: &str) -> Value {
    let (sale, ret) = if direction == "SALE" {
        (TOTAL, 0)
    } else {
        (0, TOTAL)
    };
    json!({
        "direction": direction,
        "goods": [{"name": "Товар", "quantity_milli": 1000, "price_kopecks": TOTAL,
                   "tax_group_1": 2, "tax_group_2": 0, "article_code": 42}],
        "payments": [{"type": "CASH", "amount_kopecks": TOTAL}],
        "totals": {"sale_kopecks": sale, "return_kopecks": ret},
    })
}

fn command(command_type: &str, idem: &str, reference: Value, payload: Value) -> CanonicalCommand {
    serde_json::from_value(json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": idem,
        "cashier_id": OPENER,
        "department": null,
        "return_check_number": reference,
        "payload": payload,
    }))
    .expect("the command parses")
}

fn no_goods() -> Value {
    json!({"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}})
}

/// POST one command as the register software does; the success answer (panics otherwise).
async fn answer(s: &Stand, cmd: &CanonicalCommand) -> CanonicalResponse {
    let r = handle_command(
        cmd,
        FN,
        DriverId::new(DRIVER).unwrap(),
        Protocol::Rest,
        s.app.db(),
        s.app.db_secure(),
        s.write_path.as_ref(),
    )
    .await;
    match r.body {
        IngressBody::Success(resp) => {
            assert_eq!(r.http_status, 200, "{resp:?}");
            resp
        }
        other => panic!("{}: expected a success, got {other:?}", cmd.idempotency_key),
    }
}

/// `(offline_dps_code, offline_fiscal_no, business_ts, state, server_fiscal_no)` of the
/// document answered as `resp`.
async fn row_of(
    s: &Stand,
    resp: &CanonicalResponse,
) -> (Option<String>, Option<i64>, String, String, Option<String>) {
    sqlx::query_as(
        "SELECT offline_dps_code, offline_fiscal_no, business_ts, state, server_fiscal_no \
         FROM fiscal_documents WHERE lower(hex(document_id)) = ?",
    )
    .bind(&resp.document_id)
    .fetch_one(s.db())
    .await
    .expect("the answered document")
}

/// The three values a replay must repeat.
fn identity(r: &CanonicalResponse) -> (Option<String>, Option<String>, bool) {
    (r.fiscal_id.clone(), r.fiscal_ts.clone(), r.issued_offline)
}

/// Assert `resp` is the answer for a receipt issued offline: its offline fiscal number, its
/// business time, the marker.
async fn assert_offline_answer(s: &Stand, resp: &CanonicalResponse, what: &str) {
    let (code, ordinal, business_ts, _, _) = row_of(s, resp).await;
    let code = code.unwrap_or_else(|| panic!("{what}: an offline document carries its code"));
    assert_eq!(resp.fiscal_id.as_deref(), Some(code.as_str()), "{what}");
    assert_ne!(
        resp.fiscal_id,
        ordinal.map(|n| n.to_string()),
        "{what}: never our ordinal"
    );
    // Its business time, in the one shape of the field (rehearsal 2026-12-15: it was answered
    // as stored, RFC 3339 with a fraction, while an online receipt's is `YYYY-MM-DD HH:MM:SS`).
    let business_at = chrono::DateTime::parse_from_rfc3339(&business_ts)
        .expect("business_ts is RFC 3339")
        .with_timezone(&chrono::Utc)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    assert_eq!(
        resp.fiscal_ts.as_deref(),
        Some(business_at.as_str()),
        "{what}"
    );
    assert_one_shape(resp, what);
    assert!(resp.issued_offline, "{what}");
}

/// `fiscal_ts` is `YYYY-MM-DD HH:MM:SS` (UTC), online and offline alike.
fn assert_one_shape(resp: &CanonicalResponse, what: &str) {
    let ts = resp
        .fiscal_ts
        .as_deref()
        .unwrap_or_else(|| panic!("{what}: fiscal_ts"));
    assert!(
        chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M:%S").is_ok(),
        "{what}: fiscal_ts {ts:?} is not YYYY-MM-DD HH:MM:SS"
    );
}

async fn go_offline_with_codes(s: &Stand) {
    let codes: Vec<String> = (0..20).map(|i| format!("cOde-{i:02}_x")).collect();
    prro::admin::seed_dps_offline_codes(s.db(), FN, &codes)
        .await
        .expect("seed offline codes");
    prro::admin::go_offline(s.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
}

/// The link is back: the probe (→ GOING_ONLINE), then drain ticks until ONLINE (at most 3).
async fn link_returns_and_drain(s: &Stand) {
    let b = s.registry.get(FN).expect("binding");
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    return_online_probe::run_tick_for_fn(s.db(), b.dps.as_ref(), FN, &fn_sign)
        .await
        .expect("probe tick");
    let view = RuntimeView {
        dps: b.dps.as_ref(),
        signing_ctx: &b.sign_ctx,
        fn_sign: &fn_sign,
    };
    for tick in 0..3 {
        s.app
            .drain_offline_backlog_scheduled(FN, &view)
            .await
            .unwrap_or_else(|e| panic!("drain tick {tick}: {e:?}"));
        let mode: String =
            sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
                .bind(FN)
                .fetch_one(s.db())
                .await
                .unwrap();
        if mode == "ONLINE" {
            return;
        }
    }
    panic!("the drain did not bring the register back ONLINE");
}

async fn last_server_fiscal_no(s: &Stand) -> Option<String> {
    prro::runtime::ingress::server::build_status(s.db(), FN, None)
        .await
        .expect("status")
        .last_server_fiscal_no
}

/// Sale, return (naming the offline sale by its offline number) and service cash issued
/// offline; the first answers, the replays before and after the drain; the online answer
/// and the status next to them.
#[tokio::test]
async fn an_offline_receipt_is_answered_with_its_offline_number_before_and_after_the_drain() {
    let s = stand_with(false).await;

    // ── online: unchanged ──
    answer(
        &s,
        &command("SHIFT_OPEN", "open-1", Value::Null, no_goods()),
    )
    .await;
    let online = answer(
        &s,
        &command("SELL", "sale-online", Value::Null, goods_payload("SALE")),
    )
    .await;
    let (code, _, _, state, sfn) = row_of(&s, &online).await;
    assert_eq!(
        (state.as_str(), code),
        ("ACK", None),
        "fixture: online sale"
    );
    let kvt1_at: Option<String> =
        sqlx::query_scalar("SELECT first_kvt1_at FROM fiscal_documents WHERE server_fiscal_no = ?")
            .bind(sfn.as_deref())
            .fetch_one(s.db())
            .await
            .unwrap();
    assert_eq!(
        identity(&online),
        (sfn.clone(), kvt1_at, false),
        "online: the tax service's number and confirmation time, marker off"
    );
    assert_one_shape(&online, "online sale");

    // ── offline: the first answers ──
    go_offline_with_codes(&s).await;
    let sale = answer(
        &s,
        &command("SELL", "sale-offline", Value::Null, goods_payload("SALE")),
    )
    .await;
    assert_eq!(sale.document_state, "OFFLINE_LOCAL_ACK");
    assert_offline_answer(&s, &sale, "offline sale").await;
    let sale_number = sale.fiscal_id.clone().expect("the offline sale's number");

    // A RETURN names the offline sale by the number the answer gave: accepted, kept as given.
    let ret = answer(
        &s,
        &command(
            "RETURN",
            "return-offline",
            json!(sale_number),
            goods_payload("RETURN"),
        ),
    )
    .await;
    assert_eq!(ret.document_state, "OFFLINE_LOCAL_ACK");
    assert_offline_answer(&s, &ret, "offline return").await;
    assert_ne!(
        ret.fiscal_id, sale.fiscal_id,
        "each receipt has its own number"
    );
    let ret_payload: String = sqlx::query_scalar(
        "SELECT payload_json FROM fiscal_documents WHERE lower(hex(document_id)) = ?",
    )
    .bind(&ret.document_id)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert_eq!(
        return_reference_of(&ret_payload).as_deref(),
        Some(sale_number.as_str())
    );
    let ret_doc = DocumentId::from_bytes(
        u128::from_str_radix(&ret.document_id, 16)
            .unwrap()
            .to_be_bytes(),
    );
    let inputs = with_immediate(s.db(), move |tx| {
        Box::pin(async move {
            fetch_send_inputs_tx(tx, ret_doc)
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .expect("read")
    .expect("the return");
    let envelope = build_send_envelope(&inputs, vec![1]).expect("envelope");
    assert_eq!(
        envelope.id_cancel, sale_number,
        "the drain tells the tax service which receipt is returned"
    );

    let service = answer(
        &s,
        &command(
            "SERVICE_IN",
            "cash-in-offline",
            Value::Null,
            json!({"direction": "SALE", "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}),
        ),
    )
    .await;
    assert_eq!(service.document_state, "OFFLINE_LOCAL_ACK");
    assert_offline_answer(&s, &service, "offline service cash").await;

    // The status still names only a number the tax service confirmed: the online sale's.
    assert_eq!(last_server_fiscal_no(&s).await, sfn);

    // ── the replay before the drain: the same three values ──
    let again = answer(
        &s,
        &command("SELL", "sale-offline", Value::Null, goods_payload("SALE")),
    )
    .await;
    assert_eq!(again.document_id, sale.document_id);
    assert_eq!(again.document_state, "OFFLINE_LOCAL_ACK");
    assert_eq!(identity(&again), identity(&sale), "replay before the drain");

    // ── the drain; the replay after it: still the same three values ──
    link_returns_and_drain(&s).await;
    let (_, _, _, state, drained_sfn) = row_of(&s, &sale).await;
    assert_eq!(state, "ACK", "fixture: the offline sale is confirmed");
    assert_ne!(
        drained_sfn, sale.fiscal_id,
        "fixture: this stub's tax service gave the drained sale an id of its own"
    );
    for (first, idem, cmd_type, reference, payload) in [
        (
            &sale,
            "sale-offline",
            "SELL",
            Value::Null,
            goods_payload("SALE"),
        ),
        (
            &ret,
            "return-offline",
            "RETURN",
            json!(sale_number),
            goods_payload("RETURN"),
        ),
    ] {
        let after = answer(&s, &command(cmd_type, idem, reference, payload)).await;
        assert_eq!(after.document_state, "ACK", "{idem}");
        assert_eq!(
            identity(&after),
            identity(first),
            "{idem}: replay after the drain"
        );
    }
    let online_again = answer(
        &s,
        &command("SELL", "sale-online", Value::Null, goods_payload("SALE")),
    )
    .await;
    assert_eq!(identity(&online_again), identity(&online), "online replay");
}

/// A shift opened and closed (Z) while offline: both go through the same answer path and are
/// answered with their own offline numbers.
#[tokio::test]
async fn an_offline_shift_open_and_z_are_answered_with_their_offline_numbers() {
    let s = stand_with(false).await;
    go_offline_with_codes(&s).await;

    let open = answer(
        &s,
        &command("SHIFT_OPEN", "open-off", Value::Null, no_goods()),
    )
    .await;
    assert_eq!(open.document_state, "OFFLINE_LOCAL_ACK");
    assert_offline_answer(&s, &open, "offline shift open").await;

    let z = answer(&s, &command("Z_REPORT", "z-off", Value::Null, no_goods())).await;
    assert_eq!(z.document_state, "OFFLINE_LOCAL_ACK");
    assert_offline_answer(&s, &z, "offline Z").await;
    assert_ne!(z.fiscal_id, open.fiscal_id);
}
