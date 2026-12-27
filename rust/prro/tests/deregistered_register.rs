//! A register the tax service no longer holds — `DEREGISTERED` (bd `PRRO_GATE-6ax5`): the one way
//! into the mode, no way out of it, and what the gateway does with such a register.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use drain_stop_common::*;
use prro::db::models::enums::NodeMode;
use prro::db::tx::with_immediate;
use prro::services::deregistered::{self, Deregistration};
use serde_json::{json, Value};
use sqlx::SqlitePool;

fn readings() -> Vec<Value> {
    vec![
        json!({ "at": "2026-12-27T08:00:00Z", "code": -13 }),
        json!({ "at": "2026-12-27T09:00:01Z", "code": -13 }),
    ]
}

/// The verdict's step: the gates, then the one transaction.
async fn deregister(g: &Gateway) -> Deregistration {
    let (_reconcile, gate) = g.app.deregistration_gates(FN).await;
    with_immediate(g.app.db(), move |tx| {
        Box::pin(async move {
            deregistered::deregister_tx(tx, &gate, FN, &readings(), Some("test")).await
        })
    })
    .await
    .unwrap()
}

/// `(severity, actor, payload)` of the register's rows of `kind`.
async fn rows_of_kind(pool: &SqlitePool, kind: &str) -> Vec<(String, Option<String>, Value)> {
    let raw: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT severity, actor, event_payload_json FROM audit_log \
         WHERE entity_type = 'node_state' AND entity_id = ? AND event_type = ? ORDER BY audit_id",
    )
    .bind(FN)
    .bind(kind)
    .fetch_all(pool)
    .await
    .unwrap();
    raw.into_iter()
        .map(|(s, a, p)| (s, a, serde_json::from_str(&p).unwrap()))
        .collect()
}

