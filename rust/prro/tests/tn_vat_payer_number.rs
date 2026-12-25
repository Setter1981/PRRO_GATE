//! The document header's `TN` "as WebCheck does" (operator decision 2026-12-14): the
//! register's VAT payer number when one is set, otherwise its tax number
//! (`fiscal_number_config::header_tn`).
//!
//! Every document is issued through the ONE production write path (`handle_command` → inline)
//! on the console stand (its tax service is a stub that accepts everything; nothing contacts a
//! real server), and the `TN` is read back from each document's stored `PAYLOAD_XML` — the
//! bytes that were signed. The offline-code request (T=112) is made by the running service's
//! own automation (`auto_replenish::tick_for_register`) with a signer that keeps the bytes it
//! was given. The numbers are invented.

mod admin_ui_common;
mod common;
mod console_stand;

use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use console_stand::*;
use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::ingress::dto::{CanonicalCommand, CanonicalResponse};
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::services::offline_sync::auto_replenish::{tick_for_register, Memory, Outcome, Settings};
use prro::services::offline_sync::return_online_probe;
use prro::services::print_view::{document_view, register_print, Selector};
use prro::services::reconciliation::runtime::RuntimeView;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::dto::{CheckSignBlob, OfflineCodesResponse};
use prro_print::{layout, render_text, Width};
use serde_json::{json, Value};

use common::scripted_dps::ScriptedDps;

/// The stand's register's tax number (`console_stand`).
const TAX_NUMBER: &str = "12345678";
/// An invented VAT payer number (12 digits).
const VAT: &str = "123456789012";

// ── issuing through the real write path ─────────────────────────────────────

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

fn totals_only(sale: u64, ret: u64) -> Value {
    json!({"direction": "SALE", "totals": {"sale_kopecks": sale, "return_kopecks": ret}})
}

fn apples_cash() -> Value {
    json!({
        "direction": "SALE",
        "goods": [{"name": "Яблука", "quantity_milli": 1500, "price_kopecks": 4000,
                   "tax_group_1": 1, "tax_group_2": 0, "article_code": 303}],
        "payments": [{"type": "CASH", "amount_kopecks": 6000}],
        "totals": {"sale_kopecks": 6000, "return_kopecks": 0},
    })
}

fn apples_return() -> Value {
    json!({
        "direction": "RETURN",
        "goods": [{"name": "Яблука", "quantity_milli": 1000, "price_kopecks": 4000,
                   "tax_group_1": 1, "tax_group_2": 0, "article_code": 303}],
        "payments": [{"type": "CASH", "amount_kopecks": 4000}],
        "totals": {"sale_kopecks": 0, "return_kopecks": 4000},
    })
}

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

async fn set_vat_number(s: &Stand, vat: &str) {
    sqlx::query("UPDATE fiscal_number_config SET vat_payer_inn = ? WHERE fiscal_number = ?")
        .bind(vat)
        .bind(FN)
        .execute(s.db())
        .await
        .expect("set the VAT payer number");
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
        if count(
            s.db(),
            "SELECT COUNT(*) FROM node_state WHERE fiscal_number = ? AND mode = 'ONLINE'",
        )
        .await
            == 1
        {
            return;
        }
    }
    panic!("the drain did not bring the register back ONLINE");
}

// ── reading the signed bytes back ───────────────────────────────────────────

/// The value of the one `TN="…"` attribute of a document's XML.
fn tn_of(xml: &[u8]) -> String {
    let marker = b" TN=\"";
    let at = xml
        .windows(marker.len())
        .position(|w| w == marker)
        .expect("the document has a TN attribute")
        + marker.len();
    let len = xml[at..]
        .iter()
        .position(|&b| b == b'"')
        .expect("the TN attribute is closed");
    String::from_utf8(xml[at..at + len].to_vec()).expect("TN is ASCII")
}

/// `(doc_type, lnd, PAYLOAD_XML)` of every document of the register, in local-number order.
async fn signed_documents(s: &Stand) -> Vec<(String, i64, Vec<u8>)> {
    sqlx::query_as(
        "SELECT d.doc_type, d.lnd, f.content FROM fiscal_documents d \
         JOIN document_files f ON f.document_id = d.document_id AND f.kind = 'PAYLOAD_XML' \
         WHERE d.fiscal_number = ? ORDER BY d.lnd",
    )
    .bind(FN)
    .fetch_all(s.db())
    .await
    .unwrap()
}

