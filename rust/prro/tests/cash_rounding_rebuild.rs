//! A receipt with a cash rounding and every rebuild of its XML from the STORED payload: the
//! rounding (`SMB` with `SMP` / `SMM` on the cash line) must survive each of them.
//!
//! - the re-chain of the undelivered offline tail, for both of its causes: a code request whose
//!   answer was lost and which the tax service processed, and the ruling "not accepted — deliver
//!   the rest" (one entrance, `rechain::rechain_tail`, called by the drain);
//! - the re-sign after a MAC recovery;
//! - the signing of a `PREPARED` document resumed at the start of the service;
//! - the re-issue offline of an online receipt whose send never left (a new document from the
//!   request as recorded).
//!
//! Real doors: the ingress and the write path, the supervisor's drain tick, the boot
//! reconciliation, a stub tax service that checks the `<MAC>` chain by the bytes it holds
//! (`tests/drain_stop_common`). Made-up names and sums.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use drain_stop_common::*;
use prro::app::App;
use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::invariant_scan::assert_clean;
use prro::db::models::ids::DocumentId;
use prro::operator_actions::{ActionRequest, Entry};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::supervisor::drain_tick_for_testing;
use prro::services::offline_sync::offline_code_replenish::{
    OfflineCodeReplenishService, RequestedBy,
};
use prro::services::offline_sync::rechain::EVENT_TAIL_RECHAINED;
use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
use prro::services::write_path::error_routing::MacRecoveryHint;
use prro::services::write_path::mac_recovery::{run_mac_recovery, MacRecoveryOutcome};
use prro::services::write_path::stage_sign::SigningContext;
use serde_json::json;
use sqlx::{Row, SqlitePool};

// ─── the receipts ───────────────────────────────────────────────────────────────────────────────

/// A receipt of one good: `(request key, command, goods, rounding, cash handed over)`.
type Receipt = (&'static str, &'static str, u64, i64, u64);

/// A sale rounded up and paid with change, a sale rounded down, a return rounded down, a return
/// rounded up.
const RECEIPTS: [Receipt; 4] = [
    ("up", "SELL", 23837, 13, 24000),
    ("down", "SELL", 5051, -1, 5050),
    ("ret-down", "RETURN", 1013, -13, 1000),
    ("ret-up", "RETURN", 2046, 4, 2050),
];

/// The cash line each of [`RECEIPTS`] signs.
const CASH_LINES: [&str; 4] = [
    r#"<M N="2" NM="Готівка" RM="150" SM="24000" SMB="23837" SMP="13" T="0"></M>"#,
    r#"<M N="2" NM="Готівка" SM="5050" SMB="5051" SMM="1" T="0"></M>"#,
    r#"<M N="2" NM="Готівка" SM="1000" SMB="1013" SMM="13" T="0"></M>"#,
    r#"<M N="2" NM="Готівка" SM="2050" SMB="2046" SMP="4" T="0"></M>"#,
];

fn payload((_, command, goods, rounding, cash): Receipt) -> String {
    let (direction, sale, ret) = match command {
        "SELL" => ("SALE", goods, 0),
        _ => ("RETURN", 0, goods),
    };
    json!({
        "direction": direction,
        "goods": [{"name": "Item", "quantity_milli": 1000, "price_kopecks": goods,
                   "tax_group_1": 1, "tax_group_2": 0, "article_code": 1}],
        "payments": [{"type": "CASH", "amount_kopecks": cash}],
        "totals": {"sale_kopecks": sale, "return_kopecks": ret},
        "cash_rounding_kopecks": rounding,
    })
    .to_string()
}

/// Every one of [`RECEIPTS`] issued offline by cashier A.
async fn issue_the_receipts(g: &Gateway) {
    for r in RECEIPTS {
        issue(g, CASHIER_A, r.1, r.0, &payload(r)).await;
    }
}

// ─── the ledger as stored ───────────────────────────────────────────────────────────────────────

/// A document as stored, its XML as text.
#[derive(Debug, Clone, PartialEq)]
struct Doc {
    id: Vec<u8>,
    doc_type: String,
    state: String,
    previous: String,
    payload: String,
    xml: String,
    signed: Vec<u8>,
}