/// Everything of the state row but its mode and the moment of its change.
async fn rest_of_the_state(pool: &SqlitePool) -> String {
    sqlx::query_scalar(
        "SELECT shift_state || quote(current_shift_id) || quote(current_offline_session_id) \
             || next_lnd || quote(last_known_unsigned_xml_sha256) || next_z_report_number \
             || delivery_generation || quote(active_delivery_reservation_id) \
         FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

// ─── the mover ────────────────────────────────────────────────────────────────

/// From ANY mode: one Critical row with the mode before, the readings, and every document left
/// undelivered; nothing but the mode changes; the second call writes nothing.
#[tokio::test]
async fn from_every_mode_once_with_one_row_naming_what_stays_undelivered() {
    for mode in NodeMode::ALL {
        if *mode == NodeMode::Deregistered {
            continue;
        }
        let g = gateway(Seam::Closed).await;
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
        go_offline(&g, 10).await;
        issue(&g, CASHIER_A, "SELL", "off-1", CASH_SALE).await;
        let pool = g.app.db();
        sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
            .bind(mode.as_str())
            .bind(FN)
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(
            deregistered::undelivered(pool, FN).await.unwrap(),
            vec![],
            "{mode:?}: nothing is undelivered for this reason before"
        );
        let rest = rest_of_the_state(pool).await;

        let done = deregister(&g).await;

        assert_eq!(node_mode(pool).await, "DEREGISTERED");
        assert_eq!(rest_of_the_state(pool).await, rest, "{mode:?}");
        let undelivered = deregistered::undelivered(pool, FN).await.unwrap();
        let seen: Vec<(i64, &str, &str)> = undelivered
            .iter()
            .map(|d| (d.lnd, d.doc_type.as_str(), d.state.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                (2, "OFFLINE_SESSION_BEGIN", "OFFLINE_LOCAL_ACK"),
                (3, "SELL", "OFFLINE_LOCAL_ACK")
            ],
            "the acknowledged opening is not among them"
        );
        assert_eq!(
            done,
            Deregistration::Moved {
                mode_before: *mode,
                undelivered: undelivered.clone(),
            }
        );
        let written = rows_of_kind(pool, "REGISTER_DEREGISTERED").await;
        assert_eq!(written.len(), 1);
        let (severity, actor, payload) = &written[0];
        assert_eq!(severity, "CRITICAL");
        assert_eq!(actor.as_deref(), Some("test"));
        assert_eq!(payload["mode_before"], mode.as_str());
        assert_eq!(payload["readings"], Value::Array(readings()));
        assert_eq!(payload["undelivered_count"], 2);
        assert_eq!(
            payload["undelivered"],
            Value::Array(
                undelivered
                    .iter()
                    .map(|d| json!({
                        "document_id": d.document_id,
                        "lnd": d.lnd,
                        "doc_type": d.doc_type,
                        "state": d.state,
                    }))
                    .collect()
            )
        );

        assert_eq!(deregister(&g).await, Deregistration::AlreadyDeregistered);
        assert_eq!(
            rows_of_kind(pool, "REGISTER_DEREGISTERED").await.len(),
            1,
            "{mode:?}"
        );
    }
}

/// Only on the tax service's word, and only a register that has a state.
#[tokio::test]
async fn never_without_a_reading_and_nothing_for_a_register_without_a_state() {
    let g = gateway(Seam::Closed).await;
    let gate = g.app.acquire_fn_gate(FN).await;
    let err = with_immediate(g.app.db(), move |tx| {
        Box::pin(async move { deregistered::deregister_tx(tx, &gate, FN, &[], None).await })
    })
    .await
    .expect_err("no reading");
    let err = format!("{err:#}");
    assert!(err.contains("no reading was given"), "{err}");
    assert_eq!(node_mode(g.app.db()).await, "ONLINE");

    let gate = g.app.acquire_fn_gate("4999999999").await;
    let none = with_immediate(g.app.db(), move |tx| {
        Box::pin(async move {
            deregistered::deregister_tx(tx, &gate, "4999999999", &readings(), None).await
        })
    })
    .await
    .unwrap();
    assert_eq!(none, Deregistration::NoNodeState);
}

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The source holds ONE statement that writes the mode, called only by the mover and by the start's
/// repair of a lost state row; nobody else binds the mode's word to a statement. (What would write
/// OVER the mode is refused by the database: `migration_060_node_mode_deregistered`.)
#[test]
fn nothing_else_in_the_source_writes_the_mode() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_sources(&src, &mut files);
    let mut found: BTreeMap<&str, Vec<(String, usize)>> = BTreeMap::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let name = file
            .strip_prefix(&src)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        // The unit tests of a file set modes by hand.
        let code = text.split("\n#[cfg(test)]\nmod ").next().unwrap();
        let squashed: String = code
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .flat_map(|l| l.chars().filter(|c| !c.is_whitespace() && *c != '\\'))
            .collect();
        for (what, needle) in [
            ("sql", "SETmode='DEREGISTERED'"),
            ("setter", "set_mode_deregistered_tx("),
            ("bound", "NodeMode::Deregistered.as_str()"),
        ] {
            let n = squashed.matches(needle).count();
            if n > 0 {
                found.entry(what).or_default().push((name.clone(), n));
            }
        }
    }
    for list in found.values_mut() {
        list.sort();
    }
    let node_state = "db/repositories/node_state.rs".to_string();
    let mover = "services/deregistered.rs".to_string();
    assert_eq!(
        found,
        BTreeMap::from([
            // `is_deregistered_on`, a read.
            ("bound", vec![(mover.clone(), 1)]),
            // Its definition; `deregister_tx` and `reinstall_after_loss_tx`.
            ("setter", vec![(node_state.clone(), 1), (mover, 2)]),
            ("sql", vec![(node_state, 1)]),
        ])
    );
}

const CASH_RETURN: &str = r#"{"direction":"RETURN","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}],"payments":[{"type":"CASH","amount_kopecks":1500}],"totals":{"sale_kopecks":0,"return_kopecks":1500}}"#;

