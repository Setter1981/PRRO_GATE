//! `GET /v1/request/:fn?key=<idempotency key>` — what happened to a request, asked without
//! issuing anything — through the REAL ingress router (`runtime::ingress::server::router`) over
//! the console stand: real migrated databases, the production write path, a stub tax service that
//! accepts everything (nothing contacts a real server).
//!
//! What is pinned:
//! - a request on record is answered what its repeated POST is answered now, byte for byte, in
//!   every inbox / document situation the replay knows (`rs2_replay_matrix.rs` holds the matrix of
//!   the resolver itself), with `print=1` too;
//! - no request under the key: `404 REQUEST_NOT_FOUND`, the key shown as it was read, and the key
//!   stays free; an answer that cannot be known is never a 404;
//! - asking writes nothing, whatever is asked and however often.

mod admin_ui_common;
mod common;
mod console_stand;

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use console_stand::*;
use prro::db::models::enums::{DocState, DocType, Protocol};
use prro::db::models::ids::{DocumentId, DriverId, RequestId};
use prro::db::repositories::fiscal_documents as fd;
use prro::db::repositories::ingress_inbox::InboxRow;
use prro::problems::tally;
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::runtime::ingress::server::{router, unprovisioned_router, IngressState};
use serde_json::{json, Value};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, SqliteConnection, SqlitePool};
use tokio::sync::Notify;
use tower::ServiceExt;

// ── the listener and its two callers ────────────────────────────────────────

fn ingress_over(s: &Stand, write_path: Arc<dyn WritePathEntry>) -> Router {
    router(IngressState {
        main_pool: s.app.db().clone(),
        secure_pool: s.app.db_secure().clone(),
        listener_fn: FN.to_string(),
        driver_id: DriverId::new(DRIVER).unwrap(),
        protocol: Protocol::Rest,
        write_path,
        key_valid_to: None,
        registry: None,
    })
}

/// Status and body, the body as text (every answer of the ingress is UTF-8 JSON).
type Raw = (StatusCode, String);

async fn call(r: &Router, req: Request<Body>) -> Raw {
    let resp = r.clone().oneshot(req).await.expect("router answers");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, String::from_utf8(bytes.to_vec()).expect("UTF-8"))
}

/// `POST /v1/ingress/webcheck<query>` with `cmd`.
async fn post(r: &Router, query: &str, cmd: &Value) -> Raw {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/ingress/webcheck{query}"))
        .header("content-type", "application/json")
        .body(Body::from(cmd.to_string()))
        .unwrap();
    call(r, req).await
}

// ── commands ────────────────────────────────────────────────────────────────

fn command(command_type: &str, key: &str, payload: Value) -> Value {
    json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": key,
        "cashier_id": OPENER,
        "department": null,
        "return_check_number": null,
        "payload": payload,
    })
}

/// Goods for 60.00, 100.00 handed over in cash: 40.00 of change.
fn sale(key: &str) -> Value {
    command(
        "SELL",
        key,
        json!({
            "direction": "SALE",
            "goods": [{"name": "Яблука", "quantity_milli": 1500, "price_kopecks": 4000,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 303}],
            "payments": [{"type": "CASH", "amount_kopecks": 10000}],
            "totals": {"sale_kopecks": 6000, "return_kopecks": 0},
        }),
    )
}

// ── every inbox / document situation the replay knows ───────────────────────

/// A write path that refuses without settling the row: the inbox keeps it `NEW`, and the test
/// then puts the row and its document into the situation it wants.
struct LeavesTheRow;

#[async_trait]
impl WritePathEntry for LeavesTheRow {
    async fn fiscalize(&self, row: &InboxRow) -> Result<FiscalOutcome, FiscalError> {
        Err(FiscalError::Internal {
            request_id: row.request_id,
            code: "TEST_LEAVES_THE_ROW",
        })
    }
}

#[derive(Clone, Copy)]
struct Doc {
    state: DocState,
    server_fiscal_no: Option<&'static str>,
    confirmed_at: Option<&'static str>,
    offline_number: Option<&'static str>,
    /// A person ruled it "not accepted" (`chain_superseded_at` set).
    ruled_out: bool,
    /// Stored under the request id of the offline re-issue, not under the request's own.
    reissue: bool,
}

const ONLINE: Doc = Doc {
    state: DocState::Ack,
    server_fiscal_no: None,
    confirmed_at: None,
    offline_number: None,
    ruled_out: false,
    reissue: false,
};

/// In manual reconciliation, nobody ruled on it.
const WAITS: Doc = Doc {
    state: DocState::RequiresManualReconciliation,
    ..ONLINE
};