/// The first sale's printed lines at 40 characters, trimmed.
async fn printed_sale(s: &Stand) -> Vec<String> {
    let id: Vec<u8> = sqlx::query_scalar(
        "SELECT document_id FROM fiscal_documents WHERE fiscal_number = ? AND doc_type = 'SELL' \
         ORDER BY lnd LIMIT 1",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    let doc = document_view(
        s.db(),
        s.app.db_secure(),
        FN,
        &Selector::Id(id.try_into().expect("16-byte id")),
    )
    .await
    .expect("the sale's view");
    let rp = register_print(s.db(), FN).await.expect("register profile");
    let items = layout(&doc, &rp.profile, &Default::default()).expect("the layout");
    render_text(&items, Width::new(40).expect("width"))
        .into_iter()
        .map(|l| l.trim().to_string())
        .collect()
}

// ── the scenarios ───────────────────────────────────────────────────────────

/// No VAT payer number: the header carries the tax number — byte for byte the header the
/// gateway wrote before this change — and the print shows it under «ІД», with no «ПН» line.
#[tokio::test]
async fn without_a_vat_number_the_header_carries_the_tax_number_as_before() {
    let s = stand_with(false).await;
    answer(
        &s,
        &command("SHIFT_OPEN", "open", Value::Null, totals_only(0, 0)),
    )
    .await;
    answer(&s, &command("SELL", "sale", Value::Null, apples_cash())).await;

    let docs = signed_documents(&s).await;
    let (_, lnd, sale) = docs
        .iter()
        .find(|(t, _, _)| t == "SELL")
        .expect("the sale is signed");
    let header = format!("<DAT DI=\"{lnd}\" FN=\"{FN}\" TN=\"{TAX_NUMBER}\" V=\"1\" ZN=\"0\">");
    assert!(
        sale.windows(header.len()).any(|w| w == header.as_bytes()),
        "the sale's header is {header}"
    );
    for (doc_type, _, xml) in &docs {
        assert_eq!(tn_of(xml), TAX_NUMBER, "{doc_type}");
    }

    let lines = printed_sale(&s).await;
    assert!(lines.contains(&format!("ІД {TAX_NUMBER}")), "{lines:#?}");
    assert!(!lines.iter().any(|l| l.starts_with("ПН ")), "{lines:#?}");
    assert_eq!(
        prro::admin::lookup_fn_config_for_replenish(s.db(), FN)
            .await
            .expect("the register"),
        (TAX_NUMBER.to_string(), 0),
        "the operator's code request carries the tax number too"
    );
}

/// A VAT payer number set: every kind of document the register issues carries it in `TN`
/// (shift open, service cash in and out, sale, return, the offline session's begin and end,
/// the offline sale, Z), and the print shows that same number under «ПН».
#[tokio::test]
async fn with_a_vat_number_every_document_kind_carries_it_and_the_print_shows_it() {
    let s = stand_with(false).await;
    set_vat_number(&s, VAT).await;

    answer(
        &s,
        &command("SHIFT_OPEN", "open", Value::Null, totals_only(0, 0)),
    )
    .await;
    answer(
        &s,
        &command("SERVICE_IN", "svc-in", Value::Null, totals_only(50000, 0)),
    )
    .await;
    let sale = answer(&s, &command("SELL", "sale", Value::Null, apples_cash())).await;
    let sale_number = sale.fiscal_id.clone().expect("online sale number");
    answer(
        &s,
        &command("RETURN", "return", json!(sale_number), apples_return()),
    )
    .await;
    answer(
        &s,
        &command("SERVICE_OUT", "svc-out", Value::Null, totals_only(0, 10000)),
    )
    .await;
    go_offline_with_codes(&s).await;
    answer(&s, &command("SELL", "sale-off", Value::Null, apples_cash())).await;
    link_returns_and_drain(&s).await;
    answer(
        &s,
        &command("Z_REPORT", "z", Value::Null, totals_only(0, 0)),
    )
    .await;

    let docs = signed_documents(&s).await;
    let kinds: std::collections::BTreeSet<&str> = docs.iter().map(|(t, _, _)| t.as_str()).collect();
    for kind in [
        "SHIFT_OPEN",
        "SERVICE_IN",
        "SELL",
        "RETURN",
        "SERVICE_OUT",
        "OFFLINE_SESSION_BEGIN",
        "OFFLINE_SESSION_END",
        "Z_REPORT",
    ] {
        assert!(kinds.contains(kind), "{kind} was issued: {kinds:?}");
    }
    for (doc_type, lnd, xml) in &docs {
        assert_eq!(tn_of(xml), VAT, "{doc_type} (local number {lnd})");
    }

    let rp = register_print(s.db(), FN).await.expect("register profile");
    assert_eq!(rp.profile.vat_number.as_deref(), Some(VAT));
    let lines = printed_sale(&s).await;
    assert!(lines.contains(&format!("ПН {VAT}")), "{lines:#?}");
    assert!(!lines.iter().any(|l| l.starts_with("ІД ")), "{lines:#?}");
}

// ── the offline-code request (T=112) ────────────────────────────────────────

/// A signer that keeps every byte string it is asked to sign.
#[derive(Default)]
struct KeepingSigner {
    signed: Mutex<Vec<Vec<u8>>>,
}

#[async_trait]
impl CryptoProvider for KeepingSigner {
    async fn sign_cms_detached(
        &self,
        request: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        self.signed
            .lock()
            .unwrap()
            .push(request.canonical_xml.to_vec());
        Ok(SignedCmsBytes(b"KEPT-CMS".to_vec()))
    }
    async fn verify_dstu(
        &self,
        _content_digest: &[u8],
        _sig_bytes: &[u8],
        _pubkey_compressed: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        unimplemented!("not used here")
    }
    async fn unwrap_envelope(
        &self,
        _envelope_der: &[u8],
        _originator_cert_der: &[u8],
        _session: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        unimplemented!("not used here")
    }
    async fn fetch_cert_by_ski(
        &self,
        _urls: &[String],
        _ski: &[u8; 32],
        _request_timeout: Duration,
    ) -> Result<CertDer, CryptoError> {
        unimplemented!("not used here")
    }
}

/// The running service's own code request and the operator's (`request-offline-codes`, CLI
/// and admin page — `lookup_fn_config_for_replenish`) carry the VAT payer number in `TN`.
#[tokio::test]
async fn with_a_vat_number_the_code_request_carries_it() {
    let s = stand_with(false).await;
    set_vat_number(&s, VAT).await;
    answer(
        &s,
        &command("SHIFT_OPEN", "open", Value::Null, totals_only(0, 0)),
    )
    .await;

    let signer = Arc::new(KeepingSigner::default());
    let ctx = SigningContext {
        provider: signer.clone() as Arc<dyn CryptoProvider>,
        session: SigningSession::new_for_test(OPENER.into(), [0u8; 32], vec![]),
        profile: prro_crypto::cms::profile::CmsProfile::Dstu4145WithGost34311Pb,
    };
    let dps = ScriptedDps::new(Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    dps.push_ask_codes(Ok(OfflineCodesResponse {
        codes: (0..60).map(|i| format!("code-{i}")).collect(),
    }));
    let settings = Settings {
        enabled: true,
        min_free: 50,
        batch: 500,
        check_every: Duration::from_secs(300),
        backoff: Duration::from_secs(3600),
        reach_timeout: Duration::from_millis(200),
    };
    let outcome = tick_for_register(
        &s.app,
        &dps,
        &ctx,
        None,
        &settings,
        FN,
        &mut Memory::default(),
        Instant::now(),
    )
    .await;
    assert_eq!(outcome, Outcome::Granted { inserted: 60 });
    let signed = signer.signed.lock().unwrap().clone();
    assert_eq!(signed.len(), 1, "one request signed");
    let request = String::from_utf8(signed[0].clone()).expect("the request is ASCII");
    assert!(request.contains("<C T='112'>"), "{request}");
    assert!(
        request.contains(&format!("<DAT FN='{FN}' TN='{VAT}' ")),
        "{request}"
    );
}

#[tokio::test]
async fn with_a_vat_number_the_operators_code_request_takes_it() {
    let s = stand_with(false).await;
    set_vat_number(&s, VAT).await;
    assert_eq!(
        prro::admin::lookup_fn_config_for_replenish(s.db(), FN)
            .await
            .expect("the register"),
        (VAT.to_string(), 0)
    );
}