impl Doc {
    fn is_receipt(&self) -> bool {
        matches!(self.doc_type.as_str(), "SELL" | "RETURN")
    }
}

/// Every document with its files, in `lnd` order; what is not there is empty.
async fn docs(pool: &SqlitePool) -> Vec<Doc> {
    sqlx::query(
        "SELECT fd.document_id, fd.doc_type, fd.state, fd.payload_json, \
                lower(hex(COALESCE(fd.previous_hash, x''))) AS previous, \
                COALESCE((SELECT content FROM document_files f \
                  WHERE f.document_id = fd.document_id AND f.kind = 'PAYLOAD_XML'), x'') AS xml, \
                COALESCE((SELECT content FROM document_files f \
                  WHERE f.document_id = fd.document_id AND f.kind = 'SIGNED_XML'), x'') AS signed \
         FROM fiscal_documents fd WHERE fd.fiscal_number = ? ORDER BY fd.lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|r| Doc {
        id: r.get("document_id"),
        doc_type: r.get("doc_type"),
        state: r.get("state"),
        previous: r.get("previous"),
        payload: r.get("payload_json"),
        xml: text(r.get("xml")),
        signed: r.get("signed"),
    })
    .collect()
}

fn text(xml: Vec<u8>) -> String {
    prro::xml::cp1251::decode(&xml).expect("cp1251 text")
}

/// The `<M …></M>` lines of a document.
fn payment_lines(xml: &str) -> Vec<&str> {
    xml.match_indices("<M ")
        .map(|(at, _)| {
            let end = xml[at..].find("</M>").expect("</M>") + "</M>".len();
            &xml[at..at + end]
        })
        .collect()
}

/// `xml` with nothing inside `<MAC>`.
fn without_mac(xml: &str) -> String {
    let open = xml.rfind("<MAC").expect("a <MAC> element");
    let from = open + xml[open..].find('>').expect("the tag's end") + 1;
    let to = xml.find("</MAC>").expect("</MAC>");
    format!("{}{}", &xml[..from], &xml[to..])
}

/// `new` is `old` rebuilt: another previous hash inside `<MAC>`, everything else to the byte.
fn assert_only_the_mac_differs(old: &Doc, new: &Doc) {
    assert_eq!(new.id, old.id);
    assert_eq!(new.payload, old.payload);
    assert_ne!(new.previous, old.previous, "{}: rebuilt", old.doc_type);
    assert_eq!(mac_of(new.xml.as_bytes()), new.previous);
    assert_eq!(without_mac(&new.xml), without_mac(&old.xml));
}

/// The receipts among `docs` carry [`CASH_LINES`], in order.
fn assert_the_cash_lines(docs: &[Doc]) {
    let lines: Vec<&str> = docs
        .iter()
        .filter(|d| d.is_receipt())
        .flat_map(|d| payment_lines(&d.xml))
        .collect();
    assert_eq!(lines, CASH_LINES);
}

/// Every document of `before` was re-chained and delivered: only the hash in `<MAC>` differs, what
/// was sent is what is stored, the printed bytes never went out.
async fn assert_delivered_rechained(g: &Gateway, before: &[Doc]) -> Vec<Doc> {
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE");
    let after = docs(pool).await;
    let sent = g.tax.envelopes.lock().unwrap().clone();
    let after: Vec<Doc> = before
        .iter()
        .map(|old| after.iter().find(|d| d.id == old.id).unwrap().clone())
        .collect();
    for (old, new) in before.iter().zip(&after) {
        assert_eq!(new.state, "ACK", "{}", new.doc_type);
        assert_only_the_mac_differs(old, new);
        assert!(sent.iter().any(|e| e.check_sign == new.signed));
        assert!(!sent.iter().any(|e| e.check_sign == old.signed));
    }
    g.tax.assert_nothing_registered_twice();
    assert_clean(pool).await;
    after
}

