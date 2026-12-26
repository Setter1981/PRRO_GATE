//! **ONE reading of the tax service's answer.**
//!
//! The gateway asks the tax service "what is the latest check of this register?" (`lastChk`) in many
//! places, and each turned the answer into its own type by its own rules. This module says once what
//! an answer means:
//!
//! 1. [`Raw`] — what came over the wire, its shape normalised;
//! 2. [`Subject`] — what the asker asks about: a document of ours, a code request of ours, the
//!    register's tip;
//! 3. [`Ours`] — what the ledger knows about the check that came back ([`gather`]);
//! 4. [`Reading`] — what the answer says about the subject ([`read`], pure; [`read_for`] gathers
//!    and reads).
//!
//! It reads: no transaction of its own, no network, nothing written. The caller holds the register's
//! write lease when its decision needs the ledger not to move in between. What a place DOES with a
//! reading is the place's own; no place is moved onto this module yet.
//!
//! # Matching
//!
//! A check is a candidate (the subject, its predecessor, a document of ours) by the tax service's
//! NUMBER when both the check and the candidate have one, and by CONTENT HASH when either has none.
//! So a check whose id names one of ours is that document, whatever its content: today's rule of the
//! places that compare numbers. A code request, and a seed taken over from the tax service, have no
//! number known to us: content alone.
//!
//! # The order of the rules (total: the first one that holds)
//!
//! 1. No check came back: [`Reading::NoAnswer`], [`Reading::SaysNothing`], [`Reading::Refused`],
//!    [`Reading::Empty`] — the ledger is not read.
//! 2. [`Reading::This`]. For a document also: the ledger has the check's number on the subject's
//!    own row. For the tip: the newest submitted document, or the content of the delivered tip
//!    under any id.
//! 3. [`Reading::Predecessor`] (never for [`Subject::Tip`]).
//! 4. A document of ours — found by the check's number first, by its content second:
//!    [`Reading::OwnRuledOut`], else [`Reading::OwnUndecided`], else by its place against the
//!    subject [`Reading::OwnBehind`] / [`Reading::OwnLater`]. A document never owed to the tax
//!    service (`fiscal_documents::is_ruled_out`'s table) is passed over: no variant names it.
//! 5. [`Reading::OwnRequest`].
//! 6. [`Reading::Foreign`] when the check opened, [`Reading::SaysNothing`]`(`[`Why::Unopenable`]`)`
//!    when it did not: with neither its number nor its content known, ours cannot be told from
//!    foreign.
//!
//! Where two rules hold at once (each tie has its test in `tests/tax_answer_reading.rs` or below):
//!
//! - the subject is itself ruled out or undecided → `This`;
//! - the subject request is itself outstanding or granted → `This`;
//! - the predecessor is also a taken document below the subject → `Predecessor`;
//! - the predecessor is itself undecided, or was ruled out and the tax service has since named it as
//!   its tip (`fiscal_documents::last_taken_before` stops at it) → `Predecessor`;
//! - a code request is both the predecessor and granted / outstanding → `Predecessor`;
//! - a ruled-out or undecided document is also below / above the subject → `OwnRuledOut` /
//!   `OwnUndecided`;
//! - the id names one document of ours and the content is another's, or a request's → the id's;
//! - for the tip: the newest submitted number while a granted code request already stands above it →
//!   `This` (today's `tip_consistency` on `Match`); the content of the delivered tip under the
//!   number of an older document, or an unknown one → `This` (its `Mismatch` arm).
//!
//! # What each place does with a reading TODAY (short; "=F" — the same as for a foreign check)
//!
//! Not in the table: adoption takes any readable check of the register, whatever the reading; the
//! check before deregistration and the doctor compare with the newest document and only print.
//!
//! ```text
//! place                          | Empty            | This        | Predecessor        | OwnBehind        | OwnLater             | OwnRequest             | Foreign
//! SENT probe (boot_phase)        | manual           | KVT1        | behind; request =F | stays, "behind"  | tip: ACK; else stays | ACK if our tip         | manual
//! inline confirm                 | stays SENT, row  | ACK         | behind; request =F | stays, "behind"  | cannot be            | =F                     | stays, row
//! drain confirm, fresh           | run fails        | ACK         | behind; request =F | waits, no count  | cannot be            | =F                     | run fails
//! drain confirm, replay          | manual, stop     | ACK         | behind; request =F | waits, no count  | shift to manual      | =F                     | run fails
//! KVT1 re-entry                  | run fails        | ACK         | behind; request =F | waits, no count  | drain manual; tick   | =F                     | run fails
//!                                |                  |             |                    |                  |   asks chain proof   |                        |
//! KVT1 chain proof               | not proven       | not proven  | not proven         | not proven       | ACK if our tip       | ACK if our tip         | not proven
//! held resolver, delivery retry  | first: resend    | accept      | resend             | =F               | =F                   | =F                     | a person's
//! tip guard                      | blocks           | ok          | -                  | deferred         | blocks               | outstanding: deferred  | blocks
//! block recheck                  | kept             | lifted      | -                  | nothing written  | kept                 | outstanding: lifted    | kept
//! shift release                  | refused          | release     | -                  | refused, retry   | refused              | refused                | refused
//! accepted check                 | refused          | confirmed   | refused            | refused          | refused              | refused                | refused
//! lost code request              | outstanding      | processed   | not processed      | outstanding      | outstanding          | outstanding            | outstanding
//! drain's look                   | not sent / as is | as is       | as is              | as is            | as is                | outstanding: re-chain  | as is
//! ```
//!
//! `OwnRuledOut` and `OwnUndecided` are read as foreign by every place that compares numbers (the
//! "submitted" cohort leaves manual reconciliation out). The places that compare content alone (held
//! resolver, delivery retry, lost code request, drain's look) also see the content of a NUMBERED
//! document of ours under an id we do not know as that document; here it is foreign, as it is to the
//! places that compare numbers.

