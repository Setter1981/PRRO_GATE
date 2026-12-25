//! bd `PRRO_GATE-xdux` — the note on a cash rounding of neither lawful rule
//! (`CASH_ROUNDING_OFF_TABLE`) is written by the task that carries the request, awaited: it is on
//! record when the request is answered, and a client that hung up does not lose it. It used to be
//! written detached from the answer, and only if the handler lived to it.
//!
//! The real ingress router over the console stand (one production write path, real migrated
//! databases) and a stub tax service that can hold a send or lose its answer: nothing contacts a
//! real server. All values are synthetic. What the note says of each rounding is
//! `cash_rounding.rs`'s.

mod admin_ui_common;
mod common;
mod console_stand;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use console_stand::*;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::bindings::BindingsRegistry;
use prro::runtime::ingress::inline_binding::production_write_path;
use prro::runtime::ingress::server::{router, IngressState};
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    scripted_observation, CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo,
    StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::transports::dps::raw_reply::RawSendObservation;
use serde_json::{json, Value};
use tokio::sync::Notify;
use tower::ServiceExt;

/// The stand's tax service, which takes every document, one of whose sends may wait or be left
/// without an answer.
#[derive(Default)]
struct Tax {
    takes: GenDps,
    hold_next: AtomicBool,
    lose_next: AtomicBool,
    reached: Notify,
    release: Notify,
}

#[async_trait]
impl DpsChannel for Tax {
    async fn send_chk(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        if self.hold_next.swap(false, Ordering::SeqCst) {
            self.reached.notify_one();
            self.release.notified().await;
        }
        let taken = self.takes.send_chk(e).await;
        if self.lose_next.swap(false, Ordering::SeqCst) {
            return Err(DpsError::Transport("stub: the answer is lost".into()));
        }
        taken
    }
    async fn send_chk_observed(
        &self,
        e: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        scripted_observation(self.send_chk(e).await)
    }
    async fn last_chk(&self, f: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        self.takes.last_chk(f).await
    }
    async fn ping(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.takes.ping(e).await
    }
    async fn status_rro(&self, f: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.takes.status_rro(f).await
    }
    async fn info_rro(&self, f: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        self.takes.info_rro(f).await
    }
    async fn ask_offline_codes(&self, e: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        self.takes.ask_offline_codes(e).await
    }
}

/// The stand, its tax service and the register's REST listener, a shift open.
async fn opened() -> (Stand, Arc<Tax>, Router) {
    let s = stand_with(false).await;
    let tax = Arc::new(Tax::default());
    let registry = BindingsRegistry::build_from_db(
        s.app.db_secure(),
        s.app.db(),
        tax.clone() as Arc<dyn DpsChannel>,
        &FixtureLoader,
    )
    .await
    .expect("registry");
    let r = router(IngressState {
        main_pool: s.app.db().clone(),
        secure_pool: s.app.db_secure().clone(),
        listener_fn: FN.to_string(),
        driver_id: DriverId::new(DRIVER).unwrap(),
        protocol: Protocol::Rest,
        write_path: production_write_path(s.app.clone(), Arc::new(registry)),
        key_valid_to: None,
        registry: None,
    });
    let open = command(
        "SHIFT_OPEN",
        "open",
        json!({"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}}),
    );
    assert_eq!(post(&r, &open).await.0, StatusCode::OK);
    (s, tax, r)
}

fn command(command_type: &str, idem: &str, payload: Value) -> Value {
    json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": idem,
        "cashier_id": OPENER,
        "department": null,
        "return_check_number": null,
        "payload": payload,
    })
}

/// A cash sale of `price` rounded by `rounding`, paid exactly.
fn sale(idem: &str, price: i64, rounding: i64) -> Value {
    command(
        "SELL",
        idem,
        json!({
            "direction": "SALE",
            "goods": [{"name": "Товар", "quantity_milli": 1000, "price_kopecks": price,
                       "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}],
            "payments": [{"type": "CASH", "amount_kopecks": price + rounding}],
            "totals": {"sale_kopecks": price, "return_kopecks": 0},
            "cash_rounding_kopecks": rounding,
        }),
    )
}

/// A sale of 50.35 rounded by neither rule: down by 0.05, where both round up.
fn off_table(idem: &str) -> Value {
    sale(idem, 5035, -5)
}

fn request(cmd: &Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/ingress/webcheck")
        .header("content-type", "application/json")
        .body(Body::from(cmd.to_string()))
        .unwrap()
}

async fn post(r: &Router, cmd: &Value) -> (StatusCode, Value) {
    let resp = r.clone().oneshot(request(cmd)).await.expect("answers");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).expect("a JSON answer"),
    )
}

