//! **ONE reading of the tax service's answer.**
//!
//! The gateway asks the tax service "what is the latest check of this register?" (`lastChk`) in many
//! places, and each turned the answer into its own type by its own rules. This module says once what
//! an answer means:
//!
//! 1. [`Raw`] — what came over the wire, its shape normalised ([`ask`] asks and loses nothing);
//! 2. [`Subject`] — what the asker asks about: a document of ours, a code request of ours, the
//!    register's tip;
//! 3. [`Ours`] — what the ledger knows about the check that came back ([`gather`]);
//! 4. [`Reading`] — what the answer says about the subject ([`read`], pure; [`read_for`] gathers
//!    and reads). [`disagreement`] — whether the check's id and its content name different things.
//!
//! It reads: no transaction of its own, nothing written; only [`ask`] goes to the network. The
//! caller holds the register's write lease when its decision needs the ledger not to move in
//! between. What a place DOES with a reading is the place's own.
//!
//! # Matching: content first, number second
//!
//! The signed content is the identity, the id is a label. A check that OPENS is the document, the
//! code request or the seed of ours whose CONTENT HASH it carries, whatever its id. Only when its
//! content is nothing of ours, or it does not open, is the candidate looked up by the tax service's
//! NUMBER. So:
//!
//! - an unknown id over the content of a document of ours, numbered or not → that document;
//! - an id of ours over the content of another of ours (a document, a request) → the content's;
//! - an id of ours over a content that is nothing of ours → the id's: a hash we computed differently
//!   from the tax service never sends a document to a person;
//! - a check that does not open → the id's; under an id that names nothing of ours it says nothing.
//!
//! A code request, and a seed taken over from the tax service, have no number known to us: content
//! alone. A seed taken over (`ADOPTED`, `MAC_RESEED`) has a reading only where the chain stands on
//! it — as the predecessor, or as the tip's own content. Anywhere else it "is nothing of ours" in
//! the rules above: the id decides, and under an unknown id it is `Foreign`.
//!
//! # The order of the rules (total: the first one that holds)
//!
//! 1. No check came back: [`Reading::NoAnswer`], [`Reading::SaysNothing`], [`Reading::Refused`] —
//!    the ledger is not read; [`Reading::Empty`], with whether anything stands before the subject.
//! 2. By the content, when the check opened:
//!    1. [`Reading::This`]: the subject's own; for the tip, the delivered tip's;
//!    2. [`Reading::Predecessor`] (never for [`Subject::Tip`]);
//!    3. a document of ours: the subject's own row → `This` (for the tip: the newest submitted
//!       document), else [`Reading::OwnRuledOut`], [`Reading::OwnUndecided`],
//!       [`Reading::OwnNeverOwed`] by how it stands, else by its place against the subject
//!       [`Reading::OwnBehind`] / [`Reading::OwnLater`];
//!    4. [`Reading::OwnRequest`].
//! 3. By the number, when the content gave nothing: 1–3 of the same list.
//! 4. [`Reading::Foreign`] when the check opened, [`Reading::SaysNothing`]`(`[`Why::Unopenable`]`)`
//!    when it did not: with neither its number nor its content known, ours cannot be told from
//!    foreign.
//!
//! Where two rules hold at once (each tie has its test in `tests/tax_answer_reading.rs` or below):
//!
//! - the subject is itself ruled out, undecided or never owed → `This`;
//! - the subject request is itself outstanding, granted or superseded → `This`;
//! - the predecessor is also a taken document below the subject → `Predecessor`;
//! - the predecessor is itself undecided, or was ruled out and the tax service has since named it as
//!   its tip (`fiscal_documents::last_taken_before` stops at it) → `Predecessor`;
//! - a code request is both the predecessor and granted / outstanding / superseded → `Predecessor`;
//! - a ruled-out, undecided or never owed document is also below / above the subject →
//!   `OwnRuledOut` / `OwnUndecided` / `OwnNeverOwed`;
//! - the id is the subject's and the content the predecessor's → `Predecessor`; the other way round
//!   → `This`;
//! - a code request is granted or confirmed late, and a later document of ours is taken →
//!   `Superseded`;
//! - for the tip: the newest submitted document while a granted code request already stands above it
//!   → `This`, as `tip_consistency` says today.
//!
//! Two things of ours stay `Foreign` under an unknown id: a seed taken over (above), and a code
//! request whose answer was lost, which was settled as "not processed" and has no later taken
//! document above it — the tax service showing it contradicts what settled it.
//!
//! # What each place does with a reading TODAY (short; "=F" — the same as for a foreign check)
//!
//! Not in the table: adoption takes any readable check of the register, whatever the reading; the
//! check before deregistration and the doctor compare with the newest document and only print.
//!
//! ```text
//! place                          | Empty            | This        | Predecessor        | OwnBehind        | OwnLater             | OwnRequest             | Foreign
//! SENT probe (boot_phase)        | stays, "behind"  | KVT1        | stays, "behind"    | stays, "behind"  | tip: ACK; else stays | ACK if our tip or      | manual
//!                                |                  |             |                    |                  |                      |   chained from it;     |
//!                                |                  |             |                    |                  |                      |   else stays, "behind" |
//! inline confirm                 | stays SENT, row  | ACK         | behind; request =F | stays, "behind"  | cannot be            | =F                     | stays, row
//! drain confirm, fresh           | run fails        | ACK         | behind; request =F | waits, no count  | cannot be            | =F                     | run fails
//! drain confirm, replay          | manual, stop     | ACK         | behind; request =F | waits, no count  | shift to manual      | =F                     | run fails
//! KVT1 re-entry                  | run fails        | ACK         | behind; request =F | waits, no count  | drain manual; tick   | =F                     | run fails
//!                                |                  |             |                    |                  |   asks chain proof   |                        |
//! KVT1 chain proof               | not proven       | not proven  | not proven         | not proven       | ACK if our tip       | ACK if our tip         | not proven
//! held resolver, delivery retry  | first: resend    | accept      | resend             | =F               | =F                   | =F                     | a person's
//! tip guard                      | deferred         | ok          | -                  | deferred         | blocks               | deferred               | blocks
//! block recheck                  | nothing written  | lifted      | -                  | nothing written  | kept                 | lifted                 | kept
//! shift release                  | refused, retry   | release     | -                  | refused, retry   | refused              | refused                | refused
//! accepted check                 | refused          | confirmed   | refused            | refused          | refused              | refused                | refused
//! lost code request              | outstanding      | processed   | not processed      | outstanding      | outstanding          | outstanding            | outstanding
//! drain's look                   | not sent / as is | as is       | as is              | as is            | as is                | outstanding: re-chain  | as is
//! ```
//!
//! The SENT probe, the tip guard, the block recheck and the shift release read by this module: a
//! superseded request is an answer that is behind; `OwnRuledOut` — the probe waits as for an answer
//! that is behind, the guard blocks with a cause of its own; `OwnUndecided` — the probe waits, the
//! guard defers, the recheck writes nothing; `OwnNeverOwed` =F, with a Critical row. By every other
//! place those four are read as foreign, and none of them reads both the content and the number by
//! the rule above:
//!
//! - held resolver, delivery retry, lost code request, drain's look compare content alone: an id of
//!   ours over a content that is nothing of ours is foreign to them;
//! - the rest compare numbers, some of them also the content of our own tip: an unknown id over
//!   another content of ours is foreign to them, and an id of ours over the content of another of
//!   ours is the id's.