fn online(state: DocState) -> Doc {
    Doc { state, ..ONLINE }
}

fn confirmed(server_fiscal_no: &'static str) -> Doc {
    Doc {
        server_fiscal_no: Some(server_fiscal_no),
        confirmed_at: Some("2026-06-06 12:00:05"),
        ..ONLINE
    }
}

fn offline(state: DocState, number: &'static str) -> Doc {
    Doc {
        state,
        offline_number: Some(number),
        ..ONLINE
    }
}

/// What the repeat answers.
enum Want {
    Receipt {
        state: &'static str,
        fiscal_id: &'static str,
        fiscal_ts: &'static str,
        issued_offline: bool,
    },
    Refused {
        status: u16,
        code: &'static str,
        message: &'static str,
    },
    /// `202 AWAITS_OPERATOR_RULING` with the document's id, and its tax-service number if it has one.
    AwaitsRuling {
        server_fiscal_no: Option<&'static str>,
    },
}

struct Situation {
    key: &'static str,
    inbox: &'static str,
    docs: Vec<Doc>,
    want: Want,
}

const PENDING: Want = Want::Refused {
    status: 202,
    code: "IN_PROGRESS",
    message: "the submission is still being processed; retry",
};

fn receipt_online(fiscal_id: &'static str) -> Want {
    Want::Receipt {
        state: "ACK",
        fiscal_id,
        fiscal_ts: "2026-06-06 12:00:05",
        issued_offline: false,
    }
}

fn receipt_offline(state: &'static str, fiscal_id: &'static str) -> Want {
    Want::Receipt {
        state,
        fiscal_id,
        fiscal_ts: "2026-06-06 12:00:00",
        issued_offline: true,
    }
}

fn failed(message: &'static str) -> Want {
    Want::Refused {
        status: 422,
        code: "FISCAL_REJECTED",
        message,
    }
}

const RULED_OUT: &str = "fiscal document terminally failed: ruled not accepted";

fn inbox_rejected(message: &'static str) -> Want {
    Want::Refused {
        status: 422,
        code: "INBOX_REJECTED",
        message,
    }
}

fn drift(message: &'static str) -> Want {
    Want::Refused {
        status: 500,
        code: "INBOX_LEDGER_DRIFT",
        message,
    }
}