async fn supervisor_drain(g: &Gateway) {
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

// ─── the re-chain of the offline tail ───────────────────────────────────────────────────────────

/// A shift opened online with one sale, a code request whose answer is lost, then [`RECEIPTS`]
/// offline; the link comes back — the request `processed` by the tax service or not — the
/// supervisor's drain runs once, and the shift is closed online. The tail as printed, the tail as
/// delivered, the Z's cash line.
async fn a_shift_with_a_rounded_tail(processed: bool) -> (Vec<Doc>, Vec<Doc>, String) {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "SELL", "online", CASH_SALE).await;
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
    go_offline(&g, 20).await;
    issue_the_receipts(&g).await;
    let before: Vec<Doc> = docs(pool)
        .await
        .into_iter()
        .filter(|d| d.state == "OFFLINE_LOCAL_ACK")
        .collect();
    assert_the_cash_lines(&before);
    link_back(&g).await;
    if processed {
        g.tax.process_code_request();
    }

    supervisor_drain(&g).await;

    let rechained = audit_rows(pool, EVENT_TAIL_RECHAINED).await.len();
    assert_eq!(rechained, usize::from(processed));
    let after = if processed {
        assert_delivered_rechained(&g, &before).await
    } else {
        assert_eq!(node_mode(pool).await, "ONLINE");
        docs(pool)
            .await
            .into_iter()
            .filter(|d| before.iter().any(|b| b.id == d.id))
            .collect()
    };
    issue_online(&g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
    assert_clean(pool).await;
    let z = docs(pool).await.pop().expect("the Z");
    assert_eq!(z.doc_type, "Z_REPORT");
    let lines = payment_lines(&z.xml);
    assert_eq!(lines.len(), 1, "{lines:?}");
    (before, after, lines[0].to_string())
}

/// The lost code request was processed: the tail with rounded receipts is re-chained and delivered
/// in one run, only the hash inside `<MAC>` changed; the Z counts the roundings as it does for the
/// same shift whose tail went out as printed.
#[tokio::test]
async fn a_tail_with_rounded_receipts_is_rechained_and_delivered() {
    let (_, after, z) = a_shift_with_a_rounded_tail(true).await;
    assert_the_cash_lines(&after);
    let (printed, delivered, twin_z) = a_shift_with_a_rounded_tail(false).await;
    for (old, new) in printed.iter().zip(&delivered) {
        assert_eq!(new.state, "ACK");
        assert_eq!((&new.xml, &new.signed), (&old.xml, &old.signed));
    }
    assert_eq!(z, twin_z);
    // 15.00 online + 238.50 + 50.50; 10.00 + 20.50 given back.
    assert_eq!(
        z,
        r#"<M NM="Готівка" SMI="30400" SMIM="1" SMIP="13" SMO="3050" SMOM="13" SMOP="4" T="0"></M>"#
    );
}

/// "Not accepted — deliver the rest": the first offline sale is refused, the rounded receipts and
/// the shift's Z behind it are kept as printed; the next drain re-chains them — the Z with its
/// rounding totals too — and delivers them.
#[tokio::test]
async fn the_rest_kept_by_a_ruling_is_rechained_with_its_roundings() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    go_offline(&g, 20).await;
    issue(&g, CASHIER_A, "SELL", "refused", CASH_SALE).await;
    issue_the_receipts(&g).await;
    issue(&g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
    let before = docs(pool).await;
    link_back(&g).await;
    g.tax.reject_send_in(1); // the session's BEGIN, the sale ← refused
    stop(&g).await;

    let_the_window_pass(pool).await;
    let ruling = ActionRequest::ResolveOperatorPending {
        fiscal_number: FN.into(),
        reservation_id: pending_reservation_hex(pool).await,
        resolution: "not-accepted-offline-deliver-rest".into(),
        accepted_fiscal_number: None,
        mac_seed: None,
    };
    let command = ruling.command();
    let result = runner(&g)
        .run_in_service(ruling.parse().unwrap(), Entry::AdminPage)
        .await;
    let report = prro::operator_actions::report(command, &result);
    assert_eq!(report.exit_code, 0, "{report:?}");
    // The opening, the session's BEGIN and the refused sale come before the rest.
    let rest = &before[3..];
    assert_eq!(rest.len(), RECEIPTS.len() + 1);
    assert_eq!(docs(pool).await[3..], *rest, "kept as printed");

    let minute = Duration::from_secs(60);
    g.app.advance_drain_backoff_for_testing(FN, minute).await;
    supervisor_drain(&g).await;

    let rows = audit_rows(pool, EVENT_TAIL_RECHAINED).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1["cause"], "ruling_not_accepted");
    let after = assert_delivered_rechained(&g, rest).await;
    assert_the_cash_lines(&after);
    let z = after.last().unwrap();
    assert_eq!(z.doc_type, "Z_REPORT");
    // The refused sale's 15.00 is in the Z as printed.
    assert_eq!(
        payment_lines(&z.xml),
        [
            r#"<M NM="Готівка" SMI="30400" SMIM="1" SMIP="13" SMO="3050" SMOM="13" SMOP="4" T="0"></M>"#
        ]
    );
}