use sqlx::SqliteConnection;

use super::boot_phase::last_chk_content_hash;
use super::last_chk_probe::ProbeOutcome;
use crate::db::models::enums::DocType;
use crate::db::repositories::chain_seed_transitions::{
    latest_seed_transition, SOURCE_T112, SOURCE_T112_CONFIRMED_LATE,
};
use crate::db::repositories::fiscal_documents::{self, NEVER_OWED_SQL};
use crate::services::offline_sync::offline_code_replenish::outstanding_ambiguity_on;
use crate::services::write_path::error_routing::{route_dps_error, RetryClass};
use crate::transports::dps::dto::CheckAck;
use crate::transports::dps::error::DpsError;

type Hash = [u8; 32];

// ─── 1. What came over the wire ───

/// Why an answer says nothing about what the tax service holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// The call came back with an error status (the server in front of the service refused it).
    CallStatus,
    /// The service could not answer: its `-3` / `-4`.
    Code(i32),
    /// One of the two above — [`ProbeOutcome::Unexpected`] keeps the error's text and class, not
    /// which it was.
    StatusOrCode,
    /// The body does not decode.
    Undecodable,
    /// A check came back whose signed data cannot be opened, under an id that names nothing of ours.
    Unopenable,
}

/// The content of a check: the hash of what was signed ([`last_chk_content_hash`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Content {
    Opened { unsigned_xml_sha256: Hash },
    Unopenable,
}

/// What came over the wire, its shape normalised once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Raw {
    /// The call failed at the transport.
    NoAnswer,
    /// An answer that says nothing — the set of `held_resolution::says_nothing`, but for a check
    /// that cannot be opened: that one is a [`Raw::Check`], its id may still name one of ours.
    SaysNothing(Why),
    /// Any other definite code of the tax service. `None`: the wrapper kept no code
    /// ([`ProbeOutcome::Unexpected`]), or the error is our own (`Internal`, `QueryNotSupported`),
    /// which today is no "says nothing" either.
    Refused { code: Option<i32> },
    /// "No document of this register", in both its shapes: an OK answer with an empty id and an
    /// empty content (the real service), and `NotFound`.
    Empty,
    /// The register's latest check. An id without a content, or a content without an id, is a check.
    Check { id: String, content: Content },
}

/// `by_server_fiscal_no` got a check of another id and threw its content away
/// (`DpsError::ServerFiscalIdMismatch`): what is left cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentNotKept {
    pub actual_id: String,
}

impl Raw {
    /// From [`super::last_chk_probe::probe`].
    pub fn from_probe(outcome: &ProbeOutcome) -> Self {
        match outcome {
            ProbeOutcome::Match { ack } => Self::check(&ack.id, &ack.data_sign),
            ProbeOutcome::Mismatch {
                actual_id,
                data_sign,
            } => Self::check(actual_id, data_sign),
            ProbeOutcome::NotFound => Self::Empty,
            ProbeOutcome::TransportRetry { .. } => Self::NoAnswer,
            ProbeOutcome::DecodeEscalate { .. } => Self::SaysNothing(Why::Undecodable),
            ProbeOutcome::Unexpected { class, .. } if *class == RetryClass::TransientRetry => {
                Self::SaysNothing(Why::StatusOrCode)
            }
            ProbeOutcome::Unexpected { .. } => Self::Refused { code: None },
        }
    }

    /// From a direct `DpsChannel::last_chk`, or from `DpsChannel::by_server_fiscal_no`.
    pub fn from_check_result(result: &Result<CheckAck, DpsError>) -> Result<Self, ContentNotKept> {
        let err = match result {
            Ok(ack) => return Ok(Self::check(&ack.id, &ack.data_sign)),
            Err(err) => err,
        };
        Ok(match err {
            DpsError::NotFound => Self::Empty,
            DpsError::Transport(_) => Self::NoAnswer,
            DpsError::Decode(_) => Self::SaysNothing(Why::Undecodable),
            DpsError::ServerFiscalIdMismatch { actual_id, .. } => {
                return Err(ContentNotKept {
                    actual_id: actual_id.clone(),
                })
            }
            other => {
                let code = match other {
                    DpsError::Server { code, .. }
                    | DpsError::Indeterminate { code, .. }
                    | DpsError::Authorization { code, .. } => Some(*code),
                    _ => None,
                };
                // The class the probe gives the same error (`last_chk_probe::unexpected`).
                if route_dps_error(other, DocType::Sell, true).retry_class
                    == RetryClass::TransientRetry
                {
                    Self::SaysNothing(code.map_or(Why::CallStatus, Why::Code))
                } else {
                    Self::Refused { code }
                }
            }
        })
    }