fn situations() -> Vec<Situation> {
    let s = |key, inbox, docs, want| Situation {
        key,
        inbox,
        docs,
        want,
    };
    vec![
        // In progress.
        s("new-no-doc", "NEW", vec![], PENDING),
        s("processing-no-doc", "PROCESSING", vec![], PENDING),
        s(
            "processing-sending",
            "PROCESSING",
            vec![online(DocState::Sending)],
            PENDING,
        ),
        s(
            "processing-retryable",
            "PROCESSING",
            vec![online(DocState::ErrorRetryable)],
            PENDING,
        ),
        // Issued online.
        s(
            "done-ack",
            "DONE",
            vec![confirmed("777001")],
            receipt_online("777001"),
        ),
        s(
            "new-ack",
            "NEW",
            vec![confirmed("777002")],
            receipt_online("777002"),
        ),
        // Issued offline: before the drain, on its way through it, after it.
        s(
            "processing-offline",
            "PROCESSING",
            vec![offline(DocState::OfflineLocalAck, "oFf-1_a")],
            receipt_offline("OFFLINE_LOCAL_ACK", "oFf-1_a"),
        ),
        s(
            "done-offline-draining",
            "DONE",
            vec![Doc {
                server_fiscal_no: Some("777003"),
                ..offline(DocState::Sent, "oFf-2_b")
            }],
            receipt_offline("OFFLINE_LOCAL_ACK", "oFf-2_b"),
        ),
        s(
            "done-offline-delivered",
            "DONE",
            vec![Doc {
                offline_number: Some("oFf-3_c"),
                ..confirmed("777004")
            }],
            receipt_offline("ACK", "oFf-3_c"),
        ),
        // The send never left: the original's document is aborted, the offline re-issue under
        // the derived request id is the original key's answer.
        s(
            "reissued-offline",
            "DONE",
            vec![
                online(DocState::Aborted),
                Doc {
                    reissue: true,
                    ..offline(DocState::OfflineLocalAck, "oFf-4_d")
                },
            ],
            receipt_offline("OFFLINE_LOCAL_ACK", "oFf-4_d"),
        ),
        // Refused.
        s(
            "inbox-rejected",
            "REJECTED",
            vec![],
            inbox_rejected("prior submission ended in inbox status REJECTED"),
        ),
        s(
            "inbox-error",
            "ERROR",
            vec![],
            inbox_rejected("prior submission ended in inbox status ERROR"),
        ),
        s(
            "doc-rejected",
            "PROCESSING",
            vec![online(DocState::Rejected)],
            failed("fiscal document terminally failed: REJECTED"),
        ),
        s(
            "doc-cancelled",
            "PROCESSING",
            vec![online(DocState::Cancelled)],
            failed("fiscal document terminally failed: CANCELLED"),
        ),
        s(
            "doc-manual",
            "PROCESSING",
            vec![WAITS],
            Want::AwaitsRuling {
                server_fiscal_no: None,
            },
        ),
        s(
            "doc-aborted",
            "PROCESSING",
            vec![online(DocState::Aborted)],
            Want::Refused {
                status: 422,
                code: "DOC_ABORTED",
                message: "fiscal document terminally failed: ABORTED",
            },
        ),
        // The inbox and the ledger disagree.
        s(
            "done-no-doc",
            "DONE",
            vec![],
            drift("inbox DONE but no fiscal document for this request_id"),
        ),
        s(
            "done-sending",
            "DONE",
            vec![online(DocState::Sending)],
            drift("inbox DONE but fiscal document is SENDING (not terminal-accepted)"),
        ),
        s(
            "ack-without-a-number",
            "PROCESSING",
            vec![online(DocState::Ack)],
            drift("fiscal document is ACK but has no server_fiscal_no"),
        ),
        // In manual reconciliation, nobody ruled on it: it waits, whatever became of the row
        // (an earlier version closed it) ...
        s(
            "waits-with-a-number",
            "PROCESSING",
            vec![Doc {
                server_fiscal_no: Some("777005"),
                ..WAITS
            }],
            Want::AwaitsRuling {
                server_fiscal_no: Some("777005"),
            },
        ),
        s(
            "waits-over-a-closed-row",
            "REJECTED",
            vec![Doc {
                server_fiscal_no: Some("777006"),
                ..WAITS
            }],
            Want::AwaitsRuling {
                server_fiscal_no: Some("777006"),
            },
        ),
        // ... and a receipt issued offline is answered as it was when it was issued.
        s(
            "waits-issued-offline",
            "PROCESSING",
            vec![Doc {
                server_fiscal_no: Some("777007"),
                offline_number: Some("oFf-5_e"),
                ..WAITS
            }],
            receipt_offline("OFFLINE_LOCAL_ACK", "oFf-5_e"),
        ),
        s(
            "waits-issued-offline-done",
            "DONE",
            vec![Doc {
                offline_number: Some("oFf-6_f"),
                ..WAITS
            }],
            receipt_offline("OFFLINE_LOCAL_ACK", "oFf-6_f"),
        ),
        // Ruled "not accepted": failed, over an open row, a closed one, an offline receipt's.
        s(
            "ruled-out",
            "PROCESSING",
            vec![Doc {
                server_fiscal_no: Some("777008"),
                ruled_out: true,
                ..WAITS
            }],
            failed(RULED_OUT),
        ),
        s(
            "ruled-out-over-a-closed-row",
            "REJECTED",
            vec![Doc {
                ruled_out: true,
                ..WAITS
            }],
            failed(RULED_OUT),
        ),
        s(
            "ruled-out-issued-offline",
            "DONE",
            vec![Doc {
                offline_number: Some("oFf-7_g"),
                ruled_out: true,
                ..WAITS
            }],
            failed(RULED_OUT),
        ),
        // Closed by the gateway's own fault over a document that may have left: the document
        // answers. Over one that ended without being issued, the row does.
        s(
            "closed-over-sent",
            "REJECTED",
            vec![Doc {
                server_fiscal_no: Some("777009"),
                ..online(DocState::Sent)
            }],
            PENDING,
        ),
        s(
            "closed-over-sending",
            "REJECTED",
            vec![online(DocState::Sending)],
            PENDING,
        ),
        s(
            "closed-over-ack",
            "REJECTED",
            vec![confirmed("777010")],
            receipt_online("777010"),
        ),
        s(
            "closed-over-rejected",
            "REJECTED",
            vec![online(DocState::Rejected)],
            inbox_rejected("prior submission ended in inbox status REJECTED"),
        ),
    ]
}