// ─── the re-sign after a MAC recovery ───────────────────────────────────────────────────────────

/// Each rounded receipt re-signed onto the hash the tax service names: only the hash inside `<MAC>`
/// changes, the cash line keeps its rounding, the signed file holds the new XML.
#[tokio::test]
async fn a_mac_recovery_resigns_a_rounded_receipt_with_its_rounding() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    for r in RECEIPTS {
        issue_online(&g, CASHIER_A, r.1, r.0, &payload(r)).await;
    }
    let before: Vec<Doc> = docs(pool)
        .await
        .into_iter()
        .filter(Doc::is_receipt)
        .collect();
    assert_the_cash_lines(&before);
    // The state the recovery takes a document in: refused for its hash, not recovered yet.
    sqlx::query(
        "UPDATE fiscal_documents SET state = 'ERROR_RETRYABLE' \
         WHERE doc_type IN ('SELL', 'RETURN')",
    )
    .execute(pool)
    .await
    .unwrap();
    let store = "deadbeef0123456789abcdef0123456789abcdef0123456789abcdef01234567";
    let hint = MacRecoveryHint {
        raw_error_message: format!("ERROR_BAD_HASH_PREV  store {store} chk {}", "00".repeat(32)),
    };
    for old in &before {
        let id = DocumentId::from_bytes(old.id.clone().try_into().unwrap());
        let ran = run_mac_recovery(pool, &signing_ctx_for(CASHIER_A), id, &hint).await;
        assert_eq!(ran.expect("recovered"), MacRecoveryOutcome::Resigned);
    }
    let after: Vec<Doc> = docs(pool)
        .await
        .into_iter()
        .filter(Doc::is_receipt)
        .collect();
    assert_eq!(after.len(), before.len());
    for (old, new) in before.iter().zip(&after) {
        assert_only_the_mac_differs(old, new);
        assert_eq!(new.previous, store);
        let signed = prro_crypto::cms::signed_data::extract_econtent(&new.signed).unwrap();
        assert_eq!(text(signed), new.xml, "the signed file");
    }
    assert_the_cash_lines(&after);
}

// ─── the start of the service over a PREPARED document ──────────────────────────────────────────

/// Signs as the register does until told to hang: from then on a signature is asked for, its XML
/// kept, and never comes back.
struct Hanging {
    inner: Arc<dyn CryptoProvider>,
    asked: Arc<Mutex<Option<Vec<Vec<u8>>>>>,
}

