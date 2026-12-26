//! What a person watching a register sees: the counters and the reasons for attention on
//! `GET /v1/status/:fn` (`services::register_health`).
//!
//! `attention` is the list of reasons the register needs somebody — empty when it does not.
//! Working offline is not a reason.

use std::sync::Arc;

use prro::db::models::enums::{DocType, FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{DocumentId, DriverId, RequestId, ShiftId};
use prro::db::open_pool;
use prro::db::repositories::fiscal_documents as fd;
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::node_state;
use prro::db::repositories::shifts;
use prro::db::types::{DbDocumentId, DbShiftId};
use prro::runtime::ingress::seam::UnimplementedWritePath;
use prro::runtime::ingress::server::{router, IngressState};
use prro::services::register_health::{attention, counters, Counters};
use prro::services::time_budget::{FixedClock, OFFLINE_MONTH_MAX_SECONDS};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tower::ServiceExt;

const FN: &str = "4000000001";

async fn pool() -> (tempfile::TempDir, SqlitePool, ShiftId) {
    let dir = tempfile::tempdir().expect("tempdir");
    let main = open_pool(&dir.path().join("main.db"))
        .await
        .expect("open main");
    let shift = open_shift(&main).await;
    (dir, main, shift)
}

async fn open_shift(main: &SqlitePool) -> ShiftId {
    fn_repo::insert(
        main,
        &NewFnConfig {
            fiscal_number: FN.to_string(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: Some("ТОВ «Вигадана»".into()),
            point_name: Some("Кіоск".into()),
            org_address: Some("м. Умовне, вул. Вигадана, 1".into()),
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .expect("seed fn_config");
    let shift = ShiftId::new();
    use prro::db::tx::with_immediate;
    with_immediate(main, move |tx| {
        Box::pin(async move {
            shifts::insert_created_tx(tx, shift, FN, "ONLINE", "cashier-1", 0)
                .await
                .map_err(Into::into)
        })
    })
    .await
    .expect("insert shift");
    for (from, to) in [
        (ShiftState::Created, ShiftState::Opening),
        (ShiftState::Opening, ShiftState::Opened),
    ] {
        with_immediate(main, move |tx| {
            Box::pin(async move {
                shifts::transition(tx, shift, from, to)
                    .await
                    .map(|_| ())
                    .map_err(Into::into)
            })
        })
        .await
        .expect("shift transition");
    }
    node_state::upsert_initial(main, FN, NodeMode::Online, ShiftState::Opened, 1)
        .await
        .unwrap();
    sqlx::query("UPDATE node_state SET current_shift_id = ? WHERE fiscal_number = ?")
        .bind(DbShiftId(shift))
        .bind(FN)
        .execute(main)
        .await
        .unwrap();
    shift
}

/// What a stored document needs to be told apart by the report.
struct Doc<'a> {
    lnd: i64,
    doc_type: DocType,
    state: &'a str,
    /// RFC 3339, UTC.
    at: &'a str,
    server_fiscal_no: Option<&'a str>,
    offline_fiscal_no: Option<i64>,
    z_number: Option<i64>,
    payload: String,
}

async fn store(pool: &SqlitePool, shift: ShiftId, fiscal_number: &str, doc: Doc<'_>) {
    let new = fd::NewDocument {
        document_id: DocumentId::new(),
        request_id: RequestId::new(),
        fiscal_number: fiscal_number.to_string(),
        shift_id: Some(shift),
        offline_session_id: None,
        lnd: doc.lnd,
        doc_type: doc.doc_type,
        backend_profile_id: "b".into(),
        transport_profile_id: "t".into(),
        fs_mode: "ONLINE",
        business_ts: doc.at.into(),
        total_sum_kop: None,
        payload_json: doc.payload,
        payload_sha256_canonical: [0u8; 32],
        source_sha256: [0u8; 32],
        unsigned_xml_sha256: None,
        previous_hash: None,
        signed_by_cashier_id: None,
        signing_config_snapshot_id: None,
    };
    let id = new.document_id;
    fd::insert_prepared(pool, &new).await.expect("insert");
    sqlx::query(
        "UPDATE fiscal_documents SET state = ?, server_fiscal_no = ?, offline_fiscal_no = ?, \
         z_report_number = ? WHERE document_id = ?",
    )
    .bind(doc.state)
    .bind(doc.server_fiscal_no)
    .bind(doc.offline_fiscal_no)
    .bind(doc.z_number)
    .bind(DbDocumentId(id))
    .execute(pool)
    .await
    .expect("set the document's state");
}

fn doc(lnd: i64, doc_type: DocType, state: &'static str, offline: bool) -> Doc<'static> {
    Doc {
        lnd,
        doc_type,
        state,
        at: "2026-12-01T10:00:00Z",
        server_fiscal_no: if offline { None } else { Some("srv") },
        offline_fiscal_no: if offline { Some(lnd) } else { None },
        z_number: None,
        payload: "{}".to_string(),
    }
}

async fn offline_codes(pool: &SqlitePool, fiscal_number: &str, unused: usize, used: usize) {
    for i in 0..(unused + used) {
        sqlx::query(
            "INSERT INTO offline_codes(fiscal_number, code_lnd, consumed_at) VALUES (?, ?, ?)",
        )
        .bind(fiscal_number)
        .bind(i as i64 + 1)
        .bind(if i < unused {
            None
        } else {
            Some("2026-12-01T10:00:00Z")
        })
        .execute(pool)
        .await
        .unwrap();
    }
}

fn clock() -> FixedClock {
    FixedClock::from_rfc3339("2026-12-15T12:00:00Z")
}

fn healthy() -> Counters {
    Counters {
        offline_backlog: 0,
        manual_reconciliation: 0,
        ruled_out: 0,
        offline_codes_free: 10,
        offline_month_seconds_used: 0,
        offline_enabled: true,
        auto_replenish_stopped: false,
        shift_seconds: Some(3600),
    }
}

// ── the reasons ────────────────────────────────────────────────────────────

#[test]
fn a_register_that_works_needs_nobody_online_or_offline() {
    for mode in [
        NodeMode::Online,
        NodeMode::GoingOffline,
        NodeMode::Offline,
        NodeMode::GoingOnline,
    ] {
        for shift in [
            ShiftState::Opened,
            ShiftState::Closed,
            ShiftState::OpenedLocalPendingDrain,
        ] {
            assert_eq!(
                attention(mode, shift, true, false, &healthy()),
                Vec::<&str>::new(),
                "{mode:?} {shift:?}"
            );
        }
    }
    // A backlog of offline documents is work in progress, not a reason.
    let draining = Counters {
        offline_backlog: 40,
        ..healthy()
    };
    assert!(attention(
        NodeMode::Offline,
        ShiftState::Opened,
        true,
        false,
        &draining
    )
    .is_empty());
}

#[test]
fn each_condition_that_will_not_resolve_by_itself_is_a_reason() {
    let ok = healthy();
    let one = |mode, shift, key, expiring, counters: &Counters| {
        attention(mode, shift, key, expiring, counters)
    };
    let online = NodeMode::Online;
    let opened = ShiftState::Opened;
    assert_eq!(
        one(NodeMode::StopMode, opened, true, false, &ok),
        vec!["NODE_STOP_MODE"]
    );
    assert_eq!(
        one(NodeMode::Blocked, opened, true, false, &ok),
        vec!["NODE_BLOCKED"]
    );
    assert_eq!(
        one(NodeMode::CryptoDegraded, opened, true, false, &ok),
        vec!["NODE_CRYPTO_DEGRADED"]
    );
    assert_eq!(
        one(
            online,
            ShiftState::RequiresManualReconciliation,
            true,
            false,
            &ok
        ),
        vec!["SHIFT_REQUIRES_MANUAL_RECONCILIATION"]
    );
    assert_eq!(
        one(online, ShiftState::Error, true, false, &ok),
        vec!["SHIFT_ERROR"]
    );
    assert_eq!(
        one(
            online,
            opened,
            true,
            false,
            &Counters {
                manual_reconciliation: 1,
                ..ok
            }
        ),
        vec!["DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION"]
    );
    assert_eq!(
        one(online, opened, false, false, &ok),
        vec!["NO_SIGNING_KEY"]
    );
    assert_eq!(one(online, opened, true, true, &ok), vec!["KEY_EXPIRING"]);
    assert_eq!(
        one(
            online,
            opened,
            true,
            false,
            &Counters {
                offline_codes_free: 0,
                ..ok
            }
        ),
        vec!["NO_OFFLINE_CODES"]
    );
    assert_eq!(
        one(
            online,
            opened,
            true,
            false,
            &Counters {
                offline_month_seconds_used: OFFLINE_MONTH_MAX_SECONDS,
                ..ok
            }
        ),
        vec!["OFFLINE_MONTH_LIMIT_REACHED"]
    );
}

#[test]
fn what_is_not_a_reason() {
    let ok = healthy();
    let online = NodeMode::Online;
    let opened = ShiftState::Opened;
    // No offline codes on a register that does not work offline at all.
    let no_offline = Counters {
        offline_codes_free: 0,
        offline_enabled: false,
        ..ok
    };
    assert!(attention(online, opened, true, false, &no_offline).is_empty());
    // One code left; one second under the monthly limit.
    let nearly = Counters {
        offline_codes_free: 1,
        offline_month_seconds_used: OFFLINE_MONTH_MAX_SECONDS - 1,
        ..ok
    };
    assert!(attention(online, opened, true, false, &nearly).is_empty());
}

#[test]
fn several_reasons_come_in_a_fixed_order() {
    let bad = Counters {
        offline_backlog: 3,
        manual_reconciliation: 2,
        ruled_out: 0,
        offline_codes_free: 0,
        offline_month_seconds_used: OFFLINE_MONTH_MAX_SECONDS + 5,
        offline_enabled: true,
        auto_replenish_stopped: false,
        shift_seconds: None,
    };
    assert_eq!(
        attention(
            NodeMode::StopMode,
            ShiftState::RequiresManualReconciliation,
            false,
            true,
            &bad
        ),
        vec![
            "NODE_STOP_MODE",
            "SHIFT_REQUIRES_MANUAL_RECONCILIATION",
            "DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION",
            "NO_SIGNING_KEY",
            "KEY_EXPIRING",
            "NO_OFFLINE_CODES",
            "OFFLINE_MONTH_LIMIT_REACHED",
        ]
    );
}

// ── the counters ───────────────────────────────────────────────────────────

#[tokio::test]
async fn the_counters_count_this_registers_documents_codes_and_offline_time() {
    let (_dir, pool, shift) = pool().await;
    // Offline documents the service has not confirmed yet: every state on the way.
    let mut lnd = 0;
    for state in [
        "OFFLINE_LOCAL_ACK",
        "SENDING",
        "SENT",
        "KVT1",
        "KVT2",
        "ERROR_RETRYABLE",
    ] {
        lnd += 1;
        store(&pool, shift, FN, doc(lnd, DocType::Sell, state, true)).await;
    }
    // Not a backlog: confirmed, rejected, cancelled offline documents; an online one on the wire.
    for state in ["ACK", "REJECTED", "CANCELLED"] {
        lnd += 1;
        store(&pool, shift, FN, doc(lnd, DocType::Sell, state, true)).await;
    }
    lnd += 1;
    store(&pool, shift, FN, doc(lnd, DocType::Sell, "SENDING", false)).await;
    // Waiting for a person: one offline, one online.
    lnd += 1;
    store(
        &pool,
        shift,
        FN,
        doc(lnd, DocType::Sell, "REQUIRES_MANUAL_RECONCILIATION", true),
    )
    .await;
    lnd += 1;
    store(
        &pool,
        shift,
        FN,
        doc(
            lnd,
            DocType::Return,
            "REQUIRES_MANUAL_RECONCILIATION",
            false,
        ),
    )
    .await;
    offline_codes(&pool, FN, 4, 3).await;
    // 10 hours offline earlier this month; a session of last month does not count.
    for (opened, closed) in [
        ("2026-12-02T00:00:00Z", "2026-12-02T10:00:00Z"),
        ("2026-11-02T00:00:00Z", "2026-11-03T00:00:00Z"),
    ] {
        sqlx::query(
            "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, closed_at) \
             VALUES (randomblob(16), ?, 'CLOSED', ?, ?)",
        )
        .bind(FN)
        .bind(opened)
        .bind(closed)
        .execute(&pool)
        .await
        .unwrap();
    }
    // Another register's documents and codes are not this register's.
    let other = NewFnConfig {
        fiscal_number: "4000000002".into(),
        tax_number: "12345678".into(),
        vat_payer_inn: None,
        fiscal_mode: FiscalMode::Test,
        org_name: None,
        point_name: None,
        org_address: None,
        tsp_enabled: false,
        offline_enabled: false,
        national_check_enabled: false,
        min_offline_codes: 0,
        max_offline_codes: 0,
    };
    fn_repo::insert(&pool, &other).await.unwrap();
    store(
        &pool,
        shift,
        "4000000002",
        doc(1, DocType::Sell, "OFFLINE_LOCAL_ACK", true),
    )
    .await;
    store(
        &pool,
        shift,
        "4000000002",
        doc(2, DocType::Sell, "REQUIRES_MANUAL_RECONCILIATION", true),
    )
    .await;
    offline_codes(&pool, "4000000002", 9, 0).await;

    let mine = counters(&pool, &clock(), FN).await.unwrap();
    assert_eq!(
        mine,
        Counters {
            offline_backlog: 6,
            manual_reconciliation: 2,
            ruled_out: 0,
            offline_codes_free: 4,
            // 10 h this month; November's session itself counts nothing here, but the gap
            // since it holds no receipt registered online, so its December part — 1 Dec 00:00
            // to the December session's start — is offline time too (Order 317, V.10;
            // owner's ruling 2026-12-16). Was 36_000 before that rule. 26 h since 2026-12-20:
            // the month is the Kyiv calendar month, so December starts at 2026-11-30T22:00Z
            // (00:00 Kyiv winter time), two hours before 1 Dec 00:00 UTC (24 h before that).
            offline_month_seconds_used: 36_000 + 26 * 3600,
            offline_enabled: true,
            auto_replenish_stopped: false,
            // No SHIFT_OPEN document in this fixture: no shift age to measure.
            shift_seconds: None,
        }
    );
    let theirs = counters(&pool, &clock(), "4000000002").await.unwrap();
    assert_eq!(
        theirs,
        Counters {
            offline_backlog: 1,
            manual_reconciliation: 1,
            ruled_out: 0,
            offline_codes_free: 9,
            offline_month_seconds_used: 0,
            offline_enabled: false,
            auto_replenish_stopped: false,
            shift_seconds: None,
        }
    );
}

// ── on the status route ────────────────────────────────────────────────────

async fn status(pool: &SqlitePool, key_valid_to: Option<chrono::DateTime<chrono::Utc>>) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let secure = prro::db::open_secure_pool(&dir.path().join("secure.db"))
        .await
        .unwrap();
    let state = IngressState {
        main_pool: pool.clone(),
        secure_pool: secure,
        listener_fn: FN.to_string(),
        driver_id: DriverId::new("drv-1").unwrap(),
        protocol: Protocol::Rest,
        write_path: Arc::new(UnimplementedWritePath),
        key_valid_to,
        registry: None,
    };
    let res = router(state)
        .oneshot(
            axum::http::Request::builder()
                .method("GET")
                .uri(format!("/v1/status/{FN}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), axum::http::StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn a_healthy_register_reports_its_counters_and_an_empty_attention_list() {
    let (_dir, pool, shift) = pool().await;
    store(
        &pool,
        shift,
        FN,
        doc(1, DocType::Sell, "OFFLINE_LOCAL_ACK", true),
    )
    .await;
    offline_codes(&pool, FN, 5, 0).await;
    let key = chrono::Utc::now() + chrono::Duration::days(400);

    let body = status(&pool, Some(key)).await;

    assert_eq!(body["offline_backlog"], 1);
    assert_eq!(body["manual_reconciliation"], 0);
    assert_eq!(body["offline_codes_free"], 5);
    assert_eq!(body["offline_month_seconds_used"], 0);
    assert_eq!(body["offline_month_seconds_limit"], 168 * 3600);
    assert_eq!(body["attention"], json!([]));
    // What was there before is still there.
    assert_eq!(body["node_mode"], "ONLINE");
    assert_eq!(body["shift_state"], "OPENED");
}

/// The code rows `prro admin seed-codes` writes have no tax-service code, no document can take one:
/// a register with only such rows has no free code, and the status says so.
#[tokio::test]
#[ignore = "dupmap B3: the status counts code rows without a dps_code as free, and NO_OFFLINE_CODES is not raised"]
async fn codes_no_document_can_take_are_not_shown_as_free() {
    let (_dir, pool, _shift) = pool().await;
    prro::admin::seed_offline_codes(&pool, FN, 1, 5, "drill")
        .await
        .expect("seed-codes");
    let key = chrono::Utc::now() + chrono::Duration::days(400);

    let body = status(&pool, Some(key)).await;

    assert_eq!(
        (&body["offline_codes_free"], &body["attention"]),
        (&json!(0), &json!(["NO_OFFLINE_CODES"]))
    );
}

/// `HEADER_INCOMPLETE` stands in the status while the register's current header lacks the
/// business's name, the point's name, the address or both tax numbers — absent and blank alike —
/// and is gone as soon as the header has them. Last in the list.
#[tokio::test]
async fn an_incomplete_header_is_said_and_goes_with_the_header() {
    let (_dir, pool, _shift) = pool().await;
    offline_codes(&pool, FN, 5, 0).await;
    let key = Some(chrono::Utc::now() + chrono::Duration::days(400));
    let (name, address, tax, vat) = (
        Some("ТОВ «Вигадана»"),
        Some("м. Умовне, вул. Вигадана, 1"),
        "12345678",
        Some("123456789012"),
    );
    type Header<'a> = (Option<&'a str>, Option<&'a str>, &'a str, Option<&'a str>);
    let cases: [(Header<'_>, bool, &str); 10] = [
        ((name, address, tax, None), false, "the tax number only"),
        ((None, address, tax, vat), true, "no name"),
        ((Some("  "), address, tax, vat), true, "a blank name"),
        ((name, address, tax, vat), false, "both numbers"),
        ((name, None, tax, vat), true, "no address"),
        ((name, Some(""), tax, vat), true, "an empty address"),
        ((name, address, " ", vat), false, "the VAT number only"),
        ((name, address, " ", None), true, "a blank tax number alone"),
        ((name, address, "", None), true, "no tax number at all"),
        ((name, address, tax, None), false, "complete again"),
    ];
    for ((name, address, tax, vat), incomplete, what) in cases {
        fn_repo::update_org_metadata(&pool, FN, name, Some("Кіоск"), address)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE fiscal_number_config SET tax_number = ?, vat_payer_inn = ? \
             WHERE fiscal_number = ?",
        )
        .bind(tax)
        .bind(vat)
        .bind(FN)
        .execute(&pool)
        .await
        .unwrap();
        let want = if incomplete {
            json!(["HEADER_INCOMPLETE"])
        } else {
            json!([])
        };
        assert_eq!(status(&pool, key).await["attention"], want, "{what}");
    }

    // The point's name: the header is whole again only with it.
    for (point, want) in [
        (None, json!(["HEADER_INCOMPLETE"])),
        (Some(" "), json!(["HEADER_INCOMPLETE"])),
        (Some("Кіоск"), json!([])),
    ] {
        fn_repo::update_org_metadata(&pool, FN, name, point, address)
            .await
            .unwrap();
        assert_eq!(status(&pool, key).await["attention"], want, "{point:?}");
    }

    // Beside other reasons it is the last one.
    fn_repo::update_org_metadata(&pool, FN, None, None, None)
        .await
        .unwrap();
    assert_eq!(
        status(&pool, None).await["attention"],
        json!(["NO_SIGNING_KEY", "HEADER_INCOMPLETE"])
    );
}

#[tokio::test]
async fn a_register_that_needs_somebody_says_why() {
    let (_dir, pool, shift) = pool().await;
    store(
        &pool,
        shift,
        FN,
        doc(1, DocType::Sell, "REQUIRES_MANUAL_RECONCILIATION", true),
    )
    .await;
    sqlx::query("UPDATE node_state SET mode = 'STOP_MODE' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(&pool)
        .await
        .unwrap();

    // No key loaded, no offline codes on a register enabled for offline work.
    let body = status(&pool, None).await;

    assert_eq!(body["manual_reconciliation"], 1);
    assert_eq!(
        body["attention"],
        json!([
            "NODE_STOP_MODE",
            "DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION",
            "NO_SIGNING_KEY",
            "NO_OFFLINE_CODES",
        ])
    );
}
