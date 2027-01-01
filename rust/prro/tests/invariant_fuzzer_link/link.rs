//! The link lane's link: ONE object of the case in front of the realistic simulated tax server.
//!
//! **The server** is the one that already exists — `PeerLedger` with `ServerRules::REALISTIC`
//! (`tests/common/scripted_dps.rs`), one per register over one `KeyShiftRegistry`, each behind its
//! own `ScriptedDps` with `lastChk` answered from the peer. It lives for the whole case: the
//! gateway's restarts and kills do not touch it. The lane scripts no answer: a request that reaches
//! the server is handed to it with an accepting reply, which the server's rules turn into their
//! own refusal when the document breaks one (the chain check refuses an exact copy `-12` naming the
//! server's own tip); an online document is given a fresh number, an offline one its own offline
//! number.
//!
//! **The link** decides whether a request arrives and whether its answer comes back. It counts the
//! case's wire calls (every register, every kind) and, per call, by its state:
//!
//! | state | reachability check | `status_rro` | `lastChk` | a document send / a codes request |
//! |---|---|---|---|---|
//! | `Up` | yes | the server's answer | the server's answer | reaches the server; its answer comes back |
//! | `Refused` | no | fails, never left | fails, never left | fails, never left (`scripted_connect_failure_observation`: the transport's `LocalHandshakeFailure`); nothing reaches the server |
//! | `Silent` | no | no answer | no answer | no answer (`Transport`, the call started); nothing reaches the server |
//! | `HalfOpen` | yes | the server's answer | no answer | no answer; nothing reaches the server |
//!
//! [`LinkChannel::drop_at`] — the link is `Up` until the n-th wire call from now; that call's
//! request reaches the server iff `took` (for a question `took` means nothing: the answer is lost);
//! its answer is lost; the link is `Silent` from that call on.
//!
//! [`LinkChannel::refuse_at`] — the lane's EXTENSION of the design's table: the link is `Up`
//! until the n-th wire call from now; that call cannot open its connection (never left) and the
//! link is `Refused` from that call on. Without it no send can be never-left while the gateway
//! believes the tax service reachable (`Refused` makes the reachability check say no before any
//! send), and the design's §6 asks for a never-left drain send and a never-left online sale.
//!
//! [`LinkChannel::kill_at`] — at the n-th wire call from now the gateway's process dies at that
//! call: its request reaches the server iff `took` (and the link lets it), then the call panics
//! with [`Killed`]. The harness catches the panic at the step's boundary, drops the whole gateway
//! and boots it again. Why a panic and not the main fuzzer's hang hook (park the call, drop the
//! step's future): the ingress write path runs in a task DETACHED from the request
//! (`runtime/ingress/inline_binding.rs`, `fiscalize`), so dropping the request's future leaves the
//! write path parked in the call, holding the App (and its process lock) — no restart could follow.
//! The panic unwinds the very future that made the call, the detached task's included (`fiscalize`
//! resumes the task's panic in the caller): nothing of the dead process runs after that call.
//!
//! **The request for offline codes** is answered by the server from its own state
//! (`PeerLedger::process_code_request`): the register's whole unused stock, topped up to the size
//! asked for (`ServerRules::unused_code_stock`) — so an answer mostly repeats codes the register
//! has — and the server's tip moves exactly when the request reached it, whether or not the answer
//! comes back. The three marks
//! above count it as any call; [`LinkChannel::on_codes`] sets them on the NEXT codes request,
//! whichever call that is ([`CodesFault`]). Every request is logged ([`CodesCall`]).
//!
//! [`LinkChannel::set_read_fault`] — the "read answers" lane's: the service's answer to the next
//! questions about one register is broken ([`super::read_fault`]). It is applied after the link:
//! a question the link did not carry is not answered at all and does not use the fault up.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use prro::services::offline_sync::auto_entry::DpsReachability;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    scripted_observation, scripted_raw_observation, CheckAck, CheckEnvelope, CheckSignBlob,
    OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::{AuthorizationKind, DpsError};
use prro::transports::dps::raw_reply::RawSendObservation;

use super::read_fault::{self, FaultKind, ReadEvent, ReadFault};
use crate::common::scripted_dps::{KeyShiftRegistry, PeerLedger, ScriptedDps, ServerRules};
use crate::lane::session_end::EndSend;

/// The panic payload of a killed process (see [`LinkChannel::kill_at`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Killed;

/// The state of the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    Up,
    Refused,
    Silent,
    HalfOpen,
}

/// The phase of the calls a person's read-only action makes (`OperatorAction::writes_nothing`).
pub const READ_ONLY_ACTION: &str = "operator, read-only";

/// The phase of the calls a person's `deregister` makes: the one action whose question may end in
/// the verdict.
pub const DEREGISTRATION: &str = "operator, deregister";

/// The kind of a wire call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CallKind {
    Send,
    LastChk,
    Status,
    Codes,
    /// The registration question (`infoRro`), in a case of the registration part.
    Info,
    Other,
}

/// What the tax service's books say of one register (the registration part's cases).
#[derive(Debug, Clone, Copy, Default)]
struct Book {
    /// Taken off for good: every call is answered `-13`.
    struck: bool,
    /// A glitch: so many answers more are `-13`, then normal again.
    glitch: usize,
    /// The glitch is the registration question's alone.
    questions_only: bool,
}

/// One answer to the registration question, and the register when it was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    pub fn_id: String,
    pub registered: bool,
    /// The lane's clock at the answer: the rounds' time and the case's own.
    pub at_secs: u64,
    pub phase: &'static str,
    pub before: BeforeReading,
}

/// The register as the production's rules look at it, read from the ledger by the lane's own words.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct BeforeReading {
    pub mode: String,
    /// A delivery nobody has resolved rests.
    pub unresolved: bool,
    /// An offline session is alive.
    pub session: bool,
}

/// What the link does with one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Serve,
    /// No answer; the request reached the server or not.
    NoAnswer {
        reaches: bool,
    },
    /// The connection could not be opened: nothing left.
    NeverLeft,
    /// The process dies at this call; the request reached the server or not.
    Kill {
        reaches: bool,
    },
}