    /// The one place that says what "empty" is ([`ProbeOutcome::holds_no_document`]'s rule).
    fn check(id: &str, data_sign: &[u8]) -> Self {
        if id.trim().is_empty() && data_sign.is_empty() {
            return Self::Empty;
        }
        Self::Check {
            id: id.to_string(),
            content: last_chk_content_hash(data_sign).map_or(
                Content::Unopenable,
                |unsigned_xml_sha256| Content::Opened {
                    unsigned_xml_sha256,
                },
            ),
        }
    }
}

// ─── 2. What the asker asks about ───

/// What the answer is read against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Subject {
    /// A document of ours, numbered by the tax service or not yet.
    Document {
        lnd: i64,
        server_fiscal_no: Option<String>,
        unsigned_xml_sha256: Hash,
        /// As stored; `None` — the register's first document.
        previous_hash: Option<Hash>,
    },
    /// A code request of ours (T=112) and the seed it was built on.
    Request {
        sha256: Hash,
        built_on: Option<Hash>,
    },
    /// The register's tip as the ledger has it.
    Tip,
}

// ─── 3. The ledger's side ───

/// How a document of ours stands (`fiscal_documents::is_ruled_out`'s table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    RuledOut,
    Undecided,
    NeverOwed,
    /// Every other state.
    Alive,
}

/// A document of ours, in ANY state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnDocument {
    pub lnd: i64,
    /// Never `Some("")`.
    pub server_fiscal_no: Option<String>,
    pub unsigned_xml_sha256: Option<Hash>,
    pub standing: Standing,
}

/// An element of our chain: a document (then with its number, when it has one), a code request, or
/// a seed taken over from the tax service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainElement {
    pub hash: Hash,
    pub server_fiscal_no: Option<String>,
}

/// What became of a code request of ours, as the ledger records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestState {
    /// Its answer was lost and nothing has settled it (`outstanding_ambiguity`).
    Outstanding,
    /// Granted: the codes came (`SOURCE_T112`).
    Granted,
    /// Its answer was lost, and the tax service was later seen to hold it
    /// (`SOURCE_T112_CONFIRMED_LATE`).
    ConfirmedLate,
}

/// Everything [`read`] needs from the ledger about one check and one subject.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ours {
    /// The document of ours that carries the check's id.
    pub named: Option<OwnDocument>,
    /// The document of ours that has the check's content.
    pub same_content: Option<OwnDocument>,
    /// The code request of ours that has the check's content.
    pub request: Option<RequestState>,
    /// What the tax service last took before the subject; `None` — nothing (genesis), or the
    /// subject is the tip.
    pub before: Option<ChainElement>,
    /// The first `lnd` above the subject when the subject has none itself (a request, the tip).
    pub above_from: i64,
    /// The register's newest submitted document. Read for the tip only.
    pub newest_submitted: Option<OwnDocument>,
    /// `fiscal_documents::delivered_chain_tip_unsigned_xml_sha256`. Read for an opened check only.
    pub delivered_tip: Option<Hash>,
}

// ─── 4. The reading ───

/// What the answer says about the subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    NoAnswer,
    SaysNothing(Why),
    Refused {
        code: Option<i32>,
    },
    /// The tax service holds no document of this register. Whether that is right (the subject is the
    /// register's first document) is the asker's to tell.
    Empty,
    /// The latest check is the subject.
    This,
    /// It is what the tax service last took before the subject — a document, a code request, or a
    /// seed taken over from it.
    Predecessor,
    /// It is a document of ours below the subject, not its predecessor: the answer is behind.
    OwnBehind {
        lnd: i64,
    },
    /// It is a document of ours above the subject. `is_our_tip`: its content is where delivery of
    /// our chain stands. For [`Subject::Tip`]: a document we do not count as delivered.
    OwnLater {
        lnd: i64,
        is_our_tip: bool,
    },
    /// It is a code request of ours that is neither the subject nor its predecessor.
    OwnRequest {
        state: RequestState,
    },
    /// It is a document of ours a person ruled "not accepted".
    OwnRuledOut {
        lnd: i64,
    },
    /// It is another document of ours that waits for a person in manual reconciliation.
    OwnUndecided {
        lnd: i64,
    },
    /// None of the above.
    Foreign,
}

/// A returned check, ready to be compared.
struct Shown<'a> {
    /// `None` — the check has no id.
    number: Option<&'a str>,
    /// `None` — it cannot be opened.
    hash: Option<Hash>,
}

impl<'a> Shown<'a> {
    fn new(id: &'a str, content: &Content) -> Self {
        Self {
            number: Some(id).filter(|id| !id.trim().is_empty()),
            hash: match content {
                Content::Opened {
                    unsigned_xml_sha256,
                } => Some(*unsigned_xml_sha256),
                Content::Unopenable => None,
            },
        }
    }