use sqlx::{SqliteConnection, SqlitePool};

use super::boot_phase::last_chk_content_hash;
use super::last_chk_probe::ProbeOutcome;
use crate::db::models::enums::DocType;
use crate::db::models::ids::DocumentId;
use crate::db::repositories::chain_seed_transitions::{
    latest_seed_transition, SOURCE_T112, SOURCE_T112_CONFIRMED_LATE,
};
use crate::db::repositories::fiscal_documents::{self, NEVER_OWED_SQL};
use crate::db::types::DbDocumentId;
use crate::services::offline_sync::offline_code_replenish::{
    lost_request_on, newest_accepted_lnd, outstanding_ambiguity_on,
};
use crate::services::write_path::error_routing::{route_dps_error, RetryClass};
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::{CheckAck, CheckSignBlob};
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
    /// Any other definite code of the tax service. [`ask`] always has the code. `None` comes from
    /// the older constructors only: the wrapper kept no code ([`ProbeOutcome::Unexpected`]), or the
    /// error is our own (`Internal`, `QueryNotSupported`), which today is no "says nothing" either.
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

/// **The one question**: "what is the latest check of this register?" (`lastChk`), and its answer
/// with nothing lost — the code of a refusal and the content of every check are kept. The request is
/// the one [`super::last_chk_probe::probe`] and `DpsChannel::by_server_fiscal_no` send. One call, no
/// retry; never inside a write transaction.
///
/// It lives here and not beside those two: they return types of their own, which lose what [`Raw`]
/// keeps.
pub async fn ask(channel: &dyn DpsChannel, fn_sign: &CheckSignBlob) -> Raw {
    ask_whole(channel, fn_sign).await.raw
}

/// [`ask`]'s answer with what [`Raw`] leaves out, for a place that stores the check as evidence or
/// tells a person what was said. Nothing here is read a second time: the meaning is `raw`'s.
#[derive(Debug)]
pub struct Asked {
    pub raw: Raw,
    /// The error's text; `None` — a check, or "no document of this register", or an answer a caller
    /// passed on without its words.
    pub words: Option<String>,
    /// The reply itself; `None` — an answer a caller passed on as a [`Raw`].
    pub reply: Option<Result<CheckAck, DpsError>>,
}

