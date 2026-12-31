//! A request that names no cashier (operator's decision, bd `PRRO_GATE-52qe`).
//!
//! A sale, a return, service cash in / out and the cash advance to a card are then the work of the
//! cashier who OPENED the shift; a SHIFT_OPEN — of the register's primary (default) cashier. The
//! cashier is filled in once, before the signing key is chosen (`inline::with_its_cashier`), and
//! is the one value the key, the inbox row and the document carry.
//!
//! Before it such a document was signed with the PRIMARY's key and recorded with no cashier.
//! Offline the client got its `200` and the paper, and the drain's `signer_guard` then refused the
//! document before the wire: the shift went to manual reconciliation. Online it was made and
//! aborted (`500`).
//!
//! Through the real ingress over the console stand (`tests/console_stand`): the shift is opened by
//! a cashier who is NOT the primary, unless said otherwise; the crypto provider records which
//! operator's key signed which canonical XML.

mod admin_ui_common;
mod common;
mod console_stand;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use console_stand::*;
use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::Protocol;
use prro::db::models::ids::DriverId;
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::inline_binding::{production_write_path, InlineWritePath};
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::runtime::RuntimeView;
use prro::services::time_budget::SystemClock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::{DpsError, GrpcDpsChannel, RawSendObservation};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

// ─── harness ─────────────────────────────────────────────────────────────────

/// Which operator's key signed which canonical XML (by its SHA-256).
type Signed = Arc<Mutex<HashMap<[u8; 32], String>>>;

struct Recorder {
    signed: Signed,
}

#[async_trait]
impl CryptoProvider for Recorder {
    async fn sign_cms_detached(
        &self,
        req: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        let sha: [u8; 32] = Sha256::digest(req.canonical_xml).into();
        self.signed
            .lock()
            .unwrap()
            .insert(sha, req.session.operator_id().to_string());
        Ok(SignedCmsBytes(b"RECORDED-CMS".to_vec()))
    }
    async fn verify_dstu(
        &self,
        _: &[u8],
        _: &[u8],
        _: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        unreachable!("not exercised");
    }
    async fn unwrap_envelope(
        &self,
        _: &[u8],
        _: &[u8],
        _: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        unreachable!("not exercised");
    }
    async fn fetch_cert_by_ski(
        &self,
        _: &[String],
        _: &[u8; 32],
        _: std::time::Duration,
    ) -> Result<CertDer, CryptoError> {
        unreachable!("not exercised");
    }
}

/// Every cashier's key over the recording provider; `missing` — a cashier whose key does not load.
struct RecordingLoader {
    signed: Signed,
    missing: Option<&'static str>,
}

#[async_trait]
impl OperatorKeyLoader for RecordingLoader {
    async fn load(
        &self,
        operator_id: &str,
        key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        if self.missing == Some(operator_id) {
            Err(KeyLoadFailure::FileNotFound(key_path.to_path_buf()))
        } else {
            Ok(SigningContext {
                provider: Arc::new(Recorder {
                    signed: self.signed.clone(),
                }),
                session: SigningSession::new_for_test(
                    operator_id.to_string(),
                    [7u8; 32],
                    FIXTURE_CERT_DER.to_vec(),
                ),
                profile: prro_crypto::cms::profile::CmsProfile::Dstu4145WithGost34311Pb,
            })
        }
    }
}

/// The stand's register behind the production write path with recording keys.
struct Till {
    s: Stand,
    signed: Signed,
    registry: Arc<BindingsRegistry>,
    wp: Arc<dyn WritePathEntry>,
}

async fn till() -> Till {
    let s = stand_with(false).await;
    let signed = Signed::default();
    let (registry, wp) = keys(&s, &signed, None).await;
    Till {
        s,
        signed,
        registry,
        wp,
    }
}

async fn keys(
    s: &Stand,
    signed: &Signed,
    missing: Option<&'static str>,
) -> (Arc<BindingsRegistry>, Arc<dyn WritePathEntry>) {
    let loader = RecordingLoader {
        signed: signed.clone(),
        missing,
    };
    let registry = bindings(s, s.dps.clone(), &loader).await;
    let wp = production_write_path(s.app.clone(), registry.clone());
    (registry, wp)
}

async fn bindings(
    s: &Stand,
    dps: Arc<dyn DpsChannel>,
    loader: &RecordingLoader,
) -> Arc<BindingsRegistry> {
    Arc::new(
        BindingsRegistry::build_from_db(s.app.db_secure(), s.app.db(), dps, loader)
            .await
            .expect("registry"),
    )
}