    /// The module's one matching rule: by number when both have one, else by content.
    fn is(&self, number: Option<&str>, hash: Option<Hash>) -> bool {
        match (self.number, number) {
            (Some(shown), Some(number)) => shown == number,
            _ => self.has_content(hash),
        }
    }

    fn is_document(&self, doc: &OwnDocument) -> bool {
        self.is(doc.server_fiscal_no.as_deref(), doc.unsigned_xml_sha256)
    }

    fn has_content(&self, hash: Option<Hash>) -> bool {
        self.hash.is_some() && self.hash == hash
    }
}

/// What `raw` says about `subject`, given what the ledger knows (`ours`). Pure; the order of the
/// rules is the module's header.
pub fn read(raw: &Raw, subject: &Subject, ours: &Ours) -> Reading {
    let check = match raw {
        Raw::NoAnswer => return Reading::NoAnswer,
        Raw::SaysNothing(why) => return Reading::SaysNothing(*why),
        Raw::Refused { code } => return Reading::Refused { code: *code },
        Raw::Empty => return Reading::Empty,
        Raw::Check { id, content } => Shown::new(id, content),
    };
    let named = ours.named.as_ref().filter(|d| check.is_document(d));

    let is_subject = match subject {
        Subject::Document {
            lnd,
            server_fiscal_no,
            unsigned_xml_sha256,
            ..
        } => {
            check.is(server_fiscal_no.as_deref(), Some(*unsigned_xml_sha256))
                // The asker may not know the number the ledger has on the subject's own row.
                || named.is_some_and(|d| d.lnd == *lnd)
        }
        Subject::Request { sha256, .. } => check.has_content(Some(*sha256)),
        Subject::Tip => {
            ours.newest_submitted
                .as_ref()
                .is_some_and(|d| check.is_document(d))
                || check.has_content(ours.delivered_tip)
        }
    };
    if is_subject {
        return Reading::This;
    }

    if let Some(before) = ours.before.as_ref().filter(|_| *subject != Subject::Tip) {
        if check.is(before.server_fiscal_no.as_deref(), Some(before.hash)) {
            return Reading::Predecessor;
        }
    }

    let same_content = || {
        ours.same_content
            .as_ref()
            .filter(|d| check.is_document(d) && !is_the_subjects_row(subject, d))
    };
    if let Some(doc) = named.or_else(same_content) {
        let lnd = doc.lnd;
        match doc.standing {
            Standing::RuledOut => return Reading::OwnRuledOut { lnd },
            Standing::Undecided => return Reading::OwnUndecided { lnd },
            Standing::NeverOwed => {}
            Standing::Alive if lnd < above_from(subject, ours) => {
                return Reading::OwnBehind { lnd }
            }
            Standing::Alive => {
                return Reading::OwnLater {
                    lnd,
                    is_our_tip: check.has_content(ours.delivered_tip),
                }
            }
        }
    }

    match ours.request {
        Some(state) => Reading::OwnRequest { state },
        None if check.hash.is_some() => Reading::Foreign,
        None => Reading::SaysNothing(Why::Unopenable),
    }
}

/// The ledger's row of the subject itself, reached by its content under an id that is not its
/// number (the asker knows a number the ledger does not have yet): not another document of ours.
fn is_the_subjects_row(subject: &Subject, doc: &OwnDocument) -> bool {
    matches!(subject, Subject::Document { lnd, .. } if *lnd == doc.lnd)
}

/// The first `lnd` that stands above the subject.
fn above_from(subject: &Subject, ours: &Ours) -> i64 {
    match subject {
        Subject::Document { lnd, .. } => lnd + 1,
        Subject::Request { .. } | Subject::Tip => ours.above_from,
    }
}

/// [`read`] with the ledger's facts gathered on `conn` ([`gather`]).
pub async fn read_for(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    subject: &Subject,
    raw: &Raw,
) -> sqlx::Result<Reading> {
    let ours = gather(conn, fiscal_number, subject, raw).await?;
    Ok(read(raw, subject, &ours))
}