/// [`ask`], with the reply and the error's text kept. One call, as [`ask`].
pub async fn ask_whole(channel: &dyn DpsChannel, fn_sign: &CheckSignBlob) -> Asked {
    let reply = channel.last_chk(fn_sign).await;
    let (raw, words) = match &reply {
        Ok(ack) => (Raw::check(&ack.id, &ack.data_sign), None),
        Err(err) => (
            Raw::of_error(err),
            match err {
                DpsError::NotFound => None,
                DpsError::Transport(text) | DpsError::Decode(text) => Some(text.clone()),
                other => Some(other.to_string()),
            },
        ),
    };
    Asked {
        raw,
        words,
        reply: Some(reply),
    }
}

impl Asked {
    /// An answer the caller has as a [`Raw`] only.
    pub fn without_words(raw: Raw) -> Self {
        Self {
            raw,
            words: None,
            reply: None,
        }
    }

    /// The returned check, when one came back that is not "no document of this register".
    pub fn check(&self) -> Option<&CheckAck> {
        match (&self.raw, &self.reply) {
            (Raw::Check { .. }, Some(Ok(ack))) => Some(ack),
            _ => None,
        }
    }

    /// The returned check for the two helpers that take a probe's outcome and judge a check by its
    /// content (`boot_phase::held_by_newer_chain_check`,
    /// `offline_code_replenish::settle_with_latest_check`).
    pub fn as_probe(&self) -> Option<ProbeOutcome> {
        self.check().map(|ack| ProbeOutcome::Mismatch {
            actual_id: ack.id.clone(),
            data_sign: ack.data_sign.clone(),
        })
    }

    /// The id of the check that came back; `None` — no check, or a check without one.
    pub fn shown_id(&self) -> Option<&str> {
        Some(self.check_id()).filter(|id| !id.trim().is_empty())
    }

    /// [`Asked::shown_id`] as it came; `""` — no check.
    pub fn check_id(&self) -> &str {
        match &self.raw {
            Raw::Check { id, .. } => id,
            _ => "",
        }
    }

    /// Why nothing was learnt, for a person: the error's words, else what the answer was.
    pub fn reason(&self) -> String {
        if let Raw::Check { id, .. } = &self.raw {
            return format!(
                "the tax service's latest check (id {id:?}) cannot be opened, and its id is none \
                 of ours"
            );
        }
        self.words
            .clone()
            .unwrap_or_else(|| format!("{:?}", self.raw))
    }
}

impl Raw {
    /// An error of the `lastChk` call itself.
    fn of_error(err: &DpsError) -> Self {
        match err {
            DpsError::NotFound => Self::Empty,
            DpsError::Transport(_) => Self::NoAnswer,
            // Our own side, nothing was asked. The gRPC channel's `lastChk` answers neither:
            // `QueryNotSupported` is `query_by_local_identity`'s alone, `Internal` a test double's
            // with nothing scripted.
            DpsError::Internal(_) | DpsError::QueryNotSupported(_) => Self::NoAnswer,
            DpsError::Decode(_) => Self::SaysNothing(Why::Undecodable),
            DpsError::RemoteStatus { .. } => Self::SaysNothing(Why::CallStatus),
            // `by_server_fiscal_no`'s own, never `lastChk`'s: a check whose content is not here.
            DpsError::ServerFiscalIdMismatch { actual_id, .. } => Self::Check {
                id: actual_id.clone(),
                content: Content::Unopenable,
            },
            // The tax service answered with a code. The class is the one the probe gives the same
            // error (`last_chk_probe::unexpected`).
            DpsError::Server { code, .. }
            | DpsError::Indeterminate { code, .. }
            | DpsError::Authorization { code, .. } => {
                if route_dps_error(err, DocType::Sell, true).retry_class
                    == RetryClass::TransientRetry
                {
                    Self::SaysNothing(Why::Code(*code))
                } else {
                    Self::Refused { code: Some(*code) }
                }
            }
        }
    }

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
        match result {
            Ok(ack) => Ok(Self::check(&ack.id, &ack.data_sign)),
            Err(DpsError::ServerFiscalIdMismatch { actual_id, .. }) => Err(ContentNotKept {
                actual_id: actual_id.clone(),
            }),
            // As the places that hold such a result read it today; [`ask`] says `NoAnswer`.
            Err(DpsError::Internal(_) | DpsError::QueryNotSupported(_)) => {
                Ok(Self::Refused { code: None })
            }
            Err(err) => Ok(Self::of_error(err)),
        }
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

impl Subject {
    /// **The one way to ask about a document of ours**: the document `document_id` as it stands in
    /// the ledger now. One whose content hash the ledger does not have (it was never signed, or a
    /// damaged ledger lost it) is found by its number alone: no content hashes to zeros.
    pub async fn of_document(pool: &SqlitePool, document_id: DocumentId) -> sqlx::Result<Self> {
        #[allow(clippy::type_complexity)]
        let (lnd, number, content, previous): (
            i64,
            Option<String>,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
        ) = sqlx::query_as(
            "SELECT lnd, server_fiscal_no, unsigned_xml_sha256, previous_hash \
             FROM fiscal_documents WHERE document_id = ?",
        )
        .bind(DbDocumentId(document_id))
        .fetch_one(pool)
        .await?;
        Ok(Self::Document {
            lnd,
            server_fiscal_no: number.filter(|n| !n.is_empty()),
            unsigned_xml_sha256: content.map(hash32).transpose()?.unwrap_or_default(),
            previous_hash: previous.map(hash32).transpose()?,
        })
    }

