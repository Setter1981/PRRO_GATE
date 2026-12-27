//! The undelivered offline tail is re-chained and re-signed when the tax service's chain tip turns
//! out to be a code request of ours whose answer was lost (design "the chain heals at delivery",
//! part B): `services::offline_sync::rechain::rechain_tail`, and the drain's look before its first
//! send that calls it.
//!
//! Driven over the real ingress, write path, code request, return-online probe and the supervisor's
//! real scheduled drain tick, a stub tax service that checks its chain (`tests/drain_stop_common`);
//! the register's keys through a loader that records every signature. Made-up names; the ledger
//! oracle clean after every scenario.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::attached_check::attached_check;
use drain_stop_common::*;
use prro::app::ScheduledDrainOutcome;
use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::invariant_scan::{assert_clean, scan, Violation};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::supervisor::{drain_tick_for_testing, probe_tick_for_testing};
use prro::services::offline_sync::offline_code_replenish::{
    outstanding_ambiguity, Ambiguity, OfflineCodeReplenishService, RequestedBy,
};
use prro::services::offline_sync::rechain::{
    rechain_tail, LostRace, RechainCause, RechainError, RechainRefusal, Rechained,
    EVENT_TAIL_RECHAINED,
};
use prro::services::reconciliation::{ReconciliationRuntime, RuntimeView};
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use sqlx::{Row, SqlitePool};

const CLEARED: &str = "OFFLINE_CODES_REQUEST_CLEARED";
const SKIPPED: &str = "OFFLINE_DRAIN_SKIPPED_RECHAIN_REFUSED";
const TIP_NOT_READ: &str = "OFFLINE_DRAIN_SKIPPED_TIP_NOT_READ";
const INTERRUPTED: &str = "OFFLINE_DRAIN_INTERRUPTED";
const DEFERRED: &str = "TIP_GUARD_DEFERRED_OWN_REQUEST";
const STALE: &str = "TIP_GUARD_STALE_LEDGER";
const SERVICE_IN: &str = r#"{"direction":"SALE","goods":[],"payments":[],"totals":{"sale_kopecks":90000,"return_kopecks":0}}"#;
const SERVICE_OUT: &str = r#"{"direction":"SALE","goods":[],"payments":[],"totals":{"sale_kopecks":0,"return_kopecks":100}}"#;
const RETURN: &str = r#"{"direction":"RETURN","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}],"payments":[{"type":"CASH","amount_kopecks":1500}],"totals":{"sale_kopecks":0,"return_kopecks":1500}}"#;
const EPZ: &str = r#"{"direction":"SALE","goods":[],"payments":[{"type":"CASHLESS_1","amount_kopecks":20000,"acquirer_slip":{"payment_form_index":2,"merchant_id":"M-1","terminal_id":"T-1","operation_type":"PURCHASE","pan":"**** 4242","approval_code":"APPR1","payment_system":"Visa","transaction_code":"RRN-1","fee_kopecks":0,"cashier_signature_placeholder":false,"cardholder_signature_placeholder":false}}],"totals":{"sale_kopecks":0,"return_kopecks":0}}"#;

// ─── the register's keys: every signature recorded, a change made while signing ─────────────────

/// What happens inside a signature.
enum Act {
    /// Another writer changes the database.
    Sql(SqlitePool, String),
    /// The signature never comes back.
    Hang,
}

#[derive(Default)]
struct Keys {
    /// `(cashier, XML)` of every signature, in order.
    signed: Mutex<Vec<(String, Vec<u8>)>>,
    /// The cashier whose key does not load.
    missing: Mutex<Option<String>>,
    /// The act of the n-th signature from now (0 = the next).
    act: Mutex<Option<(usize, Act)>>,
    /// Everything the database held right after that act.
    after_act: Mutex<Option<String>>,
}

impl Keys {
    fn in_signature(&self, n: usize, act: Act) {
        *self.act.lock().unwrap() = Some((n, act));
    }
    /// The act of this signature, if it is its turn.
    fn due(&self) -> Option<Act> {
        let mut act = self.act.lock().unwrap();
        match act.take() {
            Some((0, now)) => Some(now),
            Some((n, later)) => {
                *act = Some((n - 1, later));
                None
            }
            None => None,
        }
    }
    /// The cashier who signed exactly this XML.
    fn signer_of(&self, xml: &[u8]) -> String {
        let signed = self.signed.lock().unwrap();
        let who: Vec<&String> = signed
            .iter()
            .filter(|(_, x)| x == xml)
            .map(|(who, _)| who)
            .collect();
        assert_eq!(who.len(), 1, "one signature of this XML");
        who[0].clone()
    }
}

struct RecordedCrypto {
    cashier: String,
    keys: Arc<Keys>,
    inner: Arc<dyn CryptoProvider>,
}

