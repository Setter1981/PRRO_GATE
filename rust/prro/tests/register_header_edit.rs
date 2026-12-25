//! A register's header changed between its documents (`admin_w4_z0::set_register_header_by`).
//!
//! - The names and the address change at any time: a document already issued keeps the header it was
//!   issued under, the next one carries the new — within one shift, and over an undelivered offline
//!   tail, which is delivered as printed or re-chained all the same.
//! - The tax number and the VAT number are in the signed XML (`<DAT TN>`), which the signing and
//!   the re-chain build from the current settings: they change only with no open shift and no
//!   document being signed, sent or waiting for its delivery.
//!
//! Real doors: the ingress and the write path, the supervisor's drain tick, a stub tax service that
//! checks the `<MAC>` chain by the bytes it holds (`tests/drain_stop_common`). Made-up names and
//! numbers.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use drain_stop_common::*;
use prro::admin_w4_z0::{
    set_register_header_by, CfgAdminError, HeaderChange, HeaderChangeObstacle, HEADER_AUDIT_EVENT,
};
use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::invariant_scan::assert_clean;
use prro::db::repositories::fiscal_documents::TAX_NUMBER_IN_USE_STATES;
use prro::db::repositories::fiscal_number_config as fn_repo;
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::supervisor::drain_tick_for_testing;
use prro::services::offline_sync::offline_code_replenish::{
    OfflineCodeReplenishService, RequestedBy,
};
use prro::services::offline_sync::rechain::EVENT_TAIL_RECHAINED;
use prro::services::print_view::Selector;
use prro::services::printable::{self, PrintBlock, PrintSource};
use prro::services::write_path::stage_sign::SigningContext;
use sqlx::SqlitePool;
use tokio::sync::Notify;

// ─── the header and its change ──────────────────────────────────────────────────────────────────

const OLD: [&str; 3] = ["ТОВ «Перша»", "Кіоск 1", "м. Умовне, вул. Перша, 1"];
const NEW: [&str; 3] = ["ТОВ «Друга»", "Кіоск 2", "м. Умовне, вул. Друга, 2"];

fn names(header: [&str; 3]) -> HeaderChange {
    HeaderChange {
        org_name: Some(header[0].into()),
        point_name: Some(header[1].into()),
        address: Some(header[2].into()),
        ..HeaderChange::default()
    }
}

fn tax_number(number: &str) -> HeaderChange {
    HeaderChange {
        tax_number: Some(number.into()),
        ..HeaderChange::default()
    }
}

fn vat_number(number: &str) -> HeaderChange {
    HeaderChange {
        vat_number: Some(number.into()),
        ..HeaderChange::default()
    }
}

/// The change must be taken.
async fn set(g: &Gateway, change: HeaderChange) {
    let changed = set_register_header_by(g.app.db(), FN, change, None).await;
    assert!(changed.expect("the change is taken"), "something changed");
}

/// The change must be refused for its numbers, the whole of it: what stood in the way.
async fn refused(g: &Gateway, change: HeaderChange) -> HeaderChangeObstacle {
    let pool = g.app.db();
    let header = header_row(pool).await;
    let audited = audit_rows(pool, HEADER_AUDIT_EVENT).await.len();
    let refusal = set_register_header_by(pool, FN, change, None)
        .await
        .expect_err("the change is refused");
    assert_eq!(refusal.exit_code(), 64);
    assert_eq!(header_row(pool).await, header, "nothing written");
    assert_eq!(audit_rows(pool, HEADER_AUDIT_EVENT).await.len(), audited);
    let text = refusal.to_string();
    assert!(text.contains("HEADER_CHANGE_NEEDS_CLOSED_SHIFT"), "{text}");
    match refusal {
        CfgAdminError::HeaderChangeNeedsClosedShift(fiscal_number, obstacle) => {
            assert_eq!(fiscal_number, FN);
            match &obstacle {
                HeaderChangeObstacle::Shift { state } => assert!(text.contains(state), "{text}"),
                HeaderChangeObstacle::Document {
                    document_id, state, ..
                } => assert!(
                    text.contains(document_id) && text.contains(state),
                    "{text}"
                ),
            }
            obstacle
        }
        other => panic!("refused for something else: {other:?}"),
    }
}

fn shift(state: &str) -> HeaderChangeObstacle {
    HeaderChangeObstacle::Shift {
        state: state.into(),
    }
}

type Header = (
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
);

async fn header_row(pool: &SqlitePool) -> Header {
    let r = fn_repo::get(pool, FN).await.unwrap().expect("the register");
    (
        r.org_name,
        r.point_name,
        r.org_address,
        r.tax_number,
        r.vat_payer_inn,
    )
}