/// The stand's tax service behind a link whose sends never leave: each goes to a relay that
/// accepts the connection and closes it, not one byte of a request written.
struct SendsNeverLeave {
    dps: Arc<GenDps>,
    wire: GrpcDpsChannel,
}

impl SendsNeverLeave {
    async fn before(dps: Arc<GenDps>) -> Self {
        let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = relay.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = relay.accept().await {
                drop(stream);
            }
        });
        let wire = GrpcDpsChannel::connect_lazy(&format!("https://{addr}"), Duration::from_secs(5))
            .expect("the wire");
        Self { dps, wire }
    }
}

#[async_trait]
impl DpsChannel for SendsNeverLeave {
    async fn send_chk(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.wire.send_chk(e).await
    }
    async fn send_chk_observed(
        &self,
        e: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        self.wire.send_chk_observed(e).await
    }
    async fn last_chk(&self, s: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        self.dps.last_chk(s).await
    }
    async fn ping(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.dps.ping(e).await
    }
    async fn status_rro(&self, s: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.dps.status_rro(s).await
    }
    async fn info_rro(&self, s: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        self.dps.info_rro(s).await
    }
    async fn ask_offline_codes(&self, e: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        self.dps.ask_offline_codes(e).await
    }
}

/// The connection probe, forced to pass: the failure hits the send itself.
struct Up;

#[async_trait]
impl DpsReachability for Up {
    async fn reachable(&self, _timeout: Duration) -> bool {
        true
    }
}

