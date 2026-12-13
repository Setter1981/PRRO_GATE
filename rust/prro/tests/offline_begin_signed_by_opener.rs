//! An offline session BEGIN inside an open shift is signed with the SHIFT OPENER's key, whoever's
//! document opens the session (operator decision 2026-12-13).
//!
//! Live E11 / E11b on the tax service's TEST server: inside a shift everything up to its close,
//! the BEGIN included, must be signed by the cashier who opened it — a BEGIN by anybody else is
//! refused, while a Z or END by another senior cashier is accepted. The BEGIN used to be signed
//! with the key of whichever request was the session's first offline document, so a senior's
//! offline Z (allowed) as that document minted a BEGIN the server would refuse at the drain.
//! When the opener's key is not loaded, the document that would open the session is refused
//! (`422 SHIFT_OPENER_KEY_UNAVAILABLE`) before anything is minted.
//!
//! The stand's register (`tests/console_stand`: the primary, a plain and a senior cashier),
//! driven through the production write path over a registry whose crypto provider records which
//! operator's key signed which canonical XML — matched to a document by its
//! `unsigned_xml_sha256`.

mod admin_ui_common;
mod common;
mod console_stand;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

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
use prro::runtime::ingress::inline_binding::production_write_path;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use sha2::{Digest, Sha256};

const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");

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

/// Every cashier's key over the recording provider; `missing` — a cashier whose key does not
/// load (as after a restart with a broken key file).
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
            return Err(KeyLoadFailure::FileNotFound(key_path.to_path_buf()));
        }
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

/// The production write path over the stand's register with recording keys.
async fn write_path(
    s: &Stand,
    signed: &Signed,
    missing: Option<&'static str>,
) -> Arc<dyn WritePathEntry> {
    let loader = RecordingLoader {
        signed: signed.clone(),
        missing,
    };
    let registry = BindingsRegistry::build_from_db(
        s.app.db_secure(),
        s.app.db(),
        s.dps.clone() as Arc<dyn DpsChannel>,
        &loader,
    )
    .await
    .expect("registry");
    production_write_path(s.app.clone(), Arc::new(registry))
}

fn command(
    command_type: &str,
    cashier: &str,
    key: &str,
    payload: serde_json::Value,
) -> CanonicalCommand {
    serde_json::from_value(serde_json::json!({
        "schema_version": "1.0",
        "fiscal_number": FN,
        "command_type": command_type,
        "idempotency_key": key,
        "cashier_id": cashier,
        "department": null,
        "return_check_number": null,
        "payload": payload,
    }))
    .expect("the 1C wire command")
}