// ─── the documents ──────────────────────────────────────────────────────────────────────────────

/// The register with the header [`OLD`], online; the tax service checks the chain.
async fn a_register() -> Gateway {
    let g = gateway(Seam::Closed).await;
    g.tax.check_the_chain();
    set(&g, names(OLD)).await;
    g
}

/// `(document id, tax number of its XML)` of the newest document of `doc_type`.
async fn newest(pool: &SqlitePool, doc_type: &str) -> ([u8; 16], String) {
    let (id, xml): (Vec<u8>, Vec<u8>) = sqlx::query_as(
        "SELECT fd.document_id, f.content FROM fiscal_documents fd \
         JOIN document_files f ON f.document_id = fd.document_id AND f.kind = 'PAYLOAD_XML' \
         WHERE fd.doc_type = ? ORDER BY fd.lnd DESC LIMIT 1",
    )
    .bind(doc_type)
    .fetch_one(pool)
    .await
    .expect("the document and its XML");
    let xml = prro::xml::cp1251::decode(&xml).expect("cp1251 text");
    let at = xml.find(" TN=\"").expect("TN") + " TN=\"".len();
    let number = xml[at..at + xml[at..].find('"').unwrap()].to_string();
    (id.try_into().expect("16 bytes"), number)
}

/// The document of a request: its id.
async fn of_request(pool: &SqlitePool, idem: &str) -> [u8; 16] {
    let id: Vec<u8> = sqlx::query_scalar(
        "SELECT fd.document_id FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id WHERE i.idempotency_key = ?",
    )
    .bind(idem)
    .fetch_one(pool)
    .await
    .expect("the request's document");
    id.try_into().expect("16 bytes")
}

/// The signed bytes of a document, as stored.
async fn signed(pool: &SqlitePool, id: [u8; 16]) -> Vec<u8> {
    sqlx::query_scalar(
        "SELECT content FROM document_files WHERE document_id = ? AND kind = 'SIGNED_XML'",
    )
    .bind(&id[..])
    .fetch_one(pool)
    .await
    .expect("signed")
}

async fn print(g: &Gateway, id: [u8; 16]) -> PrintBlock {
    printable::build(
        g.app.db(),
        g.app.db_secure(),
        FN,
        &PrintSource::Stored(Selector::Id(id)),
        Some(prro_print::Width::new(48).expect("80 mm")),
        chrono::Utc::now(),
    )
    .await
    .expect("the form")
}

fn has(form: &PrintBlock, line: &str) -> bool {
    form.lines.iter().any(|l| l.trim() == line)
}

/// The form is headed by `header`, and by nothing of `other`.
fn assert_header(form: &PrintBlock, header: [&str; 3], other: [&str; 3], what: &str) {
    for line in header {
        assert!(has(form, line), "{what}: {line}: {:#?}", form.lines);
    }
    for line in other {
        assert!(!has(form, line), "{what}: {line}: {:#?}", form.lines);
    }
}