#[derive(Debug)]
struct LinkInner {
    state: LinkState,
    calls: usize,
    drop_at: Option<(usize, bool)>,
    refuse_at: Option<usize>,
    kill_at: Option<(usize, bool)>,
    /// The mark on the next request for offline codes.
    on_codes: Option<CodesFault>,
    /// The kill of `on_codes` takes the link down with it (no other kill does).
    down_after_a_kill: bool,
    kills: usize,
    drops: usize,
}

/// What happens to the next request for offline codes (see [`LinkChannel::on_codes`]): the drop,
/// refuse and kill marks, set on that call instead of on the n-th one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodesFault {
    /// Its answer is lost, the link `Silent` from it on (as [`LinkChannel::drop_at`]).
    Drop { took: bool },
    /// It cannot open its connection, the link `Refused` from it on (as [`LinkChannel::refuse_at`]).
    Refuse,
    /// The process dies at it (as [`LinkChannel::kill_at`]).
    Kill { took: bool },
}

/// One request for offline codes, as the link and the server saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodesCall {
    pub fn_id: String,
    pub fate: Fate,
    /// It reached the server.
    pub reached: bool,
    /// The server's refusal code (`None`: not reached, or codes given).
    pub refused: Option<i32>,
    /// How many codes the server gave.
    pub given: usize,
    /// The codes it gave, whether or not they came back to the register.
    pub codes: Vec<String>,
    /// The hash of the request's signed content.
    pub hash: Option<[u8; 32]>,
    /// `node_state.shift_state` of the register when it was asked.
    pub shift_state: String,
    /// What the gateway was doing ([`LinkChannel::set_phase`]).
    pub phase: &'static str,
    /// The register when it was asked, but for the shift.
    pub at: AskedAt,
}

/// A register at the moment of its request for codes, read from the ledger by the lane's own words.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct AskedAt {
    pub mode: String,
    /// Its offline documents not delivered yet.
    pub undelivered: i64,
    /// Its documents on the wire, or held after it.
    pub in_flight: i64,
    /// The codes no document took.
    pub free: i64,
    /// Its requests since its latest adoption, this one among them; 0 — never adopted.
    pub since_adoption: i64,
    /// The automation's row before the one of this request.
    pub row_before: Option<String>,
}

impl CodesCall {
    /// The server processed it and the register did not learn so.
    pub fn taken_unanswered(&self) -> bool {
        self.reached && self.refused.is_none() && self.fate != Fate::Served
    }

    /// The codes came back to the register.
    pub fn answered(&self) -> bool {
        self.fate == Fate::Served && self.refused.is_none()
    }
}

/// One document's sends as the link saw them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Attempts {
    /// Every send of it.
    pub wire: usize,
    /// Sends that reached the server or whose answer was lost (all but those that could not
    /// connect) — G3's count.
    pub delivered_or_lost: usize,
}

/// What happened to one wire call, for the lane's reach counters (`fn_id` from the envelope or
/// the `fn_sign`; `hash` the content hash of a sent document; `phase` what the gateway was doing,
/// as the lane last named it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkEvent {
    pub kind: CallKind,
    pub fate: Fate,
    pub fn_id: Option<String>,
    pub hash: Option<[u8; 32]>,
    pub phase: &'static str,
}

/// A wire call's fate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// The server answered and the answer came back.
    Served,
    /// The answer was lost at a drop mark (the request taken or not).
    Dropped,
    /// No answer (`Silent` / `HalfOpen`).
    Unanswered,
    /// The connection could not be opened.
    NeverLeft,
    /// The process died at this call.
    Killed,
}

/// One register's server: the realistic peer behind a `ScriptedDps`.
struct Server {
    dps: ScriptedDps,
    peer: Arc<PeerLedger>,
    next_online: Mutex<u64>,
}