#[async_trait]
impl CryptoProvider for Hanging {
    async fn sign_cms_detached(
        &self,
        request: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        let hangs = match self.asked.lock().unwrap().as_mut() {
            Some(asked) => {
                asked.push(request.canonical_xml.to_vec());
                true
            }
            None => false,
        };
        if hangs {
            std::future::pending::<()>().await;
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

struct HangingLoader(Arc<Mutex<Option<Vec<Vec<u8>>>>>);

#[async_trait]
impl OperatorKeyLoader for HangingLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let mut ctx = signing_ctx_for(operator_id);
        ctx.provider = Arc::new(Hanging {
            inner: ctx.provider,
            asked: Arc::clone(&self.0),
        });
        Ok(ctx)
    }
}

/// The service dies while a rounded receipt is being signed: the document rests `PREPARED`. The
/// next start builds its XML from the stored payload — byte for byte the XML that was being signed —
/// signs and delivers it.
#[tokio::test]
async fn a_prepared_rounded_receipt_is_signed_at_the_start_as_it_would_have_been() {
    let mut g = gateway(Seam::Closed).await;
    let asked = Arc::new(Mutex::new(None));
    g.registry = Arc::new(
        BindingsRegistry::build_from_db(
            g.app.db_secure(),
            g.app.db(),
            g.tax.clone(),
            &HangingLoader(Arc::clone(&asked)),
        )
        .await
        .expect("the registry builds"),
    );
    g.wp = Arc::new(InlineWritePath::new(g.app.clone(), g.registry.clone()));
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    *asked.lock().unwrap() = Some(Vec::new());
    let body = payload(RECEIPTS[0]);
    let died = tokio::time::timeout(
        Duration::from_secs(5),
        drive(&g, CASHIER_A, "SELL", "up", &body),
    )
    .await;
    assert!(died.is_err(), "fixture: the signature never came back");
    let being_signed = asked.lock().unwrap().take().unwrap();
    assert_eq!(being_signed.len(), 1, "fixture: one signature asked for");
    assert_eq!(doc_state(g.app.db(), "up").await, "PREPARED", "fixture");

    // What the dead process left on the disk: the signing that never ends still holds the service's
    // lock on the first files.
    let left = tempfile::tempdir().unwrap();
    let mut cfg = g.cfg.clone();
    cfg.database.db_path = left.path().join("main.db");
    cfg.database.secure_db_path = left.path().join("secure.db");
    for (from, to) in [
        (g.app.db(), &cfg.database.db_path),
        (g.app.db_secure(), &cfg.database.secure_db_path),
    ] {
        sqlx::query("VACUUM INTO ?")
            .bind(to.display().to_string())
            .execute(from)
            .await
            .unwrap();
    }
    let app = App::boot(cfg).await.expect("the service starts again");
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    app.reconcile_pending_with(ReconciliationRuntime::single_fn(view))
        .await
        .expect("boot reconciliation");

    let pool = app.db();
    // Taken by the tax service; its confirmation is the next pass's.
    assert_eq!(doc_state(pool, "up").await, "SENT");
    let sale = docs(pool).await.pop().unwrap();
    let sent = g.tax.envelopes.lock().unwrap().pop().unwrap();
    assert_eq!(sent.check_sign, sale.signed);
    assert_eq!(sale.xml, text(being_signed[0].clone()));
    assert_eq!(payment_lines(&sale.xml), CASH_LINES[..1]);
    assert_clean(pool).await;
}

// ─── the re-issue of a receipt whose send never left ────────────────────────────────────────────

/// An online rounded sale cannot open the connection: its document is aborted, and the same request
/// is issued offline — a new document from the request as recorded, with the same cash line.
#[tokio::test]
async fn a_rounded_sale_that_never_left_is_reissued_offline_with_its_rounding() {
    let g = gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    let codes: Vec<String> = (0..10).map(|i| format!("STOP-{i}")).collect();
    prro::admin::seed_dps_offline_codes(pool, FN, &codes)
        .await
        .expect("codes");
    g.tax.cut_link(0, Some(accept_and_close_relay().await));

    issue(&g, CASHIER_A, "SELL", "up", &payload(RECEIPTS[0])).await;

    let sales: Vec<Doc> = docs(pool)
        .await
        .into_iter()
        .filter(Doc::is_receipt)
        .collect();
    let states: Vec<&str> = sales.iter().map(|d| d.state.as_str()).collect();
    assert_eq!(states, ["ABORTED", "OFFLINE_LOCAL_ACK"]);
    assert_eq!(sales[1].payload, sales[0].payload);
    for sale in &sales {
        assert_eq!(payment_lines(&sale.xml), CASH_LINES[..1]);
    }
    assert_clean(pool).await;
}