    /// The same document under the number a person says it has (a ruling "accepted").
    pub fn under_the_number(mut self, number: &str) -> Self {
        if let Self::Document {
            server_fiscal_no, ..
        } = &mut self
        {
            *server_fiscal_no = Some(number.to_string()).filter(|n| !n.is_empty());
        }
        self
    }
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
    /// One of the above, or a lost one, with a later document of ours the tax service has taken: an
    /// answer that shows it is behind.
    Superseded,
}

/// What the tax service last took before the subject.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Before {
    /// Nothing: the subject is the register's first element. For the tip: the ledger holds no
    /// submitted document and no seed witness.
    Nothing,
    Element(ChainElement),
    /// Not known: the ledger records nothing before the subject and yet holds an earlier issued
    /// document; or not looked up; or the subject is
    /// the tip of a register with a history.
    #[default]
    Unknown,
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
    pub before: Before,
    /// The first `lnd` above the subject when the subject has none itself (a request, the tip).
    pub above_from: i64,
    /// The register's newest submitted document. Read for the tip only.
    pub newest_submitted: Option<OwnDocument>,
    /// `fiscal_documents::delivered_chain_tip_unsigned_xml_sha256`. Read for an opened check only.
    pub delivered_tip: Option<Hash>,
}

impl Ours {
    /// The document of ours the check is, whatever the reading: by its content, else by its number;
    /// `None` — a code request, a seed taken over, nothing of ours, or no check.
    pub fn returned_document(&self) -> Option<&OwnDocument> {
        match (&self.same_content, self.request) {
            (Some(doc), _) => Some(doc),
            (None, Some(_)) => None,
            (None, None) => self.named.as_ref(),
        }
    }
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
    /// The tax service holds no document of this register. `nothing_before`: and none is known to
    /// have been taken before the subject ([`Before::Nothing`]) — it is what the tax service holds
    /// before the register's first element. Otherwise the answer contradicts the ledger.
    Empty {
        nothing_before: bool,
    },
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
    /// It is another document of ours that, by the ledger, was never owed to the tax service
    /// (`NEVER_OWED_SQL`: `ABORTED`, `CANCELLED`, `REJECTED` without a number) — and it holds it.
    OwnNeverOwed {
        lnd: i64,
    },
    /// None of the above.
    Foreign,
}

impl Reading {
    /// The tax service could not be asked, or its answer says nothing: one case for every place.
    pub fn is_no_answer(self) -> bool {
        matches!(self, Self::NoAnswer | Self::SaysNothing(_))
    }

    /// The answer is older than what the ledger proves the tax service has taken: "no document"
    /// although something stands before the subject, an older document of ours, a code request with
    /// a later document of ours taken after it. To be asked again; it says nothing for or against
    /// the subject.
    pub fn is_behind(self) -> bool {
        matches!(
            self,
            Self::Empty {
                nothing_before: false
            } | Self::OwnBehind { .. }
                | Self::OwnRequest {
                    state: RequestState::Superseded
                }
        )
    }

    /// The kind of the reading, for the rows of the places.
    pub fn name(self) -> &'static str {
        match self {
            Self::NoAnswer => "no_answer",
            Self::SaysNothing(_) => "says_nothing",
            Self::Refused { .. } => "refused",
            Self::Empty { .. } => "empty",
            Self::This => "this",
            Self::Predecessor => "predecessor",
            Self::OwnBehind { .. } => "own_behind",
            Self::OwnLater { .. } => "own_later",
            Self::OwnRequest { .. } => "own_request",
            Self::OwnRuledOut { .. } => "own_ruled_out",
            Self::OwnUndecided { .. } => "own_undecided",
            Self::OwnNeverOwed { .. } => "own_never_owed",
            Self::Foreign => "foreign",
        }
    }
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
}

/// What `raw` says about `subject`, given what the ledger knows (`ours`). Pure; the order of the
/// rules is the module's header.
pub fn read(raw: &Raw, subject: &Subject, ours: &Ours) -> Reading {
    let check = match raw {
        Raw::NoAnswer => return Reading::NoAnswer,
        Raw::SaysNothing(why) => return Reading::SaysNothing(*why),
        Raw::Refused { code } => return Reading::Refused { code: *code },
        Raw::Empty => {
            return Reading::Empty {
                nothing_before: ours.before == Before::Nothing,
            }
        }
        Raw::Check { id, content } => Shown::new(id, content),
    };
    let by_content = check.hash.and_then(|hash| by_content(hash, subject, ours));
    let by_number = || {
        check
            .number
            .and_then(|number| by_number(number, subject, ours))
    };
    match by_content.or_else(by_number) {
        Some(reading) => reading,
        None if check.hash.is_some() => Reading::Foreign,
        None => Reading::SaysNothing(Why::Unopenable),
    }
}