#[async_trait]
impl CryptoProvider for RecordedCrypto {
    async fn sign_cms_detached(
        &self,
        request: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        self.keys
            .signed
            .lock()
            .unwrap()
            .push((self.cashier.clone(), request.canonical_xml.to_vec()));
        match self.keys.due() {
            Some(Act::Sql(pool, sql)) => {
                sqlx::query(&sql).execute(&pool).await.expect("the act");
                let held = everything(&pool).await;
                *self.keys.after_act.lock().unwrap() = Some(held);
            }
            Some(Act::Hang) => std::future::pending::<()>().await,
            None => {}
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

struct RecordedLoader(Arc<Keys>);

#[async_trait]
impl OperatorKeyLoader for RecordedLoader {
    async fn load(
        &self,
        operator_id: &str,
        key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        if self.0.missing.lock().unwrap().as_deref() == Some(operator_id) {
            return Err(KeyLoadFailure::FileNotFound(key_path.to_path_buf()));
        }
        let mut ctx = signing_ctx_for(operator_id);
        ctx.provider = Arc::new(RecordedCrypto {
            cashier: operator_id.to_string(),
            keys: Arc::clone(&self.0),
            inner: ctx.provider,
        });
        Ok(ctx)
    }
}

/// The gateway of `drain_stop_common` with the recorded keys in its registry and write path.
async fn recorded_gateway(seam: Seam) -> (Gateway, Arc<Keys>) {
    let mut g = gateway(seam).await;
    let keys = Arc::new(Keys::default());
    load_keys(&mut g, &keys, seam).await;
    (g, keys)
}

/// The register's keys (re)loaded: the registry and the write path over it.
async fn load_keys(g: &mut Gateway, keys: &Arc<Keys>, seam: Seam) {
    let dps: Arc<dyn DpsChannel> = g.tax.clone();
    g.registry = Arc::new(
        BindingsRegistry::build_from_db(
            g.app.db_secure(),
            g.app.db(),
            dps,
            &RecordedLoader(Arc::clone(keys)),
        )
        .await
        .expect("the registry builds"),
    );
    let binding = InlineWritePath::new(g.app.clone(), g.registry.clone());
    g.wp = match seam {
        Seam::Closed => Arc::new(binding),
        Seam::Open => Arc::new(binding.with_shift_open_beside_closing()),
    };
}

// ─── fixtures ───────────────────────────────────────────────────────────────────────────────────

/// A code request whose answer is lost and which the tax service cannot be asked about: the
/// ambiguity stands.
async fn lose_a_code_request(g: &Gateway) -> Ambiguity {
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
    outstanding_ambiguity(g.app.db(), FN)
        .await
        .unwrap()
        .expect("fixture: the request's fate is unknown")
}

/// Cashier B's shift opened online with one sale, a code request with a lost answer, the link lost,
/// and three offline documents: two sales and a service cash-in. The tail is four documents, the
/// session's BEGIN first — every one signed by B, who is NOT the register's primary.
async fn tail_of_four(g: &Gateway) -> Ambiguity {
    g.tax.check_the_chain();
    issue_online(g, CASHIER_B, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(g, CASHIER_B, "SELL", "online", CASH_SALE).await;
    let ambiguity = lose_a_code_request(g).await;
    go_offline(g, 20).await;
    issue(g, CASHIER_B, "SELL", "off-a", CASH_SALE).await;
    issue(g, CASHIER_B, "SELL", "off-b", CASH_SALE).await;
    issue(g, CASHIER_B, "SERVICE_IN", "off-in", SERVICE_IN).await;
    assert_clean(g.app.db()).await;
    ambiguity
}

/// The re-chain onto the confirmed request, under the register's write lease — as the drain calls it.
async fn rechain(g: &Gateway, ambiguity: &Ambiguity) -> Result<Rechained, RechainError> {
    let _lease = g.app.acquire_fn_gate(FN).await;
    rechain_tail(
        g.app.db(),
        g.registry.get(FN).expect("the register's keys"),
        FN,
        ambiguity.request_sha256,
        RechainCause::CodesRequestConfirmedLate {
            ambiguity,
            last_chk_id: "T112-1",
        },
    )
    .await
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A document as stored.
#[derive(Debug, Clone, PartialEq)]
struct Doc {
    id: String,
    lnd: i64,
    doc_type: String,
    state: String,
    previous: Option<String>,
    own: Option<String>,
    xml: Vec<u8>,
    signed: Vec<u8>,
}

/// Every document with its files, in `lnd` order.
async fn docs(pool: &SqlitePool) -> Vec<Doc> {
    let rows = sqlx::query(
        "SELECT lower(hex(fd.document_id)) AS id, fd.lnd, fd.doc_type, fd.state, \
                lower(hex(fd.previous_hash)) AS previous, lower(hex(fd.unsigned_xml_sha256)) AS own, \
                (SELECT content FROM document_files f \
                  WHERE f.document_id = fd.document_id AND f.kind = 'PAYLOAD_XML') AS xml, \
                (SELECT content FROM document_files f \
                  WHERE f.document_id = fd.document_id AND f.kind = 'SIGNED_XML') AS signed \
         FROM fiscal_documents fd WHERE fd.fiscal_number = ? ORDER BY fd.lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.iter()
        .map(|r| Doc {
            id: r.get("id"),
            lnd: r.get("lnd"),
            doc_type: r.get("doc_type"),
            state: r.get("state"),
            previous: r
                .get::<Option<String>, _>("previous")
                .filter(|h| !h.is_empty()),
            own: r.get::<Option<String>, _>("own").filter(|h| !h.is_empty()),
            xml: r.get::<Option<Vec<u8>>, _>("xml").unwrap_or_default(),
            signed: r.get::<Option<Vec<u8>>, _>("signed").unwrap_or_default(),
        })
        .collect()
}

async fn tail(pool: &SqlitePool) -> Vec<Doc> {
    docs(pool)
        .await
        .into_iter()
        .filter(|d| d.state == "OFFLINE_LOCAL_ACK")
        .collect()
}

async fn seed(pool: &SqlitePool) -> String {
    sqlx::query_scalar(
        "SELECT lower(hex(last_known_unsigned_xml_sha256)) FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `(ordinal, seed, source)` of every seed witness.
async fn witnesses(pool: &SqlitePool) -> Vec<(i64, String, String)> {
    sqlx::query_as(
        "SELECT lnd_at_write, lower(hex(new_seed)), source FROM chain_seed_transitions \
         WHERE fiscal_number = ? ORDER BY rowid",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Every row and byte of the main database, table by table.
async fn everything(pool: &SqlitePool) -> String {
    let mut out = String::new();
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
         ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    for table in tables {
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT 'quote(\"' || name || '\")' FROM pragma_table_info(?)")
                .bind(&table)
                .fetch_all(pool)
                .await
                .unwrap();
        let mut rows: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT {} FROM \"{table}\"",
            columns.join(" || ',' || ")
        ))
        .fetch_all(pool)
        .await
        .unwrap();
        rows.sort();
        out.push_str(&format!("[{table}]\n{}\n", rows.join("\n")));
    }
    out
}

/// The refusal, with every byte and row as it was.
async fn refused_unchanged(g: &Gateway, ambiguity: &Ambiguity) -> RechainRefusal {
    let pool = g.app.db();
    let before = everything(pool).await;
    let ran = rechain(g, ambiguity).await;
    assert!(
        everything(pool).await == before,
        "a refusal changes nothing: {ran:?}"
    );
    match ran {
        Err(RechainError::Refused(refusal)) => refusal,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

async fn execute(pool: &SqlitePool, sql: &str) {
    let done = sqlx::query(sql).execute(pool).await.unwrap();
    assert!(done.rows_affected() > 0, "fixture: {sql}");
}

/// The re-chained documents against the stored ones before and after: only the hash inside `<MAC>`
/// changed, the links hold from `onto`, the row, the files and the seed agree, the bytes are signed
/// by the key that signed the original.
async fn assert_rechained(pool: &SqlitePool, keys: &Keys, before: &[Doc], onto: &str) {
    let after = tail(pool).await;
    assert_eq!(after.len(), before.len());
    let mut previous = onto.to_string();
    for (old, new) in before.iter().zip(&after) {
        let kind = &old.doc_type;
        assert_eq!((&old.id, old.lnd), (&new.id, new.lnd));
        assert_eq!(
            new.previous.as_deref(),
            Some(previous.as_str()),
            "{kind}: the link"
        );
        assert_eq!(mac_of(&new.xml), previous, "{kind}: the hash in <MAC>");
        let own = hex_of(&<sha2::Sha256 as sha2::Digest>::digest(&new.xml));
        assert_eq!(
            new.own.as_deref(),
            Some(own.as_str()),
            "{kind}: its own hash"
        );
        assert_eq!(
            hex_of(&content_hash(&new.signed)),
            own,
            "{kind}: the signed file"
        );
        assert_ne!(new.own, old.own, "{kind}: re-chained");
        // Everything outside the hash inside `<MAC>` is byte for byte the printed document.
        let as_printed = replace_once(&new.xml, &previous, &mac_of(&old.xml));
        assert!(
            as_printed == old.xml,
            "{kind}: only the hash inside <MAC> differs"
        );
        assert_eq!(
            keys.signer_of(&new.xml),
            keys.signer_of(&old.xml),
            "{kind}: signed by the same cashier"
        );
        previous = own;
    }
    assert_eq!(
        seed(pool).await,
        previous,
        "the seed is the last document's hash"
    );
}

/// `xml` with its one occurrence of `from` (a hash in `<MAC>`) replaced by `to`.
fn replace_once(xml: &[u8], from: &str, to: &str) -> Vec<u8> {
    let at: Vec<usize> = (0..=xml.len() - from.len())
        .filter(|i| xml[*i..*i + from.len()].eq_ignore_ascii_case(from.as_bytes()))
        .collect();
    assert_eq!(at.len(), 1, "the previous hash stands once in the XML");
    [&xml[..at[0]], to.as_bytes(), &xml[at[0] + from.len()..]].concat()
}

/// The one audit row of a re-chain against the documents before and after.
async fn assert_audit_row(pool: &SqlitePool, before: &[Doc], onto: &str) {
    let rows = audit_rows(pool, EVENT_TAIL_RECHAINED).await;
    assert_eq!(rows.len(), 1, "one row for one re-chain");
    let (entity, row) = &rows[0];
    assert_eq!(entity, FN);
    assert_eq!(row["cause"], "codes_request_confirmed_late");
    assert_eq!(row["new_previous_hash"], onto);
    assert_eq!(row["count"], before.len());
    assert_eq!(
        row["old_tip"].as_str(),
        before.last().unwrap().own.as_deref()
    );
    let after = docs(pool).await;
    let recorded = row["documents"].as_array().unwrap();
    assert_eq!(recorded.len(), before.len());
    for (old, recorded) in before.iter().zip(recorded) {
        let new = after.iter().find(|d| d.id == old.id).unwrap();
        assert_eq!(recorded["document_id"].as_str(), Some(old.id.as_str()));
        assert_eq!(recorded["lnd"], old.lnd);
        assert_eq!(recorded["printed_sha256"].as_str(), old.own.as_deref());
        assert_eq!(recorded["new_sha256"].as_str(), new.own.as_deref());
    }
    assert_eq!(severity_of(pool, EVENT_TAIL_RECHAINED).await, "WARNING");
}

// ─── rechain_tail ───────────────────────────────────────────────────────────────────────────────

/// Every type of document that can sit in a backlog, in one tail: the session's BEGIN inside an open
/// shift, sales, service cash in and out, a return, a cash advance, the Z closing the shift, the
/// next shift's opening by the other cashier and a sale in it. Each is rebuilt from
/// its pinned inputs with ONLY the hash inside `<MAC>` changed and signed by its own cashier; the
/// seed, the witness, the settled ambiguity and the one audit row go with it.
#[tokio::test]
async fn the_whole_tail_moves_onto_the_confirmed_request_and_only_the_mac_changes() {
    let (g, keys) = recorded_gateway(Seam::Open).await;
    let pool = g.app.db();
    let ambiguity = tail_of_four(&g).await;
    issue(&g, CASHIER_B, "RETURN", "off-ret", RETURN).await;
    issue(&g, CASHIER_B, "SERVICE_OUT", "off-out", SERVICE_OUT).await;
    issue(&g, CASHIER_B, "CASH_ADVANCE_EPZ", "off-epz", EPZ).await;
    issue(&g, CASHIER_B, "Z_REPORT", "off-z", NO_GOODS).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "off-open", NO_GOODS).await;
    issue(&g, CASHIER_A, "SELL", "off-second", CASH_SALE).await;
    let before = tail(pool).await;
    let signers: Vec<String> = before.iter().map(|d| keys.signer_of(&d.xml)).collect();
    assert_eq!(
        signers[..8],
        [CASHIER_B; 8],
        "fixture: B's shift, its BEGIN too"
    );
    assert_eq!(signers[8..], [CASHIER_A; 2], "fixture: A's shift");
    let kinds: Vec<&str> = before.iter().map(|d| d.doc_type.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "OFFLINE_SESSION_BEGIN",
            "SELL",
            "SELL",
            "SERVICE_IN",
            "RETURN",
            "SERVICE_OUT",
            "CASH_ADVANCE_EPZ",
            "Z_REPORT",
            "SHIFT_OPEN",
            "SELL",
        ]
    );
    let onto = hex_of(&ambiguity.request_sha256);

    let done = rechain(&g, &ambiguity).await.expect("re-chained");

    assert_eq!(done.documents.len(), before.len());
    assert_rechained(pool, &keys, &before, &onto).await;
    assert_audit_row(pool, &before, &onto).await;
    assert_eq!(
        witnesses(pool).await,
        [(before[0].lnd, onto, "T112_CONFIRMED_LATE".to_string())]
    );
    let cleared = audit_rows(pool, CLEARED).await;
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0].1["outcome"], "processed");
    assert_eq!(cleared[0].1["trigger"], "before_drain");
    assert!(outstanding_ambiguity(pool, FN).await.unwrap().is_none());
    assert_clean(pool).await;
}

/// A SHIFT_CLOSE document of the backlog, as the Z: only the hash inside `<MAC>` changes.
#[tokio::test]
async fn a_shift_close_document_is_rebuilt_byte_for_byte_too() {
    let (g, keys) = recorded_gateway(Seam::Closed).await;
    let pool = g.app.db();
    let ambiguity = tail_of_four(&g).await;
    issue(&g, CASHIER_B, "SHIFT_CLOSE", "off-close", NO_GOODS).await;
    let before = tail(pool).await;
    assert_eq!(before.last().unwrap().doc_type, "SHIFT_CLOSE");
    rechain(&g, &ambiguity).await.expect("re-chained");
    assert_rechained(pool, &keys, &before, &hex_of(&ambiguity.request_sha256)).await;
    assert_clean(pool).await;
}

/// A session opened by an offline SHIFT_OPEN: its BEGIN is bound to no shift and names no cashier —
/// it is re-signed by the cashier whose SHIFT_OPEN opened the session, not by the primary.
#[tokio::test]
async fn the_begin_before_an_offline_shift_open_is_resigned_by_the_opener() {
    let (g, keys) = recorded_gateway(Seam::Closed).await;
    let pool = g.app.db();
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(&g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
    go_offline(&g, 20).await;
    issue(&g, CASHIER_B, "SHIFT_OPEN", "off-open", NO_GOODS).await;
    issue(&g, CASHIER_B, "SELL", "off-sell", CASH_SALE).await;
    let before = tail(pool).await;
    assert_eq!(before[0].doc_type, "OFFLINE_SESSION_BEGIN");
    assert_eq!(keys.signer_of(&before[0].xml), CASHIER_B, "fixture");
    let ambiguity = Ambiguity {
        request_sha256: [0x5A; 32],
        built_on: None,
        accepted_lnd: None,
        age_secs: 0,
    };
    rechain(&g, &ambiguity).await.expect("re-chained");
    assert_rechained(pool, &keys, &before, &hex_of(&ambiguity.request_sha256)).await;
    assert_clean(pool).await;
}

/// Between two shifts of cashier A the link is lost and cashier B opens a shift offline: the session's
/// BEGIN, bound to no shift, and B's SHIFT_OPEN, both signed by B. The tip it is re-chained onto.
async fn a_shift_opened_offline_by_b(g: &Gateway) -> Ambiguity {
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    issue_online(g, CASHIER_A, "Z_REPORT", "z", NO_GOODS).await;
    go_offline(g, 20).await;
    issue(g, CASHIER_B, "SHIFT_OPEN", "off-open", NO_GOODS).await;
    Ambiguity {
        request_sha256: [0x5A; 32],
        built_on: None,
        accepted_lnd: None,
        age_secs: 0,
    }
}

/// The tail of [`a_shift_opened_offline_by_b`] is `kinds`, signed by `signers`; it is re-chained,
/// every document signed by its own cashier.
async fn rechained_by_their_own(
    g: &Gateway,
    keys: &Keys,
    ambiguity: &Ambiguity,
    kinds: &[&str],
    signers: &[&str],
) {
    let pool = g.app.db();
    let before = tail(pool).await;
    let of: Vec<&str> = before.iter().map(|d| d.doc_type.as_str()).collect();
    assert_eq!(of, kinds, "fixture");
    let by: Vec<String> = before.iter().map(|d| keys.signer_of(&d.xml)).collect();
    assert_eq!(by, signers, "fixture");
    rechain(g, ambiguity).await.expect("re-chained");
    assert_rechained(pool, keys, &before, &hex_of(&ambiguity.request_sha256)).await;
    assert_clean(pool).await;
}

/// A shift opened offline and nothing sold in it yet: the BEGIN's signer is told by the SHIFT_OPEN
/// alone, no other document of the shift is needed for it.
#[tokio::test]
async fn a_begin_and_the_shift_open_alone_are_rechained() {
    let (g, keys) = recorded_gateway(Seam::Closed).await;
    let ambiguity = a_shift_opened_offline_by_b(&g).await;
    rechained_by_their_own(
        &g,
        &keys,
        &ambiguity,
        &["OFFLINE_SESSION_BEGIN", "SHIFT_OPEN"],
        &[CASHIER_B; 2],
    )
    .await;
}

/// The same shift closed offline by another, senior cashier: her Z is the only document behind the
/// SHIFT_OPEN, and the BEGIN is still the opener's — not re-signed with the closer's key.
#[tokio::test]
async fn the_begin_is_the_openers_though_another_cashier_closed_the_shift() {
    use prro::db::repositories::cashier_roles::{replace_for_register, CashierRole};
    let (g, keys) = recorded_gateway(Seam::Closed).await;
    let ambiguity = a_shift_opened_offline_by_b(&g).await;
    replace_for_register(
        g.app.db(),
        FN,
        &[CashierRole {
            fiscal_number: FN.into(),
            cashier_id: CASHIER_A.into(),
            senior: true,
            dps_status: Some(1),
            matched_by: "SKI".into(),
            refreshed_at: "2026-12-09T20:00:00Z".into(),
        }],
    )
    .await
    .unwrap();
    issue(&g, CASHIER_A, "Z_REPORT", "off-z", NO_GOODS).await;
    rechained_by_their_own(
        &g,
        &keys,
        &ambiguity,
        &["OFFLINE_SESSION_BEGIN", "SHIFT_OPEN", "Z_REPORT"],
        &[CASHIER_B, CASHIER_B, CASHIER_A],
    )
    .await;
}

/// A document refused after signing (`ABORTED`) in the middle of the tail is dead: it is passed over,
/// keeps its bytes and its back-pointer, and the oracle accepts the pointer through the recorded
/// re-chain — and only through it.
#[tokio::test]
async fn an_aborted_document_inside_the_tail_is_passed_over() {
    let (g, keys) = recorded_gateway(Seam::Closed).await;
    let pool = g.app.db();
    let ambiguity = tail_of_four(&g).await;
    // The newest document as a post-sign refusal leaves it: signed, never issued, the seed unmoved.
    execute(
        pool,
        "UPDATE node_state SET last_known_unsigned_xml_sha256 = \
            (SELECT previous_hash FROM fiscal_documents ORDER BY lnd DESC LIMIT 1)",
    )
    .await;
    execute(
        pool,
        "UPDATE fiscal_documents SET state = 'ABORTED' \
         WHERE lnd = (SELECT MAX(lnd) FROM fiscal_documents)",
    )
    .await;
    let aborted = docs(pool).await.pop().unwrap();
    assert_clean(pool).await;
    issue(&g, CASHIER_B, "SELL", "off-after", CASH_SALE).await;
    let before = tail(pool).await;

    rechain(&g, &ambiguity).await.expect("re-chained");

    assert_rechained(pool, &keys, &before, &hex_of(&ambiguity.request_sha256)).await;
    assert!(
        docs(pool).await.contains(&aborted),
        "the dead document is untouched"
    );
    assert_clean(pool).await;
}

/// Each refusal by name, every byte and row as it was.
#[tokio::test]
async fn refused_no_tail() {
    let (g, _) = recorded_gateway(Seam::Closed).await;
    issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
    let ambiguity = lose_a_code_request(&g).await;
    assert_eq!(
        refused_unchanged(&g, &ambiguity).await,
        RechainRefusal::NoTail
    );
    // … and with an offline session that has no document yet.
    go_offline(&g, 20).await;
    assert_eq!(
        refused_unchanged(&g, &ambiguity).await,
        RechainRefusal::NoTail
    );
}

#[tokio::test]
async fn refused_a_document_in_flight() {
    for state in ["PREPARED", "SIGNED", "ENCRYPTED", "SENDING"] {
        let (g, _) = recorded_gateway(Seam::Closed).await;
        let pool = g.app.db();
        let ambiguity = tail_of_four(&g).await;
        let last = tail(pool).await.pop().unwrap();
        execute(
            pool,
            &format!(
                "UPDATE fiscal_documents SET state = '{state}' WHERE lnd = {}",
                last.lnd
            ),
        )
        .await;
        assert_eq!(
            refused_unchanged(&g, &ambiguity).await,
            RechainRefusal::DocumentInFlight {
                lnd: last.lnd,
                state: state.to_string()
            }
        );
    }
}

#[tokio::test]
async fn refused_another_live_document_behind_the_first() {
    for state in [
        "ERROR_RETRYABLE",
        "SENT",
        "ACK",
        "REQUIRES_MANUAL_RECONCILIATION",
    ] {
        let (g, _) = recorded_gateway(Seam::Closed).await;
        let pool = g.app.db();
        let ambiguity = tail_of_four(&g).await;
        let second = tail(pool).await[1].clone();
        execute(
            pool,
            &format!(
                "UPDATE fiscal_documents SET state = '{state}' WHERE lnd = {}",
                second.lnd
            ),
        )
        .await;
        assert_eq!(
            refused_unchanged(&g, &ambiguity).await,
            RechainRefusal::UnexpectedDocument {
                lnd: second.lnd,
                state: state.to_string()
            }
        );
    }
}

/// An undelivered offline document of ANOTHER offline session behind the first is not of the tail.
/// CRAFTED: a document of the tail bound to a session closed before.
#[tokio::test]
async fn refused_a_document_of_another_session_behind_the_first() {
    let (g, _) = recorded_gateway(Seam::Closed).await;
    let pool = g.app.db();
    let ambiguity = tail_of_four(&g).await;
    let third = tail(pool).await[2].lnd;
    let other = "11".repeat(16);
    execute(
        pool,
        &format!(
            "INSERT INTO offline_sessions(offline_session_id, fiscal_number, state, opened_at, \
                closed_at) \
             VALUES (X'{other}', '{FN}', 'CLOSED', '2026-12-01T08:00:00Z', '2026-12-01T09:00:00Z')"
        ),
    )
    .await;
    execute(
        pool,
        &format!("UPDATE fiscal_documents SET offline_session_id = X'{other}' WHERE lnd = {third}"),
    )
    .await;
    assert_eq!(
        refused_unchanged(&g, &ambiguity).await,
        RechainRefusal::UnexpectedDocument {
            lnd: third,
            state: "OFFLINE_LOCAL_ACK".to_string()
        }
    );
}

/// A delivery reservation of the document at `lnd`, its call not started.
async fn reserve(pool: &SqlitePool, lnd: i64) {
    execute(
        pool,
        &format!(
            "INSERT INTO delivery_reservation(reservation_id, document_id, fiscal_number, \
                attempt_no, dps_protocol_id, protocol_contract_version, envelope_hash) \
             SELECT randomblob(16), document_id, fiscal_number, 1, 'FSCO_ZZD', 1, randomblob(32) \
             FROM fiscal_documents WHERE lnd = {lnd}"
        ),
    )
    .await;
}

/// The bytes of the document at `lnd` left once and the call is settled (no active fence): the
/// document itself is back at `OFFLINE_LOCAL_ACK`.
async fn bytes_left_and_settled(pool: &SqlitePool, lnd: i64) {
    reserve(pool, lnd).await;
    let of = format!("document_id = (SELECT document_id FROM fiscal_documents WHERE lnd = {lnd})");
    for set in [
        "state = 'CALL_STARTED', call_started_at = '2026-12-22T00:00:00Z', authorized_generation = 1",
        "state = 'OUTCOME_OBSERVED', submission_certainty = 'SUBMITTED_UNKNOWN', \
         response_provenance = 'NO_RESPONSE', routing_class = 'TransientRetry', \
         node_effect = 'NoNodeEffect', evidence_kind = 'NoResponse', evidence_text = 'Timeout', \
         apply_state = 'PENDING_APPLY'",
        "apply_state = 'APPLIED'",
    ] {
        execute(
            pool,
            &format!("UPDATE delivery_reservation SET {set} WHERE {of}"),
        )
        .await;
    }
}

/// A document whose bytes have EVER left is never re-chained — wherever it stands in the tail, and
/// though nothing about its delivery is open any more.
#[tokio::test]
async fn a_document_whose_bytes_have_left_is_never_rechained() {
    for at in [0, 2] {
        let (g, _) = recorded_gateway(Seam::Closed).await;
        let pool = g.app.db();
        let ambiguity = tail_of_four(&g).await;
        let doc = tail(pool).await[at].clone();
        bytes_left_and_settled(pool, doc.lnd).await;
        let before = everything(pool).await;
        let ran = rechain(&g, &ambiguity).await;
        assert!(
            matches!(&ran, Err(RechainError::Refused(RechainRefusal::BytesHaveLeft { lnd })) if *lnd == doc.lnd),
            "the bytes of document {} have left: {ran:?}",
            doc.lnd
        );
        assert!(everything(pool).await == before, "nothing changed");
    }
}

#[tokio::test]
async fn refused_a_delivery_not_resolved() {
    let (g, _) = recorded_gateway(Seam::Closed).await;
    let pool = g.app.db();
    let ambiguity = tail_of_four(&g).await;
    let first = tail(pool).await[0].lnd;
    reserve(pool, first).await;
    assert_eq!(
        refused_unchanged(&g, &ambiguity).await,
        RechainRefusal::DeliveryUnresolved
    );
}

#[tokio::test]
async fn refused_the_sessions_end_minted() {
    let (g, _) = recorded_gateway(Seam::Closed).await;
    let pool = g.app.db();
    let ambiguity = tail_of_four(&g).await;
    let session: String =
        sqlx::query_scalar("SELECT lower(hex(offline_session_id)) FROM offline_sessions")
            .fetch_one(pool)
            .await
            .unwrap();
    // The END's identity, as the drain mints it (`session_end_request_id`).
    let key = format!("b10-end-{FN}-{session}");
    let digest = <sha2::Sha256 as sha2::Digest>::digest(key.as_bytes());
    let last = tail(pool).await.pop().unwrap().lnd;
    execute(
        pool,
        &format!(
            "UPDATE fiscal_documents SET request_id = X'{}' WHERE lnd = {last}",
            hex_of(&digest[..16])
        ),
    )
    .await;
    assert_eq!(
        refused_unchanged(&g, &ambiguity).await,
        RechainRefusal::SessionEndMinted
    );
}

#[tokio::test]
async fn refused_a_signer_that_is_not_available() {
    let (mut g, keys) = recorded_gateway(Seam::Closed).await;
    let ambiguity = tail_of_four(&g).await;
    let of_b = tail(g.app.db()).await[0].lnd;
    *keys.missing.lock().unwrap() = Some(CASHIER_B.to_string());
    load_keys(&mut g, &keys, Seam::Closed).await;
    let signatures = keys.signed.lock().unwrap().len();
    let refusal = refused_unchanged(&g, &ambiguity).await;
    assert!(
        matches!(refusal, RechainRefusal::SignerUnavailable { lnd, .. } if lnd == of_b),
        "{refusal:?}"
    );
    assert_eq!(
        keys.signed.lock().unwrap().len(),
        signatures,
        "found out before the first signature"
    );
}

/// The header's tax number is the one signing input not pinned on the document: changed since, the
/// document cannot be rebuilt as it was printed.
#[tokio::test]
async fn refused_inputs_that_are_not_the_printed_ones() {
    let (g, _) = recorded_gateway(Seam::Closed).await;
    let pool = g.app.db();
    let ambiguity = tail_of_four(&g).await;
    let first = tail(pool).await[0].lnd;
    execute(
        pool,
        "UPDATE fiscal_number_config SET tax_number = '87654321'",
    )
    .await;
    let refusal = refused_unchanged(&g, &ambiguity).await;
    assert!(
        matches!(refusal, RechainRefusal::InputsDiffer { lnd, .. } if lnd == first),
        "{refusal:?}"
    );
}

#[tokio::test]
async fn refused_a_seed_that_is_not_the_tails_tip() {
    let (g, _) = recorded_gateway(Seam::Closed).await;
    let pool = g.app.db();
    let ambiguity = tail_of_four(&g).await;
    execute(
        pool,
        "UPDATE node_state SET last_known_unsigned_xml_sha256 = zeroblob(32)",
    )
    .await;
    assert_eq!(
        refused_unchanged(&g, &ambiguity).await,
        RechainRefusal::SeedNotTheTailTip
    );
}

/// A crash before the commit changes nothing: the call dropped in the middle of the signing, and the
/// transaction failing at its last statement.
#[tokio::test]
async fn a_crash_before_the_commit_changes_nothing() {
    let (g, keys) = recorded_gateway(Seam::Closed).await;
    let pool = g.app.db();
    let ambiguity = tail_of_four(&g).await;
    let before = everything(pool).await;

    keys.in_signature(2, Act::Hang);
    let cut = tokio::time::timeout(Duration::from_millis(500), rechain(&g, &ambiguity)).await;
    assert!(cut.is_err(), "dropped inside the third signature");
    assert!(everything(pool).await == before, "nothing changed");

    sqlx::query(
        "CREATE TRIGGER cut_at_the_audit_row BEFORE INSERT ON audit_log \
         WHEN NEW.event_type = 'OFFLINE_TAIL_RECHAINED' \
         BEGIN SELECT RAISE(ABORT, 'the disk is gone'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    let failed = rechain(&g, &ambiguity).await;
    assert!(
        matches!(&failed, Err(e) if e.code() == "FAULT"),
        "{failed:?}"
    );
    assert!(everything(pool).await == before, "nothing changed");
    sqlx::query("DROP TRIGGER cut_at_the_audit_row")
        .execute(pool)
        .await
        .unwrap();

    // Asked again, it re-chains.
    let old = tail(pool).await;
    rechain(&g, &ambiguity).await.expect("re-chained");
    assert_audit_row(pool, &old, &hex_of(&ambiguity.request_sha256)).await;
    assert_clean(pool).await;
}

/// The compare-and-sets lose to a change made while the tail was being signed (the caller's lease
/// makes it impossible; they are the backstop): a named error, and only that other change stands.
#[tokio::test]
async fn a_concurrent_change_is_not_overwritten() {
    type Expected = fn(i64) -> LostRace;
    let cases: [(&str, Expected); 5] = [
        (
            "UPDATE node_state SET last_known_unsigned_xml_sha256 = zeroblob(32)",
            |_| LostRace::SeedMoved,
        ),
        (
            "UPDATE fiscal_documents SET unsigned_xml_sha256 = zeroblob(32) \
             WHERE lnd = (SELECT MAX(lnd) FROM fiscal_documents)",
            |lnd| LostRace::DocumentChanged { lnd },
        ),
        (
            "UPDATE fiscal_documents SET state = 'ABORTED' \
             WHERE lnd = (SELECT MAX(lnd) FROM fiscal_documents)",
            |_| LostRace::TailChanged,
        ),
        (
            "UPDATE fiscal_documents SET state = 'SENDING' \
             WHERE lnd = (SELECT MAX(lnd) FROM fiscal_documents)",
            |lnd| LostRace::DocumentChanged { lnd },
        ),
        (
            "INSERT INTO delivery_reservation(reservation_id, document_id, fiscal_number, \
                attempt_no, dps_protocol_id, protocol_contract_version, envelope_hash) \
             SELECT randomblob(16), document_id, fiscal_number, 1, 'FSCO_ZZD', 1, randomblob(32) \
             FROM fiscal_documents WHERE lnd = (SELECT MAX(lnd) FROM fiscal_documents)",
            |_| LostRace::DeliveryStarted,
        ),
    ];
    for (sql, expected) in cases {
        let (g, keys) = recorded_gateway(Seam::Closed).await;
        let pool = g.app.db();
        let ambiguity = tail_of_four(&g).await;
        let last = tail(pool).await.pop().unwrap().lnd;
        keys.in_signature(3, Act::Sql(pool.clone(), sql.to_string()));
        let ran = rechain(&g, &ambiguity).await;
        assert!(
            matches!(&ran, Err(RechainError::LostRace(lost)) if *lost == expected(last)),
            "{sql}: {ran:?}"
        );
        let after_act = keys.after_act.lock().unwrap().take().expect("the act ran");
        assert!(
            everything(pool).await == after_act,
            "{sql}: nothing else changed"
        );
    }
}

/// A re-chain without its journal row — the customer's printed hash lost — is reported by the
/// ledger oracle, and so is a row that names another printed hash.
#[tokio::test]
async fn the_oracle_reports_a_rechain_without_its_journal_row() {
    let (g, _) = recorded_gateway(Seam::Closed).await;
    let pool = g.app.db();
    let ambiguity = tail_of_four(&g).await;
    let before = tail(pool).await;
    rechain(&g, &ambiguity).await.expect("re-chained");
    assert_clean(pool).await;

    let printed = before[1].own.clone().unwrap();
    execute(
        pool,
        &format!(
            "UPDATE audit_log SET event_payload_json = \
                replace(event_payload_json, '{printed}', '{}') \
             WHERE event_type = 'OFFLINE_TAIL_RECHAINED'",
            "ab".repeat(32)
        ),
    )
    .await;
    let found = scan(pool).await.unwrap();
    assert!(
        matches!(&found[..], [Violation::HashNotOfItsSigning { document_id_hex, journal_hex, .. }]
            if *document_id_hex == before[1].id && *journal_hex == printed),
        "{found:?}"
    );

    execute(
        pool,
        "DELETE FROM audit_log WHERE event_type = 'OFFLINE_TAIL_RECHAINED'",
    )
    .await;
    let found = scan(pool).await.unwrap();
    let mut reported: Vec<String> = found
        .iter()
        .map(|v| match v {
            Violation::HashNotOfItsSigning {
                document_id_hex, ..
            } => document_id_hex.clone(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    reported.sort();
    let mut every: Vec<String> = before.iter().map(|d| d.id.clone()).collect();
    every.sort();
    assert_eq!(reported, every, "every re-chained document is reported");
}

// ─── part B: the drain looks before it sends ────────────────────────────────────────────────────

/// One scheduled drain pass of the supervisor (its real `drain_tick`).
async fn supervisor_drain(g: &Gateway) {
    drain_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// The same scheduled drain without the keys: the drain as it was before it looked.
async fn drain_as_before(g: &Gateway) {
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let ran = g
        .app
        .drain_offline_backlog_scheduled(FN, &view)
        .await
        .expect("a drain tick");
    assert!(matches!(ran, ScheduledDrainOutcome::Ran(_)), "{ran:?}");
}

/// What a drain left: the documents' states, the register's mode, its sessions, how many sends,
/// whether the lost request still waits for its check (an accepted document settles it too).
async fn outcome(g: &Gateway) -> String {
    let pool = g.app.db();
    let states: Vec<(i64, String, String)> = docs(pool)
        .await
        .into_iter()
        .map(|d| (d.lnd, d.doc_type, d.state))
        .collect();
    format!(
        "{states:?} {} {:?} sends={} waits={}",
        node_mode(pool).await,
        session_states(pool).await,
        g.tax.sends(),
        outstanding_ambiguity(pool, FN).await.unwrap().is_some()
    )
}

/// What the tax service's latest check is when the drain comes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Tip {
    /// The last online document: the lost request was not processed.
    WhatTheTailChainsFrom,
    /// The tail's first document itself.
    TheFirstDocumentItself,
    /// Our lost request: it was processed.
    TheLostRequest,
    /// A check we know nothing of.
    Unexplained,
    /// It says it holds no check of the register.
    NoCheckAtAll,
}

/// The register back online with the tail undelivered and the tax service as `tip` says.
async fn ready_to_drain(tip: Tip) -> (Gateway, Arc<Keys>, Ambiguity, Vec<Doc>) {
    let (g, keys) = recorded_gateway(Seam::Closed).await;
    let ambiguity = tail_of_four(&g).await;
    let before = tail(g.app.db()).await;
    link_back(&g).await;
    match tip {
        Tip::WhatTheTailChainsFrom => {}
        Tip::TheFirstDocumentItself => {
            g.tax.refuse_copies();
            g.tax.hold("STOP-0", &before[0].signed);
        }
        Tip::TheLostRequest => {
            g.tax.process_code_request();
        }
        Tip::Unexplained => show_a_foreign_check(&g).await,
        Tip::NoCheckAtAll => g.tax.last_chk_holds_none(),
    }
    (g, keys, ambiguity, before)
}

/// The tax service's latest check is one we cannot explain: another program's, under a number that
/// is not ours (a document of ours under a foreign number is ours — the content is believed).
async fn show_a_foreign_check(g: &Gateway) {
    let foreign = attached_check(b"another program's check");
    g.tax.show_content_as_latest("NOT-OURS", &foreign);
}

/// The drain that looks leaves exactly what the drain that did not look leaves; no document was
/// re-chained or re-signed, no explanation recorded.
async fn drains_as_before(tip: Tip) -> (Gateway, Vec<Doc>) {
    let (twin, ..) = ready_to_drain(tip).await;
    drain_as_before(&twin).await;
    let expected = outcome(&twin).await;

    let (g, _, _, before) = ready_to_drain(tip).await;
    let pool = g.app.db();
    let asked = g.tax.last_chks();
    supervisor_drain(&g).await;
    assert!(g.tax.last_chks() > asked, "{tip:?}: it looked");
    assert_eq!(audit_rows(pool, EVENT_TAIL_RECHAINED).await, [], "{tip:?}");
    assert_eq!(audit_rows(pool, SKIPPED).await, [], "{tip:?}");
    assert_eq!(audit_rows(pool, CLEARED).await, [], "{tip:?}");
    assert_eq!(witnesses(pool).await, [], "{tip:?}");
    let after = docs(pool).await;
    for old in &before {
        let new = after.iter().find(|d| d.id == old.id).unwrap();
        assert_eq!(
            (&new.previous, &new.own, &new.xml, &new.signed),
            (&old.previous, &old.own, &old.xml, &old.signed),
            "{tip:?}: document {} keeps its bytes",
            old.lnd
        );
    }
    assert_eq!(outcome(&g).await, expected, "{tip:?}: as before");
    assert_clean(pool).await;
    (g, before)
}

/// Case 1: the tip is what the first undelivered document chains from — the drain delivers the tail
/// as it is.
#[tokio::test]
async fn case_1_the_tip_the_tail_chains_from_drains_as_before() {
    let (g, before) = drains_as_before(Tip::WhatTheTailChainsFrom).await;
    assert_eq!(node_mode(g.app.db()).await, "ONLINE");
    assert_eq!(session_states(g.app.db()).await, ["CLOSED"]);
    let sent = g.tax.envelopes.lock().unwrap().clone();
    for doc in &before {
        assert!(sent.iter().any(|e| e.check_sign == doc.signed));
    }
}

/// Case 2: the tip is the first undelivered document ITSELF (the tax service holds it) — today's
/// evidence path, never a re-chain.
#[tokio::test]
async fn case_2_the_first_document_already_held_is_not_rechained() {
    drains_as_before(Tip::TheFirstDocumentItself).await;
}

/// Case 3: the tip is our lost code request — the tail is re-chained onto it and delivered whole in
/// the SAME run to a tax service that checks its chain; the session closes, the register is online,
/// and the next online sale is accepted.
#[tokio::test]
async fn case_3_the_lost_request_heals_and_the_whole_tail_is_delivered_in_the_same_run() {
    let (g, keys, ambiguity, before) = ready_to_drain(Tip::TheLostRequest).await;
    let pool = g.app.db();
    let onto = hex_of(&ambiguity.request_sha256);
    let sends = g.tax.sends();

    supervisor_drain(&g).await;

    assert_eq!(node_mode(pool).await, "ONLINE", "drained in one run");
    assert_eq!(session_states(pool).await, ["CLOSED"]);
    let after = docs(pool).await;
    assert!(after.iter().all(|d| d.state == "ACK"), "{after:?}");
    assert_eq!(
        g.tax.sends(),
        sends + before.len() + 1,
        "the tail and the END"
    );
    g.tax.assert_nothing_registered_twice();
    assert_audit_row(pool, &before, &onto).await;
    assert_eq!(
        witnesses(pool).await,
        [(
            before[0].lnd,
            onto.clone(),
            "T112_CONFIRMED_LATE".to_string()
        )]
    );
    assert!(outstanding_ambiguity(pool, FN).await.unwrap().is_none());
    // What was sent is what is stored, and the printed bytes never went on the wire.
    let sent = g.tax.envelopes.lock().unwrap().clone();
    let mut previous = onto;
    for old in &before {
        let new = after.iter().find(|d| d.id == old.id).unwrap();
        assert_eq!(new.previous.as_deref(), Some(previous.as_str()));
        assert!(sent.iter().any(|e| e.check_sign == new.signed));
        assert!(!sent.iter().any(|e| e.check_sign == old.signed));
        assert_eq!(keys.signer_of(&new.xml), keys.signer_of(&old.xml));
        previous = new.own.clone().unwrap();
    }
    assert_clean(pool).await;

    issue_online(&g, CASHIER_B, "SELL", "next", CASH_SALE).await;
    assert_clean(pool).await;
}

/// Case 4: a tip we cannot explain — never re-chained onto; the drain is as it was.
#[tokio::test]
async fn case_4_an_unexplained_tip_is_never_rechained_onto() {
    drains_as_before(Tip::Unexplained).await;
}

/// The supervisor's return-online probe pass (its real `probe_tick`).
async fn supervisor_probe(g: &Gateway) {
    probe_tick_for_testing(&g.app, &g.registry, &[FN.to_string()]).await;
}

/// An hour of the supervisor's two loops ticking once a minute, the probe's tick first or the
/// drain's (nothing fixes their order), while every drain may send nothing for the reason `why`: no
/// pass ends in a mode that refuses sales; the drains, and with them the interrupts, follow the
/// back-off alone — the first, then in minutes 1, 3, 7, 15 and 31 (windows of 1, 2, 4, 8, 16 and 30
/// minutes); a sale by `cashier` after each failed drain, and between them, is issued offline.
/// Returns the tail, those sales in it.
async fn an_hour_that_may_send_nothing(
    g: &Gateway,
    probe_first: bool,
    cashier: &str,
    why: &str,
) -> Vec<Doc> {
    let pool = g.app.db();
    let sends = g.tax.sends();
    supervisor_drain(g).await;
    assert_eq!(audit_rows(pool, INTERRUPTED).await.len(), 1);
    for minute in 1..=60 {
        g.app
            .advance_drain_backoff_for_testing(FN, Duration::from_secs(60))
            .await;
        if probe_first {
            supervisor_probe(g).await;
        }
        supervisor_drain(g).await;
        if !probe_first {
            supervisor_probe(g).await;
        }
        assert_eq!(node_mode(pool).await, "OFFLINE", "minute {minute}");
        let drained_in = [1, 3, 7, 15, 31];
        assert_eq!(
            audit_rows(pool, INTERRUPTED).await.len(),
            1 + drained_in.iter().filter(|m| **m <= minute).count(),
            "minute {minute}: the interrupts follow the back-off"
        );
        if drained_in.contains(&minute) || minute % 20 == 0 {
            issue(
                g,
                cashier,
                "SELL",
                &format!("off-minute-{minute}"),
                CASH_SALE,
            )
            .await;
        }
    }
    assert_eq!(g.tax.sends(), sends, "nothing sent in the hour");
    let expected = tail(pool).await;
    assert_sells_offline(g, why, &expected, 6).await;
    expected
}

/// The tip unread for an hour, in both orders of the two loops' ticks; then it is read, and the next
/// due pass delivers everything.
#[tokio::test]
async fn an_hour_with_the_tip_unread_never_stops_the_sales() {
    for probe_first in [false, true] {
        eprintln!("TRACE the probe's tick first: {probe_first}");
        let (g, _, ambiguity, before) = ready_to_drain(Tip::TheLostRequest).await;
        g.tax.last_chk_down(true);
        let after = an_hour_that_may_send_nothing(&g, probe_first, CASHIER_B, TIP_NOT_READ).await;
        assert_eq!(after.len(), before.len() + 8, "every sale joined the tail");
        g.tax.last_chk_down(false);
        probe_after(&g, 1).await;
        assert_healed(&g, &after, &hex_of(&ambiguity.request_sha256)).await;
    }
}

/// The same hour with the re-chain refused: a cashier's key is not there.
#[tokio::test]
async fn an_hour_with_the_rechain_refused_never_stops_the_sales() {
    for probe_first in [false, true] {
        eprintln!("TRACE the probe's tick first: {probe_first}");
        let (mut g, keys, ambiguity) = without_the_key_of_a_closed_shift().await;
        let before = tail(g.app.db()).await;
        let after = an_hour_that_may_send_nothing(&g, probe_first, CASHIER_A, SKIPPED).await;
        assert_eq!(after.len(), before.len() + 8, "every sale joined the tail");
        *keys.missing.lock().unwrap() = None;
        load_keys(&mut g, &keys, Seam::Open).await;
        probe_after(&g, 1).await;
        assert_healed(&g, &after, &hex_of(&ambiguity.request_sha256)).await;
    }
}

/// `minutes` go by for the register's drain back-off, then the return-online probe (which drains a
/// register it brings back in the same pass).
async fn probe_after(g: &Gateway, minutes: u64) {
    g.app
        .advance_drain_backoff_for_testing(FN, Duration::from_secs(60 * minutes))
        .await;
    supervisor_probe(g).await;
}

/// The drain looked and might send nothing, `times` times by now: no document's call was even
/// prepared, the undelivered documents are `expected`, the lost request still waits; the register is
/// back to selling offline in its one session; each time one Warning `why` row and, after it, one
/// interrupt row with no held document.
async fn assert_sells_offline(g: &Gateway, why: &str, expected: &[Doc], times: usize) {
    let pool = g.app.db();
    let calls: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_reservation dr \
         JOIN fiscal_documents fd USING (document_id) WHERE fd.state = 'OFFLINE_LOCAL_ACK'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(calls, 0, "no document's call was even prepared");
    assert_eq!(tail(pool).await, expected, "the tail as it was");
    assert!(outstanding_ambiguity(pool, FN).await.unwrap().is_some());
    assert_eq!(node_mode(pool).await, "OFFLINE", "sells offline");
    assert_eq!(session_states(pool).await, ["OPEN"], "the same session");
    assert_eq!(audit_rows(pool, why).await.len(), times, "one {why} each");
    assert_eq!(severity_of(pool, why).await, "WARNING");
    let interrupted = audit_rows(pool, INTERRUPTED).await;
    assert_eq!(interrupted.len(), times, "{interrupted:?}");
    for (entity, row) in &interrupted {
        assert_eq!(entity, FN);
        assert_eq!(row["cause"], "nothing_may_be_sent");
        assert_eq!(row["mode_from"], "GOING_ONLINE");
        assert_eq!(row["session_from"], "OPEN");
        assert!(row["held_reservation_id"].is_null());
        assert!(row["held_document_id"].is_null());
    }
    assert_clean(pool).await;
}

/// Case 5: the question gets no answer, or one whose content cannot be read — nothing is sent (the
/// first document's bytes leaving would make the tail un-re-chainable for good), and the register
/// that delivers nothing goes on SELLING OFFLINE: a sale made meanwhile joins the tail. Neither the
/// drain nor the return-online probe asks again before the drain's back-off passes (a minute, then
/// two); the Warning row is written again only by the next failed drain. Answered, the whole tail
/// with that sale is delivered in one run: re-chained when the tip is the request, as it is when the
/// tip is what the tail chains from.
#[tokio::test]
async fn case_5_no_answer_sends_nothing_until_the_tip_is_read() {
    type Answers = fn(&Gateway, bool);
    let no_answer: Answers = |g, broken| g.tax.last_chk_down(broken);
    let unreadable: Answers = |g, broken| g.tax.last_chk_without_receipt(broken);
    for (tip, broken) in [
        (Tip::TheLostRequest, no_answer),
        (Tip::WhatTheTailChainsFrom, no_answer),
        (Tip::TheLostRequest, unreadable),
        (Tip::WhatTheTailChainsFrom, unreadable),
    ] {
        let (g, _, ambiguity, before) = ready_to_drain(tip).await;
        let pool = g.app.db();
        let onto = hex_of(&ambiguity.request_sha256);
        let sends = g.tax.sends();
        broken(&g, true);
        supervisor_drain(&g).await;
        // A sale goes on, offline, in the same session: the tail's next link.
        issue(&g, CASHIER_B, "SELL", "off-wait", CASH_SALE).await;
        let printed = before.last().unwrap().own.clone();
        let before = tail(pool).await;
        assert_eq!(before.len(), 5, "{tip:?}: the sale joined the tail");
        assert_eq!(before[4].previous, printed);
        assert_sells_offline(&g, TIP_NOT_READ, &before, 1).await;
        let rows = audit_rows(pool, TIP_NOT_READ).await;
        assert_eq!(rows[0].0, FN);
        assert_eq!(rows[0].1["request_sha256"], onto);
        assert!(!rows[0].1["reason"].as_str().unwrap().is_empty());

        // Before the back-off passes nobody asks and nothing moves.
        let asked = g.tax.last_chks();
        supervisor_probe(&g).await;
        supervisor_drain(&g).await;
        assert_eq!(g.tax.last_chks(), asked, "{tip:?}: not due");
        assert_sells_offline(&g, TIP_NOT_READ, &before, 1).await;

        // A minute later the probe brings it back and its drain, in the same pass, gets no answer
        // again.
        probe_after(&g, 1).await;
        assert_sells_offline(&g, TIP_NOT_READ, &before, 2).await;

        // The tax service answers. The next window is two minutes.
        broken(&g, false);
        probe_after(&g, 1).await;
        assert_eq!(node_mode(pool).await, "OFFLINE", "{tip:?}: not due yet");
        assert_eq!(g.tax.sends(), sends, "{tip:?}: nothing sent all along");
        probe_after(&g, 1).await;
        match tip {
            Tip::TheLostRequest => assert_healed(&g, &before, &onto).await,
            _ => {
                assert_delivered(&g).await;
                assert_eq!(audit_rows(pool, EVENT_TAIL_RECHAINED).await, []);
                let after = docs(pool).await;
                for old in &before {
                    let new = after.iter().find(|d| d.id == old.id).unwrap();
                    assert_eq!((&new.own, &new.signed), (&old.own, &old.signed));
                }
            }
        }
    }
}

/// The offline limits are judged while the register waits as for any offline work: past the 36 hours
/// of its session, and with no offline codes left, a sale is refused by name and mints nothing.
#[tokio::test]
async fn the_offline_limits_hold_while_the_tip_cannot_be_read() {
    let (g, _, _, before) = ready_to_drain(Tip::TheLostRequest).await;
    let pool = g.app.db();
    g.tax.last_chk_down(true);
    supervisor_drain(&g).await;
    assert_sells_offline(&g, TIP_NOT_READ, &before, 1).await;

    let opened_at: String = sqlx::query_scalar("SELECT opened_at FROM offline_sessions")
        .fetch_one(pool)
        .await
        .unwrap();
    let opened = |at: String| format!("UPDATE offline_sessions SET opened_at = '{at}'");
    let long_ago = (chrono::Utc::now() - chrono::Duration::hours(37)).to_rfc3339();
    execute(pool, &opened(long_ago)).await;
    let refused = drive(&g, CASHIER_B, "SELL", "off-37h", CASH_SALE).await;
    assert_eq!(
        refused.code, "OFFLINE_SESSION_LIMIT_EXCEEDED",
        "{refused:?}"
    );
    execute(pool, &opened(opened_at)).await;

    execute(pool, "DELETE FROM offline_codes WHERE consumed_at IS NULL").await;
    let refused = drive(&g, CASHIER_B, "SELL", "off-no-codes", CASH_SALE).await;
    assert_eq!(refused.code, "OFFLINE_CODE_RESERVE_HELD", "{refused:?}");
    assert_sells_offline(&g, TIP_NOT_READ, &before, 1).await;
}

/// An explicit drain (the operator's — handed no keys) does not look and never reports "nothing may
/// be sent": it sends as it always did, and nothing interrupts it.
#[tokio::test]
async fn an_explicit_drain_does_not_look_and_is_not_interrupted() {
    let (g, ..) = ready_to_drain(Tip::WhatTheTailChainsFrom).await;
    let pool = g.app.db();
    g.tax.last_chk_down(true);
    let sends = g.tax.sends();
    let summary = drain_tick(&g).await.expect("the explicit drain");
    assert!(!summary.nothing_may_be_sent());
    assert_eq!(g.tax.sends(), sends + 1, "the first document went");
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(audit_rows(pool, TIP_NOT_READ).await, []);
    assert_eq!(audit_rows(pool, INTERRUPTED).await, []);
}

/// Case 6: the tax service says it holds no check of the register, in either shape, though it took
/// the documents before the tail: its answer is late (rule G4 of the one reading), so the tip is not
/// known and nothing is sent, as when the question got no answer; the register sells offline, and
/// the next due drain, told the truth, delivers everything. The name is of the time when such an
/// answer let the drain go on.
#[tokio::test]
async fn case_6_no_check_at_all_drains_as_before() {
    for (tip, shape) in [
        (Tip::NoCheckAtAll, None),
        (Tip::WhatTheTailChainsFrom, Some(LastChkReply::NoDocument)),
    ] {
        let (g, _, _, before) = ready_to_drain(tip).await;
        if let Some(shape) = shape {
            g.tax.answer_last_chk_in(0, shape);
        }
        let sends = g.tax.sends();
        supervisor_drain(&g).await;
        assert_eq!(g.tax.sends(), sends, "{shape:?}: nothing sent");
        assert_sells_offline(&g, TIP_NOT_READ, &before, 1).await;
        if shape.is_some() {
            probe_after(&g, 1).await;
            assert_delivered(&g).await;
        }
    }
}

/// The same answers when nothing stands before the tail — the register's first document is the
/// tail's: true, so the drain sends as it is (rule G4). The code request, its answer lost, was the
/// register's first question to the tax service.
#[tokio::test]
async fn no_check_at_all_and_nothing_before_the_tail_drains_as_it_is() {
    for shape in NO_DOCUMENT {
        let (g, _) = recorded_gateway(Seam::Closed).await;
        let pool = g.app.db();
        g.tax.say_no_document();
        lose_a_code_request(&g).await;
        go_offline(&g, 20).await;
        issue(&g, CASHIER_B, "SHIFT_OPEN", "off-open", NO_GOODS).await;
        issue(&g, CASHIER_B, "SELL", "off-a", CASH_SALE).await;
        link_back(&g).await;
        g.tax.answer_last_chk_in(0, shape);
        supervisor_drain(&g).await;
        assert_eq!(audit_rows(pool, TIP_NOT_READ).await, [], "{shape:?}");
        assert_delivered(&g).await;
    }
}

/// The Warning row of a drain that might send nothing says WHICH answer it met: "no document of the
/// register" (in both its shapes) from a tax service that took one, or a question that failed, with
/// the failure's own words.
#[tokio::test]
async fn the_row_of_an_unread_tip_says_which_answer_it_was() {
    for (reply, words) in [
        (
            LastChkReply::NoDocument,
            "it holds no document of the register, and it took one before",
        ),
        (
            LastChkReply::NotFound,
            "it holds no document of the register, and it took one before",
        ),
        (
            LastChkReply::CarrierStatus,
            "latest check could not be read: ",
        ),
        (LastChkReply::CarrierStatus, "PermissionDenied"),
    ] {
        let (g, _, _, before) = ready_to_drain(Tip::WhatTheTailChainsFrom).await;
        let sends = g.tax.sends();
        g.tax.answer_last_chk_in(0, reply);
        supervisor_drain(&g).await;
        assert_eq!(g.tax.sends(), sends, "{reply:?}: nothing sent");
        assert_sells_offline(&g, TIP_NOT_READ, &before, 1).await;
        let row = audit_rows(g.app.db(), TIP_NOT_READ).await.remove(0).1;
        let reason = row["reason"].as_str().expect("a reason");
        assert!(reason.contains(words), "{reply:?}: {reason}");
    }
}

/// The lost code request is what the tail ALREADY chains from: the register, new here, was adopted
/// from the tax service when its latest check was that request (what the adoption leaves is written
/// by hand: the seed and its witness), and nothing has settled the request since. The tail goes as
/// it was printed: nothing is re-chained or signed again.
#[tokio::test]
async fn a_tail_that_chains_from_the_lost_request_already_is_sent_as_it_is() {
    let (g, _) = recorded_gateway(Seam::Closed).await;
    let pool = g.app.db();
    g.tax.check_the_chain();
    g.tax.say_no_document();
    let ambiguity = lose_a_code_request(&g).await;
    g.tax.process_code_request();
    sqlx::query(
        "INSERT INTO chain_seed_transitions (fiscal_number, lnd_at_write, new_seed, source) \
         SELECT fiscal_number, next_lnd, ?, 'ADOPTED' FROM node_state WHERE fiscal_number = ?",
    )
    .bind(&ambiguity.request_sha256[..])
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    prro::db::repositories::node_state::seed_prevhash(pool, FN, &ambiguity.request_sha256)
        .await
        .unwrap();
    go_offline(&g, 20).await;
    issue(&g, CASHIER_B, "SHIFT_OPEN", "off-open", NO_GOODS).await;
    issue(&g, CASHIER_B, "SELL", "off-a", CASH_SALE).await;
    link_back(&g).await;
    let before = tail(pool).await;
    assert_eq!(
        before[0].previous,
        Some(hex_of(&ambiguity.request_sha256)),
        "fixture: chained from the request"
    );
    assert!(
        outstanding_ambiguity(pool, FN).await.unwrap().is_some(),
        "fixture: not settled"
    );

    supervisor_drain(&g).await;

    assert_eq!(audit_rows(pool, EVENT_TAIL_RECHAINED).await, []);
    assert_eq!(audit_rows(pool, SKIPPED).await, []);
    assert_delivered(&g).await;
    let after = docs(pool).await;
    for old in &before {
        let new = after.iter().find(|d| d.id == old.id).unwrap();
        assert_eq!((&new.own, &new.signed), (&old.own, &old.signed));
    }
}

/// Everything is delivered: the register online, its session closed, every document accepted once.
async fn assert_delivered(g: &Gateway) {
    let pool = g.app.db();
    assert_eq!(node_mode(pool).await, "ONLINE");
    assert_eq!(session_states(pool).await, ["CLOSED"]);
    let after = docs(pool).await;
    assert!(after.iter().all(|d| d.state == "ACK"), "{after:?}");
    g.tax.assert_nothing_registered_twice();
    assert_clean(pool).await;
}

/// The tail `before` was re-chained onto the request `onto` and everything is delivered.
async fn assert_healed(g: &Gateway, before: &[Doc], onto: &str) {
    assert_delivered(g).await;
    assert_audit_row(g.app.db(), before, onto).await;
    assert!(outstanding_ambiguity(g.app.db(), FN)
        .await
        .unwrap()
        .is_none());
}

async fn severity_of(pool: &SqlitePool, event: &str) -> String {
    sqlx::query_scalar("SELECT severity FROM audit_log WHERE event_type = ?")
        .bind(event)
        .fetch_one(pool)
        .await
        .unwrap()
}

// ─── a start before the drain ───────────────────────────────────────────────────────────────────

/// The start, as the service runs it: the recheck of a tip-guard block, boot reconciliation, the
/// tip guard — with the register's key.
async fn restart(g: &Gateway) {
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    g.app
        .reconcile_pending_with(ReconciliationRuntime::single_fn(RuntimeView {
            dps: &*g.tax,
            signing_ctx: &ctx,
            fn_sign: &sign,
        }))
        .await
        .expect("the start reconciles");
}

/// The whole story: the answer to the code request lost, offline documents issued after it, the
/// machine restarted with the link up before any drain. The start finds the tax service's latest
/// check to be our own request: no block, the mode untouched, one Info row; then the return-online
/// probe and the supervisor's drain re-chain the tail and deliver it.
#[tokio::test]
async fn a_restart_before_the_drain_leaves_our_own_request_to_it() {
    let (g, _) = recorded_gateway(Seam::Closed).await;
    let pool = g.app.db();
    let ambiguity = tail_of_four(&g).await;
    let onto = hex_of(&ambiguity.request_sha256);
    let before = tail(pool).await;
    let request_id = g.tax.process_code_request();

    restart(&g).await;

    assert_eq!(node_mode(pool).await, "OFFLINE", "untouched, not blocked");
    assert_eq!(audit_rows(pool, STALE).await, []);
    assert_eq!(audit_rows(pool, "TIP_GUARD_OK").await, []);
    let deferred = audit_rows(pool, DEFERRED).await;
    assert_eq!(deferred.len(), 1, "{deferred:?}");
    assert_eq!(deferred[0].0, FN);
    assert_eq!(deferred[0].1["fiscal_number"], FN);
    assert_eq!(
        deferred[0].1["expected_server_fiscal_no"].as_str(),
        server_number(pool, "online").await.as_deref()
    );
    assert_eq!(deferred[0].1["dps_last_chk_id"], request_id);
    assert_eq!(deferred[0].1["request_sha256"], onto);
    assert_eq!(severity_of(pool, DEFERRED).await, "INFO");
    assert_eq!(tail(pool).await, before, "the start changes no document");
    assert!(outstanding_ambiguity(pool, FN).await.unwrap().is_some());
    assert_clean(pool).await;

    link_back(&g).await;
    supervisor_drain(&g).await;
    assert_healed(&g, &before, &onto).await;
}

/// The start's row of our own request says what became of the request: its answer was lost and
/// nothing has settled it.
#[tokio::test]
async fn the_starts_row_of_our_own_request_names_its_state() {
    let (g, ..) = ready_to_drain(Tip::TheLostRequest).await;
    let pool = g.app.db();
    restart(&g).await;
    let deferred = audit_rows(pool, DEFERRED).await;
    assert_eq!(deferred.len(), 1, "{deferred:?}");
    assert_eq!(deferred[0].1["request_state"], "OUTSTANDING");
}

/// A register the tip guard BLOCKED on a MISMATCH while a lost request is outstanding (blocked by
/// the real guard: the tax service's latest check was one we could not explain). The drain does not
/// run for it.
async fn blocked_with_a_tail() -> (Gateway, Ambiguity, Vec<Doc>) {
    let (g, _) = recorded_gateway(Seam::Closed).await;
    let pool = g.app.db();
    let ambiguity = tail_of_four(&g).await;
    show_a_foreign_check(&g).await;
    restart(&g).await;
    assert_eq!(node_mode(pool).await, "BLOCKED");
    let stale = audit_rows(pool, STALE).await;
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert_eq!(stale[0].1["divergence"], "MISMATCH");
    assert_eq!(stale[0].1["dps_last_chk_id"], "NOT-OURS");
    let sends = g.tax.sends();
    supervisor_drain(&g).await;
    assert_eq!(g.tax.sends(), sends, "no drain while BLOCKED");
    let before = tail(pool).await;
    (g, ambiguity, before)
}

/// A register already BLOCKED in that state (an earlier version blocked it): the next start sees the
/// tax service's latest check to be our outstanding request and lifts the block, with no person —
/// to `GOING_ONLINE`, a session waiting to be drained, from where the drain re-chains and delivers.
#[tokio::test]
async fn a_restart_lifts_the_block_of_our_own_request_and_the_drain_delivers() {
    let (g, ambiguity, before) = blocked_with_a_tail().await;
    let pool = g.app.db();
    let request_id = g.tax.process_code_request();

    restart(&g).await;

    assert_eq!(node_mode(pool).await, "GOING_ONLINE", "lifted");
    let lifted = audit_rows(pool, "TIP_GUARD_BLOCK_LIFTED_AT_BOOT").await;
    assert_eq!(lifted.len(), 1, "{lifted:?}");
    assert_eq!(lifted[0].1["matched_by"], "OWN_OUTSTANDING_REQUEST");
    assert_eq!(lifted[0].1["dps_last_chk_id"], request_id);
    assert_eq!(lifted[0].1["mode_after"], "GOING_ONLINE");
    assert_eq!(audit_rows(pool, DEFERRED).await.len(), 1, "the guard after");
    assert_eq!(audit_rows(pool, STALE).await.len(), 1, "no new block");
    assert_clean(pool).await;

    supervisor_drain(&g).await;
    assert_healed(&g, &before, &hex_of(&ambiguity.request_sha256)).await;
}

/// The operator's `recheck-tip` (the page's button is the same call) names the reason and changes
/// what the start's recheck changes — the block — and nothing more.
#[tokio::test]
async fn the_operators_recheck_lifts_the_block_of_our_own_request_by_name() {
    let (g, ambiguity, before) = blocked_with_a_tail().await;
    let pool = g.app.db();
    let request_id = g.tax.process_code_request();

    let outcome = prro::admin::recheck_tip(pool, FN, &*g.tax, &fn_sign())
        .await
        .expect("rechecked");

    let expected = server_number(pool, "online").await.unwrap();
    assert_eq!(
        outcome,
        prro::admin::RecheckTipOutcome::Lifted {
            fiscal_number: FN.to_string(),
            expected_server_fiscal_no: expected,
            dps_last_chk_id: request_id,
            matched_by: "OWN_OUTSTANDING_REQUEST",
            mode_after: "GOING_ONLINE",
        }
    );
    assert_eq!(node_mode(pool).await, "GOING_ONLINE");
    assert_eq!(audit_rows(pool, "ADMIN_TIP_BLOCK_LIFTED").await.len(), 1);
    assert_eq!(tail(pool).await, before);
    assert!(outstanding_ambiguity(pool, FN).await.unwrap().is_some());
    assert_eq!(witnesses(pool).await, []);

    supervisor_drain(&g).await;
    assert_healed(&g, &before, &hex_of(&ambiguity.request_sha256)).await;
}

/// An outstanding request explains only ITSELF: with a third check as the tax service's latest the
/// start blocks as it always did, and the next start keeps the block.
#[tokio::test]
async fn an_outstanding_request_does_not_excuse_a_foreign_tip() {
    let (g, _, before) = blocked_with_a_tail().await;
    let pool = g.app.db();
    restart(&g).await;
    assert_eq!(node_mode(pool).await, "BLOCKED");
    assert_eq!(
        audit_rows(pool, "TIP_GUARD_BLOCK_KEPT_AT_BOOT").await.len(),
        1
    );
    assert_eq!(audit_rows(pool, DEFERRED).await, []);
    assert_eq!(tail(pool).await, before);
    assert!(outstanding_ambiguity(pool, FN).await.unwrap().is_some());
    assert_clean(pool).await;
}

/// With no lost request outstanding the drain asks nothing it did not ask before.
#[tokio::test]
async fn without_a_lost_request_nothing_more_is_asked() {
    let mut asked = Vec::new();
    for looks in [false, true] {
        let (g, _) = recorded_gateway(Seam::Closed).await;
        g.tax.check_the_chain();
        issue_online(&g, CASHIER_A, "SHIFT_OPEN", "open", NO_GOODS).await;
        go_offline(&g, 20).await;
        issue(&g, CASHIER_A, "SELL", "off-a", CASH_SALE).await;
        link_back(&g).await;
        let before = g.tax.last_chks();
        match looks {
            true => supervisor_drain(&g).await,
            false => drain_as_before(&g).await,
        }
        assert_eq!(node_mode(g.app.db()).await, "ONLINE");
        assert_clean(g.app.db()).await;
        asked.push(g.tax.last_chks() - before);
    }
    assert_eq!(asked[0], asked[1]);
}

/// The register on its way back, its lost request the tax service's tip, and a tail of two shifts:
/// cashier B's, closed offline, whose key is no longer there — and A's, opened after it, selling.
async fn without_the_key_of_a_closed_shift() -> (Gateway, Arc<Keys>, Ambiguity) {
    let (mut g, keys) = recorded_gateway(Seam::Open).await;
    let ambiguity = tail_of_four(&g).await;
    issue(&g, CASHIER_B, "Z_REPORT", "off-z", NO_GOODS).await;
    issue(&g, CASHIER_A, "SHIFT_OPEN", "off-open", NO_GOODS).await;
    issue(&g, CASHIER_A, "SELL", "off-second", CASH_SALE).await;
    link_back(&g).await;
    g.tax.process_code_request();
    *keys.missing.lock().unwrap() = Some(CASHIER_B.to_string());
    load_keys(&mut g, &keys, Seam::Open).await;
    (g, keys, ambiguity)
}

/// The tail must be re-chained and a cashier's key is not there: nothing is sent (the bytes would
/// leave and could never be re-chained), one Warning row per failed drain, and the register goes on
/// selling offline. The cashier whose key is gone (B) has closed the shift offline; the sales go on
/// in A's shift, opened after it. The key back, the next due drain re-chains and delivers the whole
/// tail — the documents of both shifts, the sale made meanwhile too.
#[tokio::test]
async fn a_refused_rechain_sends_nothing_and_heals_when_the_key_is_back() {
    let (mut g, keys, ambiguity) = without_the_key_of_a_closed_shift().await;
    let pool = g.app.db().clone();
    let before = tail(&pool).await;
    let sends = g.tax.sends();

    supervisor_drain(&g).await;
    issue(&g, CASHIER_A, "SELL", "off-wait", CASH_SALE).await;
    let printed = before.last().unwrap().own.clone();
    let before = tail(&pool).await;
    assert_eq!(before.len(), 8, "the sale joined the tail");
    assert_eq!(before[7].previous, printed);
    supervisor_drain(&g).await;
    assert_sells_offline(&g, SKIPPED, &before, 1).await;
    let rows = audit_rows(&pool, SKIPPED).await;
    assert_eq!(rows[0].1["code"], "SIGNER_UNAVAILABLE");
    assert_eq!(rows[0].1["cause"], "codes_request_confirmed_late");

    *keys.missing.lock().unwrap() = None;
    load_keys(&mut g, &keys, Seam::Open).await;
    assert_eq!(g.tax.sends(), sends, "nothing sent all along");
    probe_after(&g, 1).await;
    assert_healed(&g, &before, &hex_of(&ambiguity.request_sha256)).await;
}
