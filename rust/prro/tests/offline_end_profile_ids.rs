//! Rehearsal 2026-12-15 — the offline session's END document (`OFFLINE_SESSION_END`) and its
//! `transport_trace` row carried the backend / transport profile ids `b` / `t`, while every other
//! document of the register, the session's BEGIN included, carried the register's own
//! (`dps-prro` / `grpc-cabinet-test`). The END is minted directly by the drain
//! (`backlog_drain::mint_session_end_prepared`, not `stage_acquire`), and it had the test labels
//! written in. Now it takes the register's binding from `node_state`, as every other document.
//!
//! One offline session through the ONE production write path on the console stand (a stub tax
//! service that accepts every document; nothing contacts a real server). The stand's own
//! `node_state` fixture labels ARE `b` / `t`, so the register is rebound first to what
//! `profile_bindings::ensure` gives a test register.

mod admin_ui_common;
mod common;
mod console_stand;

use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::runtime::RuntimeView;
use prro::transports::dps::dto::CheckSignBlob;
use serde_json::{json, Value};

const BACKEND: &str = "dps-prro";
const TRANSPORT: &str = "grpc-cabinet-test";

fn command(command_type: &str, idem: &str, payload: Value) -> CanonicalCommand {
    serde_json::from_value(json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": idem,
        "cashier_id": OPENER,
        "department": null,
        "return_check_number": null,
        "payload": payload,
    }))
    .expect("the command parses")
}

async fn answer(s: &Stand, cmd: &CanonicalCommand) -> String {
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
        IngressBody::Success(resp) => resp.document_state,
        other => panic!("{}: expected a success, got {other:?}", cmd.idempotency_key),
    }
}

#[tokio::test]
async fn the_end_of_an_offline_session_and_its_trace_carry_the_register_s_own_profile_ids() {
    let s = stand_with(false).await;
    sqlx::query(
        "UPDATE node_state SET backend_profile_id = ?, transport_profile_id = ? \
         WHERE fiscal_number = ?",
    )
    .bind(BACKEND)
    .bind(TRANSPORT)
    .bind(FN)
    .execute(s.db())
    .await
    .unwrap();

    let no_goods = json!({"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}});
    assert_eq!(
        answer(&s, &command("SHIFT_OPEN", "open", no_goods)).await,
        "ACK"
    );

    let codes: Vec<String> = (0..10).map(|i| format!("cOde-{i:02}_x")).collect();
    prro::admin::seed_dps_offline_codes(s.db(), FN, &codes)
        .await
        .expect("seed offline codes");
    prro::admin::go_offline(s.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
    let sale = json!({
        "direction": "SALE",
        "goods": [{"name": "Товар", "quantity_milli": 1000, "price_kopecks": 5000,
                   "tax_group_1": 2, "tax_group_2": 0, "article_code": 42}],
        "payments": [{"type": "CASH", "amount_kopecks": 5000}],
        "totals": {"sale_kopecks": 5000, "return_kopecks": 0},
    });
    assert_eq!(
        answer(&s, &command("SELL", "sale-offline", sale)).await,
        "OFFLINE_LOCAL_ACK"
    );

    // The link is back: the probe, then drain ticks until ONLINE — the END is minted, sent last.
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
    let mut mode = String::new();
    for tick in 0..3 {
        s.app
            .drain_offline_backlog_scheduled(FN, &view)
            .await
            .unwrap_or_else(|e| panic!("drain tick {tick}: {e:?}"));
        mode = sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(s.db())
            .await
            .unwrap();
        if mode == "ONLINE" {
            break;
        }
    }
    assert_eq!(
        mode, "ONLINE",
        "fixture: the drain brought the register back"
    );

    let end: (String, String, String) = sqlx::query_as(
        "SELECT state, backend_profile_id, transport_profile_id FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'OFFLINE_SESSION_END'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .expect("the session's END");
    assert_eq!(
        end,
        (
            "ACK".to_string(),
            BACKEND.to_string(),
            TRANSPORT.to_string()
        ),
        "the END carries the register's own binding"
    );

    // Every document of the register (SHIFT_OPEN, BEGIN, SELL, END) — one binding.
    let docs: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT doc_type, backend_profile_id, transport_profile_id FROM fiscal_documents \
         WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap();
    assert!(
        docs.iter().any(|(t, _, _)| t == "OFFLINE_SESSION_BEGIN"),
        "fixture: the session has its BEGIN: {docs:?}"
    );
    for (doc_type, backend, transport) in &docs {
        assert_eq!(
            (backend.as_str(), transport.as_str()),
            (BACKEND, TRANSPORT),
            "{doc_type}"
        );
    }

    // Every transport trace row of them, the END's included.
    let traces: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT d.doc_type, t.backend_profile_id, t.transport_profile_id \
         FROM transport_trace t JOIN fiscal_documents d ON d.document_id = t.document_id \
         WHERE d.fiscal_number = ?",
    )
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap();
    assert!(
        traces.iter().any(|(t, _, _)| t == "OFFLINE_SESSION_END"),
        "fixture: the END was sent: {traces:?}"
    );
    for (doc_type, backend, transport) in &traces {
        assert_eq!(
            (backend.as_str(), transport.as_str()),
            (BACKEND, TRANSPORT),
            "trace of {doc_type}"
        );
    }
}