/// The link and the servers behind it (see the module docs).
pub struct LinkChannel {
    inner: Mutex<LinkInner>,
    servers: HashMap<String, Server>,
    attempts: Mutex<HashMap<[u8; 32], Attempts>>,
    /// Calls by kind that the server answered.
    served: Mutex<HashMap<CallKind, usize>>,
    /// What the gateway is doing, as the lane names it (for the events).
    phase: Mutex<&'static str>,
    /// Every call's fate since the lane last took them.
    events: Mutex<Vec<LinkEvent>>,
    /// The case's database, for the read events' before / after.
    pool: SqlitePool,
    /// "No document" in the production client's shape instead of the double's `Err(NotFound)`.
    as_production: AtomicBool,
    /// The registers' read faults.
    read_faults: Mutex<HashMap<String, ReadFault>>,
    /// The broken answers kept for one asker's next `lastChk` ([`LinkChannel::break_answer_to`]).
    kept_for: Mutex<Vec<(&'static str, FaultKind)>>,
    /// The distorted questions since the lane last took them; a window without its `after` is open.
    reads: Mutex<Vec<ReadEvent>>,
    /// The requests for offline codes since the lane last took them.
    codes_calls: Mutex<Vec<CodesCall>>,
    /// The offline codes whose answer came back to the register (and the ones it began with).
    codes_arrived: Mutex<HashMap<String, Vec<String>>>,
    /// The tax service's books of the registers; `None` — the case has no registration part, and
    /// `infoRro` is not answered.
    books: Mutex<Option<HashMap<String, Book>>>,
    /// The answers to the registration question since the lane last took them.
    readings: Mutex<Vec<Reading>>,
    /// The sends refused `-13` since the lane last took them: the register and the document.
    refused_sends: Mutex<Vec<(String, Option<[u8; 32]>)>>,
    /// How many of a register's next ENDs are refused, and with what code.
    refuse_ends: Mutex<HashMap<String, (usize, i32)>>,
    /// The document (hex) of a register to be refused the next time it is sent.
    refuse_document: Mutex<HashMap<String, String>>,
    /// The documents so refused since the lane last took them: the register and the document.
    refused_documents: Mutex<Vec<(String, String)>>,
    /// The calls made with an END since the lane last took them.
    ends: Mutex<Vec<EndSend>>,
    /// How far the rounds have moved the clock, and when the case began.
    passed_secs: AtomicU64,
    began: Instant,
}

/// `sha256` of a signed document's content (the document's `unsigned_xml_sha256`).
pub fn content_hash(check_sign: &[u8]) -> Option<[u8; 32]> {
    let content = prro_crypto::cms::signed_data::extract_econtent(check_sign).ok()?;
    Some(Sha256::digest(&content).into())
}

impl LinkChannel {
    /// The link (up) in front of one realistic server per register of `registers`
    /// (`(fiscal number, its one cashier)`), the servers sharing one key registry. `pool` is a
    /// pool of the case's database the servers read the outgoing document from.
    pub fn new(pool: &SqlitePool, registers: &[(String, String)]) -> Arc<Self> {
        let keys = KeyShiftRegistry::new();
        let servers = registers
            .iter()
            .map(|(fn_id, cashier)| {
                let peer = PeerLedger::new(pool.clone(), fn_id.clone());
                peer.set_server_rules(ServerRules::REALISTIC);
                peer.share_key_registry(keys.clone());
                peer.set_primary_signer(cashier);
                let dps =
                    ScriptedDps::new(Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)))
                        .with_peer(peer.clone());
                dps.answer_last_chk_from_peer();
                (
                    fn_id.clone(),
                    Server {
                        dps,
                        peer,
                        next_online: Mutex::new(0),
                    },
                )
            })
            .collect();
        Arc::new(LinkChannel {
            inner: Mutex::new(LinkInner {
                state: LinkState::Up,
                calls: 0,
                drop_at: None,
                refuse_at: None,
                kill_at: None,
                on_codes: None,
                down_after_a_kill: false,
                kills: 0,
                drops: 0,
            }),
            servers,
            attempts: Mutex::new(HashMap::new()),
            served: Mutex::new(HashMap::new()),
            phase: Mutex::new("start"),
            events: Mutex::new(Vec::new()),
            pool: pool.clone(),
            as_production: AtomicBool::new(false),
            read_faults: Mutex::new(HashMap::new()),
            kept_for: Mutex::new(Vec::new()),
            reads: Mutex::new(Vec::new()),
            codes_calls: Mutex::new(Vec::new()),
            codes_arrived: Mutex::new(HashMap::new()),
            books: Mutex::new(None),
            readings: Mutex::new(Vec::new()),
            refused_sends: Mutex::new(Vec::new()),
            refuse_ends: Mutex::new(HashMap::new()),
            refuse_document: Mutex::new(HashMap::new()),
            refused_documents: Mutex::new(Vec::new()),
            ends: Mutex::new(Vec::new()),
            passed_secs: AtomicU64::new(0),
            began: Instant::now(),
        })
    }

    // ── the registration (see `lane::registration`) ───────────────────────────────

    /// From now on the tax service answers the registration question.
    pub fn answer_about_registration(&self) {
        *self.books.lock().unwrap() = Some(HashMap::new());
    }

    /// The tax service takes the register off its books: every call of it is answered `-13`.
    pub fn strike_off(&self, fn_id: &str) {
        let mut books = self.books.lock().unwrap();
        let books = books.as_mut().expect("a case of the registration part");
        books.entry(fn_id.to_string()).or_default().struck = true;
    }

    /// The next `answers` of the register's calls (`questions_only`: of the registration question)
    /// are `-13`, then normal; 0 — the glitch is over.
    pub fn glitch(&self, fn_id: &str, answers: usize, questions_only: bool) {
        let mut books = self.books.lock().unwrap();
        let books = books.as_mut().expect("a case of the registration part");
        let book = books.entry(fn_id.to_string()).or_default();
        book.glitch = answers;
        book.questions_only = questions_only;
    }

    /// Is this call, which reached the tax service, answered `-13`? A glitch's answer is used up.
    fn not_registered(&self, fn_id: &str, kind: CallKind) -> bool {
        let mut books = self.books.lock().unwrap();
        match books.as_mut().and_then(|b| b.get_mut(fn_id)) {
            None => false,
            Some(book) if book.struck => true,
            Some(book) => {
                let hit = book.glitch > 0 && (!book.questions_only || kind == CallKind::Info);
                book.glitch -= usize::from(hit);
                hit
            }
        }
    }

    /// `secs` have passed for the lane.
    pub fn time_passes(&self, secs: u64) {
        self.passed_secs.fetch_add(secs, Ordering::SeqCst);
    }

    /// The lane's clock now, as [`Reading::at_secs`] tells it.
    pub fn now_secs(&self) -> u64 {
        self.passed_secs.load(Ordering::SeqCst) + self.began.elapsed().as_secs()
    }

    /// How many answers to the registration question wait to be taken, and the last of them.
    pub fn readings_so_far(&self) -> (usize, Option<Reading>) {
        let readings = self.readings.lock().unwrap();
        (readings.len(), readings.last().cloned())
    }

    /// The answers to the registration question since the last call of this.
    pub fn take_readings(&self) -> Vec<Reading> {
        std::mem::take(&mut *self.readings.lock().unwrap())
    }

    /// The sends refused `-13` since the last call of this.
    pub fn take_refused_sends(&self) -> Vec<(String, Option<[u8; 32]>)> {
        std::mem::take(&mut *self.refused_sends.lock().unwrap())
    }

    // ── the session's END (see `lane::session_end`) ─────────────────────────────────

    /// The register's next `answers` ENDs sent for the first time are refused `code`; 0 — no more.
    pub fn refuse_ends(&self, fn_id: &str, answers: usize, code: i32) {
        let mut ends = self.refuse_ends.lock().unwrap();
        ends.insert(fn_id.to_string(), (answers, code));
    }

    /// The calls made with an END since the last call of this.
    pub fn take_ends(&self) -> Vec<EndSend> {
        std::mem::take(&mut *self.ends.lock().unwrap())
    }

    /// The refusal of this document, if it is an END to be refused and the call is `served`; every
    /// call with an END is noted, whatever becomes of it.
    async fn end_refused(&self, fn_id: &str, hash: Option<[u8; 32]>, served: bool) -> Option<i32> {
        let hash = hash?;
        let doc_type: Option<String> = sqlx::query_scalar(
            "SELECT doc_type FROM fiscal_documents \
             WHERE fiscal_number = ? AND unsigned_xml_sha256 = ?",
        )
        .bind(fn_id)
        .bind(hash.to_vec())
        .fetch_optional(&self.pool)
        .await
        .unwrap();
        doc_type.filter(|t| t == "OFFLINE_SESSION_END")?;
        let first = self.attempts(&hash).wire == 1;
        let refused = match self.refuse_ends.lock().unwrap().get_mut(fn_id) {
            Some((left, code)) if served && first && *left > 0 => {
                *left -= 1;
                Some(*code)
            }
            _ => None,
        };
        self.ends.lock().unwrap().push(EndSend {
            fn_id: fn_id.to_string(),
            hash,
            at_secs: self.passed_secs.load(Ordering::SeqCst) + self.began.elapsed().as_secs(),
            phase: *self.phase.lock().unwrap(),
            refused,
        });
        refused
    }

    // ── a document of the backlog (see `lane::boundary`) ────────────────────────────

    /// The register's document `document_id` (hex) is refused the next time it is sent and the
    /// answer comes back, once; `None` — no more.
    pub fn refuse_document(&self, fn_id: &str, document_id: Option<String>) {
        let mut marks = self.refuse_document.lock().unwrap();
        match document_id {
            Some(id) => marks.insert(fn_id.to_string(), id),
            None => marks.remove(fn_id),
        };
    }

    /// The register's document still to be refused.
    pub fn to_be_refused(&self, fn_id: &str) -> Option<String> {
        self.refuse_document.lock().unwrap().get(fn_id).cloned()
    }

    /// The documents refused since the last call of this.
    pub fn take_refused_documents(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.refused_documents.lock().unwrap())
    }

    /// The refusal of this document, if it is the one marked; the mark is used up. By its id: a
    /// re-chain changes its hash.
    async fn document_refused(&self, fn_id: &str, hash: Option<[u8; 32]>) -> Option<i32> {
        let marked = self.to_be_refused(fn_id)?;
        let sent: Option<String> = sqlx::query_scalar(
            "SELECT lower(hex(document_id)) FROM fiscal_documents \
             WHERE fiscal_number = ? AND unsigned_xml_sha256 = ?",
        )
        .bind(fn_id)
        .bind(hash?.to_vec())
        .fetch_optional(&self.pool)
        .await
        .unwrap();
        sent.filter(|id| *id == marked).map(|id| {
            self.refuse_document(fn_id, None);
            let met = (fn_id.to_string(), id);
            self.refused_documents.lock().unwrap().push(met);
            crate::lane::boundary::REFUSED
        })
    }

    // ── the offline codes ──────────────────────────────────────────────────────────

    /// The register's pool begins with `codes`: its server gave them, the register has them.
    pub fn begins_with_codes(&self, fn_id: &str, codes: &[String]) {
        self.peer(fn_id).gave_codes_before(codes);
        self.arrived(fn_id, codes);
    }

    fn arrived(&self, fn_id: &str, codes: &[String]) {
        let mut arrived = self.codes_arrived.lock().unwrap();
        let of = arrived.entry(fn_id.to_string()).or_default();
        of.extend(codes.iter().cloned());
    }

    /// The codes the register has been given, answer after answer (one whose answer was lost is not
    /// here): a code comes as often as an answer carried it.
    pub fn codes_arrived(&self, fn_id: &str) -> Vec<String> {
        let arrived = self.codes_arrived.lock().unwrap();
        arrived.get(fn_id).cloned().unwrap_or_default()
    }

    /// The requests for offline codes since the last call of this.
    pub fn take_codes_calls(&self) -> Vec<CodesCall> {
        std::mem::take(&mut *self.codes_calls.lock().unwrap())
    }

    /// `fault` happens to the next request for offline codes, whichever register's. A drop or a
    /// refusal: the link is `Up` until then. The mark waits for that request — a kill too, unlike
    /// [`Self::kill_at`]'s — until the link's state is next set.
    pub fn on_codes(&self, fault: CodesFault) {
        let mut inner = self.inner.lock().unwrap();
        if !matches!(fault, CodesFault::Kill { .. }) {
            inner.state = LinkState::Up;
            inner.drop_at = None;
            inner.refuse_at = None;
        }
        inner.on_codes = Some(fault);
    }

    // ── the read fault (the "read answers" lane; see `read_fault`) ─────────────────

    /// From now on a register the server holds no document of is answered as production's client
    /// would answer: OK with an empty id (the double's own answer is `Err(NotFound)`).
    pub fn speak_as_production(&self) {
        self.as_production.store(true, Ordering::SeqCst);
    }

    /// The next `calls` questions of `fn_id` that `kind` applies to are answered broken. Gives the
    /// fault it replaces.
    pub fn set_read_fault(&self, fn_id: &str, kind: FaultKind, calls: usize) -> Option<ReadFault> {
        self.read_faults.lock().unwrap().insert(
            fn_id.to_string(),
            ReadFault {
                kind,
                calls_left: calls,
                used: 0,
            },
        )
    }

    /// The next `lastChk` `caller` (one of [`read_fault::callers`]) asks is answered under `kind`,
    /// whoever else is told the truth before it. For the directed tests (one register); a fault of
    /// [`Self::set_read_fault`] waits meanwhile.
    pub fn break_answer_to(&self, caller: &'static str, kind: FaultKind) {
        self.kept_for.lock().unwrap().push((caller, kind));
    }

    /// The broken answers of [`Self::break_answer_to`] nobody has asked for yet.
    pub fn answers_kept(&self) -> usize {
        self.kept_for.lock().unwrap().len()
    }

    /// The register's live read fault.
    pub fn read_fault(&self, fn_id: &str) -> Option<ReadFault> {
        let faults = self.read_faults.lock().unwrap();
        faults.get(fn_id).copied().filter(|f| f.calls_left > 0)
    }

    /// The all-clear: no read fault left. Gives the ones that were (used up or not).
    pub fn clear_read_faults(&self) -> Vec<ReadFault> {
        let mut faults = self.read_faults.lock().unwrap();
        faults.drain().map(|(_, f)| f).collect()
    }

    /// The fault this question is answered under, one of its calls used.
    fn use_read_fault(&self, fn_id: &str, call: CallKind) -> Option<FaultKind> {
        let peer = &self.servers.get(fn_id)?.peer;
        let (latest, session_open) = (peer.latest_check(), peer.server_session_open());
        let mut kept = self.kept_for.lock().unwrap();
        if call == CallKind::LastChk && !kept.is_empty() {
            let asker = read_fault::caller_of();
            let at = (kept.iter()).position(|(caller, kind)| {
                asker.as_ref() == Ok(caller) && kind.applies(call, latest.as_ref(), session_open)
            });
            if let Some(at) = at {
                return Some(kept.remove(at).1);
            }
        }
        let mut faults = self.read_faults.lock().unwrap();
        let fault = faults.get_mut(fn_id)?;
        if fault.calls_left == 0 || !fault.kind.applies(call, latest.as_ref(), session_open) {
            return None;
        }
        fault.calls_left -= 1;
        fault.used += 1;
        Some(fault.kind)
    }

    /// Log a question answered under `kind` and open its window.
    async fn open_read(&self, fn_id: &str, kind: FaultKind, distorted: bool, said_nothing: bool) {
        let caller = match read_fault::caller_of() {
            Ok(name) => name,
            Err(stack) => panic!("LANE BUG: an asker the lane does not know: {stack}"),
        };
        // Said into the same log the gateway says its reading into (`tax_answer_rows`).
        tracing::debug!(target: "read_fault", asker = caller, "a broken answer");
        let before = read_fault::snapshot(&self.pool, fn_id).await;
        self.reads.lock().unwrap().push(ReadEvent {
            fn_id: fn_id.to_string(),
            kind,
            caller,
            distorted,
            said_nothing,
            names_the_predecessor: false,
            before,
            after: None,
            died: false,
            rows: Vec::new(),
            phase: *self.phase.lock().unwrap(),
            answered: None,
        });
    }

    /// Close the open windows: what their askers did is what the ledger shows now. Called at EVERY
    /// wire call, whichever register's: the audit rows of a window are not told apart by register,
    /// and the gateway's loops go through the registers one after another — by the next register's
    /// first call the last one's asker is done.
    pub async fn close_reads(&self) {
        let open: Vec<(usize, String, i64)> = self
            .reads
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(_, e)| e.after.is_none() && !e.died)
            .map(|(i, e)| (i, e.fn_id.clone(), e.before.audit))
            .collect();
        for (i, fn_id, from) in open {
            let after = read_fault::snapshot(&self.pool, &fn_id).await;
            let rows = sqlx::query_as(
                "SELECT audit_id, event_type, severity FROM audit_log \
                 WHERE audit_id > ? AND audit_id <= ? ORDER BY audit_id",
            )
            .bind(from)
            .bind(after.audit)
            .fetch_all(&self.pool)
            .await
            .unwrap();
            let mut reads = self.reads.lock().unwrap();
            reads[i].rows = rows;
            reads[i].after = Some(after);
        }
    }

    /// The distorted questions since the last call of this.
    pub fn take_reads(&self) -> Vec<ReadEvent> {
        std::mem::take(&mut *self.reads.lock().unwrap())
    }

    /// The process dies at this call: its open windows never close (what the next process does is
    /// not what their askers did).
    fn die(&self) -> ! {
        for e in self.reads.lock().unwrap().iter_mut() {
            e.died |= e.after.is_none();
        }
        std::panic::panic_any(Killed)
    }

    /// Name what the gateway is doing now (a POS request, a loop's pass, a start).
    pub fn set_phase(&self, phase: &'static str) {
        *self.phase.lock().unwrap() = phase;
    }

    /// The calls' fates since the last call of this.
    pub fn take_events(&self) -> Vec<LinkEvent> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }

    /// How many calls are logged since [`Self::take_events`], and the ones after the first `from`.
    pub fn events_so_far(&self) -> usize {
        self.events.lock().unwrap().len()
    }

    pub fn events_after(&self, from: usize) -> Vec<LinkEvent> {
        self.events.lock().unwrap()[from..].to_vec()
    }

    pub fn state(&self) -> LinkState {
        self.inner.lock().unwrap().state
    }

    /// `LinkDown(kind)` / `LinkUp`: the link is now `state`; a pending drop is cleared.
    pub fn set(&self, state: LinkState) {
        let mut inner = self.inner.lock().unwrap();
        inner.state = state;
        inner.drop_at = None;
        inner.refuse_at = None;
        inner.on_codes = None;
    }

    /// `RefuseAt{n}` (the lane's extension of the design's table, see `lane::Op::RefuseAt`): the
    /// link is `Up` until the `n`-th wire call from now; that call cannot open its connection
    /// (a send: the never-left evidence; nothing reaches the server), and the link is `Refused`
    /// from that call on.
    pub fn refuse_at(&self, n: usize) {
        let mut inner = self.inner.lock().unwrap();
        inner.state = LinkState::Up;
        inner.drop_at = None;
        let at = inner.calls + n.max(1) - 1;
        inner.refuse_at = Some(at);
    }

    /// `DropAt{n, took}`: the link is `Up` until the `n`-th wire call from now (1 = the next).
    pub fn drop_at(&self, n: usize, took: bool) {
        let mut inner = self.inner.lock().unwrap();
        inner.state = LinkState::Up;
        inner.refuse_at = None;
        let at = inner.calls + n.max(1) - 1;
        inner.drop_at = Some((at, took));
    }

    /// Does the link go down (`Refused`) with the kill at the codes request ([`CodesFault::Kill`]) —
    /// the PC restarts without the link?
    pub fn down_after_a_codes_kill(&self, down: bool) {
        self.inner.lock().unwrap().down_after_a_kill = down;
    }

    /// Whether a drop mark is still waiting for its call.
    pub fn drop_pending(&self) -> bool {
        self.inner.lock().unwrap().drop_at.is_some()
    }

    /// `Kill{n, took}`: the process dies at the `n`-th wire call from now (1 = the next).
    pub fn kill_at(&self, n: usize, took: bool) {
        let mut inner = self.inner.lock().unwrap();
        let at = inner.calls + n.max(1) - 1;
        inner.kill_at = Some((at, took));
    }

    /// Clear a kill mark that did not fire (the step made fewer calls).
    pub fn disarm_kill(&self) {
        self.inner.lock().unwrap().kill_at = None;
    }

    pub fn kill_armed(&self) -> bool {
        self.inner.lock().unwrap().kill_at.is_some()
    }

    /// Wire calls of the case so far.
    pub fn calls(&self) -> usize {
        self.inner.lock().unwrap().calls
    }

    /// Kills / drops that fired so far.
    pub fn kills(&self) -> usize {
        self.inner.lock().unwrap().kills
    }

    pub fn drops(&self) -> usize {
        self.inner.lock().unwrap().drops
    }

    /// The reachability check of the automatic offline entry, read from the state.
    pub fn reachable(&self) -> bool {
        matches!(self.state(), LinkState::Up | LinkState::HalfOpen)
    }

    /// The register's server.
    pub fn peer(&self, fn_id: &str) -> Arc<PeerLedger> {
        self.servers[fn_id].peer.clone()
    }

    /// The sends the link saw of the document with content hash `hash`.
    pub fn attempts(&self, hash: &[u8; 32]) -> Attempts {
        self.attempts
            .lock()
            .unwrap()
            .get(hash)
            .copied()
            .unwrap_or_default()
    }

    /// Calls of `kind` the server answered (the answer may still have been lost at a drop).
    pub fn served(&self, kind: CallKind) -> usize {
        self.served.lock().unwrap().get(&kind).copied().unwrap_or(0)
    }

    fn count_served(&self, kind: CallKind) {
        *self.served.lock().unwrap().entry(kind).or_insert(0) += 1;
    }

    /// One wire call: count it, decide its fate and log it. The lock is released before the
    /// caller acts.
    fn on_call(&self, kind: CallKind, fn_id: Option<String>, hash: Option<[u8; 32]>) -> Verdict {
        let (verdict, fate) = self.decide(kind);
        let phase = *self.phase.lock().unwrap();
        self.events.lock().unwrap().push(LinkEvent {
            kind,
            fate,
            fn_id,
            hash,
            phase,
        });
        verdict
    }

    fn decide(&self, kind: CallKind) -> (Verdict, Fate) {
        let mut inner = self.inner.lock().unwrap();
        let n = inner.calls;
        inner.calls += 1;
        let state = inner.state;
        let mut codes_kill = false;
        if kind == CallKind::Codes {
            // The mark on this very call is the same mark, set now.
            match inner.on_codes.take() {
                Some(CodesFault::Kill { took }) => {
                    codes_kill = true;
                    inner.kill_at = Some((n, took));
                }
                Some(CodesFault::Drop { took }) => inner.drop_at = Some((n, took)),
                Some(CodesFault::Refuse) => inner.refuse_at = Some(n),
                None => {}
            }
        }
        if let Some((at, took)) = inner.kill_at {
            if at == n {
                inner.kill_at = None;
                inner.kills += 1;
                if codes_kill && std::mem::take(&mut inner.down_after_a_kill) {
                    inner.state = LinkState::Refused;
                }
                let reaches = took && passes(state, kind);
                return (Verdict::Kill { reaches }, Fate::Killed);
            }
        }
        if let Some((at, took)) = inner.drop_at {
            if at == n {
                inner.drop_at = None;
                inner.drops += 1;
                inner.state = LinkState::Silent;
                let reaches = took && passes(state, kind);
                return (Verdict::NoAnswer { reaches }, Fate::Dropped);
            }
        }
        if inner.refuse_at == Some(n) {
            inner.refuse_at = None;
            inner.drops += 1;
            inner.state = LinkState::Refused;
            return (Verdict::NeverLeft, Fate::NeverLeft);
        }
        match state {
            LinkState::Up => (Verdict::Serve, Fate::Served),
            LinkState::Refused => (Verdict::NeverLeft, Fate::NeverLeft),
            LinkState::Silent => (Verdict::NoAnswer { reaches: false }, Fate::Unanswered),
            LinkState::HalfOpen if kind == CallKind::Status => (Verdict::Serve, Fate::Served),
            LinkState::HalfOpen => (Verdict::NoAnswer { reaches: false }, Fate::Unanswered),
        }
    }

    fn server_of(&self, fn_id: &str) -> Result<&Server, DpsError> {
        self.servers
            .get(fn_id)
            .ok_or_else(|| DpsError::Internal(format!("link: no server for register {fn_id}")))
    }

    /// The register a signed `fn_sign` names (its content is the fiscal number).
    fn register_of(fn_sign: &CheckSignBlob) -> Option<String> {
        let content = prro_crypto::cms::signed_data::extract_econtent(&fn_sign.0).ok()?;
        String::from_utf8(content).ok()
    }

    /// Hand the document to its register's server: an accepting reply, turned by the server's
    /// rules into their refusal when it breaks one. A register it does not know is refused first.
    async fn deliver(
        &self,
        envelope: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        if self.not_registered(&envelope.rro_fn, CallKind::Send) {
            let refused = (envelope.rro_fn, content_hash(&envelope.check_sign));
            self.refused_sends.lock().unwrap().push(refused);
            not_registered_reply()
        } else {
            scripted_observation(self.accept(envelope).await)
        }
    }

    async fn accept(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let server = self.server_of(&envelope.rro_fn)?;
        let id = if envelope.id_offline.is_empty() {
            let mut next = server.next_online.lock().unwrap();
            *next += 1;
            format!("SIM-{}-{}", envelope.rro_fn, *next)
        } else {
            envelope.id_offline.clone()
        };
        server.dps.push_send(Ok(CheckAck {
            id,
            id_sign: vec![],
            data_sign: vec![0xDE; 64],
        }));
        server.dps.send_chk(envelope).await
    }

    /// One document send through the link.
    async fn send(
        &self,
        envelope: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        self.close_reads().await;
        let hash = content_hash(&envelope.check_sign);
        let verdict = self.on_call(CallKind::Send, Some(envelope.rro_fn.clone()), hash);
        if let Some(hash) = hash {
            let mut attempts = self.attempts.lock().unwrap();
            let a = attempts.entry(hash).or_default();
            a.wire += 1;
            if verdict != Verdict::NeverLeft {
                a.delivered_or_lost += 1;
            }
        }
        let served = verdict == Verdict::Serve;
        let end_refused = self.end_refused(&envelope.rro_fn, hash, served).await;
        let refused = match end_refused {
            None if served => self.document_refused(&envelope.rro_fn, hash).await,
            end => end,
        };
        match verdict {
            Verdict::Serve => {
                self.count_served(CallKind::Send);
                match refused {
                    Some(code) => refused_reply(code, "stub: the document is refused"),
                    None => self.deliver(envelope).await,
                }
            }
            Verdict::NoAnswer { reaches } => {
                if reaches {
                    self.count_served(CallKind::Send);
                    let _ = self.deliver(envelope).await;
                }
                scripted_observation(Err(DpsError::Transport(
                    "link: no answer (the call started)".into(),
                )))
            }
            Verdict::NeverLeft => {
                prro::transports::dps::grpc::scripted_connect_failure_observation()
            }
            Verdict::Kill { reaches } => {
                if reaches {
                    self.count_served(CallKind::Send);
                    let _ = self.deliver(envelope).await;
                }
                self.die()
            }
        }
    }

    /// A question (not a send) about register `fn_id`: `Ok` — ask the server; `Err` — the link's
    /// failure.
    fn question(&self, kind: CallKind, fn_id: Option<String>) -> Result<(), DpsError> {
        match self.on_call(kind, fn_id, None) {
            Verdict::Serve => {
                self.count_served(kind);
                Ok(())
            }
            Verdict::NoAnswer { .. } => Err(DpsError::Transport(
                "link: no answer (the call started)".into(),
            )),
            Verdict::NeverLeft => Err(DpsError::Transport(
                "link: the connection could not be opened (nothing was sent)".into(),
            )),
            Verdict::Kill { .. } => self.die(),
        }
    }
}