/// The reading of a check with this content; `None` — it is nothing of ours.
fn by_content(hash: Hash, subject: &Subject, ours: &Ours) -> Option<Reading> {
    let is_our_tip = ours.delivered_tip == Some(hash);
    let is_subject = match subject {
        Subject::Document {
            unsigned_xml_sha256: own,
            ..
        }
        | Subject::Request { sha256: own, .. } => *own == hash,
        Subject::Tip => is_our_tip,
    };
    if is_subject {
        return Some(Reading::This);
    }
    if predecessor(subject, ours).is_some_and(|before| before.hash == hash) {
        return Some(Reading::Predecessor);
    }
    match &ours.same_content {
        Some(doc) => Some(of_document(doc, subject, ours, is_our_tip)),
        None => ours.request.map(|state| Reading::OwnRequest { state }),
    }
}

/// The reading of a check with this id and no content of ours; `None` — it names nothing of ours.
fn by_number(number: &str, subject: &Subject, ours: &Ours) -> Option<Reading> {
    let is_subject = matches!(subject, Subject::Document { server_fiscal_no: Some(own), .. }
        if own == number);
    if is_subject {
        return Some(Reading::This);
    }
    if predecessor(subject, ours).is_some_and(|b| b.server_fiscal_no.as_deref() == Some(number)) {
        return Some(Reading::Predecessor);
    }
    // Its content is not our tip's: nothing of ours has it.
    ours.named
        .as_ref()
        .map(|doc| of_document(doc, subject, ours, false))
}

/// What stands before the subject, when it is known. The tip has no predecessor.
fn predecessor<'a>(subject: &Subject, ours: &'a Ours) -> Option<&'a ChainElement> {
    match &ours.before {
        Before::Element(before) if *subject != Subject::Tip => Some(before),
        _ => None,
    }
}

/// The reading of a check that is the document `doc` of ours, not the subject's predecessor.
fn of_document(doc: &OwnDocument, subject: &Subject, ours: &Ours, is_our_tip: bool) -> Reading {
    let lnd = doc.lnd;
    // The asker may not know the number the ledger has on the subject's own row.
    let is_subject = match subject {
        Subject::Document { lnd: own, .. } => *own == lnd,
        Subject::Request { .. } => false,
        Subject::Tip => ours.newest_submitted.as_ref().is_some_and(|d| d.lnd == lnd),
    };
    if is_subject {
        return Reading::This;
    }
    match doc.standing {
        Standing::RuledOut => Reading::OwnRuledOut { lnd },
        Standing::Undecided => Reading::OwnUndecided { lnd },
        Standing::NeverOwed => Reading::OwnNeverOwed { lnd },
        Standing::Alive if lnd < above_from(subject, ours) => Reading::OwnBehind { lnd },
        Standing::Alive => Reading::OwnLater { lnd, is_our_tip },
    }
}