fn hex(bytes: [u8; 16]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Situation `i`'s request id, and its `n`-th document's id: fixed, so the answers are.
fn rid(i: usize) -> [u8; 16] {
    [u8::try_from(i + 1).unwrap(); 16]
}
fn doc_id(i: usize, n: usize) -> [u8; 16] {
    let mut id = [0xd0; 16];
    id[14] = u8::try_from(i + 1).unwrap();
    id[15] = u8::try_from(n).unwrap();
    id
}

impl Situation {
    /// The repeat's body, byte for byte, written out by hand: a change of the answer's layout is
    /// a change of what cash programs read.
    fn golden(&self, i: usize) -> Raw {
        let request_id = hex(rid(i));
        match &self.want {
            Want::Receipt {
                state,
                fiscal_id,
                fiscal_ts,
                issued_offline,
            } => {
                let document_id = hex(doc_id(i, self.docs.len() - 1));
                (
                    StatusCode::OK,
                    format!(
                        r#"{{"ok":true,"request_id":"{request_id}","schema_version":"1.0","document_id":"{document_id}","fiscal_id":"{fiscal_id}","fiscal_ts":"{fiscal_ts}","issued_offline":{issued_offline},"document_state":"{state}","sale_total_kopecks":6000,"return_total_kopecks":0,"change_kopecks":4000}}"#
                    ),
                )
            }
            Want::Refused {
                status,
                code,
                message,
            } => (
                StatusCode::from_u16(*status).unwrap(),
                format!(
                    r#"{{"ok":false,"request_id":"{request_id}","schema_version":"1.0","error_code":"{code}","error_message":"{message}","config_drift":false}}"#
                ),
            ),
            Want::AwaitsRuling { server_fiscal_no } => {
                let document_id = hex(doc_id(i, 0));
                let number = server_fiscal_no
                    .map(|n| format!(r#","server_fiscal_no":"{n}""#))
                    .unwrap_or_default();
                (
                    StatusCode::ACCEPTED,
                    format!(
                        r#"{{"ok":false,"request_id":"{request_id}","schema_version":"1.0","error_code":"AWAITS_OPERATOR_RULING","error_message":"Документ очікує рішення адміністратора. Повторно не пробивайте.","config_drift":false,"document_id":"{document_id}"{number}}}"#
                    ),
                )
            }
        }
    }

    /// The request's first POST through the router (its row is then the POST's own: the payload
    /// and the hash a repeat is compared with), then the row and the documents as wanted.
    async fn plant(&self, i: usize, r: &Router, pool: &SqlitePool) {
        let (status, body) = post(r, "", &sale(self.key)).await;
        assert_eq!(status, 500, "fixture, {}: {body}", self.key);
        let n = sqlx::query(
            "UPDATE ingress_inbox SET request_id = ?, status = ? \
             WHERE fiscal_number = ? AND idempotency_key = ? AND status = 'NEW'",
        )
        .bind(&rid(i)[..])
        .bind(self.inbox)
        .bind(FN)
        .bind(self.key)
        .execute(pool)
        .await
        .expect("the row as wanted")
        .rows_affected();
        assert_eq!(n, 1, "fixture, {}: the POST left its row", self.key);
        for (n, doc) in self.docs.iter().enumerate() {
            let request_id = if doc.reissue {
                fd::reissue_request_id(&rid(i))
            } else {
                rid(i)
            };
            plant_doc(pool, request_id, doc_id(i, n), (10 * i + n) as i64, doc).await;
        }
    }
}

async fn plant_doc(
    pool: &SqlitePool,
    request_id: [u8; 16],
    document_id: [u8; 16],
    seq: i64,
    doc: &Doc,
) {
    fd::insert_prepared(
        pool,
        &fd::NewDocument {
            document_id: DocumentId::from_bytes(document_id),
            request_id: RequestId::from_bytes(request_id),
            fiscal_number: FN.to_string(),
            shift_id: None,
            offline_session_id: None,
            lnd: 1000 + seq,
            doc_type: DocType::Sell,
            backend_profile_id: "b".to_string(),
            transport_profile_id: "t".to_string(),
            fs_mode: "ONLINE",
            business_ts: "2026-06-06T12:00:00Z".to_string(),
            total_sum_kop: Some(6000),
            payload_json: r#"{"items":[],"payments":[]}"#.to_string(),
            payload_sha256_canonical: [0u8; 32],
            source_sha256: [0u8; 32],
            unsigned_xml_sha256: None,
            previous_hash: None,
            signed_by_cashier_id: None,
            signing_config_snapshot_id: None,
        },
    )
    .await
    .expect("insert_prepared");
    sqlx::query(
        "UPDATE fiscal_documents SET state = ?, server_fiscal_no = ?, first_kvt1_at = ?, \
         offline_fiscal_no = ?, offline_dps_code = ?, chain_superseded_at = ? \
         WHERE document_id = ?",
    )
    .bind(doc.state.as_str())
    .bind(doc.server_fiscal_no)
    .bind(doc.confirmed_at)
    .bind(doc.offline_number.map(|_| 1 + seq))
    .bind(doc.offline_number)
    .bind(doc.ruled_out.then_some("2026-06-07 09:00:00"))
    .bind(&document_id[..])
    .execute(pool)
    .await
    .expect("the document as wanted");
}

/// The stand with every situation planted, and the listener a repeat is sent to.
async fn planted() -> (Stand, Router) {
    let s = stand_with(false).await;
    let r = ingress_over(&s, Arc::new(LeavesTheRow));
    for (i, situation) in situations().iter().enumerate() {
        situation.plant(i, &r, s.db()).await;
    }
    (s, r)
}

/// The golden of the POST's replay answers: taken on the code of before the route existed, but for a
/// document in manual reconciliation and a closed row over a live document, which are answered by
/// the document's standing.
#[tokio::test]
async fn a_repeated_post_is_answered_with_these_bytes() {
    let (_s, r) = planted().await;
    for (i, situation) in situations().iter().enumerate() {
        assert_eq!(
            post(&r, "", &sale(situation.key)).await,
            situation.golden(i),
            "{}",
            situation.key
        );
    }
}

// ── the route ───────────────────────────────────────────────────────────────

async fn get(r: &Router, uri: &str) -> Raw {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    call(r, req).await
}

/// `GET /v1/request/<FN>?<query>`.
async fn ask(r: &Router, query: &str) -> Raw {
    get(r, &format!("/v1/request/{FN}?{query}")).await
}

fn parsed(raw: &Raw) -> Value {
    serde_json::from_str(&raw.1).unwrap_or_else(|e| panic!("{e}: {raw:?}"))
}

/// `404 REQUEST_NOT_FOUND`, the key as the gateway read it.
fn assert_not_found(raw: &Raw, key: &str) {
    let v = parsed(raw);
    assert_eq!(raw.0, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(v["error_code"], "REQUEST_NOT_FOUND", "{v}");
    assert_eq!(v["key"], key, "{v}");
    assert_eq!(v["schema_version"], "1.0", "{v}");
}

/// Two databases watched from outside the pools: `PRAGMA data_version` of a connection changes
/// when ANY other connection commits a write — an update, or an insert undone by a delete,
/// included. Beside it the row count of every table, so that a failure names the table.
struct Watch {
    connections: Vec<SqliteConnection>,
}

#[derive(Debug, PartialEq, Eq)]
struct Seen {
    versions: Vec<i64>,
    rows: Vec<(String, i64)>,
}

impl Watch {
    async fn over(s: &Stand) -> Self {
        let mut connections = Vec::new();
        for name in ["main.db", "secure.db"] {
            let options = SqliteConnectOptions::new().filename(s.dir.path().join(name));
            connections.push(options.connect().await.expect("a second connection"));
        }
        Self { connections }
    }

    async fn look(&mut self) -> Seen {
        let mut seen = Seen {
            versions: Vec::new(),
            rows: Vec::new(),
        };
        for c in &mut self.connections {
            let tables: Vec<String> = sqlx::query_scalar(
                "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
            )
            .fetch_all(&mut *c)
            .await
            .unwrap();
            assert!(!tables.is_empty());
            for table in tables {
                let n: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM \"{table}\""))
                    .fetch_one(&mut *c)
                    .await
                    .unwrap();
                seen.rows.push((table, n));
            }
            seen.versions.push(
                sqlx::query_scalar("PRAGMA data_version")
                    .fetch_one(&mut *c)
                    .await
                    .unwrap(),
            );
        }
        seen
    }
}

/// Every situation of the replay matrix, the re-issue under a derived request id among them: the
/// route's status and body are the repeat's (the golden, and a repeat really sent) — and asking
/// writes nothing.
#[tokio::test]
async fn the_route_answers_every_situation_as_the_repeat_is_answered_and_writes_nothing() {
    let (s, r) = planted().await;
    let mut watch = Watch::over(&s).await;
    let before = watch.look().await;
    let mut told = Vec::new();
    for (i, situation) in situations().iter().enumerate() {
        let key = situation.key;
        let answer = ask(&r, &format!("key={key}")).await;
        assert_eq!(answer, situation.golden(i), "{key}");
        let with_print = ask(&r, &format!("key={key}&print=1")).await;
        told.push((key, answer, with_print));
    }
    assert_eq!(watch.look().await, before, "asking wrote something");
    for (key, answer, with_print) in told {
        assert_eq!(answer, post(&r, "", &sale(key)).await, "{key}");
        assert_eq!(
            with_print,
            post(&r, "?print=1", &sale(key)).await,
            "{key}, print=1"
        );
    }
}

/// Really issued — a sale and a Z online, a sale offline: the repeat's bytes, with the print
/// block when it is asked for, whatever its width.
#[tokio::test]
async fn an_issued_receipt_is_answered_as_its_repeat_with_its_print_block() {
    let s = stand_with(false).await;
    let r = ingress_over(&s, s.write_path.clone());
    issue(&r, &shift_open("open")).await;
    issue(&r, &sale("online")).await;
    issue(&r, &command("Z_REPORT", "z", totals_only())).await;
    issue(&r, &shift_open("open-2")).await;
    go_offline(&s, 20).await;
    issue(&r, &sale("offline")).await;

    let mut watch = Watch::over(&s).await;
    let commands = [
        sale("online"),
        command("Z_REPORT", "z", totals_only()),
        sale("offline"),
    ];
    let queries = [
        "",
        "print=1",
        "print=1&width=40",
        "print=1&width=no",
        "print=0",
    ];
    let before = watch.look().await;
    let mut told = Vec::new();
    for cmd in &commands {
        let key = cmd["idempotency_key"].as_str().unwrap();
        for query in queries {
            told.push(ask(&r, &format!("key={key}&{query}")).await);
        }
    }
    assert_eq!(watch.look().await, before, "asking wrote something");

    let mut told = told.into_iter();
    for cmd in &commands {
        for query in queries {
            let answer = told.next().unwrap();
            let what = format!("{} {query}", cmd["idempotency_key"]);
            assert_eq!(answer, post(&r, &format!("?{query}"), cmd).await, "{what}");
            let v = parsed(&answer);
            assert_eq!(answer.0, StatusCode::OK, "{what}: {v}");
            assert_eq!(
                v["issued_offline"],
                cmd["idempotency_key"] == "offline",
                "{what}"
            );
            assert_eq!(
                v["print"].is_object(),
                matches!(query, "print=1" | "print=1&width=40"),
                "{what}: {v}"
            );
        }
    }
}

async fn issue(r: &Router, cmd: &Value) {
    let answer = post(r, "", cmd).await;
    assert_eq!(answer.0, StatusCode::OK, "fixture: {answer:?}");
}

fn totals_only() -> Value {
    json!({"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}})
}

fn shift_open(key: &str) -> Value {
    command("SHIFT_OPEN", key, totals_only())
}

async fn go_offline(s: &Stand, codes: usize) {
    let codes: Vec<String> = (0..codes).map(|i| format!("cOde-{i:02}_x")).collect();
    if !codes.is_empty() {
        prro::admin::seed_dps_offline_codes(s.db(), FN, &codes)
            .await
            .expect("seed offline codes");
    }
    prro::admin::go_offline(s.db(), FN, "tax service unreachable")
        .await
        .expect("GO_OFFLINE");
}

/// No request under the key: 404, nothing written — and the `POST` with that key, sent after it,
/// is a first request: carried out once.
#[tokio::test]
async fn an_unknown_key_is_not_found_and_stays_free_for_the_first_request() {
    let s = stand_with(false).await;
    let r = ingress_over(&s, s.write_path.clone());
    issue(&r, &shift_open("open")).await;
    let mut watch = Watch::over(&s).await;
    let before = watch.look().await;
    assert_not_found(&ask(&r, "key=late&print=1").await, "late");
    assert_eq!(watch.look().await, before, "asking wrote something");

    assert_eq!(docs_of(s.db(), "SELL").await, 0);
    let first = post(&r, "", &sale("late")).await;
    assert_eq!(first.0, StatusCode::OK, "{first:?}");
    assert_eq!(docs_of(s.db(), "SELL").await, 1);
    let told = ask(&r, "key=late").await;
    assert_eq!(told.0, StatusCode::OK, "{told:?}");
    assert_eq!(
        parsed(&told)["document_id"],
        parsed(&first)["document_id"],
        "the receipt the request was carried out with"
    );
    assert_eq!(docs_of(s.db(), "SELL").await, 1);
}

/// Refused before it was accepted — at validation, or by a refusal that created nothing and
/// frees the key; an X report records nothing either: 404. A refusal that is on record is
/// answered as its repeat is.
#[tokio::test]
async fn a_refused_request_is_not_found_unless_its_refusal_is_on_record() {
    let s = stand_with(false).await;
    let r = ingress_over(&s, s.write_path.clone());

    // On record: no shift is open.
    let refused = post(&r, "", &sale("no-shift")).await;
    assert_eq!(parsed(&refused)["error_code"], "NO_OPEN_SHIFT");
    let told = ask(&r, "key=no-shift").await;
    assert_eq!(parsed(&told)["error_code"], "INBOX_REJECTED");
    assert_eq!(told, post(&r, "", &sale("no-shift")).await);

    issue(&r, &shift_open("open")).await;
    let mut underpaid = sale("underpaid");
    underpaid["payload"]["payments"][0]["amount_kopecks"] = json!(100);
    let refused = post(&r, "", &underpaid).await;
    assert_eq!(parsed(&refused)["error_code"], "UNDERPAYMENT_REFUSED");
    assert_not_found(&ask(&r, "key=underpaid").await, "underpaid");

    issue_x(&r).await;
    assert_not_found(&ask(&r, "key=x").await, "x");

    go_offline(&s, 0).await;
    let refused = post(&r, "", &sale("no-codes")).await;
    assert_eq!(
        parsed(&refused)["error_code"],
        "OFFLINE_SESSION_BEGIN_PENDING"
    );
    assert_not_found(&ask(&r, "key=no-codes").await, "no-codes");
}

async fn issue_x(r: &Router) {
    issue(r, &command("X_REPORT", "x", totals_only())).await;
}

/// The key is the register's: the same key recorded for another register of the gateway is not
/// this register's request; another register's number is refused.
#[tokio::test]
async fn the_key_and_the_listener_belong_to_one_register() {
    const OTHER: &str = "4000000056";
    let s = stand_with(false).await;
    let r = ingress_over(&s, Arc::new(LeavesTheRow));
    sqlx::query(
        "INSERT INTO ingress_inbox (request_id, fiscal_number, protocol, operation_type, \
         idempotency_key, status, payload_json, payload_sha256_canonical) \
         VALUES (?, ?, 'REST', 'SELL', 'shared', 'REJECTED', '{}', zeroblob(32))",
    )
    .bind(&[7u8; 16][..])
    .bind(OTHER)
    .execute(s.db())
    .await
    .expect("the other register's request");

    assert_not_found(&ask(&r, "key=shared").await, "shared");
    let refused = get(&r, &format!("/v1/request/{OTHER}?key=shared")).await;
    assert_eq!(refused.0, StatusCode::FORBIDDEN, "{refused:?}");
    assert_eq!(parsed(&refused)["error_code"], "FN_FORBIDDEN");

    // Both registers hold the key: each request is its own.
    post(&r, "", &sale("shared")).await;
    let told = ask(&r, "key=shared").await;
    assert_eq!(parsed(&told)["error_code"], "IN_PROGRESS", "{told:?}");
    assert_eq!(told, post(&r, "", &sale("shared")).await);
}

/// The query's `key` is percent-decoded and nothing else: a plus is a plus however it is sent, a
/// space is `%20`; a key encoded wrongly is refused, or shown back as it was read.
#[tokio::test]
async fn the_key_is_percent_decoded_only() {
    let s = stand_with(false).await;
    let r = ingress_over(&s, Arc::new(LeavesTheRow));
    for key in ["a+b/c==", "a b", "чек-1&2"] {
        post(&r, "", &sale(key)).await;
    }
    for (query, key) in [
        ("key=a+b/c==", "a+b/c=="),
        ("key=a%2Bb%2Fc%3D%3D", "a+b/c=="),
        ("key=a%2bb%2fc%3d%3d", "a+b/c=="),
        ("key=a%20b", "a b"),
        ("key=%D1%87%D0%B5%D0%BA-1%262", "чек-1&2"),
        // Any other parameter is ignored, readable or not.
        ("foo=1&key=a%20b&KEY=x&bar=%zz&%FF", "a b"),
    ] {
        let told = ask(&r, query).await;
        assert_eq!(told.0, StatusCode::ACCEPTED, "{query}: {told:?}");
        assert_eq!(told, post(&r, "", &sale(key)).await, "{query}");
    }
    assert_not_found(&ask(&r, "key=a+b").await, "a+b");
    assert_not_found(&ask(&r, "key=a%2520b").await, "a%20b");
}

#[tokio::test]
async fn a_missing_or_unreadable_key_is_refused() {
    let s = stand_with(false).await;
    let r = ingress_over(&s, Arc::new(LeavesTheRow));
    let no_query = get(&r, &format!("/v1/request/{FN}")).await;
    let mut refused = vec![("no query", no_query)];
    for query in [
        "",
        "foo=1",
        "KEY=a",
        "key",
        "key=",
        "key=a&key=a",
        "key=a&key",
        "key=%",
        "key=a%4",
        "key=%zz",
        "key=%4z",
        "key=%+41",
        // Not UTF-8: a stray byte, and Cyrillic in windows-1251.
        "key=%FF",
        "key=%F7%E5%EA",
    ] {
        refused.push((query, ask(&r, query).await));
    }
    for (query, answer) in refused {
        assert_eq!(answer.0, StatusCode::BAD_REQUEST, "{query:?}: {answer:?}");
        assert_eq!(
            parsed(&answer)["error_code"],
            "BAD_REQUEST_KEY",
            "{query:?}"
        );
    }

    // The gateway's own namespace: refused as the POST refuses it.
    let without_id = |raw: Raw| {
        let mut v = parsed(&raw);
        v.as_object_mut().unwrap().remove("request_id");
        (raw.0, v)
    };
    let told = without_id(ask(&r, "key=offline-reissue-1").await);
    assert_eq!(told.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(told.1["error_code"], "IDEMPOTENCY_KEY_RESERVED");
    assert_eq!(
        told,
        without_id(post(&r, "", &sale("offline-reissue-1")).await)
    );
}

/// Asked fifty times, of a request on record, a refused one and an unknown one: the same
/// answers, nothing written, and nothing counted for the problem journal (a repeated POST is).
#[tokio::test]
async fn asking_fifty_times_changes_nothing() {
    let (s, r) = planted().await;
    let mut watch = Watch::over(&s).await;
    let before = watch.look().await;
    let counted = tally::totals();
    let issued = ask(&r, "key=done-ack").await;
    let refused = ask(&r, "key=doc-rejected").await;
    for _ in 1..50 {
        assert_eq!(ask(&r, "key=done-ack").await, issued);
        assert_eq!(ask(&r, "key=doc-rejected").await, refused);
        assert_not_found(&ask(&r, "key=nobody").await, "nobody");
    }
    assert_eq!(watch.look().await, before, "asking wrote something");
    assert_eq!(tally::growth(&counted, &tally::totals()), vec![]);
    post(&r, "", &sale("doc-rejected")).await;
    assert_eq!(
        tally::growth(&counted, &tally::totals()),
        vec![((FN.to_string(), "FISCAL_REJECTED".to_string()), 1)],
        "the repeated POST is counted"
    );
}

/// The production write path behind a gate: the request waits at it until it is let through.
struct Gated {
    inner: Arc<dyn WritePathEntry>,
    reached: Notify,
    open: Notify,
}

#[async_trait]
impl WritePathEntry for Gated {
    async fn fiscalize(&self, row: &InboxRow) -> Result<FiscalOutcome, FiscalError> {
        self.reached.notify_one();
        self.open.notified().await;
        self.inner.fiscalize(row).await
    }
}

/// The POST is still being carried out: "in progress", as a second POST hears; once it is
/// answered, its receipt.
#[tokio::test]
async fn a_request_still_being_carried_out_is_in_progress() {
    let s = stand_with(false).await;
    issue(&ingress_over(&s, s.write_path.clone()), &shift_open("open")).await;
    let gate = Arc::new(Gated {
        inner: s.write_path.clone(),
        reached: Notify::new(),
        open: Notify::new(),
    });
    let r = ingress_over(&s, gate.clone());
    let first = {
        let r = r.clone();
        tokio::spawn(async move { post(&r, "", &sale("slow")).await })
    };
    gate.reached.notified().await;
    let told = ask(&r, "key=slow").await;
    assert_eq!(told.0, StatusCode::ACCEPTED, "{told:?}");
    assert_eq!(parsed(&told)["error_code"], "IN_PROGRESS");
    assert_eq!(told, post(&r, "", &sale("slow")).await);
    gate.open.notify_one();
    let first = first.await.unwrap();
    assert_eq!(first.0, StatusCode::OK, "{first:?}");
    let told = ask(&r, "key=slow").await;
    assert_eq!(
        parsed(&told)["document_id"],
        parsed(&first)["document_id"],
        "{told:?}"
    );
    assert_eq!(docs_of(s.db(), "SELL").await, 1);
}

/// What cannot be read is never "not found": the inbox unreadable, the documents unreadable — a
/// 500. A register not set up yet: the 503 of every other route.
#[tokio::test]
async fn an_unknown_answer_is_never_not_found() {
    let (s, r) = planted().await;
    for table in ["fiscal_documents", "ingress_inbox"] {
        sqlx::query(&format!("ALTER TABLE {table} RENAME TO {table}_gone"))
            .execute(s.db())
            .await
            .expect("rename");
        let told = ask(&r, "key=done-ack").await;
        assert_eq!(told.0, StatusCode::INTERNAL_SERVER_ERROR, "{told:?}");
        assert_eq!(parsed(&told)["error_code"], "INTERNAL", "{table}");
    }
    let told = ask(&unprovisioned_router(FN.to_string()), "key=done-ack").await;
    assert_eq!(told.0, StatusCode::SERVICE_UNAVAILABLE, "{told:?}");
    assert_eq!(parsed(&told)["error_code"], "FN_NOT_PROVISIONED");
}
