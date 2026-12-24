//! `GET /v1/request/:fn?key=<idempotency key>` — what happened to a request, asked without
//! issuing anything — through the REAL ingress router (`runtime::ingress::server::router`) over
//! the console stand: real migrated databases, the production write path, a stub tax service that
//! accepts everything (nothing contacts a real server).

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
use prro::runtime::ingress::seam::{FiscalError, FiscalOutcome, WritePathEntry};
use prro::runtime::ingress::server::{router, IngressState};
use serde_json::{json, Value};
use sqlx::SqlitePool;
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
    /// Stored under the request id of the offline re-issue, not under the request's own.
    reissue: bool,
}

const ONLINE: Doc = Doc {
    state: DocState::Ack,
    server_fiscal_no: None,
    confirmed_at: None,
    offline_number: None,
    reissue: false,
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
            Want::Refused {
                status: 422,
                code: "INBOX_REJECTED",
                message: "prior submission ended in inbox status REJECTED",
            },
        ),
        s(
            "inbox-error",
            "ERROR",
            vec![],
            Want::Refused {
                status: 422,
                code: "INBOX_REJECTED",
                message: "prior submission ended in inbox status ERROR",
            },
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
            vec![online(DocState::RequiresManualReconciliation)],
            failed("fiscal document terminally failed: REQUIRES_MANUAL_RECONCILIATION"),
        ),
        s(
            "doc-aborted",
            "PROCESSING",
            vec![online(DocState::Aborted)],
            failed("fiscal document terminally failed: ABORTED"),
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
         offline_fiscal_no = ?, offline_dps_code = ? WHERE document_id = ?",
    )
    .bind(doc.state.as_str())
    .bind(doc.server_fiscal_no)
    .bind(doc.confirmed_at)
    .bind(doc.offline_number.map(|_| 1 + seq))
    .bind(doc.offline_number)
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

/// The golden of the POST's replay answers, taken on the code of before the route existed.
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