async fn supervisor_drain(g: &Gateway) {
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// The link back, the backlog delivered whole.
async fn deliver(g: &Gateway) {
    link_back(g).await;
    supervisor_drain(g).await;
    assert_eq!(node_mode(g.app.db()).await, "ONLINE", "delivered");
    g.tax.assert_nothing_registered_twice();
}

/// A code request whose answer is lost (`tests/rechain_tail.rs`).
async fn lose_a_code_request(g: &Gateway) {
    g.tax.last_chk_down(true);
    let asked = OfflineCodeReplenishService::replenish_signed_by(
        &g.app,
        g.tax.as_ref(),
        &signing_ctx_for(CASHIER_A),
        FN,
        "12345678",
        1,
        10,
        RequestedBy::Operator,
    )
    .await;
    assert!(asked.is_err(), "fixture: the answer is lost: {asked:?}");
    g.tax.last_chk_down(false);
}

// ─── the names and the address, at any time ─────────────────────────────────────────────────────

/// One shift, the names changed in the middle of it with the register offline: the sales before
/// reprint as they were printed, the sales after and the shift's Z are under the new header, and the
/// offline sale printed before the change is delivered after it with the very bytes it had.
#[tokio::test]
async fn one_shift_prints_each_document_under_the_header_it_was_issued_under() {
    let g = a_register().await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "online-old", CASH_SALE).await;
    go_offline(&g, 20).await;
    issue(&g, CASHIER_A, "SELL", "offline-old", CASH_SALE).await;
    let (online_old, offline_old) = (
        of_request(pool, "online-old").await,
        of_request(pool, "offline-old").await,
    );
    let printed = [print(&g, online_old).await, print(&g, offline_old).await];
    let bytes = signed(pool, offline_old).await;

    set(&g, names(NEW)).await;

    assert_eq!(
        [print(&g, online_old).await, print(&g, offline_old).await],
        printed,
        "the reprint is the print, byte for byte"
    );
    issue(&g, CASHIER_A, "SELL", "offline-new", CASH_SALE).await;
    deliver(&g).await;
    issue_online(&g, CASHIER_A, "SELL", "online-new", CASH_SALE).await;
    issue_online(&g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;

    assert_eq!(signed(pool, offline_old).await, bytes, "never signed again");
    assert_eq!(audit_rows(pool, EVENT_TAIL_RECHAINED).await.len(), 0);
    let sent = g.tax.envelopes.lock().unwrap().clone();
    assert_eq!(
        sent.iter().filter(|e| e.check_sign == bytes).count(),
        1,
        "delivered as printed"
    );
    for idem in ["online-old", "offline-old"] {
        let form = print(&g, of_request(pool, idem).await).await;
        assert_header(&form, OLD, NEW, idem);
    }
    for idem in ["offline-new", "online-new", "z"] {
        let form = print(&g, of_request(pool, idem).await).await;
        assert_header(&form, NEW, OLD, idem);
    }
    assert_clean(pool).await;
}

/// The names changed over an undelivered offline tail that must be re-chained (a code request whose
/// answer was lost was processed after all): it is, and it is delivered — the names are in no byte
/// that is signed.
#[tokio::test]
async fn a_tail_is_rechained_after_the_names_changed() {
    let g = a_register().await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "online", CASH_SALE).await;
    lose_a_code_request(&g).await;
    go_offline(&g, 20).await;
    issue(&g, CASHIER_A, "SELL", "off-a", CASH_SALE).await;
    let sale = of_request(pool, "off-a").await;
    let bytes = signed(pool, sale).await;

    set(&g, names(NEW)).await;
    issue(&g, CASHIER_A, "SELL", "off-b", CASH_SALE).await;
    // The numbers would make it refuse: they do not change.
    assert_eq!(refused(&g, tax_number("87654321")).await, shift("OPENED"));

    g.tax.process_code_request();
    deliver(&g).await;

    assert_eq!(audit_rows(pool, EVENT_TAIL_RECHAINED).await.len(), 1);
    assert_ne!(signed(pool, sale).await, bytes, "fixture: it was re-chained");
    for idem in ["off-a", "off-b"] {
        assert_eq!(doc_state(pool, idem).await, "ACK", "{idem}");
    }
    assert_header(&print(&g, sale).await, OLD, NEW, "re-chained");
    assert_clean(pool).await;
}

// ─── the two numbers ────────────────────────────────────────────────────────────────────────────

/// Refused with the shift open, with the shift closed offline and not delivered yet, and with a
/// shift a person must settle — the names of the same request with it; allowed once the shift is
/// closed and everything is delivered: the next document is signed and printed under the new number.
#[tokio::test]
async fn a_number_changes_only_between_shifts_with_everything_delivered() {
    let g = a_register().await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    let mixed = HeaderChange {
        tax_number: Some("87654321".into()),
        ..names(NEW)
    };
    assert_eq!(refused(&g, mixed.clone()).await, shift("OPENED"));
    assert_eq!(
        refused(&g, vat_number("210987654321")).await,
        shift("OPENED")
    );

    go_offline(&g, 20).await;
    issue(&g, CASHIER_A, "SELL", "off", CASH_SALE).await;
    issue(&g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
    assert_eq!(refused(&g, mixed.clone()).await, shift(CLPD));

    // The same shift, in a person's hands.
    let current = current(pool).await;
    let put = |state: &'static str| async move {
        sqlx::query("UPDATE shifts SET state = ? WHERE shift_id = ?")
            .bind(state)
            .bind(current.as_bytes().to_vec())
            .execute(pool)
            .await
            .unwrap();
    };
    put(RMR).await;
    assert_eq!(refused(&g, mixed.clone()).await, shift(RMR));
    // Even a shift that is over does not let the number go while its tail is on this computer.
    put("CLOSED").await;
    assert!(matches!(
        refused(&g, mixed.clone()).await,
        HeaderChangeObstacle::Document { state, .. } if state == "OFFLINE_LOCAL_ACK"
    ));
    put(CLPD).await;

    deliver(&g).await;
    let z = newest(pool, "Z_REPORT").await;
    assert_eq!(z.1, "12345678");
    set(&g, mixed).await;

    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open-2", NO_GOODS).await;
    let (open, number) = newest(pool, "SHIFT_OPEN").await;
    assert_eq!(number, "87654321", "signed");
    let form = print(&g, open).await;
    assert_header(&form, NEW, OLD, "the opening");
    assert!(has(&form, "ІД 87654321"), "{:#?}", form.lines);
    let old_z = print(&g, z.0).await;
    assert_header(&old_z, OLD, NEW, "the Z before");
    assert!(has(&old_z, "ІД 12345678"), "{:#?}", old_z.lines);

    // The VAT number: set it, and clear it again.
    issue_online(&g, CASHIER_A, "Z_REPORT", "z-2", NO_GOODS).await;
    set(&g, vat_number("210987654321")).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open-3", NO_GOODS).await;
    let (open, number) = newest(pool, "SHIFT_OPEN").await;
    assert_eq!(number, "210987654321", "signed");
    let form = print(&g, open).await;
    assert!(has(&form, "ПН 210987654321"), "{:#?}", form.lines);
    issue_online(&g, CASHIER_A, "Z_REPORT", "z-3", NO_GOODS).await;
    set(&g, vat_number("")).await;
    assert_eq!(header_row(pool).await.4, None);
    assert_clean(pool).await;
}