/// `-13` to a call whose answer is a check, read by production's own decoder.
fn not_registered_reply() -> (Result<CheckAck, DpsError>, RawSendObservation) {
    refused_reply(-13, "stub: no such register")
}

/// A refusal with `code`, read by production's own decoder.
fn refused_reply(code: i32, why: &str) -> (Result<CheckAck, DpsError>, RawSendObservation) {
    scripted_raw_observation(prro::transports::dps::gen::CheckResponse {
        id: String::new(),
        status: code,
        id_sign: vec![],
        data_sign: vec![],
        error_message: why.into(),
    })
}

/// `-13` to `statusRro` / `infoRro` (`dps::dto`).
fn not_registered_error() -> DpsError {
    DpsError::Authorization {
        code: -13,
        kind: AuthorizationKind::FiscalNumberNotRegistered,
        message: "stub: no such register".into(),
    }
}

/// Whether a request in link state `state` would get to the server at all (a kill or a drop at
/// that call takes it only if the link let it through).
fn passes(state: LinkState, kind: CallKind) -> bool {
    match state {
        LinkState::Up => true,
        LinkState::HalfOpen => kind == CallKind::Status,
        LinkState::Refused | LinkState::Silent => false,
    }
}

#[async_trait]
impl DpsChannel for LinkChannel {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.send(envelope).await.0
    }

    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        self.send(envelope).await
    }

    async fn last_chk(&self, fn_sign: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        let fn_id = Self::register_of(fn_sign);
        self.close_reads().await;
        self.question(CallKind::LastChk, fn_id.clone())?;
        let fn_id =
            fn_id.ok_or_else(|| DpsError::Decode("link: fn_sign names no register".into()))?;
        if self.not_registered(&fn_id, CallKind::LastChk) {
            not_registered_reply().0?;
        }
        let server = self.server_of(&fn_id)?;
        let truth = match server.dps.last_chk(fn_sign).await {
            Err(DpsError::NotFound) if self.as_production.load(Ordering::SeqCst) => {
                read_fault::truthful(None)
            }
            answered => answered,
        };
        let Some(kind) = self.use_read_fault(&fn_id, CallKind::LastChk) else {
            return truth;
        };
        let latest = server.peer.latest_check();
        let given = read_fault::last_chk_under(kind, latest.as_ref(), |k| {
            server.peer.check_accepted_ago(k)
        });
        let distorted = !read_fault::same_check(&given, &truth);
        let said_nothing = matches!(&given, Ok(a) if a.id.is_empty());
        self.open_read(&fn_id, kind, distorted, said_nothing).await;
        if let Ok(told) = &given {
            let issues = server.peer.wire_issues();
            let mut reads = self.reads.lock().unwrap();
            let asked = reads.last_mut().expect("the question just logged");
            asked.names_the_predecessor = asked.held_stands_on(&issues, &told.id);
        }
        given
    }

    async fn ping(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.question(CallKind::Other, Some(envelope.rro_fn))?;
        Err(DpsError::Transport("link: ping is not modelled".into()))
    }

    async fn status_rro(&self, fn_sign: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        let fn_id = Self::register_of(fn_sign);
        self.close_reads().await;
        self.question(CallKind::Status, fn_id.clone())?;
        let fn_id =
            fn_id.ok_or_else(|| DpsError::Decode("link: fn_sign names no register".into()))?;
        if self.not_registered(&fn_id, CallKind::Status) {
            Err(not_registered_error())?;
        }
        let server = self.server_of(&fn_id)?;
        // The server answers from its own state (rule 4); the scripted leaf only says "answered".
        server.dps.push_status(Ok(StatusSnapshot {
            open_shift: false,
            online: true,
            last_signer: String::new(),
        }));
        let truth = server.dps.status_rro(fn_sign).await?;
        let Some(kind) = self.use_read_fault(&fn_id, CallKind::Status) else {
            return Ok(truth);
        };
        let said_online = truth.online;
        let given = read_fault::status_under(kind, truth);
        let distorted = !matches!(&given, Ok(s) if s.online == said_online);
        self.open_read(&fn_id, kind, distorted, false).await;
        given
    }

    async fn info_rro(&self, fn_sign: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        let fn_id = Self::register_of(fn_sign);
        if self.books.lock().unwrap().is_none() {
            self.question(CallKind::Other, fn_id.clone())?;
            Err(DpsError::Transport("link: no operator list".into()))?;
        }
        self.question(CallKind::Info, fn_id.clone())?;
        let fn_id =
            fn_id.ok_or_else(|| DpsError::Decode("link: fn_sign names no register".into()))?;
        let before: BeforeReading = sqlx::query_as(
            "SELECT mode, \
                EXISTS (SELECT 1 FROM delivery_reservation r \
                        WHERE r.fiscal_number = n.fiscal_number \
                          AND (r.state IN ('RESERVED_NOT_STARTED', 'CALL_STARTED') \
                               OR (r.state = 'OUTCOME_OBSERVED' \
                                   AND r.apply_state = 'PENDING_APPLY'))) \
                  AS unresolved, \
                EXISTS (SELECT 1 FROM offline_sessions s WHERE s.fiscal_number = n.fiscal_number \
                          AND s.state IN ('OPENING', 'OPEN', 'DRAINING')) AS session \
             FROM node_state n WHERE fiscal_number = ?",
        )
        .bind(&fn_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DpsError::Internal(format!("link: the register when it asked: {e}")))?;
        let registered = !self.not_registered(&fn_id, CallKind::Info);
        let at_secs = self.now_secs();
        self.readings.lock().unwrap().push(Reading {
            fn_id,
            registered,
            at_secs,
            phase: *self.phase.lock().unwrap(),
            before,
        });
        if !registered {
            Err(not_registered_error())?;
        }
        Ok(RroInfo {
            status_rro: 1,
            open_shift: true,
            online: true,
            last_signer: "stub".into(),
            name: "stub".into(),
            name_to: "stub".into(),
            addr: "stub".into(),
            single_tax: false,
            offline_allowed: true,
            add_num: 0,
            pn: String::new(),
            operators: Vec::new(),
            tins: String::new(),
            lnum: 1,
            name_pay: String::new(),
        })
    }

    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        self.close_reads().await;
        let fn_id = envelope.rro_fn.clone();
        let shift_state: String =
            sqlx::query_scalar("SELECT shift_state FROM node_state WHERE fiscal_number = ?")
                .bind(&fn_id)
                .fetch_one(&self.pool)
                .await
                .map_err(|e| DpsError::Internal(format!("link: the register's row: {e}")))?;
        let phase = *self.phase.lock().unwrap();
        let at: AskedAt = sqlx::query_as(
            "SELECT mode, \
                (SELECT COUNT(*) FROM fiscal_documents d WHERE d.fiscal_number = n.fiscal_number \
                   AND offline_fiscal_no IS NOT NULL \
                   AND state IN ('OFFLINE_LOCAL_ACK', 'ERROR_RETRYABLE')) AS undelivered, \
                (SELECT COUNT(*) FROM fiscal_documents d WHERE d.fiscal_number = n.fiscal_number \
                   AND state = 'SENDING') AS in_flight, \
                (SELECT COUNT(*) FROM offline_codes c WHERE c.fiscal_number = n.fiscal_number \
                   AND consumed_at IS NULL) AS free, \
                (SELECT COUNT(*) FROM audit_log a WHERE a.entity_id = n.fiscal_number \
                   AND event_type = 'OFFLINE_CODES_REQUEST_INTENT' \
                   AND audit_id > (SELECT MAX(audit_id) FROM audit_log \
                                   WHERE entity_id = n.fiscal_number \
                                     AND event_type = 'REGISTER_ADOPTED_FROM_TAX_SERVICE')) \
                  AS since_adoption, \
                (SELECT event_type FROM audit_log a WHERE a.entity_id = n.fiscal_number \
                   AND entity_type = 'offline_code_replenish' \
                 ORDER BY audit_id DESC LIMIT 1 OFFSET 1) AS row_before \
             FROM node_state n WHERE fiscal_number = ?",
        )
        .bind(&fn_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DpsError::Internal(format!("link: the register when it asked: {e}")))?;
        let hash = content_hash(&envelope.check_sign);
        let verdict = self.on_call(CallKind::Codes, Some(fn_id.clone()), hash);
        let (reached, fate) = match verdict {
            Verdict::Serve => (true, Fate::Served),
            Verdict::NoAnswer { reaches } => (reaches, Fate::Unanswered),
            Verdict::NeverLeft => (false, Fate::NeverLeft),
            Verdict::Kill { reaches } => (reaches, Fate::Killed),
        };
        let answered = if reached {
            self.count_served(CallKind::Codes);
            if self.not_registered(&fn_id, CallKind::Codes) {
                Some(Err(not_registered_reply().0.expect_err("a refusal")))
            } else {
                let peer = self.server_of(&fn_id)?.peer.clone();
                Some(peer.process_code_request(envelope.check_sign))
            }
        } else {
            None
        };
        self.codes_calls.lock().unwrap().push(CodesCall {
            fn_id: fn_id.clone(),
            fate,
            reached,
            refused: match &answered {
                Some(Err(DpsError::Server { code, .. } | DpsError::Authorization { code, .. })) => {
                    Some(*code)
                }
                Some(Err(e)) => panic!("LANE BUG: the server could not read a codes request: {e}"),
                _ => None,
            },
            given: match &answered {
                Some(Ok(answer)) => answer.codes.len(),
                _ => 0,
            },
            codes: match &answered {
                Some(Ok(answer)) => answer.codes.clone(),
                _ => Vec::new(),
            },
            hash,
            shift_state,
            phase,
            at,
        });
        match (verdict, answered) {
            (Verdict::Kill { .. }, _) => self.die(),
            (Verdict::Serve, Some(answer)) => {
                if let Ok(given) = &answer {
                    self.arrived(&fn_id, &given.codes);
                }
                answer
            }
            (Verdict::NeverLeft, _) => {
                Err(prro::transports::dps::grpc::scripted_connect_failure_of_a_code_request())
            }
            _ => Err(DpsError::Transport(
                "link: no answer (the call started)".into(),
            )),
        }
    }
}

/// The automatic offline entry's reachability check, read from the link.
pub struct LinkReach(pub Arc<LinkChannel>);

#[async_trait]
impl DpsReachability for LinkReach {
    async fn reachable(&self, _timeout: Duration) -> bool {
        self.0.reachable()
    }
}