// ─── what the register answers ────────────────────────────────────────────────

/// Every document request: `422 REGISTER_DEREGISTERED`, the same for ever under the same key, a new
/// key too; nothing is minted and the tax service hears nothing. The status names the reason.
#[tokio::test]
async fn every_document_request_is_refused_for_good() {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    // Cash for the return: a request wrong by itself is told so first, on any register.
    issue_online(&g, CASHIER_A, "SELL", "cash", CASH_SALE).await;
    deregister(&g).await;
    let pool = g.app.db();
    let before = shift_and_documents(pool).await;
    let (sent, asked) = (g.tax.sends(), g.tax.last_chks());

    for (command, payload) in [
        ("SELL", CASH_SALE),
        ("RETURN", CASH_RETURN),
        ("SHIFT_OPEN", NO_GOODS),
        ("Z_REPORT", NO_GOODS),
        ("SHIFT_CLOSE", NO_GOODS),
    ] {
        let first = drive(&g, CASHIER_A, command, &format!("dead-{command}"), payload).await;
        assert_eq!(
            (first.status, first.code.as_str()),
            (422, "REGISTER_DEREGISTERED"),
            "{command}"
        );
        let new_key = drive(&g, CASHIER_A, command, &format!("new-{command}"), payload).await;
        assert_eq!(
            (new_key.status, new_key.code.as_str()),
            (422, "REGISTER_DEREGISTERED"),
            "{command}"
        );
        let repeat = drive(&g, CASHIER_A, command, &format!("dead-{command}"), payload).await;
        assert_eq!(
            (repeat.status, repeat.code.as_str()),
            (422, "INBOX_REJECTED"),
            "{command}: the refusal stays with the key"
        );
    }
    let after = shift_and_documents(pool).await;
    assert_eq!(after, before, "nothing was minted");
    assert_eq!((g.tax.sends(), g.tax.last_chks()), (sent, asked));

    let status = prro::runtime::ingress::server::build_status(pool, FN, None)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&status).unwrap()["node_mode"],
        "DEREGISTERED"
    );
    assert_eq!(
        status.attention,
        ["REGISTER_DEREGISTERED"],
        "the one reason, the fixture's own (no codes, no header) not beside it"
    );
}

async fn shift_and_documents(pool: &SqlitePool) -> (Vec<(String, String)>, Vec<String>) {
    let documents = sqlx::query_scalar(
        "SELECT lower(hex(document_id)) || state FROM fiscal_documents ORDER BY lnd",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    (shift_rows(pool).await, documents)
}

// ─── the start ────────────────────────────────────────────────────────────────

/// The state row lost, the ledger kept: the start puts the final mode back, not a block that a
/// recheck could lift.
#[tokio::test]
async fn a_lost_state_row_is_rebuilt_deregistered() {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "sale-1", CASH_SALE).await;
    deregister(&g).await;
    sqlx::query("DELETE FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .execute(g.app.db())
        .await
        .unwrap();

    let g = g.restart().await;

    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "DEREGISTERED");
    let rebuilt = rows_of_kind(pool, "BOOT_LEDGER_WITHOUT_NODE_STATE_DEREGISTERED").await;
    assert_eq!(rebuilt.len(), 1);
    assert_eq!(rebuilt[0].0, "CRITICAL");
    assert!(rows_of_kind(pool, "BOOT_LEDGER_WITHOUT_NODE_STATE_BLOCKED")
        .await
        .is_empty());

    // The next start finds it as it is and writes nothing about it.
    let g = g.restart().await;
    assert_eq!(node_mode(g.app.db()).await, "DEREGISTERED");
    assert_eq!(
        rows_of_kind(g.app.db(), "BOOT_LEDGER_WITHOUT_NODE_STATE_DEREGISTERED")
            .await
            .len(),
        1
    );
}