/// The link lost between two shifts, a shift opening refused: the offline session's BEGIN waits for
/// its delivery with no shift at all.
async fn a_begin_alone(g: &Gateway) {
    let pool = g.app.db();
    go_offline(g, 10).await;
    let answer = drive_without_a_cashier(g).await;
    assert_ne!(answer, 200, "fixture: the opening is refused");
    let documents: Vec<(String, String)> =
        sqlx::query_as("SELECT doc_type, state FROM fiscal_documents")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(
        documents,
        [("OFFLINE_SESSION_BEGIN".into(), "OFFLINE_LOCAL_ACK".into())],
        "fixture"
    );
    assert_eq!(shift_rows(pool).await, [], "fixture: no shift");
}

/// A `SHIFT_OPEN` that names no cashier; its HTTP status.
async fn drive_without_a_cashier(g: &Gateway) -> u16 {
    use prro::db::models::enums::Protocol;
    use prro::db::models::ids::DriverId;
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"SHIFT_OPEN","idempotency_key":"no-cashier","cashier_id":null,"department":null,"return_check_number":null,"payload":{NO_GOODS}}}"#
    );
    prro::runtime::ingress::handler::handle_command(
        &serde_json::from_str(&body).unwrap(),
        FN,
        DriverId::new("drv-test").unwrap(),
        Protocol::Rest,
        g.app.db(),
        g.app.db_secure(),
        &*g.wp,
    )
    .await
    .http_status
}

/// No shift, but the session's BEGIN undelivered: a number is refused, naming the document; the
/// names are not; delivered, the number changes.
#[tokio::test]
async fn a_number_is_refused_over_an_undelivered_session_begin_alone() {
    let g = a_register().await;
    let pool = g.app.db();
    a_begin_alone(&g).await;
    let (begin, lnd): (String, i64) =
        sqlx::query_as("SELECT lower(hex(document_id)), lnd FROM fiscal_documents")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        refused(&g, tax_number("87654321")).await,
        HeaderChangeObstacle::Document {
            document_id: begin,
            lnd,
            state: "OFFLINE_LOCAL_ACK".into()
        }
    );
    set(&g, names(NEW)).await;

    deliver(&g).await;
    set(&g, tax_number("87654321")).await;
    assert_clean(pool).await;
}

/// Which states of a document keep the number: the five in which it may still be signed, or its
/// bytes rebuilt, and no other.
#[tokio::test]
async fn only_an_unfinished_document_keeps_the_number() {
    let g = a_register().await;
    let pool = g.app.db();
    a_begin_alone(&g).await;
    let keeps: Vec<&str> = TAX_NUMBER_IN_USE_STATES
        .iter()
        .map(|s| s.as_str())
        .collect();
    assert_eq!(
        keeps,
        [
            "PREPARED",
            "SIGNED",
            "ENCRYPTED",
            "SENDING",
            "OFFLINE_LOCAL_ACK"
        ]
    );
    let states = [
        "PREPARED",
        "SIGNED",
        "ENCRYPTED",
        "SENDING",
        "SENT",
        "KVT1",
        "KVT2",
        "ACK",
        "OFFLINE_LOCAL_ACK",
        "REJECTED",
        "CANCELLED",
        "ERROR_RETRYABLE",
        "REQUIRES_MANUAL_RECONCILIATION",
        "ABORTED",
    ];
    for (i, state) in states.into_iter().enumerate() {
        sqlx::query("UPDATE fiscal_documents SET state = ?")
            .bind(state)
            .execute(pool)
            .await
            .unwrap();
        let change = tax_number(&format!("876543{i:02}"));
        if keeps.contains(&state) {
            assert!(matches!(
                refused(&g, change).await,
                HeaderChangeObstacle::Document { state: s, .. } if s == state
            ));
        } else {
            set(&g, change).await;
        }
    }
}