/// A check whose id and whose content name different things.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Disagreement {
    /// The `lnd` of the document of ours the id names.
    pub by_number: Option<i64>,
    /// What of ours has the content.
    pub by_content: Option<ByContent>,
    pub kind: DisagreementKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByContent {
    Document { lnd: i64 },
    Request,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisagreementKind {
    /// The id is one document's of ours, the content another's, or a code request's. Read by the
    /// content.
    IdOursContentOther,
    /// The id names nothing of ours, the content is a document of ours that has ANOTHER number.
    /// Read by the content.
    IdUnknownContentOurs,
    /// The id is a document's of ours, the content no document and no request of ours. Read by the
    /// id.
    IdOursContentUnknown,
}

/// Do the check's id and its content name different things? [`read`] answers by one of them; this
/// says that there was another. `None` for a check without an id or that does not open, and where
/// the id is simply new to us: a code request, and a document we have no number for, are always
/// shown under an id we do not know. Pure.
pub fn disagreement(raw: &Raw, ours: &Ours) -> Option<Disagreement> {
    let Raw::Check { id, content } = raw else {
        return None;
    };
    let check = Shown::new(id, content);
    let (number, _) = (check.number?, check.hash?);
    let by_number = ours.named.as_ref().map(|d| d.lnd);
    let same_content = ours.same_content.as_ref();
    let its_number = same_content.and_then(|d| d.server_fiscal_no.as_deref());
    if its_number == Some(number) {
        return None;
    }
    let by_content = match same_content {
        Some(d) => Some(ByContent::Document { lnd: d.lnd }),
        None => ours.request.map(|_| ByContent::Request),
    };
    let kind = match (by_number, by_content) {
        (Some(_), Some(_)) => DisagreementKind::IdOursContentOther,
        (Some(_), None) => DisagreementKind::IdOursContentUnknown,
        (None, Some(_)) if its_number.is_some() => DisagreementKind::IdUnknownContentOurs,
        (None, _) => return None,
    };
    Some(Disagreement {
        by_number,
        by_content,
        kind,
    })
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

/// What the ledger of `fiscal_number` knows about the check in `raw` and about `subject`; about the
/// subject alone when the answer is "no document of this register"; nothing, without a read, for
/// any other answer without a check, and for a check that is the subject beyond doubt
/// ([`is_plainly_the_subject`]). Several short reads on the caller's connection, no transaction
/// of its own.
pub async fn gather(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    subject: &Subject,
    raw: &Raw,
) -> sqlx::Result<Ours> {
    let mut ours = Ours::default();
    match raw {
        Raw::NoAnswer | Raw::SaysNothing(_) | Raw::Refused { .. } => return Ok(ours),
        Raw::Empty => {}
        Raw::Check { id, content } => {
            let check = Shown::new(id, content);
            if is_plainly_the_subject(&check, subject) {
                return Ok(ours);
            }
            if let Some(number) = check.number {
                ours.named = document_with_number(conn, fiscal_number, number).await?;
            }
            if let Some(hash) = check.hash {
                ours.same_content = document_with_content(conn, fiscal_number, &hash).await?;
                ours.request = request_state(conn, fiscal_number, &hash).await?;
                ours.delivered_tip = fiscal_documents::delivered_chain_tip_unsigned_xml_sha256_on(
                    &mut *conn,
                    fiscal_number,
                )
                .await?
                .map(hash32)
                .transpose()?;
            }
        }
    }
    match subject {
        Subject::Document {
            lnd, previous_hash, ..
        } => {
            (ours.before, _) = before(conn, fiscal_number, *previous_hash, *lnd).await?;
        }
        Subject::Request { sha256, built_on } => {
            // A request nobody recorded has no place: any issued document may stand before it.
            let place = recorded_request(conn, fiscal_number, sha256)
                .await?
                .map_or(i64::MAX, |r| r.above_from);
            let next_lnd;
            (ours.before, next_lnd) = before(conn, fiscal_number, *built_on, place).await?;
            ours.above_from = match ours.before {
                // Where it was built is not recorded: nothing is claimed to stand above it.
                Before::Element(_) => next_lnd.unwrap_or(i64::MAX),
                // Built at genesis: every document of ours stands above it.
                Before::Nothing | Before::Unknown => 0,
            };
        }
        Subject::Tip => {
            let newest =
                fiscal_documents::last_submitted_server_fiscal_no(&mut *conn, fiscal_number)
                    .await?;
            let witness = latest_seed_transition(&mut *conn, fiscal_number).await?;
            if newest.is_none() && witness.is_none() {
                ours.before = Before::Nothing;
            }
            if let Some(number) = newest {
                ours.newest_submitted = document_with_number(conn, fiscal_number, &number).await?;
            }
            let submitted = ours.newest_submitted.as_ref().map_or(0, |d| d.lnd + 1);
            let witnessed = witness.map_or(0, |(_seed, lnd_at_write)| lnd_at_write);
            ours.above_from = submitted.max(witnessed);
        }
    }
    Ok(ours)
}

/// The check is the document asked about under its own number, its content the document's too or not
/// to be opened: [`Reading::This`], and no [`disagreement`], whatever the ledger holds. The answer to
/// nearly every online receipt — read without a statement, because the look-ups by number and by
/// content go through every document of the register.
fn is_plainly_the_subject(check: &Shown<'_>, subject: &Subject) -> bool {
    match subject {
        Subject::Document {
            server_fiscal_no: Some(own),
            unsigned_xml_sha256,
            ..
        } => {
            check.number == Some(own.as_str())
                && check.hash.is_none_or(|hash| hash == *unsigned_xml_sha256)
        }
        _ => false,
    }
}

/// What the tax service last took before the element at `place` (its `lnd`, or the first `lnd` after
/// a request) chained on `previous_hash` (`fiscal_documents::last_taken_before`), and the first
/// `lnd` after it, when the ledger holds it.
///
/// `last_taken_before` answers "genesis" from the recorded hash alone. Whether that is "nothing" is
/// asked of the ledger (`fiscal_documents::exists_issued_before`): an issued document below the
/// element that claims genesis contradicts it. That element is the last superseded document passed
/// over on the way back, or the asked one when none was.
async fn before(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    previous_hash: Option<Hash>,
    place: i64,
) -> sqlx::Result<(Before, Option<i64>)> {
    let taken = fiscal_documents::last_taken_before(
        &mut *conn,
        fiscal_number,
        previous_hash.map(|h| h.to_vec()),
    )
    .await?;
    let Some(hash) = taken.hash.map(hash32).transpose()? else {
        let first = taken.passed.last().map_or(place, |(_, lnd)| *lnd);
        let contradicted =
            fiscal_documents::exists_issued_before(&mut *conn, fiscal_number, first).await?;
        let before = if contradicted {
            Before::Unknown
        } else {
            Before::Nothing
        };
        return Ok((before, None));
    };
    if let Some(doc) = document_with_content(conn, fiscal_number, &hash).await? {
        let element = ChainElement {
            hash,
            server_fiscal_no: doc.server_fiscal_no,
        };
        return Ok((Before::Element(element), Some(doc.lnd + 1)));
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
    Ok((Before::Element(element), next_lnd))
}

/// A code request of ours as the ledger records it.
struct RecordedRequest {
    /// `None` — its answer was lost, and no witness says the tax service holds it.
    witness: Option<RequestState>,
    /// The first `lnd` above it: every document below it was issued before the request.
    above_from: i64,
}

/// What became of the code request with this content; `None` — no request of ours, or a lost one
/// that was settled as "not processed" with nothing taken above it.
async fn request_state(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    hash: &Hash,
) -> sqlx::Result<Option<RequestState>> {
    let Some(request) = recorded_request(conn, fiscal_number, hash).await? else {
        return Ok(None);
    };
    if newest_accepted_lnd(&mut *conn, fiscal_number).await? >= Some(request.above_from) {
        return Ok(Some(RequestState::Superseded));
    }
    if request.witness.is_some() {
        return Ok(request.witness);
    }
    Ok(outstanding_ambiguity_on(conn, fiscal_number)
        .await?
        .filter(|a| a.request_sha256 == *hash)
        .map(|_| RequestState::Outstanding))
}

/// The code request with this content: its witness (the seed moved to it), else the record of its
/// lost answer.
async fn recorded_request(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    hash: &Hash,
) -> sqlx::Result<Option<RecordedRequest>> {
    let witness: Option<(String, i64)> = sqlx::query_as(
        "SELECT source, lnd_at_write FROM chain_seed_transitions \
         WHERE fiscal_number = ? AND new_seed = ? AND source IN (?, ?) \
         ORDER BY rowid DESC LIMIT 1",
    )
    .bind(fiscal_number)
    .bind(&hash[..])
    .bind(SOURCE_T112)
    .bind(SOURCE_T112_CONFIRMED_LATE)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((source, lnd_at_write)) = witness {
        return Ok(Some(RecordedRequest {
            witness: Some(if source == SOURCE_T112 {
                RequestState::Granted
            } else {
                RequestState::ConfirmedLate
            }),
            above_from: lnd_at_write,
        }));
    }
    let lost = lost_request_on(conn, fiscal_number, hash).await?;
    Ok(lost.map(|lost| RecordedRequest {
        witness: None,
        // The rule `outstanding_ambiguity` lets go of a request by.
        above_from: lost.accepted_lnd.map_or(0, |lnd| lnd + 1),
    }))
}

/// The document of ours that carries `number`, in ANY state (`submitted_below_lnd_with_number`
/// sees only the submitted ones).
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
            before: Before::Element(ChainElement {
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
            (
                Raw::Empty,
                Reading::Empty {
                    nothing_before: false,
                },
            ),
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

    /// "No document of this register" is what is expected only where nothing is known to stand
    /// before the subject; "not known" is not "nothing".
    #[test]
    fn empty_says_whether_anything_stands_before() {
        let known = Before::Element(ChainElement {
            hash: PREV,
            server_fiscal_no: None,
        });
        for (before, nothing_before) in [
            (Before::Nothing, true),
            (Before::Unknown, false),
            (known, false),
        ] {
            let ours = Ours {
                before,
                ..Ours::default()
            };
            for subject in [document(None), request(), Subject::Tip] {
                assert_eq!(
                    read(&Raw::Empty, &subject, &ours),
                    Reading::Empty { nothing_before },
                    "{subject:?} {ours:?}"
                );
            }
        }
    }

    /// Both are looked at: the content first, the number when the content is nothing of ours. (The
    /// test's name is older than the rule.)
    #[test]
    fn a_candidate_is_matched_by_number_first_and_by_content_without_one() {
        let rows = [
            // (the check, the subject has a number, is it the subject)
            (check("N5", opened(SUBJECT)), true, true),
            (check("N5", opened(OTHER)), true, true),
            (check("N5", Content::Unopenable), true, true),
            (check("N5", opened(PREV)), true, false),
            (check("X9", opened(SUBJECT)), true, true),
            (check("X9", opened(OTHER)), true, false),
            (check("A4", opened(SUBJECT)), true, true),
            (check("", opened(SUBJECT)), true, true),
            (check(" ", opened(SUBJECT)), true, true),
            (check("X9", opened(SUBJECT)), false, true),
            (check("X9", opened(OTHER)), false, false),
            (check("X9", Content::Unopenable), false, false),
        ];
        // What stands before the subject has a number of its own, "A4".
        let ours = Ours {
            before: Before::Element(ChainElement {
                hash: PREV,
                server_fiscal_no: Some("A4".into()),
            }),
            ..Ours::default()
        };
        for (raw, numbered, is_subject) in rows {
            let got = read(&raw, &document(numbered.then_some("N5")), &ours);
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

    /// The subject's content under a number that is not the subject's: the subject, whether or not
    /// the ledger's row was looked up. (The test's name is older than the rule.)
    #[test]
    fn the_subjects_content_under_another_number_is_foreign() {
        let row = Ours {
            same_content: Some(own(5, None, SUBJECT, Standing::Alive)),
            ..Ours::default()
        };
        for ours in [row, Ours::default()] {
            assert_eq!(
                read(&check("X9", opened(SUBJECT)), &document(Some("N5")), &ours),
                Reading::This
            );
        }
    }

    /// The tip has no predecessor, even if the facts carry one.
    #[test]
    fn the_tip_has_no_predecessor() {
        let ours = Ours {
            before: Before::Element(ChainElement {
                hash: OTHER,
                server_fiscal_no: Some("A4".into()),
            }),
            ..Ours::default()
        };
        for shown in [check("X9", opened(OTHER)), check("A4", opened(SUBJECT))] {
            assert_eq!(read(&shown, &Subject::Tip, &ours), Reading::Foreign);
        }
        for shown in [check("X9", opened(OTHER)), check("A4", opened([0x11; 32]))] {
            assert_eq!(read(&shown, &request(), &ours), Reading::Predecessor);
        }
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

    /// A document never owed to the tax service, which the tax service nevertheless names, reads as
    /// itself wherever it stands, never as foreign. (The test's name is older than the rule.)
    #[test]
    fn a_never_owed_document_is_foreign() {
        for lnd in [4, 9] {
            let ours = Ours {
                same_content: Some(own(lnd, None, OTHER, Standing::NeverOwed)),
                above_from: 8,
                ..Ours::default()
            };
            for subject in [document(Some("N5")), request(), Subject::Tip] {
                assert_eq!(
                    read(&check("X9", opened(OTHER)), &subject, &ours),
                    Reading::OwnNeverOwed { lnd },
                    "{subject:?}"
                );
            }
        }
    }

    /// Where the id and the content name different things, and where the id is only new to us.
    #[test]
    fn a_disagreement_is_said_and_a_new_id_is_none() {
        use DisagreementKind::*;
        let named = || Some(own(3, Some("N3"), PREV, Standing::Alive));
        let numbered = |number| Some(own(4, number, OTHER, Standing::Alive));
        let shown = |id| check(id, opened(OTHER));
        let request = Some(RequestState::Granted);
        let document = |lnd| Some(ByContent::Document { lnd });
        for (what, raw, named, same_content, request, expected) in [
            (
                "two documents",
                shown("N3"),
                named(),
                numbered(Some("N4")),
                None,
                Some((Some(3), document(4), IdOursContentOther)),
            ),
            (
                "the content has no number yet",
                shown("N3"),
                named(),
                numbered(None),
                None,
                Some((Some(3), document(4), IdOursContentOther)),
            ),
            (
                "the content is a request",
                shown("N3"),
                named(),
                None,
                request,
                Some((Some(3), Some(ByContent::Request), IdOursContentOther)),
            ),
            (
                "the content is nothing of ours",
                shown("N3"),
                named(),
                None,
                None,
                Some((Some(3), None, IdOursContentUnknown)),
            ),
            (
                "the id is nothing of ours",
                shown("X9"),
                None,
                numbered(Some("N4")),
                None,
                Some((None, document(4), IdUnknownContentOurs)),
            ),
            (
                "they agree",
                shown("N4"),
                numbered(Some("N4")),
                numbered(Some("N4")),
                None,
                None,
            ),
            (
                "a number we do not have yet",
                shown("X9"),
                None,
                numbered(None),
                None,
                None,
            ),
            ("a request", shown("X9"), None, None, request, None),
            ("foreign", shown("X9"), None, None, None, None),
            ("no id", shown(""), None, numbered(Some("N4")), None, None),
            (
                "unopenable",
                check("N3", Content::Unopenable),
                named(),
                None,
                None,
                None,
            ),
            ("no check", Raw::Empty, None, None, None, None),
        ] {
            let ours = Ours {
                named,
                same_content,
                request,
                ..Ours::default()
            };
            assert_eq!(
                disagreement(&raw, &ours).map(|d| (d.by_number, d.by_content, d.kind)),
                expected,
                "{what}"
            );
        }
    }

    /// A hash of another length is a damaged ledger, not "no hash".
    #[test]
    fn a_hash_of_another_length_is_an_error() {
        assert_eq!(hash32(vec![7; 32]).unwrap(), [7; 32]);
        assert!(hash32(vec![7; 31]).is_err());
    }
}