/// What the ledger of `fiscal_number` knows about the check in `raw` and about `subject`. When no
/// check came back there is nothing to look up: the default, without a read. Several short reads on
/// the caller's connection, no transaction of its own.
pub async fn gather(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    subject: &Subject,
    raw: &Raw,
) -> sqlx::Result<Ours> {
    let Raw::Check { id, content } = raw else {
        return Ok(Ours::default());
    };
    let check = Shown::new(id, content);
    let mut ours = Ours::default();
    if let Some(number) = check.number {
        ours.named = document_with_number(conn, fiscal_number, number).await?;
    }
    if let Some(hash) = check.hash {
        ours.same_content = document_with_content(conn, fiscal_number, &hash).await?;
        ours.request = request_state(conn, fiscal_number, &hash).await?;
        ours.delivered_tip =
            fiscal_documents::delivered_chain_tip_unsigned_xml_sha256_on(&mut *conn, fiscal_number)
                .await?
                .map(hash32)
                .transpose()?;
    }
    match subject {
        Subject::Document { previous_hash, .. } => {
            ours.before = before(conn, fiscal_number, *previous_hash)
                .await?
                .map(|(element, _)| element);
        }
        Subject::Request { built_on, .. } => match before(conn, fiscal_number, *built_on).await? {
            // Built at genesis: every document of ours stands above it.
            None => {}
            Some((element, next_lnd)) => {
                ours.before = Some(element);
                // Where it was built is not recorded: nothing is claimed to stand above it.
                ours.above_from = next_lnd.unwrap_or(i64::MAX);
            }
        },
        Subject::Tip => {
            let newest =
                fiscal_documents::last_submitted_server_fiscal_no(&mut *conn, fiscal_number)
                    .await?;
            if let Some(number) = newest {
                ours.newest_submitted = document_with_number(conn, fiscal_number, &number).await?;
            }
            let submitted = ours.newest_submitted.as_ref().map_or(0, |d| d.lnd + 1);
            let witnessed = latest_seed_transition(&mut *conn, fiscal_number)
                .await?
                .map_or(0, |(_seed, lnd_at_write)| lnd_at_write);
            ours.above_from = submitted.max(witnessed);
        }
    }
    Ok(ours)
}

/// What the tax service last took before something chained on `previous_hash`
/// (`fiscal_documents::last_taken_before`), and the first `lnd` after it, when the ledger holds it.
async fn before(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    previous_hash: Option<Hash>,
) -> sqlx::Result<Option<(ChainElement, Option<i64>)>> {
    let taken = fiscal_documents::last_taken_before(
        &mut *conn,
        fiscal_number,
        previous_hash.map(|h| h.to_vec()),
    )
    .await?;
    let Some(hash) = taken.hash.map(hash32).transpose()? else {
        return Ok(None);
    };
    if let Some(doc) = document_with_content(conn, fiscal_number, &hash).await? {
        let element = ChainElement {
            hash,
            server_fiscal_no: doc.server_fiscal_no,
        };
        return Ok(Some((element, Some(doc.lnd + 1))));
    }
    // A code request or a seed taken over from the tax service: whatever its source.
    let next_lnd: Option<i64> = sqlx::query_scalar(
        "SELECT lnd_at_write FROM chain_seed_transitions \
         WHERE fiscal_number = ? AND new_seed = ? ORDER BY rowid DESC LIMIT 1",
    )
    .bind(fiscal_number)
    .bind(&hash[..])
    .fetch_optional(&mut *conn)
    .await?;
    let element = ChainElement {
        hash,
        server_fiscal_no: None,
    };
    Ok(Some((element, next_lnd)))
}

/// What became of the code request with this content; `None` — no request of ours. A witness (the
/// seed moved to it) goes before the outstanding ambiguity: it is what settles one.
async fn request_state(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    hash: &Hash,
) -> sqlx::Result<Option<RequestState>> {
    let source: Option<String> = sqlx::query_scalar(
        "SELECT source FROM chain_seed_transitions \
         WHERE fiscal_number = ? AND new_seed = ? AND source IN (?, ?) \
         ORDER BY rowid DESC LIMIT 1",
    )
    .bind(fiscal_number)
    .bind(&hash[..])
    .bind(SOURCE_T112)
    .bind(SOURCE_T112_CONFIRMED_LATE)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(source) = source {
        return Ok(Some(if source == SOURCE_T112 {
            RequestState::Granted
        } else {
            RequestState::ConfirmedLate
        }));
    }
    Ok(outstanding_ambiguity_on(conn, fiscal_number)
        .await?
        .filter(|a| a.request_sha256 == *hash)
        .map(|_| RequestState::Outstanding))
}

/// The document of ours that carries `number`, in ANY state (`is_submitted_number` and
/// `submitted_below_lnd_with_number` see only the submitted ones).
async fn document_with_number(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    number: &str,
) -> sqlx::Result<Option<OwnDocument>> {
    // ordering-justified: `ux_fd_fn_lnd(fiscal_number, lnd)` is UNIQUE and the query is scoped to
    // one register, so `lnd` breaks every tie.
    let row: Option<DocumentFacts> = sqlx::query_as(&format!(
        "SELECT lnd, server_fiscal_no, unsigned_xml_sha256, state, \
                chain_superseded_at IS NOT NULL AS superseded, {NEVER_OWED_SQL} AS never_owed \
         FROM fiscal_documents WHERE fiscal_number = ? AND server_fiscal_no = ? \
         ORDER BY lnd DESC LIMIT 1"
    ))
    .bind(fiscal_number)
    .bind(number)
    .fetch_optional(conn)
    .await?;
    row.map(own_document).transpose()
}

/// The document of ours whose content hashes to `hash`, in ANY state.
async fn document_with_content(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    hash: &Hash,
) -> sqlx::Result<Option<OwnDocument>> {
    // ordering-justified: `ux_fd_fn_lnd(fiscal_number, lnd)` is UNIQUE and the query is scoped to
    // one register, so `lnd` breaks every tie.
    let row: Option<DocumentFacts> = sqlx::query_as(&format!(
        "SELECT lnd, server_fiscal_no, unsigned_xml_sha256, state, \
                chain_superseded_at IS NOT NULL AS superseded, {NEVER_OWED_SQL} AS never_owed \
         FROM fiscal_documents WHERE fiscal_number = ? AND unsigned_xml_sha256 = ? \
         ORDER BY lnd DESC LIMIT 1"
    ))
    .bind(fiscal_number)
    .bind(&hash[..])
    .fetch_optional(conn)
    .await?;
    row.map(own_document).transpose()
}