/// The register's sales, `(document id, state)`, in order.
async fn sales(s: &Stand) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT lower(hex(document_id)), state FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = 'SELL' ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap()
}

/// The notes as they are on record NOW, `(entity type, document id, severity, payload)`.
async fn notes(s: &Stand) -> Vec<(String, String, String, Value)> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT entity_type, entity_id, severity, event_payload_json FROM audit_log \
         WHERE event_type = 'CASH_ROUNDING_OFF_TABLE' ORDER BY audit_id",
    )
    .fetch_all(s.db())
    .await
    .unwrap();
    rows.into_iter()
        .map(|(t, id, severity, p)| (t, id, severity, serde_json::from_str(&p).unwrap()))
        .collect()
}

/// The note of an [`off_table`] sale whose document is `document_id`.
fn note_on(document_id: &str) -> (String, String, String, Value) {
    (
        "fiscal_document".to_string(),
        document_id.to_string(),
        "INFO".to_string(),
        json!({"goods_kop": 5035, "rounding": -5, "table_rounding": 15, "ten_rounding": 5}),
    )
}

/// The note is on record at the moment the answer is returned — nothing is waited for.
#[tokio::test]
async fn the_note_is_on_record_when_the_answer_is_returned() {
    let (s, _tax, r) = opened().await;
    let mut expected = Vec::new();
    for idem in ["off-1", "off-2", "off-3"] {
        let (status, answer) = post(&r, &off_table(idem)).await;
        let on_record = notes(&s).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        expected.push(note_on(answer["document_id"].as_str().unwrap()));
        assert_eq!(on_record, expected, "{idem}");
    }
    // By a rule (to 10 kopecks), and not rounded: none.
    for (idem, rounding) in [("ten", 5), ("unrounded", 0)] {
        let (status, answer) = post(&r, &sale(idem, 5035, rounding)).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(notes(&s).await, expected, "{idem}");
    }
}

/// A receipt whose answer from the tax service was lost has a document too, not issued yet: noted
/// when the client is told it is in progress.
#[tokio::test]
async fn a_held_receipt_is_noted_when_it_is_answered() {
    let (s, tax, r) = opened().await;
    tax.lose_next.store(true, Ordering::SeqCst);
    let (status, answer) = post(&r, &off_table("held")).await;
    let on_record = notes(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    let sales = sales(&s).await;
    let [(document_id, state)] = sales.as_slice() else {
        panic!("one sale: {sales:?}");
    };
    assert_eq!(state, "SENDING");
    assert_eq!(on_record, [note_on(document_id)]);
}

/// The client hangs up while its sale is on the wire (the request's future is dropped, as the
/// server drops it): the receipt is issued AND noted by the task the shutdown waits for.
#[tokio::test]
async fn a_client_that_hung_up_leaves_the_receipt_and_the_note() {
    let (s, tax, r) = opened().await;
    tax.hold_next.store(true, Ordering::SeqCst);
    let asked = tokio::spawn(r.clone().oneshot(request(&off_table("left"))));
    tokio::time::timeout(Duration::from_secs(10), tax.reached.notified())
        .await
        .expect("the sale's send is on the wire");
    asked.abort();
    assert!(asked.await.unwrap_err().is_cancelled(), "no answer");
    assert_eq!(notes(&s).await, [], "the sale is still on the wire");
    tax.release.notify_one();

    let tasks = s.app.write_path_tasks();
    tasks.close();
    tokio::time::timeout(Duration::from_secs(10), tasks.wait())
        .await
        .expect("the write path ends");
    let on_record = notes(&s).await;
    let sales = sales(&s).await;
    let [(document_id, state)] = sales.as_slice() else {
        panic!("one sale: {sales:?}");
    };
    assert_eq!(state, "ACK");
    assert_eq!(on_record, [note_on(document_id)]);
}

/// The same request again, and one with another rounding under its key: no second note.
#[tokio::test]
async fn a_repeat_writes_no_second_note() {
    let (s, _tax, r) = opened().await;
    let (status, first) = post(&r, &off_table("again")).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let expected = [note_on(first["document_id"].as_str().unwrap())];
    for _ in 0..2 {
        let (status, repeat) = post(&r, &off_table("again")).await;
        assert_eq!(status, StatusCode::OK, "{repeat}");
        assert_eq!(repeat["document_id"], first["document_id"]);
        assert_eq!(notes(&s).await, expected);
    }
    let (status, conflict) = post(&r, &sale("again", 5035, 25)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(notes(&s).await, expected);
    assert_eq!(sales(&s).await.len(), 1);
}