// ─── a change while a document is being signed ──────────────────────────────────────────────────

/// Signs as the register does; the first signature after [`arm`](Self::arm) waits for `release`.
struct Paused {
    inner: Arc<dyn CryptoProvider>,
    gate: Arc<Gate>,
}

#[derive(Default)]
struct Gate {
    armed: AtomicBool,
    asked: Notify,
    release: Notify,
}

#[async_trait]
impl CryptoProvider for Paused {
    async fn sign_cms_detached(
        &self,
        request: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        if self.gate.armed.swap(false, Ordering::SeqCst) {
            self.gate.asked.notify_one();
            self.gate.release.notified().await;
        }
        self.inner.sign_cms_detached(request).await
    }
    async fn verify_dstu(
        &self,
        _: &[u8],
        _: &[u8],
        _: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        unreachable!("verify_dstu is not exercised here");
    }
    async fn unwrap_envelope(
        &self,
        _: &[u8],
        _: &[u8],
        _: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        unreachable!("unwrap_envelope is not exercised here");
    }
    async fn fetch_cert_by_ski(
        &self,
        _: &[String],
        _: &[u8; 32],
        _: Duration,
    ) -> Result<CertDer, CryptoError> {
        unreachable!("fetch_cert_by_ski is not exercised here");
    }
}

struct PausedLoader(Arc<Gate>);

#[async_trait]
impl OperatorKeyLoader for PausedLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = signing_ctx_for(operator_id);
        ctx.provider = Arc::new(Paused {
            inner: ctx.provider,
            gate: Arc::clone(&self.0),
        });
        Ok(ctx)
    }
}

/// Between the minting of a document (its header pinned) and its signature — the writer takes no
/// lease of the register — a change of the number is refused by the `PREPARED` row itself, so what
/// is signed is what was pinned. Seen on the BEGIN of an offline session, which has no shift row to
/// refuse by, and on an online opening, which has.
#[tokio::test]
async fn a_number_is_refused_while_a_document_rests_prepared() {
    for offline in [true, false] {
        let mut g = a_register().await;
        let gate = Arc::new(Gate::default());
        g.registry = Arc::new(
            BindingsRegistry::build_from_db(
                g.app.db_secure(),
                g.app.db(),
                g.tax.clone(),
                &PausedLoader(Arc::clone(&gate)),
            )
            .await
            .expect("the registry builds"),
        );
        g.wp = Arc::new(InlineWritePath::new(g.app.clone(), g.registry.clone()));
        let pool = g.app.db();
        if offline {
            go_offline(&g, 10).await;
        }

        gate.armed.store(true, Ordering::SeqCst);
        let (answer, obstacle) = tokio::join!(
            drive(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS),
            async {
                tokio::time::timeout(Duration::from_secs(20), gate.asked.notified())
                    .await
                    .expect("a signature is asked for");
                let resting: Vec<String> =
                    sqlx::query_scalar("SELECT state FROM fiscal_documents")
                        .fetch_all(pool)
                        .await
                        .unwrap();
                assert_eq!(resting, ["PREPARED"], "fixture");
                let obstacle = refused(&g, tax_number("87654321")).await;
                gate.release.notify_one();
                obstacle
            }
        );
        assert_eq!(answer.status, 200, "{answer:?}");
        if offline {
            assert!(
                matches!(&obstacle, HeaderChangeObstacle::Document { state, .. } if state == "PREPARED"),
                "{obstacle:?}"
            );
        } else {
            assert_eq!(obstacle, shift("OPENING"));
        }
        let first = if offline {
            "OFFLINE_SESSION_BEGIN"
        } else {
            "SHIFT_OPEN"
        };
        let (id, number) = newest(pool, first).await;
        assert_eq!(number, "12345678", "signed as pinned");
        let form = print(&g, id).await;
        assert!(has(&form, "ІД 12345678"), "{:#?}", form.lines);
        assert_clean(pool).await;
    }
}
