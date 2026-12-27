//! A register the tax service no longer holds — `DEREGISTERED` (bd `PRRO_GATE-6ax5`): the one way
//! into the mode, no way out of it, and what the gateway does with such a register.

mod admin_ui_common;
mod common;
mod drain_stop_common;
mod operator_actions_common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use admin_ui_common::{get, send, visible_text};
use drain_stop_common::*;
use operator_actions_common::sign_in;
use prro::db::models::enums::{NodeMode, Protocol};
use prro::db::models::ids::DriverId;
use prro::db::tx::with_immediate;
use prro::operator_actions::{self, ActionRequest, Entry};
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::server::{router, IngressState};
use prro::services::deregistered::{self, Deregistration};
use serde_json::{json, Value};
use sqlx::SqlitePool;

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
        assert_eq!(payload["readings"], Value::Array(not_registered_twice()));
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
            deregistered::deregister_tx(tx, &gate, "4999999999", &not_registered_twice(), None)
                .await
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
            // The maintenance page compares what it read; `is_deregistered_on`, a read.
            (
                "bound",
                vec![
                    ("admin_ui/maintenance.rs".to_string(), 2),
                    (mover.clone(), 1),
                ],
            ),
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

/// `GET <path>` of the register's own listener.
async fn read(g: &Gateway, path: &str) -> (u16, Value) {
    let listener = router(IngressState {
        main_pool: g.app.db().clone(),
        secure_pool: g.app.db_secure().clone(),
        listener_fn: FN.to_string(),
        driver_id: DriverId::new("drv-test").unwrap(),
        protocol: Protocol::Rest,
        write_path: g.wp.clone(),
        key_valid_to: None,
        registry: None,
    });
    let answer = send(&listener, get(path, None)).await;
    let body = serde_json::from_str(&answer.body).expect("JSON");
    (answer.status.as_u16(), body)
}

/// Reading goes on: the reprint (of a document never delivered too), the X report, the question
/// about a request; the pages say what became of the documents and offer nothing to press.
#[tokio::test]
async fn reading_goes_on_and_the_pages_say_what_was_not_delivered() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    sqlx::query(
        "UPDATE fiscal_number_config SET org_name = 'ТОВ Тест', point_name = 'Крамниця', \
         org_address = 'м. Київ'",
    )
    .execute(pool)
    .await
    .unwrap();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "taken", CASH_SALE).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "left", CASH_SALE).await;
    let left: String = sqlx::query_scalar(
        "SELECT lower(hex(document_id)) FROM fiscal_documents \
         WHERE doc_type = 'SELL' AND state = 'OFFLINE_LOCAL_ACK'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let router = admin_router(&g, runner(&g));
    let (cookie, _) = sign_in(&router).await;
    let page = |path: String| {
        let (router, cookie) = (router.clone(), cookie.clone());
        async move {
            let r = send(&router, get(&path, Some(&cookie))).await;
            assert_eq!(r.status.as_u16(), 200, "{path}");
            r.body
        }
    };
    const MARK: &str = "не передано — касу знято з обліку";
    let receipt = format!("/kasa/{FN}/chek/{left}");
    assert!(!visible_text(&page(receipt.clone()).await).contains(MARK));

    deregister(&g).await;

    for path in [
        format!("/v1/print/{FN}?last=1"),
        format!("/v1/print/{FN}?doc={left}"),
        format!("/v1/request/{FN}?key=taken"),
        format!("/v1/request/{FN}?key=left"),
        format!("/v1/status/{FN}"),
    ] {
        let (status, body) = read(&g, &path).await;
        assert_eq!(status, 200, "{path}: {body}");
    }
    let x: CanonicalCommand = serde_json::from_str(&format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"X_REPORT","idempotency_key":"x","cashier_id":"{CASHIER_A}","department":null,"return_check_number":null,"payload":{NO_GOODS}}}"#
    ))
    .unwrap();
    let x = handle_command(
        &x,
        FN,
        DriverId::new("drv-test").unwrap(),
        Protocol::Rest,
        pool,
        g.app.db_secure(),
        &*g.wp,
    )
    .await;
    assert_eq!(x.http_status, 200);
    assert!(matches!(x.body, IngressBody::XReport(_)));

    assert!(visible_text(&page(receipt).await).contains(MARK));
    let taken: String = sqlx::query_scalar(
        "SELECT lower(hex(document_id)) FROM fiscal_documents WHERE doc_type = 'SELL' \
         AND state = 'ACK'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let taken = page(format!("/kasa/{FN}/chek/{taken}")).await;
    assert!(!visible_text(&taken).contains(MARK), "it was delivered");

    let maintenance = page(format!("/kasa/{FN}/obsluhovuvannia")).await;
    let says = visible_text(&maintenance);
    assert!(says.contains("ДПС зняла касу з обліку"), "{says}");
    assert!(says.contains("Не передано в ДПС документів: 2"), "{says}");
    assert!(maintenance.contains(&left), "each is named");
    let action = format!("action=\"/kasa/{FN}/obsluhovuvannia/");
    assert!(!maintenance.contains(&action), "no button");
    page(format!("/kasa/{FN}/zvit")).await;
}