/// What the cash-register program sends; `cashier` `None` — the field is `null`.
fn command(command_type: &str, cashier: Option<&str>, key: &str) -> CanonicalCommand {
    let bread = json!([{"name": "Хліб", "quantity_milli": 1000, "price_kopecks": 2550,
                        "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}]);
    let cash = json!([{"type": "CASH", "amount_kopecks": 2550}]);
    let totals = |sale: u64, back: u64| json!({"sale_kopecks": sale, "return_kopecks": back});
    let payload: Value = match command_type {
        "SELL" => json!({"direction": "SALE", "goods": bread, "payments": cash,
                         "totals": totals(2550, 0)}),
        "RETURN" => json!({"direction": "RETURN", "goods": bread, "payments": cash,
                           "totals": totals(0, 2550)}),
        "SERVICE_IN" => json!({"totals": totals(100_000, 0)}),
        "SERVICE_OUT" => json!({"totals": totals(0, 10_000)}),
        "CASH_ADVANCE_EPZ" => json!({
            "payments": [{"type": "CASHLESS_1", "amount_kopecks": 10_000, "acquirer_slip": {
                "payment_form_index": 2, "merchant_id": "S0000001", "terminal_id": "T0000001",
                "operation_type": "Видача готівки", "pan": "XXXXXXXXXXXX1111",
                "approval_code": "123456", "payment_system": "VISA",
                "transaction_code": "000000000001", "fee_kopecks": 0,
                "cashier_signature_placeholder": false,
                "cardholder_signature_placeholder": false}}],
            "totals": totals(0, 0)}),
        _ => json!({"totals": totals(0, 0)}),
    };
    serde_json::from_value(json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": key,
        "cashier_id": cashier,
        "payload": payload,
    }))
    .expect("the wire command")
}

/// The answer: the status, the code (`OK` on success), the document's id and state.
type Answer = (u16, String, Option<(String, String)>);

impl Till {
    async fn send(&self, cmd: &CanonicalCommand) -> Answer {
        self.send_by(&self.wp, cmd).await
    }

    async fn send_by(&self, wp: &Arc<dyn WritePathEntry>, cmd: &CanonicalCommand) -> Answer {
        let resp = handle_command(
            cmd,
            FN,
            DriverId::new(DRIVER).unwrap(),
            Protocol::Rest,
            self.s.app.db(),
            self.s.app.db_secure(),
            wp.as_ref(),
        )
        .await;
        match resp.body {
            IngressBody::Error(e) => (resp.http_status, e.error_code, None),
            IngressBody::Success(r) => (
                resp.http_status,
                "OK".into(),
                Some((r.document_id, r.document_state)),
            ),
            IngressBody::XReport(_) => (resp.http_status, "OK".into(), None),
        }
    }

    /// Issued in `state`; the document's id.
    async fn issued(&self, cmd: &CanonicalCommand, state: &str) -> String {
        let answer = self.send(cmd).await;
        let (status, code, document) = &answer;
        assert_eq!((*status, code.as_str()), (200, "OK"), "{cmd:?}: {answer:?}");
        let (id, real) = document.clone().expect("a document");
        assert_eq!(real, state, "{cmd:?}");
        id
    }

    /// Refused with `status` and `code`, and nothing made of it.
    async fn refused(&self, cmd: &CanonicalCommand, status: u16, code: &str) {
        self.refused_by(&self.wp, cmd, status, code).await;
    }

    async fn refused_by(
        &self,
        wp: &Arc<dyn WritePathEntry>,
        cmd: &CanonicalCommand,
        status: u16,
        code: &str,
    ) {
        let before = self.ledger().await;
        let answer = self.send_by(wp, cmd).await;
        assert_eq!(answer, (status, code.to_string(), None), "{cmd:?}");
        assert_eq!(self.ledger().await, before, "nothing minted, taken or sent");
    }

    /// What a refused request must leave as it was: the documents, the next local number, the
    /// offline codes not taken, the sends.
    async fn ledger(&self) -> (i64, i64, i64, usize) {
        let db = self.s.db();
        (
            count(
                db,
                "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?",
            )
            .await,
            count(
                db,
                "SELECT next_lnd FROM node_state WHERE fiscal_number = ?",
            )
            .await,
            count(
                db,
                "SELECT COUNT(*) FROM offline_codes \
                 WHERE fiscal_number = ? AND consumed_at IS NULL",
            )
            .await,
            self.s.dps.sent(),
        )
    }

    async fn seed_codes(&self) {
        let codes: Vec<String> = (0..20).map(|i| format!("cOde-{i:02}_x")).collect();
        prro::admin::seed_dps_offline_codes(self.s.db(), FN, &codes)
            .await
            .expect("offline codes");
    }

    async fn go_offline(&self) {
        self.seed_codes().await;
        prro::admin::go_offline(self.s.db(), FN, "test: network down")
            .await
            .expect("GO_OFFLINE");
    }

    /// The link is back: the probe, then the drain to its end. The register must be `ONLINE`.
    async fn deliver(&self) {
        let b = self.registry.get(FN).expect("binding");
        let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
        return_online_probe::run_tick_for_fn(self.s.db(), b.dps.as_ref(), FN, &fn_sign)
            .await
            .expect("probe");
        let view = RuntimeView {
            dps: b.dps.as_ref(),
            signing_ctx: &b.sign_ctx,
            fn_sign: &fn_sign,
        };
        for _ in 0..3 {
            self.s
                .app
                .drain_offline_backlog_scheduled(FN, &view)
                .await
                .expect("drain");
            if self.mode().await == "ONLINE" {
                break;
            }
        }
        assert_eq!(self.mode().await, "ONLINE", "the backlog is delivered");
    }

    async fn mode(&self) -> String {
        sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
            .bind(FN)
            .fetch_one(self.s.db())
            .await
            .unwrap()
    }

    /// The register's documents of `doc_type`: the state, the cashier the document names, the
    /// cashier its request names, and whose key signed it.
    async fn documents(&self, doc_type: &str) -> Vec<Doc> {
        type Row = (String, Option<String>, Option<String>, Vec<u8>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT fd.state, fd.signed_by_cashier_id, ii.signed_by_cashier_id, \
             fd.unsigned_xml_sha256 \
             FROM fiscal_documents fd JOIN ingress_inbox ii ON ii.request_id = fd.request_id \
             WHERE fd.fiscal_number = ? AND fd.doc_type = ? ORDER BY fd.lnd",
        )
        .bind(FN)
        .bind(doc_type)
        .fetch_all(self.s.db())
        .await
        .unwrap();
        let signed = self.signed.lock().unwrap();
        rows.into_iter()
            .map(|(state, document, request, sha)| Doc {
                state,
                document,
                request,
                key: signed.get(sha.as_slice()).cloned(),
            })
            .collect()
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Doc {
    state: String,
    document: Option<String>,
    request: Option<String>,
    key: Option<String>,
}

fn all_by(cashier: &str, state: &str) -> Doc {
    Doc {
        state: state.into(),
        document: Some(cashier.into()),
        request: Some(cashier.into()),
        key: Some(cashier.into()),
    }
}

/// Every document only the opener may sign, in an order the drawer allows.
const THE_OPENERS: [&str; 5] = [
    "SERVICE_IN",
    "SELL",
    "RETURN",
    "SERVICE_OUT",
    "CASH_ADVANCE_EPZ",
];

// ─── the opener ──────────────────────────────────────────────────────────────

/// Online, in a shift the primary did NOT open: each is issued as the opener's — his key, his
/// name in the request and in the document.
#[tokio::test]
async fn online_a_document_that_names_nobody_is_the_openers() {
    let t = till().await;
    t.issued(&command("SHIFT_OPEN", Some(PLAIN), "open"), "ACK")
        .await;
    for op in THE_OPENERS {
        t.issued(&command(op, None, op), "ACK").await;
        assert_eq!(t.documents(op).await, [all_by(PLAIN, "ACK")], "{op}");
    }
    prro::db::invariant_scan::assert_clean(t.s.db()).await;
}

/// Offline the same, and the drain delivers every one of them, the session's BEGIN included; the
/// shift stays open (it used to go to manual reconciliation at the first).
#[tokio::test]
async fn offline_a_document_that_names_nobody_is_the_openers_and_is_delivered() {
    let t = till().await;
    t.issued(&command("SHIFT_OPEN", Some(PLAIN), "open"), "ACK")
        .await;
    t.go_offline().await;
    for op in THE_OPENERS {
        t.issued(&command(op, None, op), "OFFLINE_LOCAL_ACK").await;
        assert_eq!(
            t.documents(op).await,
            [all_by(PLAIN, "OFFLINE_LOCAL_ACK")],
            "{op}"
        );
    }
    t.deliver().await;
    for op in THE_OPENERS {
        assert_eq!(t.documents(op).await, [all_by(PLAIN, "ACK")], "{op}");
    }
    let begin = t.documents("OFFLINE_SESSION_BEGIN").await;
    assert_eq!(begin.len(), 1);
    assert_eq!((begin[0].state.as_str()), "ACK");
    assert_eq!(begin[0].key.as_deref(), Some(PLAIN));
    assert_eq!(shift_state(t.s.db()).await, "OPENED");
    prro::db::invariant_scan::assert_clean(t.s.db()).await;
}

/// The send never leaves: the sale is aborted and issued again offline — both are the opener's,
/// and the drain delivers the second.
#[tokio::test]
async fn the_reissue_of_a_send_that_never_left_is_the_openers_too() {
    let t = till().await;
    t.issued(&command("SHIFT_OPEN", Some(PLAIN), "open"), "ACK")
        .await;
    t.seed_codes().await;
    let link = Arc::new(SendsNeverLeave::before(t.s.dps.clone()).await);
    let loader = RecordingLoader {
        signed: t.signed.clone(),
        missing: None,
    };
    let registry = bindings(&t.s, link, &loader).await;
    let wp: Arc<dyn WritePathEntry> = Arc::new(
        InlineWritePath::new_with_clock(t.s.app.clone(), registry, Arc::new(SystemClock))
            .with_reachability(Arc::new(Up)),
    );
    let answer = t.send_by(&wp, &command("SELL", None, "sale")).await;
    let state = answer.2.as_ref().map(|(_, state)| state.as_str());
    assert_eq!(state, Some("OFFLINE_LOCAL_ACK"), "{answer:?}");
    let aborted = all_by(PLAIN, "ABORTED");
    let expected = [aborted, all_by(PLAIN, "OFFLINE_LOCAL_ACK")];
    assert_eq!(t.documents("SELL").await, expected);

    t.deliver().await;
    assert_eq!(t.documents("SELL").await[1], all_by(PLAIN, "ACK"));
    prro::db::invariant_scan::assert_clean(t.s.db()).await;
}

/// The opener's key is not loaded: the answer is the one a named cashier without a key gets, and
/// nothing is made; the primary's key does not stand in for it.
#[tokio::test]
async fn without_the_openers_key_nothing_is_made_of_it() {
    let t = till().await;
    t.issued(&command("SHIFT_OPEN", Some(PLAIN), "open"), "ACK")
        .await;
    let (_registry, wp) = keys(&t.s, &t.signed, Some(PLAIN)).await;
    for (cashier, key) in [(None, "nobody"), (Some(PLAIN), "named")] {
        let cmd = command("SELL", cashier, key);
        t.refused_by(&wp, &cmd, 422, "CASHIER_KEY_UNAVAILABLE")
            .await;
    }
}

/// No shift open: there is nobody to name, and the answer is `NO_OPEN_SHIFT` as before.
#[tokio::test]
async fn with_no_shift_open_the_answer_is_still_no_open_shift() {
    let t = till().await;
    t.refused(&command("SELL", None, "sale-1"), 422, "NO_OPEN_SHIFT")
        .await;
    t.refused(&command("SERVICE_IN", None, "in-1"), 422, "NO_OPEN_SHIFT")
        .await;
    t.go_offline().await;
    t.refused(&command("SELL", None, "sale-2"), 422, "NO_OPEN_SHIFT")
        .await;
}

/// ANOTHER cashier named is never replaced: refused before anything is made — the cash advance to
/// a card too, which used to be made and aborted online, and issued and never delivered offline.
#[tokio::test]
async fn another_cashier_named_is_refused_before_the_mint_the_cash_advance_included() {
    let t = till().await;
    t.issued(&command("SHIFT_OPEN", Some(PLAIN), "open"), "ACK")
        .await;
    t.issued(&command("SERVICE_IN", None, "in"), "ACK").await;
    for (round, by) in [("on", OPENER), ("off", SENIOR)] {
        for op in THE_OPENERS {
            let cmd = command(op, Some(by), &format!("{op}-{round}"));
            t.refused(&cmd, 422, "SIGNER_CASHIER_MISMATCH").await;
        }
        if round == "on" {
            t.go_offline().await;
        }
    }
    assert_eq!(docs_of(t.s.db(), "OFFLINE_SESSION_BEGIN").await, 0);
}

// ─── the shift's opening ─────────────────────────────────────────────────────

/// SHIFT_OPEN that names nobody is the primary's; what follows it with no cashier is his too —
/// online, and after an outage offline.
#[tokio::test]
async fn a_shift_opened_by_nobody_is_the_primarys_and_so_are_its_receipts() {
    for offline in [false, true] {
        let t = till().await;
        let state = if offline {
            t.go_offline().await;
            "OFFLINE_LOCAL_ACK"
        } else {
            "ACK"
        };
        t.issued(&command("SHIFT_OPEN", None, "open"), state).await;
        t.issued(&command("SELL", None, "sale"), state).await;
        if offline {
            t.deliver().await;
        }
        for op in ["SHIFT_OPEN", "SELL"] {
            assert_eq!(t.documents(op).await, [all_by(OPENER, "ACK")], "{op}");
        }
        let opener: String =
            sqlx::query_scalar("SELECT opened_by_cashier_id FROM shifts WHERE fiscal_number = ?")
                .bind(FN)
                .fetch_one(t.s.db())
                .await
                .unwrap();
        assert_eq!(opener, OPENER);
        prro::db::invariant_scan::assert_clean(t.s.db()).await;
    }
}

// ─── repeats ─────────────────────────────────────────────────────────────────

/// The same request again is the same document — with no cashier, with the opener named, and over
/// a request the previous version stored with no cashier.
#[tokio::test]
async fn a_repeat_meets_the_same_document() {
    let t = till().await;
    t.issued(&command("SHIFT_OPEN", Some(PLAIN), "open"), "ACK")
        .await;
    let nobody = command("SELL", None, "sale");
    let id = t.issued(&nobody, "ACK").await;
    let before = t.ledger().await;
    assert_eq!(t.issued(&nobody, "ACK").await, id);
    let named = command("SELL", Some(PLAIN), "sale");
    assert_eq!(t.issued(&named, "ACK").await, id);

    sqlx::query("UPDATE ingress_inbox SET signed_by_cashier_id = NULL WHERE idempotency_key = ?")
        .bind("sale")
        .execute(t.s.db())
        .await
        .unwrap();
    for cmd in [&nobody, &named] {
        assert_eq!(t.issued(cmd, "ACK").await, id);
    }
    assert_eq!(t.ledger().await, before, "no second document");
}

// ─── the close, as before ────────────────────────────────────────────────────

/// Not changed by the decision: a Z that names nobody is signed with the primary's key, and
/// neither the request nor the document names a cashier.
#[tokio::test]
async fn a_z_that_names_nobody_is_signed_with_the_primarys_key_as_before() {
    let t = till().await;
    t.issued(&command("SHIFT_OPEN", Some(PLAIN), "open"), "ACK")
        .await;
    t.issued(&command("Z_REPORT", None, "z"), "ACK").await;
    let as_before = Doc {
        state: "ACK".into(),
        document: None,
        request: None,
        key: Some(OPENER.into()),
    };
    assert_eq!(t.documents("Z_REPORT").await, [as_before]);
}