#[derive(sqlx::FromRow)]
struct DocumentFacts {
    lnd: i64,
    server_fiscal_no: Option<String>,
    unsigned_xml_sha256: Option<Vec<u8>>,
    state: String,
    superseded: bool,
    never_owed: bool,
}

fn own_document(row: DocumentFacts) -> sqlx::Result<OwnDocument> {
    let standing = if fiscal_documents::is_ruled_out(&row.state, row.superseded) {
        Standing::RuledOut
    } else if fiscal_documents::is_undecided(&row.state, row.superseded) {
        Standing::Undecided
    } else if row.never_owed {
        Standing::NeverOwed
    } else {
        Standing::Alive
    };
    Ok(OwnDocument {
        lnd: row.lnd,
        server_fiscal_no: row.server_fiscal_no.filter(|n| !n.is_empty()),
        unsigned_xml_sha256: row.unsigned_xml_sha256.map(hash32).transpose()?,
        standing,
    })
}

fn hash32(bytes: Vec<u8>) -> sqlx::Result<Hash> {
    let len = bytes.len();
    bytes
        .try_into()
        .map_err(|_| sqlx::Error::Decode(format!("a chain hash of {len} bytes, not 32").into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::reconciliation::held_resolution::says_nothing;
    use prro_domain::delivery::{DecodedResponseDigest, GrpcStatusDigest};
    use sha2::{Digest, Sha256};

    const SUBJECT: Hash = [0x50; 32];
    const PREV: Hash = [0x40; 32];
    const OTHER: Hash = [0x77; 32];

    /// The DER an attached CMS has around its content, and nothing else: all that opening reads.
    fn attached(content: &[u8]) -> Vec<u8> {
        fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
            let mut out = vec![tag, u8::try_from(body.len()).unwrap()];
            assert!(body.len() < 0x80, "short form only");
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

    fn ack(id: &str, data_sign: Vec<u8>) -> CheckAck {
        CheckAck {
            id: id.into(),
            id_sign: vec![],
            data_sign,
        }
    }

    fn remote_status() -> DpsError {
        DpsError::RemoteStatus {
            code: "Unavailable".into(),
            message: "the server in front".into(),
            digest: GrpcStatusDigest::from_transport_digest([0xAB; 32]),
        }
    }

    fn indeterminate() -> DpsError {
        DpsError::Indeterminate {
            code: -4,
            message: "unknown".into(),
            digest: DecodedResponseDigest::from_transport_digest([0xAB; 32]),
        }
    }

    fn server(code: i32) -> DpsError {
        DpsError::Server {
            code,
            message: "text".into(),
        }
    }

    /// What `last_chk_probe::probe` makes of the same wire answer.
    fn probed(result: &Result<CheckAck, DpsError>, expected: &str) -> ProbeOutcome {
        match result {
            Ok(a) if a.id == expected => ProbeOutcome::Match {
                ack: ack(&a.id, a.data_sign.clone()),
            },
            Ok(a) => ProbeOutcome::Mismatch {
                actual_id: a.id.clone(),
                data_sign: a.data_sign.clone(),
            },
            Err(DpsError::NotFound) => ProbeOutcome::NotFound,
            Err(DpsError::Transport(reason)) => ProbeOutcome::TransportRetry {
                reason: reason.clone(),
            },
            Err(DpsError::Decode(reason)) => ProbeOutcome::DecodeEscalate {
                reason: reason.clone(),
            },
            Err(err) => ProbeOutcome::Unexpected {
                dps_error: err.to_string(),
                class: route_dps_error(err, DocType::Sell, true).retry_class,
            },
        }
    }

    fn opened(hash: Hash) -> Content {
        Content::Opened {
            unsigned_xml_sha256: hash,
        }
    }

    fn check(id: &str, content: Content) -> Raw {
        Raw::Check {
            id: id.into(),
            content,
        }
    }

    /// Every shape of the wire: `(name, answer, through from_check_result, through from_probe)`.
    fn wire() -> Vec<(&'static str, Result<CheckAck, DpsError>, Raw, Raw)> {
        let same = |raw: Raw| (raw.clone(), raw);
        let content: Hash = Sha256::digest(b"<X/>").into();
        [
            (
                "transport",
                Err(DpsError::Transport("down".into())),
                same(Raw::NoAnswer),
            ),
            (
                "undecodable",
                Err(DpsError::Decode("garbage".into())),
                same(Raw::SaysNothing(Why::Undecodable)),
            ),
            (
                "error status",
                Err(remote_status()),
                (
                    Raw::SaysNothing(Why::CallStatus),
                    Raw::SaysNothing(Why::StatusOrCode),
                ),
            ),
            (
                "-3",
                Err(server(-3)),
                (
                    Raw::SaysNothing(Why::Code(-3)),
                    Raw::SaysNothing(Why::StatusOrCode),
                ),
            ),
            (
                "-4",
                Err(indeterminate()),
                (
                    Raw::SaysNothing(Why::Code(-4)),
                    Raw::SaysNothing(Why::StatusOrCode),
                ),
            ),
            (
                "-2",
                Err(server(-2)),
                (Raw::Refused { code: Some(-2) }, Raw::Refused { code: None }),
            ),
            (
                "our own fault",
                Err(DpsError::Internal("bug".into())),
                same(Raw::Refused { code: None }),
            ),
            (
                "empty, not found",
                Err(DpsError::NotFound),
                same(Raw::Empty),
            ),
            (
                "empty, an OK of nothing",
                Ok(ack("", vec![])),
                same(Raw::Empty),
            ),
            ("empty, a blank id", Ok(ack("  ", vec![])), same(Raw::Empty)),
            (
                "a check",
                Ok(ack("A1", attached(b"<X/>"))),
                same(check("A1", opened(content))),
            ),
            (
                "a check that cannot be opened",
                Ok(ack("A1", vec![0xFF; 80])),
                same(check("A1", Content::Unopenable)),
            ),
            (
                "an id without a content",
                Ok(ack("A1", vec![])),
                same(check("A1", Content::Unopenable)),
            ),
            (
                "a content without an id",
                Ok(ack("", attached(b"<X/>"))),
                same(check("", opened(content))),
            ),
        ]
        .into_iter()
        .map(|(name, result, (direct, probe))| (name, result, direct, probe))
        .collect()
    }

    #[test]
    fn each_shape_of_the_wire_has_one_raw_through_either_wrapper() {
        for (name, result, direct, through_probe) in wire() {
            assert_eq!(Raw::from_check_result(&result), Ok(direct), "{name}");
            for expected in ["A1", "", "other"] {
                assert_eq!(
                    Raw::from_probe(&probed(&result, expected)),
                    through_probe,
                    "{name}, expected id {expected:?}"
                );
            }
        }
    }

    /// `by_server_fiscal_no` keeps no content of a check with another id: said, never guessed.
    #[test]
    fn a_check_whose_content_the_wrapper_threw_away_is_not_a_raw() {
        assert_eq!(
            Raw::from_check_result(&Err(DpsError::ServerFiscalIdMismatch {
                expected_id: "A1".into(),
                actual_id: "B2".into(),
            })),
            Err(ContentNotKept {
                actual_id: "B2".into()
            })
        );
    }

    /// "Says nothing" is the set the held resolver calls so, but for the check that cannot be
    /// opened, which keeps its id here.
    #[test]
    fn says_nothing_is_the_set_the_held_resolver_has() {
        for (name, result, ..) in wire() {
            let probe = probed(&result, "A1");
            let ours = matches!(
                Raw::from_probe(&probe),
                Raw::NoAnswer
                    | Raw::SaysNothing(_)
                    | Raw::Check {
                        content: Content::Unopenable,
                        ..
                    }
            );
            assert_eq!(ours, says_nothing(&probe), "{name}");
        }
    }

    fn document(number: Option<&str>) -> Subject {
        Subject::Document {
            lnd: 5,
            server_fiscal_no: number.map(str::to_string),
            unsigned_xml_sha256: SUBJECT,
            previous_hash: Some(PREV),
        }
    }

    fn request() -> Subject {
        Subject::Request {
            sha256: SUBJECT,
            built_on: Some(PREV),
        }
    }

    fn own(lnd: i64, number: Option<&str>, hash: Hash, standing: Standing) -> OwnDocument {
        OwnDocument {
            lnd,
            server_fiscal_no: number.map(str::to_string),
            unsigned_xml_sha256: Some(hash),
            standing,
        }
    }

    /// A ledger in which every rule that needs a check would hold.
    fn everything_matches() -> Ours {
        Ours {
            named: Some(own(4, Some("A1"), OTHER, Standing::Alive)),
            same_content: Some(own(4, Some("A1"), OTHER, Standing::Alive)),
            request: Some(RequestState::Granted),
            before: Some(ChainElement {
                hash: OTHER,
                server_fiscal_no: Some("A1".into()),
            }),
            above_from: 5,
            newest_submitted: Some(own(4, Some("A1"), OTHER, Standing::Alive)),
            delivered_tip: Some(OTHER),
        }
    }

    /// No check came back: the answer is the reading, for every subject, whatever the ledger holds.
    #[test]
    fn an_answer_without_a_check_is_its_own_reading() {
        let rows = [
            (Raw::NoAnswer, Reading::NoAnswer),
            (
                Raw::SaysNothing(Why::Code(-3)),
                Reading::SaysNothing(Why::Code(-3)),
            ),
            (
                Raw::SaysNothing(Why::Undecodable),
                Reading::SaysNothing(Why::Undecodable),
            ),
            (
                Raw::Refused { code: Some(-2) },
                Reading::Refused { code: Some(-2) },
            ),
            (Raw::Empty, Reading::Empty),
        ];
        for subject in [
            document(Some("N5")),
            document(None),
            request(),
            Subject::Tip,
        ] {
            for (raw, expected) in &rows {
                for ours in [Ours::default(), everything_matches()] {
                    assert_eq!(read(raw, &subject, &ours), *expected, "{raw:?} {subject:?}");
                }
            }
        }
    }

    /// The one matching rule: by number when both have one, else by content.
    #[test]
    fn a_candidate_is_matched_by_number_first_and_by_content_without_one() {
        let rows = [
            // (the check, the subject has a number, is it the subject)
            (check("N5", opened(SUBJECT)), true, true),
            (check("N5", opened(OTHER)), true, true),
            (check("N5", Content::Unopenable), true, true),
            (check("X9", opened(SUBJECT)), true, false),
            (check("", opened(SUBJECT)), true, true),
            (check(" ", opened(SUBJECT)), true, true),
            (check("X9", opened(SUBJECT)), false, true),
            (check("X9", opened(OTHER)), false, false),
            (check("X9", Content::Unopenable), false, false),
        ];
        for (raw, numbered, is_subject) in rows {
            let got = read(&raw, &document(numbered.then_some("N5")), &Ours::default());
            assert_eq!(
                got == Reading::This,
                is_subject,
                "{raw:?} {numbered} {got:?}"
            );
        }
    }

    /// Two contents that cannot be told are not "the same content".
    #[test]
    fn an_unopened_check_never_matches_by_content() {
        // No delivered tip either: `None` on both sides is no match.
        let ours = Ours {
            same_content: Some(OwnDocument {
                unsigned_xml_sha256: None,
                ..own(4, None, OTHER, Standing::Alive)
            }),
            ..Ours::default()
        };
        for subject in [document(None), request(), Subject::Tip] {
            assert_eq!(
                read(&check("X9", Content::Unopenable), &subject, &ours),
                Reading::SaysNothing(Why::Unopenable),
                "{subject:?}"
            );
        }
    }

    /// An asker that does not know the subject's number learns nothing wrong: the ledger's row does.
    #[test]
    fn the_number_on_the_subjects_own_row_is_the_subjects() {
        let ours = Ours {
            named: Some(own(5, Some("N5"), SUBJECT, Standing::Undecided)),
            ..Ours::default()
        };
        assert_eq!(
            read(&check("N5", Content::Unopenable), &document(None), &ours),
            Reading::This
        );
    }

    /// The subject's content under a number that is not the subject's (the asker knows the number,
    /// the row does not yet) is no other document of ours: foreign, as the SENT probe reads it.
    #[test]
    fn the_subjects_content_under_another_number_is_foreign() {
        let ours = Ours {
            same_content: Some(own(5, None, SUBJECT, Standing::Alive)),
            ..Ours::default()
        };
        assert_eq!(
            read(&check("X9", opened(SUBJECT)), &document(Some("N5")), &ours),
            Reading::Foreign
        );
    }

    /// The tip has no predecessor, even if the facts carry one.
    #[test]
    fn the_tip_has_no_predecessor() {
        let ours = Ours {
            before: Some(ChainElement {
                hash: OTHER,
                server_fiscal_no: None,
            }),
            ..Ours::default()
        };
        let shown = check("X9", opened(OTHER));
        assert_eq!(read(&shown, &Subject::Tip, &ours), Reading::Foreign);
        assert_eq!(read(&shown, &request(), &ours), Reading::Predecessor);
    }

    /// Below, at and above the subject's place, for each kind of subject.
    #[test]
    fn a_document_of_ours_is_behind_or_later_by_its_place() {
        for (subject, first_above) in [(document(Some("N5")), 6), (request(), 8), (Subject::Tip, 8)]
        {
            for lnd in [first_above - 2, first_above - 1, first_above] {
                if matches!(subject, Subject::Document { .. }) && lnd == 5 {
                    continue; // the subject itself
                }
                let ours = Ours {
                    named: Some(own(lnd, Some("A1"), OTHER, Standing::Alive)),
                    above_from: 8,
                    ..Ours::default()
                };
                let expected = if lnd < first_above {
                    Reading::OwnBehind { lnd }
                } else {
                    Reading::OwnLater {
                        lnd,
                        is_our_tip: false,
                    }
                };
                assert_eq!(
                    read(&check("A1", opened(OTHER)), &subject, &ours),
                    expected,
                    "{subject:?}"
                );
            }
        }
    }

    /// A document never owed to the tax service is no variant of its own: passed over, to foreign.
    #[test]
    fn a_never_owed_document_is_foreign() {
        let ours = Ours {
            same_content: Some(own(4, None, OTHER, Standing::NeverOwed)),
            ..Ours::default()
        };
        assert_eq!(
            read(&check("X9", opened(OTHER)), &document(Some("N5")), &ours),
            Reading::Foreign
        );
    }

    /// A hash of another length is a damaged ledger, not "no hash".
    #[test]
    fn a_hash_of_another_length_is_an_error() {
        assert_eq!(hash32(vec![7; 32]).unwrap(), [7; 32]);
        assert!(hash32(vec![7; 31]).is_err());
    }
}
