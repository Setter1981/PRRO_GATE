//! The one reading of the tax service's answer (`services::reconciliation::tax_answer`) over a real
//! ledger: every situation that reaches each `Reading`, each tie its header names, and its agreement
//! with the two shared verdicts the gateway has today (`boot_phase::tip_consistency`,
//! `held_resolution::decide`).
//!
//! The main ledger ([`Ledger::with_history`]), oldest first:
//!
//! ```text
//! 1  N1  ACK                      chained on nothing
//! 2  N2  manual, undecided        chained on 1
//! 3  N3  ACK                      chained on 2
//! 4  N4  manual, ruled out        chained on 3
//!    R   a granted code request   built on 3
//! 5  N5  ACK                      chained on R
//! 6  N6  SENT                     chained on 5
//! 7  N7  SENT                     chained on 6 — our tip
//! ```

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use common::scripted_dps::{DpsCall, ScriptedDps};
use prro::db::models::enums::{DocType, FiscalMode, Severity};
use prro::db::repositories::audit_log;
use prro::db::repositories::chain_seed_transitions::{
    SOURCE_ADOPTED, SOURCE_MAC_RESEED, SOURCE_T112, SOURCE_T112_CONFIRMED_LATE,
};
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::services::offline_sync::offline_code_replenish::{
    EVENT_CODES_REQUEST_AMBIGUOUS, EVENT_CODES_REQUEST_CLEARED,
};
use prro::services::reconciliation::boot_phase::{tip_consistency, TipConsistency, TipMatchedBy};
use prro::services::reconciliation::held_resolution::{decide, Decision, KeepReason};
use prro::services::reconciliation::last_chk_probe::ProbeOutcome;
use prro::services::reconciliation::tax_answer::{
    ask, disagreement, gather, read_for, Asked, ByContent, Content, DisagreementKind, Raw, Reading,
    RequestState, Subject, Why,
};
use prro::services::write_path::error_routing::route_dps_error;
use prro::transports::dps::dto::{CheckAck, CheckSignBlob};
use prro::transports::dps::error::{AuthorizationKind, DpsError};
use prro_domain::delivery::{DecodedResponseDigest, GrpcStatusDigest};

const FN: &str = "4000000001";
const OTHER_FN: &str = "4000000002";

// ─── The check ───

/// The DER an attached CMS has around its content, and nothing else: all that opening one reads.
fn attached(content: &[u8]) -> Vec<u8> {
    fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        assert!(body.len() < 0x80, "short form only");
        let mut out = vec![tag, body.len() as u8];
        out.extend_from_slice(body);
        out
    }
    let oid = tlv(0x06, &[0x2A]);
    let encap = tlv(
        0x30,
        &[oid.clone(), tlv(0xA0, &tlv(0x04, content))].concat(),
    );
    let signed = tlv(0x30, &[tlv(0x02, &[1]), tlv(0x31, &[]), encap].concat());
    tlv(0x30, &[oid, tlv(0xA0, &signed)].concat())
}

/// The content hash of what is called `name` here.
fn h(name: &str) -> [u8; 32] {
    Sha256::digest(name.as_bytes()).into()
}

fn hex(name: &str) -> String {
    h(name).iter().map(|b| format!("{b:02x}")).collect()
}

fn ack(id: &str, data_sign: Vec<u8>) -> CheckAck {
    CheckAck {
        id: id.into(),
        id_sign: vec![],
        data_sign,
    }
}

fn raw(result: Result<CheckAck, DpsError>) -> Raw {
    Raw::of_reply(&result)
}

/// The latest check: `id`, and the content called `name`.
fn check(id: &str, name: &str) -> Raw {
    raw(Ok(ack(id, attached(name.as_bytes()))))
}

/// A latest check whose signed data cannot be opened.
fn unopenable(id: &str) -> Raw {
    raw(Ok(ack(id, vec![0xFF; 80])))
}

// ─── The ledger ───

struct Ledger {
    pool: SqlitePool,
    _dir: tempfile::TempDir,
}

/// A document called `name` (its content), chained on what is called `prev`.
struct Doc<'a> {
    lnd: i64,
    state: &'a str,
    number: Option<&'a str>,
    name: &'a str,
    prev: Option<&'a str>,
    ruled_out: bool,
    offline: bool,
}

impl<'a> Doc<'a> {
    fn new(lnd: i64, state: &'a str, name: &'a str, prev: Option<&'a str>) -> Self {
        Self {
            lnd,
            state,
            number: None,
            name,
            prev,
            ruled_out: false,
            offline: false,
        }
    }
    fn number(mut self, number: &'a str) -> Self {
        self.number = Some(number);
        self
    }
    fn ruled_out(mut self) -> Self {
        self.ruled_out = true;
        self
    }
    fn offline(mut self) -> Self {
        self.offline = true;
        self
    }
}

const MANUAL: &str = "REQUIRES_MANUAL_RECONCILIATION";