/// Every action that would send or change something: exit 65, named, nothing written; the two that
/// only look are carried out.
#[tokio::test]
async fn every_action_but_the_two_that_only_look_is_refused_by_name() {
    let g = gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    go_offline(&g, 10).await;
    issue(&g, CASHIER_A, "SELL", "left", CASH_SALE).await;
    deregister(&g).await;
    let pool = g.app.db();
    let register = || FN.to_string();
    let reason = || "test".to_string();
    let id = || "ab".repeat(16);
    let adopt = |dry_run| ActionRequest::AdoptRegister {
        fiscal_number: register(),
        next_z_number: None,
        dry_run,
        resume_after_other_program: true,
    };
    let refused = [
        ActionRequest::ResetStopMode {
            fiscal_number: register(),
            reason: reason(),
        },
        ActionRequest::RecheckTip {
            fiscal_number: register(),
        },
        ActionRequest::RecheckDocument {
            fiscal_number: register(),
            document_id: id(),
        },
        ActionRequest::CheckHeld {
            fiscal_number: register(),
        },
        ActionRequest::ResolveOperatorPending {
            fiscal_number: register(),
            reservation_id: id(),
            resolution: "not-accepted".into(),
            accepted_fiscal_number: None,
            mac_seed: None,
        },
        ActionRequest::ResumeDelivery {
            fiscal_number: register(),
        },
        ActionRequest::RetryDelivery {
            fiscal_number: register(),
        },
        ActionRequest::GoOffline {
            fiscal_number: register(),
            reason: reason(),
            for_s: 3600,
        },
        ActionRequest::GoOnline {
            fiscal_number: register(),
            reason: reason(),
        },
        ActionRequest::RequestOfflineCodes {
            fiscal_number: register(),
            size: Some(10),
            di: 1,
        },
        adopt(false),
    ];
    let looks = [
        adopt(true),
        ActionRequest::CheckBeforeDeregistration {
            fiscal_number: register(),
        },
    ];
    let before = ledger(pool).await;
    let sent = g.tax.sends();
    for (action, is_refused) in refused
        .into_iter()
        .map(|a| (a, true))
        .chain(looks.into_iter().map(|a| (a, false)))
    {
        let command = action.command();
        let result = runner(&g)
            .run_in_service(action.parse().unwrap(), Entry::AdminPage)
            .await;
        let report = operator_actions::report(command, &result);
        let words = format!("{:?}{:?}", report.stdout, report.stderr);
        assert_eq!(
            words.contains("REGISTER_DEREGISTERED"),
            is_refused,
            "{command}: {words}"
        );
        if is_refused {
            assert_eq!(report.exit_code, 65, "{command}: {words}");
        }
        assert_eq!(ledger(pool).await, before, "{command} changes nothing");
    }
    assert_eq!(g.tax.sends(), sent);
    assert_eq!(node_mode(pool).await, "DEREGISTERED");
}

// ─── the ledger oracle ────────────────────────────────────────────────────────

/// The kinds of violation the oracle finds, each once.
async fn found(pool: &SqlitePool) -> BTreeSet<String> {
    prro::db::invariant_scan::scan(pool)
        .await
        .unwrap()
        .iter()
        .map(|v| {
            let text = format!("{v:?}");
            text.split(' ').next().unwrap().to_string()
        })
        .collect()
}

/// What nobody will ever finish on a deregistered register is no violation there — and is one on
/// the same ledger in every other mode, and on a register beside a deregistered one. Everything
/// else the oracle asks of a deregistered register as of any.
#[tokio::test]
async fn the_oracle_excuses_only_what_rests_on_a_deregistered_register() {
    for (kind, craft) in [
        (
            "StuckSending",
            "UPDATE fiscal_documents SET state = 'SENDING' WHERE lnd = 3",
        ),
        (
            "StuckNonTerminalDoc",
            "UPDATE fiscal_documents SET state = 'SIGNED' WHERE lnd = 3",
        ),
        (
            "OrphanedPendingDrainShift",
            "UPDATE fiscal_documents SET state = 'CANCELLED' WHERE doc_type = 'SHIFT_OPEN'",
        ),
    ] {
        let g = gateway(Seam::Closed).await;
        let pool = g.app.db();
        go_offline(&g, 10).await;
        issue(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
        issue(&g, CASHIER_A, "SELL", "sale", CASH_SALE).await;
        assert_eq!(found(pool).await, BTreeSet::new(), "fixture");
        sqlx::query(craft).execute(pool).await.unwrap();
        // Another register, deregistered: it excuses nothing of this one's.
        for insert in [
            "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES ('4999999999', '12345678', 'test')",
            "INSERT INTO node_state(fiscal_number, mode, shift_state, next_lnd) \
             VALUES ('4999999999', 'DEREGISTERED', 'CLOSED', 1)",
        ] {
            sqlx::query(insert).execute(pool).await.unwrap();
        }
        for mode in NodeMode::ALL {
            if *mode != NodeMode::Deregistered {
                sqlx::query("UPDATE node_state SET mode = ? WHERE fiscal_number = ?")
                    .bind(mode.as_str())
                    .bind(FN)
                    .execute(pool)
                    .await
                    .unwrap();
                assert!(found(pool).await.contains(kind), "{kind} in {mode:?}");
            }
        }
        let before = found(pool).await;
        deregister(&g).await;
        let mut excused = before.clone();
        excused.remove(kind);
        assert_eq!(found(pool).await, excused, "{kind}: it and nothing else");

        // Any other violation is one on this register too.
        sqlx::query(
            "UPDATE fiscal_documents SET state = 'ACK', server_fiscal_no = NULL WHERE lnd = 3",
        )
        .execute(pool)
        .await
        .unwrap();
        let after = found(pool).await;
        assert!(after.contains("AckWithoutServerFiscalNo"), "{after:?}");
    }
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