fn no_payload() -> serde_json::Value {
    serde_json::json!({"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}})
}

fn sale(cashier: &str, key: &str) -> CanonicalCommand {
    let payload = serde_json::json!({
        "direction": "SALE",
        "goods": [{"name": "Хліб", "quantity_milli": 1000, "price_kopecks": 2550,
                   "tax_group_1": 1, "tax_group_2": 0, "article_code": 101}],
        "payments": [{"type": "CASH", "amount_kopecks": 2550}],
        "totals": {"sale_kopecks": 2550, "return_kopecks": 0}
    });
    command("SELL", cashier, key, payload)
}

/// The 1C answer: HTTP status, error code (`OK` on success), the document state of a success.
async fn send_1c(
    s: &Stand,
    wp: &Arc<dyn WritePathEntry>,
    cmd: &CanonicalCommand,
) -> (u16, String, Option<String>) {
    let resp = handle_command(
        cmd,
        FN,
        DriverId::new(DRIVER).unwrap(),
        Protocol::Rest,
        s.app.db(),
        s.app.db_secure(),
        wp.as_ref(),
    )
    .await;
    match resp.body {
        IngressBody::Error(e) => (resp.http_status, e.error_code, None),
        IngressBody::Success(r) => (resp.http_status, "OK".into(), Some(r.document_state)),
        IngressBody::XReport(_) => (resp.http_status, "OK".into(), None),
    }
}

async fn go_offline(s: &Stand) {
    prro::admin::go_offline(s.db(), FN, "begin signer test: network down")
        .await
        .expect("GO_OFFLINE");
    let codes: Vec<String> = (0..10).map(|j| format!("BEGCODE{j:03}")).collect();
    prro::admin::seed_dps_offline_codes(s.db(), FN, &codes)
        .await
        .expect("codes");
}

/// The operator whose key signed the register's only document of `doc_type`.
async fn signer_of(s: &Stand, signed: &Signed, doc_type: &str) -> String {
    let sha: Vec<u8> = sqlx::query_scalar(
        "SELECT unsigned_xml_sha256 FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = ?",
    )
    .bind(FN)
    .bind(doc_type)
    .fetch_one(s.db())
    .await
    .unwrap();
    let sha: [u8; 32] = sha.try_into().expect("32 bytes");
    signed
        .lock()
        .unwrap()
        .get(&sha)
        .cloned()
        .unwrap_or_else(|| panic!("{doc_type}: no recorded signature"))
}

async fn scalar(s: &Stand, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(FN)
        .fetch_one(s.db())
        .await
        .unwrap()
}

/// A senior cashier's offline Z is the session's first offline document: the BEGIN it opens
/// the session with is signed with the opener's key, the Z itself with the senior's.
#[tokio::test]
async fn a_seniors_offline_z_opens_the_session_with_the_openers_key() {
    let s = stand().await;
    let signed = Signed::default();
    let wp = write_path(&s, &signed, None).await;
    let opened = send_1c(&s, &wp, &command("SHIFT_OPEN", PLAIN, "open", no_payload())).await;
    assert_eq!(opened.1, "OK", "{opened:?}");
    go_offline(&s).await;

    let z = send_1c(
        &s,
        &wp,
        &command("Z_REPORT", SENIOR, "z-senior", no_payload()),
    )
    .await;

    assert_eq!(z, (200, "OK".into(), Some("OFFLINE_LOCAL_ACK".into())));
    assert_eq!(signer_of(&s, &signed, "OFFLINE_SESSION_BEGIN").await, PLAIN);
    assert_eq!(signer_of(&s, &signed, "Z_REPORT").await, SENIOR);
    assert_eq!(signer_of(&s, &signed, "SHIFT_OPEN").await, PLAIN);
    prro::db::invariant_scan::assert_clean(s.db()).await;
}

/// The opener's own first offline sale: the BEGIN and the sale are the opener's, as before.
#[tokio::test]
async fn the_openers_own_first_offline_sale_is_unchanged() {
    let s = stand().await;
    let signed = Signed::default();
    let wp = write_path(&s, &signed, None).await;
    send_1c(&s, &wp, &command("SHIFT_OPEN", PLAIN, "open", no_payload())).await;
    go_offline(&s).await;

    let sold = send_1c(&s, &wp, &sale(PLAIN, "sale-plain")).await;

    assert_eq!(sold, (200, "OK".into(), Some("OFFLINE_LOCAL_ACK".into())));
    assert_eq!(signer_of(&s, &signed, "OFFLINE_SESSION_BEGIN").await, PLAIN);
    assert_eq!(signer_of(&s, &signed, "SELL").await, PLAIN);
    prro::db::invariant_scan::assert_clean(s.db()).await;
}

/// The opener's key is not loaded (after a restart with a broken key file): the senior's offline
/// Z that would open the session is refused before anything is minted — no BEGIN, no Z, no code
/// taken, no local number — and a replay is answered from that refusal.
#[tokio::test]
async fn without_the_openers_key_the_document_that_would_open_the_session_is_refused() {
    let s = stand().await;
    let signed = Signed::default();
    let all_keys = write_path(&s, &signed, None).await;
    send_1c(
        &s,
        &all_keys,
        &command("SHIFT_OPEN", PLAIN, "open", no_payload()),
    )
    .await;
    go_offline(&s).await;
    let without_opener = write_path(&s, &signed, Some(PLAIN)).await;
    let documents = "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ?";
    let free_codes =
        "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NULL";
    let next_lnd = "SELECT next_lnd FROM node_state WHERE fiscal_number = ?";
    let before = (
        scalar(&s, documents).await,
        scalar(&s, free_codes).await,
        scalar(&s, next_lnd).await,
    );

    let z = command("Z_REPORT", SENIOR, "z-senior", no_payload());
    let refused = send_1c(&s, &without_opener, &z).await;

    assert_eq!(refused, (422, "SHIFT_OPENER_KEY_UNAVAILABLE".into(), None));
    let after = (
        scalar(&s, documents).await,
        scalar(&s, free_codes).await,
        scalar(&s, next_lnd).await,
    );
    assert_eq!(
        after, before,
        "nothing minted, no code taken, no local number"
    );
    let status: String = sqlx::query_scalar(
        "SELECT status FROM ingress_inbox WHERE fiscal_number = ? AND idempotency_key = 'z-senior'",
    )
    .bind(FN)
    .fetch_one(s.db())
    .await
    .unwrap();
    assert_eq!(status, "REJECTED");
    assert_eq!(shift_state(s.db()).await, "OPENED");

    let replay = send_1c(&s, &without_opener, &z).await;
    assert_eq!(replay, (422, "INBOX_REJECTED".into(), None));
}