impl Ledger {
    async fn empty() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let pool = prro::db::open_pool(&dir.path().join("reading.db"))
            .await
            .unwrap();
        for fiscal_number in [FN, OTHER_FN] {
            fn_repo::insert(
                &pool,
                &NewFnConfig {
                    fiscal_number: fiscal_number.into(),
                    tax_number: "12345678".into(),
                    vat_payer_inn: None,
                    fiscal_mode: FiscalMode::Test,
                    org_name: None,
                    point_name: None,
                    org_address: None,
                    tsp_enabled: false,
                    offline_enabled: true,
                    national_check_enabled: false,
                    min_offline_codes: 0,
                    max_offline_codes: 0,
                },
            )
            .await
            .unwrap();
        }
        Self { pool, _dir: dir }
    }

    async fn with_history() -> Self {
        let l = Self::empty().await;
        l.doc(Doc::new(1, "ACK", "d1", None).number("N1")).await;
        l.doc(Doc::new(2, MANUAL, "d2", Some("d1")).number("N2"))
            .await;
        l.doc(Doc::new(3, "ACK", "d3", Some("d2")).number("N3"))
            .await;
        l.doc(
            Doc::new(4, MANUAL, "d4", Some("d3"))
                .number("N4")
                .ruled_out(),
        )
        .await;
        l.witness(5, "R", SOURCE_T112).await;
        l.doc(Doc::new(5, "ACK", "d5", Some("R")).number("N5"))
            .await;
        l.doc(Doc::new(6, "SENT", "d6", Some("d5")).number("N6"))
            .await;
        l.doc(Doc::new(7, "SENT", "d7", Some("d6")).number("N7"))
            .await;
        l
    }

    async fn doc(&self, d: Doc<'_>) {
        self.doc_of(FN, d).await;
    }

    async fn doc_of(&self, fiscal_number: &str, d: Doc<'_>) {
        let mut id = [0u8; 16];
        id[0] = u8::try_from(d.lnd).unwrap();
        id[1] = fiscal_number.as_bytes()[9];
        sqlx::query(
            "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, lnd, doc_type, \
                state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
                server_fiscal_no, offline_fiscal_no, payload_json, payload_sha256_canonical, \
                unsigned_xml_sha256, previous_hash, chain_superseded_at) \
             VALUES (?1, ?1, ?2, ?3, 'SELL', ?4, 'b', 't', ?5, '2026-12-26T00:00:00Z', ?6, ?7, \
                '{}', ?8, ?9, ?10, ?11)",
        )
        .bind(&id[..])
        .bind(fiscal_number)
        .bind(d.lnd)
        .bind(d.state)
        .bind(if d.offline { "OFFLINE" } else { "ONLINE" })
        .bind(d.number)
        .bind(d.offline.then_some(d.lnd))
        .bind(&[0u8; 32][..])
        .bind(&h(d.name)[..])
        .bind(d.prev.map(|p| h(p).to_vec()))
        .bind(d.ruled_out.then_some("2026-12-26T00:00:00Z"))
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// The seed moved to what is called `name` with no document of ours.
    async fn witness(&self, lnd_at_write: i64, name: &str, source: &str) {
        sqlx::query(
            "INSERT INTO chain_seed_transitions (fiscal_number, lnd_at_write, new_seed, source) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(FN)
        .bind(lnd_at_write)
        .bind(&h(name)[..])
        .bind(source)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// The code request called `name`, built on `built_on`, whose answer was lost.
    async fn lost_request(&self, name: &str, built_on: &str, accepted_lnd: i64) {
        self.lost_request_at(name, Some(built_on), Some(accepted_lnd))
            .await;
    }

    async fn lost_request_at(&self, name: &str, built_on: Option<&str>, accepted_lnd: Option<i64>) {
        let payload = serde_json::json!({
            "request_sha256": hex(name),
            "built_on_seed": built_on.map(hex),
            "accepted_lnd": accepted_lnd,
        });
        self.row(EVENT_CODES_REQUEST_AMBIGUOUS, Severity::Critical, payload)
            .await;
    }

    /// The lost request called `name` was settled as "not processed".
    async fn not_processed(&self, name: &str) {
        let payload = serde_json::json!({ "request_sha256": hex(name) });
        self.row(EVENT_CODES_REQUEST_CLEARED, Severity::Info, payload)
            .await;
    }

    /// A row as the gateway writes it: its severity included.
    async fn row(&self, event: &str, severity: Severity, payload: serde_json::Value) {
        audit_log::append(
            &self.pool,
            "node_state",
            FN,
            event,
            severity,
            None,
            Some(&payload.to_string()),
        )
        .await
        .unwrap();
    }

    async fn read(&self, subject: &Subject, raw: &Raw) -> Reading {
        let mut conn = self.pool.acquire().await.unwrap();
        read_for(&mut conn, FN, subject, raw).await.unwrap()
    }

    /// `(what is shown, the check, the reading expected)`, all against one subject.
    async fn table(&self, subject: &Subject, rows: &[(&str, Raw, Reading)]) {
        for (what, raw, expected) in rows {
            assert_eq!(
                self.read(subject, raw).await,
                *expected,
                "{what}, asked about {subject:?}"
            );
        }
    }
}

/// The subject: the document called `name`.
fn document(lnd: i64, number: Option<&str>, name: &str, prev: Option<&str>) -> Subject {
    Subject::Document {
        lnd,
        server_fiscal_no: number.map(str::to_string),
        unsigned_xml_sha256: h(name),
        previous_hash: prev.map(h),
    }
}

fn request(name: &str, built_on: Option<&str>) -> Subject {
    Subject::Request {
        sha256: h(name),
        built_on: built_on.map(h),
    }
}

fn behind(lnd: i64) -> Reading {
    Reading::OwnBehind { lnd }
}

fn later(lnd: i64, is_our_tip: bool) -> Reading {
    Reading::OwnLater { lnd, is_our_tip }
}

fn own_request(state: RequestState) -> Reading {
    Reading::OwnRequest { state }
}

fn empty(nothing_before: bool) -> Reading {
    Reading::Empty { nothing_before }
}

const SUPERSEDED: Reading = Reading::OwnRequest {
    state: RequestState::Superseded,
};
const CANNOT_TELL: Reading = Reading::SaysNothing(Why::Unopenable);

// ─── The readings ───

#[tokio::test]
async fn a_numbered_document_against_every_check() {
    let l = Ledger::with_history().await;
    l.table(
        &document(6, Some("N6"), "d6", Some("d5")),
        &[
            ("itself", check("N6", "d6"), Reading::This),
            ("itself, no id", check("", "d6"), Reading::This),
            ("itself, unopenable", unopenable("N6"), Reading::This),
            ("the one before", check("N5", "d5"), Reading::Predecessor),
            (
                "the one before, unopenable",
                unopenable("N5"),
                Reading::Predecessor,
            ),
            ("an older one", check("N3", "d3"), behind(3)),
            ("an older one, unopenable", unopenable("N1"), behind(1)),
            (
                "an undecided one",
                check("N2", "d2"),
                Reading::OwnUndecided { lnd: 2 },
            ),
            (
                "a ruled-out one",
                check("N4", "d4"),
                Reading::OwnRuledOut { lnd: 4 },
            ),
            (
                "a ruled-out one, unopenable",
                unopenable("N4"),
                Reading::OwnRuledOut { lnd: 4 },
            ),
            ("the newer one, our tip", check("N7", "d7"), later(7, true)),
            (
                "the newer one, unopenable",
                unopenable("N7"),
                later(7, false),
            ),
            ("an older code request", check("X9", "R"), SUPERSEDED),
            ("a foreign check", check("X9", "x"), Reading::Foreign),
            ("a foreign check, no id", check("", "x"), Reading::Foreign),
            ("an unknown id, unopenable", unopenable("X9"), CANNOT_TELL),
            ("no id, unopenable", unopenable(""), CANNOT_TELL),
        ],
    )
    .await;
}

/// A later document that is not where delivery of our chain stands.
#[tokio::test]
async fn a_later_document_that_is_not_our_tip() {
    let l = Ledger::with_history().await;
    l.table(
        &document(5, Some("N5"), "d5", Some("R")),
        &[
            ("the next one", check("N6", "d6"), later(6, false)),
            ("the newest one", check("N7", "d7"), later(7, true)),
        ],
    )
    .await;
}

/// The map's e-T112: what stands before a numbered document is a code request.
#[tokio::test]
async fn a_code_request_is_the_predecessor_of_a_numbered_document() {
    let l = Ledger::with_history().await;
    l.table(
        &document(5, Some("N5"), "d5", Some("R")),
        &[
            ("the request", check("X9", "R"), Reading::Predecessor),
            ("the request, no id", check("", "R"), Reading::Predecessor),
            ("the document before it", check("N3", "d3"), behind(3)),
        ],
    )
    .await;
}

/// A document the tax service has not numbered: itself by content, others as they are.
#[tokio::test]
async fn an_unnumbered_document_is_recognised_by_content() {
    let l = Ledger::with_history().await;
    l.doc(Doc::new(8, "SENDING", "d8", Some("d7"))).await;
    l.table(
        &document(8, None, "d8", Some("d7")),
        &[
            ("itself, a new id", check("X9", "d8"), Reading::This),
            ("the one before", check("N7", "d7"), Reading::Predecessor),
            ("an older one", check("N6", "d6"), behind(6)),
            (
                "a ruled-out one",
                check("N4", "d4"),
                Reading::OwnRuledOut { lnd: 4 },
            ),
            ("a foreign check", check("X9", "x"), Reading::Foreign),
            ("an unknown id, unopenable", unopenable("X9"), CANNOT_TELL),
        ],
    )
    .await;
    // Seen from the document before it: ours, above, and not where delivery stands.
    assert_eq!(
        l.read(
            &document(7, Some("N7"), "d7", Some("d6")),
            &check("X9", "d8")
        )
        .await,
        later(8, false)
    );
}

/// The register's first document: "no document of this register" is an answer of its own, and
/// nothing is its predecessor.
#[tokio::test]
async fn the_first_document_has_no_predecessor() {
    let l = Ledger::empty().await;
    l.doc(Doc::new(1, "SENDING", "d1", None)).await;
    l.table(
        &document(1, None, "d1", None),
        &[
            ("nothing", raw(Err(DpsError::NotFound)), empty(true)),
            ("nothing", raw(Ok(ack("", vec![]))), empty(true)),
            ("itself", check("N1", "d1"), Reading::This),
            ("a foreign check", check("X9", "x"), Reading::Foreign),
        ],
    )
    .await;
}

#[tokio::test]
async fn the_tip_against_every_check() {
    let l = Ledger::with_history().await;
    l.table(
        &Subject::Tip,
        &[
            ("the newest", check("N7", "d7"), Reading::This),
            ("the newest, unopenable", unopenable("N7"), Reading::This),
            ("the newest, no id", check("", "d7"), Reading::This),
            ("an older one", check("N6", "d6"), behind(6)),
            ("an older one, unopenable", unopenable("N6"), behind(6)),
            (
                "an undecided one",
                check("N2", "d2"),
                Reading::OwnUndecided { lnd: 2 },
            ),
            (
                "a ruled-out one",
                check("N4", "d4"),
                Reading::OwnRuledOut { lnd: 4 },
            ),
            ("an older code request", check("X9", "R"), SUPERSEDED),
            ("a foreign check", check("X9", "x"), Reading::Foreign),
            ("an unknown id, unopenable", unopenable("X9"), CANNOT_TELL),
        ],
    )
    .await;
}

/// A document the tax service holds and we count undelivered: a restored ledger. Not our tip, and
/// not behind.
#[tokio::test]
async fn the_tip_against_an_undelivered_offline_document() {
    let l = Ledger::with_history().await;
    for (lnd, name, prev) in [(8, "o8", "d7"), (9, "o9", "o8")] {
        l.doc(Doc::new(lnd, "OFFLINE_LOCAL_ACK", name, Some(prev)).offline())
            .await;
    }
    l.table(
        &Subject::Tip,
        &[
            ("where delivery stands", check("N7", "d7"), Reading::This),
            ("the first of the tail", check("X9", "o8"), later(8, false)),
            ("the last of the tail", check("X9", "o9"), later(9, false)),
        ],
    )
    .await;
}

/// The same document BELOW a later seed witness, and below a later taken one: still not behind the
/// tip — we do not know that the tax service took it. About a document or a code request above it,
/// it is an older document of ours, as any other. A taken one is behind them all.
#[tokio::test]
async fn an_undelivered_document_below_what_moved_the_chain_since() {
    for (state, number, about_the_tip) in [
        ("OFFLINE_LOCAL_ACK", None, later(8, false)),
        ("SENDING", None, later(8, false)),
        ("ERROR_RETRYABLE", None, later(8, false)),
        ("SENT", Some("N8"), behind(8)),
        ("ACK", Some("N8"), behind(8)),
    ] {
        let l = Ledger::with_history().await;
        let mut below = Doc::new(8, state, "o8", Some("d7")).offline();
        below.number = number;
        l.doc(below).await;
        l.doc(Doc::new(9, "OFFLINE_LOCAL_ACK", "o9", Some("o8")).offline())
            .await;
        l.witness(10, "W", SOURCE_T112_CONFIRMED_LATE).await;
        let shown = check("N8", "o8");
        // Behind only where it is not the newest submitted one itself.
        let tip = match number {
            Some(_) => Reading::This,
            None => about_the_tip,
        };
        assert_eq!(l.read(&Subject::Tip, &shown).await, tip, "{state}");
        l.doc(Doc::new(10, "SENT", "d10", Some("W")).number("N10"))
            .await;
        for (subject, expected) in [
            (Subject::Tip, about_the_tip),
            (document(10, Some("N10"), "d10", Some("W")), behind(8)),
            (request("Q", Some("W")), behind(8)),
            (document(7, Some("N7"), "d7", Some("d6")), later(8, false)),
        ] {
            assert_eq!(
                l.read(&subject, &shown).await,
                expected,
                "{state}, {subject:?}"
            );
        }
    }
}

/// The register that issued nothing: whatever comes back is above it.
#[tokio::test]
async fn the_tip_of_an_empty_ledger() {
    let l = Ledger::empty().await;
    l.table(
        &Subject::Tip,
        &[
            ("nothing", raw(Ok(ack("", vec![]))), empty(true)),
            ("a foreign check", check("X9", "x"), Reading::Foreign),
            ("an unknown id, unopenable", unopenable("X9"), CANNOT_TELL),
        ],
    )
    .await;
}

/// A code request whose answer was lost, asked about and seen from the other subjects.
#[tokio::test]
async fn a_lost_code_request() {
    let l = Ledger::with_history().await;
    l.lost_request("Q", "d7", 7).await;
    l.table(
        &request("Q", Some("d7")),
        &[
            ("itself", check("X9", "Q"), Reading::This),
            (
                "what it was built on",
                check("N7", "d7"),
                Reading::Predecessor,
            ),
            ("an older document", check("N6", "d6"), behind(6)),
            ("an older request", check("X9", "R"), SUPERSEDED),
            (
                "a ruled-out document",
                check("N4", "d4"),
                Reading::OwnRuledOut { lnd: 4 },
            ),
            ("a foreign check", check("X9", "x"), Reading::Foreign),
            ("an unknown id, unopenable", unopenable("X9"), CANNOT_TELL),
        ],
    )
    .await;
    let outstanding = own_request(RequestState::Outstanding);
    for subject in [
        Subject::Tip,
        document(6, Some("N6"), "d6", Some("d5")),
        document(7, Some("N7"), "d7", Some("d6")),
    ] {
        assert_eq!(
            l.read(&subject, &check("X9", "Q")).await,
            outstanding,
            "{subject:?}"
        );
    }
}

/// A request the seed moved to is what its witness says, until the tax service has taken a document
/// of ours above it: then an answer that shows it is behind. A document above it that is not taken
/// yet changes nothing.
#[tokio::test]
async fn a_code_request_confirmed_late() {
    for (source, state) in [
        (SOURCE_T112, RequestState::Granted),
        (SOURCE_T112_CONFIRMED_LATE, RequestState::ConfirmedLate),
    ] {
        let l = Ledger::with_history().await;
        let below = document(6, Some("N6"), "d6", Some("d5"));
        let shown = check("X9", "Q");
        l.witness(8, "Q", source).await;
        assert_eq!(l.read(&below, &shown).await, own_request(state));
        l.doc(Doc::new(8, "OFFLINE_LOCAL_ACK", "o8", Some("Q")).offline())
            .await;
        assert_eq!(l.read(&below, &shown).await, own_request(state));
        l.doc(Doc::new(9, "SENT", "d9", Some("o8")).number("N9"))
            .await;
        for subject in [below, Subject::Tip, request("Q2", Some("d9"))] {
            assert_eq!(l.read(&subject, &shown).await, SUPERSEDED, "{subject:?}");
        }
    }
}

/// A lost code request with a later taken document above it is no longer outstanding; it is still
/// ours, and the answer that shows it is behind. So is one lost before the newest lost one.
#[tokio::test]
async fn a_lost_code_request_under_a_later_taken_document_is_superseded() {
    let l = Ledger::with_history().await;
    l.lost_request("Q", "d7", 7).await;
    let below = document(6, Some("N6"), "d6", Some("d5"));
    let shown = check("X9", "Q");
    assert_eq!(
        l.read(&below, &shown).await,
        own_request(RequestState::Outstanding)
    );
    l.doc(Doc::new(8, "SENT", "d8", Some("d7")).number("N8"))
        .await;
    for subject in [&below, &Subject::Tip] {
        assert_eq!(l.read(subject, &shown).await, SUPERSEDED, "{subject:?}");
    }
    l.lost_request("Q2", "d8", 8).await;
    assert_eq!(l.read(&below, &shown).await, SUPERSEDED);
    // Asked about itself, it is the subject.
    assert_eq!(
        l.read(&request("Q", Some("d7")), &shown).await,
        Reading::This
    );
}

/// A code request the ledger does not record is nothing of ours.
#[tokio::test]
async fn a_request_nobody_recorded_is_foreign() {
    let l = Ledger::with_history().await;
    l.lost_request("Q", "d7", 7).await;
    assert_eq!(
        l.read(&Subject::Tip, &check("X9", "Q2")).await,
        Reading::Foreign
    );
}

/// Where a request stands among the documents is what it was built on.
#[tokio::test]
async fn documents_above_and_below_a_code_request() {
    let l = Ledger::with_history().await;
    // Built on another request, itself between 4 and 5.
    l.table(
        &request("Q", Some("R")),
        &[
            (
                "what it was built on",
                check("X9", "R"),
                Reading::Predecessor,
            ),
            ("the document below", check("N3", "d3"), behind(3)),
            ("the document above", check("N5", "d5"), later(5, false)),
            ("our tip", check("N7", "d7"), later(7, true)),
        ],
    )
    .await;
    // Built at genesis: everything stands above.
    l.table(
        &request("Q", None),
        &[("the first document", check("N1", "d1"), later(1, false))],
    )
    .await;
    // Built on something the ledger does not hold: nothing is claimed to stand above.
    l.table(
        &request("Q", Some("nowhere")),
        &[("our tip", check("N7", "d7"), behind(7))],
    )
    .await;
}

/// The tax service's numbers and our contents are the REGISTER's.
#[tokio::test]
async fn another_registers_document_is_foreign() {
    let l = Ledger::with_history().await;
    l.doc_of(OTHER_FN, Doc::new(1, "ACK", "z1", None).number("Z1"))
        .await;
    for subject in [
        Subject::Tip,
        document(6, Some("N6"), "d6", Some("d5")),
        request("Q", Some("d7")),
    ] {
        for raw in [check("Z1", "z1"), check("X9", "z1")] {
            assert_eq!(l.read(&subject, &raw).await, Reading::Foreign);
        }
    }
}

/// The two shapes of "empty", through both wrappers, for every subject.
#[tokio::test]
async fn both_shapes_of_empty_read_the_same() {
    let l = Ledger::with_history().await;
    let shapes = [
        raw(Err(DpsError::NotFound)),
        raw(Ok(ack("", vec![]))),
        Raw::from_probe(&ProbeOutcome::NotFound),
        Raw::from_probe(&ProbeOutcome::Mismatch {
            actual_id: String::new(),
            data_sign: vec![],
        }),
        Raw::from_probe(&ProbeOutcome::Match {
            ack: ack("", vec![]),
        }),
    ];
    for (subject, nothing_before) in [
        (Subject::Tip, false),
        (document(1, Some("N1"), "d1", None), true),
        (document(6, Some("N6"), "d6", Some("d5")), false),
        (request("Q", Some("d7")), false),
    ] {
        for shape in &shapes {
            assert_eq!(
                l.read(&subject, shape).await,
                empty(nothing_before),
                "{subject:?}"
            );
        }
    }
}

/// "Nothing before" is what the ledger proves, and a contradiction in it is "not known".
#[tokio::test]
async fn empty_against_what_the_ledger_holds_before_the_subject() {
    let nothing = raw(Ok(ack("", vec![])));

    // A register that issued nothing: whatever is asked about is its first.
    let l = Ledger::empty().await;
    for subject in [Subject::Tip, request("Q", None)] {
        assert_eq!(l.read(&subject, &nothing).await, empty(true), "{subject:?}");
    }

    // An earlier document that was never issued stands before nobody.
    let l = Ledger::empty().await;
    l.doc(Doc::new(1, "REJECTED", "d1", None)).await;
    l.doc(Doc::new(2, "SENDING", "d2", None)).await;
    let second = document(2, None, "d2", None);
    assert_eq!(l.read(&second, &nothing).await, empty(true));

    // An earlier issued one contradicts "chained on nothing".
    let l = Ledger::empty().await;
    l.doc(Doc::new(1, "ACK", "d1", None).number("N1")).await;
    l.doc(Doc::new(2, "SENDING", "d2", None)).await;
    assert_eq!(l.read(&second, &nothing).await, empty(false));
    assert_eq!(l.read(&request("Q", None), &nothing).await, empty(false));

    // A tail kept behind the register's first document, ruled out: nothing was taken before it.
    let l = Ledger::empty().await;
    l.doc(Doc::new(1, MANUAL, "o1", None).offline().ruled_out())
        .await;
    l.doc(Doc::new(2, "OFFLINE_LOCAL_ACK", "o2", Some("o1")).offline())
        .await;
    let tail = document(2, None, "o2", Some("o1"));
    assert_eq!(l.read(&tail, &nothing).await, empty(true));
    // The same, but the ruled-out one is not the first.
    let l = Ledger::empty().await;
    l.doc(Doc::new(1, "ACK", "d1", None).number("N1")).await;
    l.doc(Doc::new(2, MANUAL, "o2", None).offline().ruled_out())
        .await;
    l.doc(Doc::new(3, "OFFLINE_LOCAL_ACK", "o3", Some("o2")).offline())
        .await;
    let tail = document(3, None, "o3", Some("o2"));
    assert_eq!(l.read(&tail, &nothing).await, empty(false));

    // A request lost at genesis, and offline documents issued after it.
    let l = Ledger::empty().await;
    l.lost_request_at("Q", None, None).await;
    l.doc(Doc::new(1, "OFFLINE_LOCAL_ACK", "o1", None).offline())
        .await;
    for (subject, expected) in [
        (request("Q", None), true),
        (Subject::Tip, true),
        (document(1, None, "o1", None), true),
        // Not on record, so it may have been built after `o1`.
        (request("Q2", None), false),
    ] {
        assert_eq!(
            l.read(&subject, &nothing).await,
            empty(expected),
            "{subject:?}"
        );
    }

    // A request granted at genesis is the register's first element, and stands before the rest.
    let l = Ledger::empty().await;
    l.witness(1, "G", SOURCE_T112).await;
    assert_eq!(l.read(&Subject::Tip, &nothing).await, empty(false));
    l.doc(Doc::new(1, "ACK", "d1", Some("G")).number("N1"))
        .await;
    for (subject, expected) in [
        (request("G", None), true),
        (document(1, Some("N1"), "d1", Some("G")), false),
        (Subject::Tip, false),
    ] {
        assert_eq!(
            l.read(&subject, &nothing).await,
            empty(expected),
            "{subject:?}"
        );
    }
}

/// No check came back: the answer itself, whatever is asked about.
#[tokio::test]
async fn an_answer_without_a_check() {
    let l = Ledger::with_history().await;
    let rows = [
        (DpsError::Transport("down".into()), Reading::NoAnswer),
        (
            DpsError::Decode("garbage".into()),
            Reading::SaysNothing(Why::Undecodable),
        ),
        (
            DpsError::Server {
                code: -3,
                message: String::new(),
            },
            Reading::SaysNothing(Why::Code(-3)),
        ),
        (
            DpsError::Server {
                code: -2,
                message: String::new(),
            },
            Reading::Refused { code: Some(-2) },
        ),
    ];
    for (err, expected) in rows {
        let raw = raw(Err(err));
        for subject in [
            Subject::Tip,
            document(6, Some("N6"), "d6", Some("d5")),
            request("Q", Some("d7")),
        ] {
            assert_eq!(l.read(&subject, &raw).await, expected, "{subject:?}");
        }
    }
}

// ─── The ties the header names ───

#[tokio::test]
async fn tie_the_subject_itself_ruled_out_or_undecided_is_the_subject() {
    let l = Ledger::with_history().await;
    l.doc(Doc::new(8, "ABORTED", "d8", Some("d7"))).await;
    for (subject, shown) in [
        (document(4, Some("N4"), "d4", Some("d3")), check("N4", "d4")),
        (document(2, Some("N2"), "d2", Some("d1")), check("N2", "d2")),
        // Never owed, and named by the tax service.
        (document(8, None, "d8", Some("d7")), check("X9", "d8")),
    ] {
        assert_eq!(l.read(&subject, &shown).await, Reading::This);
    }
}

#[tokio::test]
async fn tie_the_subject_request_itself_granted_or_outstanding_is_the_subject() {
    let l = Ledger::with_history().await;
    l.lost_request("Q", "d7", 7).await;
    for (subject, shown) in [
        (request("R", Some("d3")), check("X9", "R")),
        (request("Q", Some("d7")), check("X9", "Q")),
    ] {
        assert_eq!(l.read(&subject, &shown).await, Reading::This);
    }
}

#[tokio::test]
async fn tie_the_predecessor_is_also_below() {
    let l = Ledger::with_history().await;
    assert_eq!(
        l.read(
            &document(6, Some("N6"), "d6", Some("d5")),
            &check("N5", "d5")
        )
        .await,
        Reading::Predecessor
    );
}

#[tokio::test]
async fn tie_an_undecided_predecessor_is_the_predecessor() {
    let l = Ledger::with_history().await;
    assert_eq!(
        l.read(
            &document(3, Some("N3"), "d3", Some("d2")),
            &check("N2", "d2")
        )
        .await,
        Reading::Predecessor
    );
}

/// "Not accepted — deliver the rest" leaves a tail chained on the ruled-out document: what stands
/// before the tail is what the tax service took before that document. Unless the tax service has
/// named the ruled-out document as its tip since: then it does hold it.
#[tokio::test]
async fn tie_a_ruled_out_predecessor_and_the_tax_services_word_against_the_ruling() {
    for source in [SOURCE_MAC_RESEED, SOURCE_ADOPTED] {
        let l = Ledger::empty().await;
        l.doc(Doc::new(1, "ACK", "d1", None).number("N1")).await;
        l.doc(Doc::new(2, MANUAL, "o2", Some("d1")).offline().ruled_out())
            .await;
        l.doc(Doc::new(3, "OFFLINE_LOCAL_ACK", "o3", Some("o2")).offline())
            .await;
        let tail = document(3, None, "o3", Some("o2"));
        l.table(
            &tail,
            &[
                (
                    "before the ruled-out",
                    check("N1", "d1"),
                    Reading::Predecessor,
                ),
                (
                    "the ruled-out",
                    check("X9", "o2"),
                    Reading::OwnRuledOut { lnd: 2 },
                ),
            ],
        )
        .await;

        l.witness(4, "o2", source).await;
        l.table(
            &tail,
            &[
                ("the ruled-out", check("X9", "o2"), Reading::Predecessor),
                ("before the ruled-out", check("N1", "d1"), behind(1)),
            ],
        )
        .await;
    }
}

#[tokio::test]
async fn tie_a_code_request_that_is_the_predecessor() {
    let l = Ledger::with_history().await;
    l.lost_request("Q", "d7", 7).await;
    l.witness(8, "R2", SOURCE_T112).await;
    for (state, subject, shown) in [
        (
            "granted",
            document(8, None, "d8", Some("R2")),
            check("X9", "R2"),
        ),
        (
            // Granted, and superseded: 5, 6 and 7 are taken.
            "superseded",
            document(5, Some("N5"), "d5", Some("R")),
            check("X9", "R"),
        ),
        ("outstanding", request("Q2", Some("Q")), check("X9", "Q")),
    ] {
        assert_eq!(
            l.read(&subject, &shown).await,
            Reading::Predecessor,
            "{state}"
        );
    }
}

/// A ruled-out and an undecided document above the subject (below it: the tables above).
#[tokio::test]
async fn tie_ruled_out_and_undecided_before_the_place() {
    let l = Ledger::with_history().await;
    l.table(
        &document(1, Some("N1"), "d1", None),
        &[
            (
                "undecided, above",
                check("N2", "d2"),
                Reading::OwnUndecided { lnd: 2 },
            ),
            (
                "ruled out, above",
                check("N4", "d4"),
                Reading::OwnRuledOut { lnd: 4 },
            ),
        ],
    )
    .await;
}

/// The id names one of ours and the content is another's: the content decides. The id decides where
/// the content is nothing of ours.
#[tokio::test]
async fn tie_the_id_of_one_and_the_content_of_another() {
    let l = Ledger::with_history().await;
    let subject = document(6, Some("N6"), "d6", Some("d5"));
    l.table(
        &subject,
        &[
            (
                "own id, the predecessor's",
                check("N6", "d5"),
                Reading::Predecessor,
            ),
            (
                "the predecessor's id, own",
                check("N5", "d6"),
                Reading::This,
            ),
            ("own id, an older one's", check("N6", "d3"), behind(3)),
            ("an older id, our tip's", check("N3", "d7"), later(7, true)),
            ("an older id, a request's", check("N3", "R"), SUPERSEDED),
        ],
    )
    .await;
    l.table(
        &subject,
        &[
            ("own id, unknown", check("N6", "x"), Reading::This),
            (
                "the predecessor's id, unknown",
                check("N5", "x"),
                Reading::Predecessor,
            ),
            ("an older id, unknown", check("N3", "x"), behind(3)),
            ("a later id, unknown", check("N7", "x"), later(7, false)),
            (
                "a ruled-out id, unknown",
                check("N4", "x"),
                Reading::OwnRuledOut { lnd: 4 },
            ),
        ],
    )
    .await;
    // An unknown id and the content of a NUMBERED document of ours: that document.
    l.table(
        &subject,
        &[
            ("own content", check("X9", "d6"), Reading::This),
            ("the predecessor's", check("X9", "d5"), Reading::Predecessor),
            ("an older one's", check("X9", "d3"), behind(3)),
            (
                "a ruled-out one's",
                check("X9", "d4"),
                Reading::OwnRuledOut { lnd: 4 },
            ),
        ],
    )
    .await;
}

/// The seed taken over from the tax service has no reading where the chain does not stand on it, so
/// it takes nothing from the id.
#[tokio::test]
async fn tie_the_id_of_one_and_the_content_of_a_seed_taken_over() {
    let l = Ledger::with_history().await;
    l.witness(8, "taken over", SOURCE_ADOPTED).await;
    l.doc(Doc::new(8, "SENT", "d8", Some("taken over")).number("N8"))
        .await;
    let shown = check("N3", "taken over");
    for (subject, expected) in [
        (document(6, Some("N6"), "d6", Some("d5")), behind(3)),
        (Subject::Tip, behind(3)),
        (
            document(8, Some("N8"), "d8", Some("taken over")),
            Reading::Predecessor,
        ),
    ] {
        assert_eq!(l.read(&subject, &shown).await, expected, "{subject:?}");
    }
}

/// What the reading leaves out: the id and the content named different things.
#[tokio::test]
async fn a_disagreement_of_the_id_and_the_content() {
    use DisagreementKind::*;
    let l = Ledger::with_history().await;
    l.doc(Doc::new(8, "SENDING", "d8", Some("d7"))).await;
    let mut conn = l.pool.acquire().await.unwrap();
    let of = |lnd| Some(ByContent::Document { lnd });
    for (id, name, expected) in [
        ("N3", "d7", Some((Some(3), of(7), IdOursContentOther))),
        ("N3", "d8", Some((Some(3), of(8), IdOursContentOther))),
        (
            "N3",
            "R",
            Some((Some(3), Some(ByContent::Request), IdOursContentOther)),
        ),
        ("N3", "x", Some((Some(3), None, IdOursContentUnknown))),
        ("X9", "d3", Some((None, of(3), IdUnknownContentOurs))),
        ("N3", "d3", None),
        ("X9", "d8", None),
        ("X9", "R", None),
        ("X9", "x", None),
        ("", "d3", None),
    ] {
        let raw = check(id, name);
        for subject in [Subject::Tip, document(6, Some("N6"), "d6", Some("d5"))] {
            let ours = gather(&mut conn, FN, &subject, &raw).await.unwrap();
            assert_eq!(
                disagreement(&raw, &ours).map(|d| (d.by_number, d.by_content, d.kind)),
                expected,
                "{id} over {name}, {subject:?}"
            );
        }
    }
}

/// The tip after a granted code request: both the request and the newest number are the tip, and the
/// content of the delivered tip is the tip under any id.
#[tokio::test]
async fn tie_the_tip_under_a_granted_code_request() {
    let l = Ledger::with_history().await;
    l.witness(8, "R2", SOURCE_T112).await;
    l.table(
        &Subject::Tip,
        &[
            ("the request", check("X9", "R2"), Reading::This),
            ("the newest number", check("N7", "d7"), Reading::This),
            (
                "an older number, the request",
                check("N6", "R2"),
                Reading::This,
            ),
            ("an older number", check("N6", "d6"), behind(6)),
            ("the newest number, an older", check("N7", "d6"), behind(6)),
            (
                "an unknown id, the newest",
                check("X9", "d7"),
                Reading::This,
            ),
            (
                "the newest number, unknown",
                check("N7", "x"),
                Reading::This,
            ),
            // Unopenable, so not the request by content, and not a number of ours.
            ("an unknown id, unopenable", unopenable("X9"), CANNOT_TELL),
        ],
    )
    .await;
}

// ─── What no variant names (stated, not hidden) ───

/// Two things of ours have no variant and are foreign, as today: a seed taken over from the tax
/// service that is not the predecessor, and a lost code request settled as "not processed" with
/// nothing taken above it.
#[tokio::test]
async fn what_has_no_variant_is_foreign() {
    let below = document(6, Some("N6"), "d6", Some("d5"));
    for source in [SOURCE_ADOPTED, SOURCE_MAC_RESEED] {
        let l = Ledger::with_history().await;
        l.witness(9, "taken over", source).await;
        l.doc(Doc::new(9, "SENT", "d9", Some("taken over")).number("N9"))
            .await;
        let shown = check("X9", "taken over");
        assert_eq!(l.read(&below, &shown).await, Reading::Foreign);
        // As the predecessor, the seed taken over is what it is.
        let on_it = document(9, Some("N9"), "d9", Some("taken over"));
        assert_eq!(l.read(&on_it, &shown).await, Reading::Predecessor);
    }

    let l = Ledger::with_history().await;
    l.lost_request("Q", "d7", 7).await;
    l.not_processed("Q").await;
    assert_eq!(l.read(&below, &check("X9", "Q")).await, Reading::Foreign);
}

/// A document of ours the ledger says was never owed to the tax service, and the tax service shows
/// it: said, under whatever id, below and above the subject. Never an ordinary foreign check.
#[tokio::test]
async fn a_never_owed_document_the_tax_service_shows() {
    for state in ["ABORTED", "CANCELLED", "REJECTED"] {
        let l = Ledger::with_history().await;
        l.doc(Doc::new(8, state, "d8", Some("d7"))).await;
        l.doc(Doc::new(9, "SENT", "d9", Some("d7")).number("N9"))
            .await;
        for subject in [
            document(6, Some("N6"), "d6", Some("d5")),
            document(9, Some("N9"), "d9", Some("d7")),
            request("Q", Some("d7")),
            Subject::Tip,
        ] {
            for id in ["X9", "", "N3"] {
                assert_eq!(
                    l.read(&subject, &check(id, "d8")).await,
                    Reading::OwnNeverOwed { lnd: 8 },
                    "{state}, id {id:?}, {subject:?}"
                );
            }
        }
    }
}

// ─── The question ───

/// `ask` keeps what each shape of the answer has: the code of a refusal, the content of every check.
#[tokio::test]
async fn ask_keeps_the_code_and_the_content() {
    let server = |code| DpsError::Server {
        code,
        message: "text".into(),
    };
    let shown = |id: &str, content| Raw::Check {
        id: id.into(),
        content,
    };
    let opened = |name| Content::Opened {
        unsigned_xml_sha256: h(name),
    };
    let rows = [
        (Err(DpsError::Transport("down".into())), Raw::NoAnswer),
        // Our own side: nothing was asked.
        (Err(DpsError::Internal("bug".into())), Raw::NoAnswer),
        (Err(DpsError::QueryNotSupported("query")), Raw::NoAnswer),
        (
            Err(DpsError::RemoteStatus {
                code: "PermissionDenied".into(),
                message: "the server in front".into(),
                digest: GrpcStatusDigest::from_transport_digest([0xAB; 32]),
            }),
            Raw::SaysNothing(Why::CallStatus),
        ),
        (Err(server(-3)), Raw::SaysNothing(Why::Code(-3))),
        (
            Err(DpsError::Indeterminate {
                code: -4,
                message: "unknown".into(),
                digest: DecodedResponseDigest::from_transport_digest([0xAB; 32]),
            }),
            Raw::SaysNothing(Why::Code(-4)),
        ),
        (
            Err(DpsError::Decode("garbage".into())),
            Raw::SaysNothing(Why::Undecodable),
        ),
        (Err(server(-2)), Raw::Refused { code: Some(-2) }),
        (
            Err(DpsError::Authorization {
                code: -13,
                kind: AuthorizationKind::FiscalNumberNotRegistered,
                message: "text".into(),
            }),
            Raw::Refused { code: Some(-13) },
        ),
        // "No document of this register", in both shapes.
        (Ok(ack("", vec![])), Raw::Empty),
        (Err(DpsError::NotFound), Raw::Empty),
        (Ok(ack("N1", attached(b"d1"))), shown("N1", opened("d1"))),
        // The tax service holds SOMETHING: not empty.
        (Ok(ack("", attached(b"d1"))), shown("", opened("d1"))),
        (Ok(ack("", vec![0xFF; 80])), shown("", Content::Unopenable)),
        (Ok(ack("N1", vec![])), shown("N1", Content::Unopenable)),
        (
            Ok(ack("N1", vec![0xFF; 80])),
            shown("N1", Content::Unopenable),
        ),
        // A check whose content was thrown away before it got here: still its id's.
        (
            Err(DpsError::ServerFiscalIdMismatch {
                expected_id: "N1".into(),
                actual_id: "N2".into(),
            }),
            shown("N2", Content::Unopenable),
        ),
    ];
    let asked = Arc::new(AtomicUsize::new(0));
    let tax = ScriptedDps::new(Arc::new(AtomicUsize::new(0)), asked.clone());
    let fn_sign = CheckSignBlob(vec![0xAB, 0xCD]);
    for (n, (answer, expected)) in rows.into_iter().enumerate() {
        let what = format!("{answer:?}");
        tax.push_last(answer);
        assert_eq!(ask(&tax, &fn_sign).await, expected, "{what}");
        assert_eq!(asked.load(Ordering::SeqCst), n + 1, "one call: {what}");
    }
    assert!(tax
        .calls()
        .iter()
        .all(|c| matches!(c, DpsCall::LastChk(blob) if blob.0 == fn_sign.0)));
}

// ─── Agreement with today's shared verdicts ───

fn probe_of(expected: &str, id: &str, data_sign: Vec<u8>) -> ProbeOutcome {
    if id == expected {
        ProbeOutcome::Match {
            ack: ack(id, data_sign),
        }
    } else {
        ProbeOutcome::Mismatch {
            actual_id: id.into(),
            data_sign,
        }
    }
}

/// `tip_consistency` is what the reading of `Subject::Tip` means for the boot tip guard, the recheck
/// of its block and the release of a shift: every answer, and the decision made of it. (The name is
/// from when `tip_consistency` read the ledger itself.)
#[tokio::test]
async fn the_tip_reads_as_tip_consistency_does() {
    let l = Ledger::with_history().await;
    l.lost_request("Q", "d7", 7).await;
    let bytes = |name: &str| attached(name.as_bytes());
    let consistent = |id: &str, matched_by| TipConsistency::Consistent {
        dps_last_chk_id: id.into(),
        matched_by,
    };
    let behind_at = |id: &str| TipConsistency::AnswerBehind {
        dps_last_chk_id: id.into(),
    };
    let shown = [
        (
            ("N7", bytes("d7")),
            consistent("N7", TipMatchedBy::ServerFiscalNo),
        ),
        (
            ("N7", vec![0xFF; 80]),
            consistent("N7", TipMatchedBy::ServerFiscalNo),
        ),
        (
            ("X9", bytes("d7")),
            consistent("X9", TipMatchedBy::ChainTipContent),
        ),
        (
            ("X9", bytes("Q")),
            TipConsistency::OwnOutstandingRequest {
                dps_last_chk_id: "X9".into(),
                request_sha256: h("Q"),
                state: RequestState::Outstanding,
            },
        ),
        (("N6", bytes("d6")), behind_at("N6")),
        (("N6", vec![0xFF; 80]), behind_at("N6")),
        // A code request of ours a taken document has since followed.
        (("X9", bytes("R")), behind_at("X9")),
        (
            ("N2", bytes("d2")),
            TipConsistency::UndecidedDocument {
                dps_last_chk_id: "N2".into(),
                lnd: 2,
            },
        ),
        (
            ("N4", bytes("d4")),
            TipConsistency::RuledOutDocumentTaken {
                dps_last_chk_id: "N4".into(),
                lnd: 4,
            },
        ),
        (
            ("X9", bytes("x")),
            TipConsistency::Diverged {
                dps_last_chk_id: "X9".into(),
            },
        ),
        // "No document of this register" (the live shape; the doubles' one is `Raw::Empty` too).
        (("", vec![]), TipConsistency::EmptyAnswer),
    ];
    for ((id, data_sign), expected) in shown {
        let raw = Raw::of_reply(&Ok(ack(id, data_sign)));
        let reading = l.read(&Subject::Tip, &raw).await;
        assert_eq!(
            tip_consistency(reading, &raw, "N7"),
            expected,
            "{raw:?} read {reading:?}"
        );
    }
    // A check that cannot be opened under an unknown id is no answer: the callers ask about that
    // first, and it never reads as our tip.
    let raw = Raw::of_reply(&Ok(ack("X9", vec![0xFF; 80])));
    let reading = l.read(&Subject::Tip, &raw).await;
    assert_eq!(reading, CANNOT_TELL);
    assert!(matches!(
        tip_consistency(reading, &raw, "N7"),
        TipConsistency::Diverged { .. }
    ));
}

/// The held resolver decides by the reading: what it does with each.
#[tokio::test]
async fn a_held_document_reads_as_the_held_resolver_decides() {
    let l = Ledger::with_history().await;
    l.doc(Doc::new(8, "SENDING", "d8", Some("d7"))).await;
    let subject = document(8, None, "d8", Some("d7"));
    let bytes = |name: &str| attached(name.as_bytes());
    for (id, data_sign, expected) in [
        ("X9", bytes("d8"), Reading::This),
        ("N7", bytes("d7"), Reading::Predecessor),
        ("N6", bytes("d6"), behind(6)),
        ("N4", bytes("d4"), Reading::OwnRuledOut { lnd: 4 }),
        ("X9", bytes("x"), Reading::Foreign),
        ("X9", vec![0xFF; 80], CANNOT_TELL),
        ("", vec![], empty(false)),
    ] {
        let probe = probe_of("", id, data_sign);
        let raw = Raw::from_probe(&probe);
        let reading = l.read(&subject, &raw).await;
        assert_eq!(reading, expected, "{probe:?}");
        let today = decide(reading, &Asked::without_words(raw));
        let agree = match &today {
            Decision::Accept { .. } => reading == Reading::This,
            Decision::Keep(KeepReason::Predecessor { .. }) => reading == Reading::Predecessor,
            Decision::Keep(KeepReason::Foreign { .. }) => reading == Reading::Foreign,
            Decision::Keep(KeepReason::AnswerBehind { .. }) => reading == behind(6),
            Decision::Keep(KeepReason::AnotherOfOurs { .. }) => {
                reading == Reading::OwnRuledOut { lnd: 4 }
            }
            Decision::Keep(KeepReason::Unreadable { .. }) => reading == CANNOT_TELL,
            Decision::Keep(KeepReason::NoChecks) => reading == empty(false),
            Decision::Keep(_) => false,
        };
        assert!(agree, "{probe:?}: today {today:?}, read {reading:?}");
    }
}

/// The class that makes an error "say nothing" is the write path's own, for a real error too.
#[test]
fn an_unexpected_error_is_classed_by_the_write_path() {
    for (code, says_nothing) in [(-3, true), (-2, false)] {
        let err = DpsError::Server {
            code,
            message: String::new(),
        };
        let probe = ProbeOutcome::Unexpected {
            dps_error: err.to_string(),
            class: route_dps_error(&err, DocType::Sell, true).retry_class,
        };
        assert_eq!(
            matches!(Raw::from_probe(&probe), Raw::SaysNothing(_)),
            says_nothing,
            "{code}"
        );
    }
}
