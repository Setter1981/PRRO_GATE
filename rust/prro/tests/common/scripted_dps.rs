//! Reusable scripted `DpsChannel` stub for integration tests
//! (invariant-fuzzer Phase 0, Task 0).
//!
//! De-dups the two former `KpStub` copies that lived in
//! `tests/kill_point_matrix.rs` and `tests/online_convergence_tick.rs`.
//! This is the *superset* of both: the kill-point stub (dual response
//! queues + shared `Arc<AtomicUsize>` counters that survive the simulated
//! restart + per-method oneshot "hang" hooks for drop-injection) is the
//! source of truth; the convergence stub was the same shape minus the hang
//! hooks.
//!
//! Two additions over the former `KpStub`:
//!
//!   1. **Call log (the "envelope spy").**  Every `send_chk` / `last_chk`
//!      call is recorded, in order, with its envelope metadata (a clone of
//!      the `CheckEnvelope` / `CheckSignBlob`).  The fuzzer interpreter
//!      (Task 2+) asserts on the exact wire sequence; the K/convergence
//!      tests only need the counters and ignore the log.
//!
//!   2. **Typed unexpected-call error (no panic).**  An over-call against an
//!      empty queue returns `DpsError::Internal` — the variant the transport
//!      module documents for exactly this ("stub paths so they fail loudly
//!      without panicking").  The former `KpStub` did `pop_front().expect(..)`,
//!      which surfaces an over-send as a *panic* — flaky inside a dropped /
//!      spawned future under the fuzzer.  Returning a typed `Err` lets an
//!      over-send surface as a clean assertion instead.  This does not change
//!      any existing test: the K/convergence tests never over-call in their
//!      green happy path (and where over-call is the bug under test, e.g. the
//!      AUD-K8-1 re-tick pin, the counter increments *before* the queue check,
//!      so the wrongful call is still caught by the `send_calls == N`
//!      assertion / the surrounding `drain(..).expect(..)`).
//!
//! **Concurrency contract.**  `std::sync::Mutex` (not `tokio::sync::Mutex`):
//! every lock is taken, mutated, and dropped within a single statement — no
//! guard is ever held across an `.await`.  The hang hook awaits a `oneshot`
//! *after* the guard is released.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tokio::sync::oneshot;

use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::{AuthorizationKind, DpsError};

/// One recorded wire call — the "envelope spy" entry.  Carries the call kind
/// plus a clone of the argument so a test can assert the exact wire sequence
/// and per-call metadata (`lnd` on a send, the `fn_sign` blob on a lastChk).
#[derive(Debug, Clone)]
pub enum DpsCall {
    SendChk(CheckEnvelope),
    LastChk(CheckSignBlob),
    /// T=112 ASK_OFFLINE_CODES call — carries the envelope sent to DPS.
    AskCodes(CheckEnvelope),
}

// ─── Peer-tip axis, PHASE A: observe, never override ────────────────────
//
// Spec: `docs/superpowers/specs/2026-07-31-spec-fuzzer-peer-tip-axis.md`.
//
// The fuzzer models only OUR side of the MAC chain; the peer's tip is whatever
// the script says it is.  Phase A introduces the peer's tip as harness state and
// checks — WITHOUT changing a single reply — that our movers table is right:
// on every wire send, the outgoing document's `previous_hash` must already equal
// the peer's tip, unless a divergence-creating event happened first.
//
// Why this is the load test of the table and not decoration: a wrong mover (say,
// "an offline issuance advances the peer") desynchronises the two sides, and the
// very next send records a mismatch on a run where nothing diverged.  Phase A
// therefore fails loudly on a table error BEFORE any override or model work is
// built on top of it.
//
// The peer reads the REAL ledger (what production actually committed and put on
// the wire), which is sound because the pin-tx and persist-tx are committed
// before stage 4's wire call and the call itself runs outside any write tx
// (frozen invariant #1).

/// The outgoing document as the peer sees it: `(lnd, doc_type, previous_hash,
/// unsigned_xml_sha256)` — the chain link it presents, and what the peer's tip
/// becomes if it accepts.
type OutgoingDoc = (i64, String, Option<Vec<u8>>, Option<Vec<u8>>);

/// Peer-tip axis PHASE C-2 — what the peer did with a document whose reply told the client
/// NOTHING.  The fuzzer's `op::PeerTruth` maps onto this; the two are separate types on purpose:
/// `op.rs` is the fuzzer's own alphabet and this stub is shared with ten other test binaries that
/// must not gain a dependency on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerAcceptance {
    /// The peer TOOK the document — its tip advances onto it while ours holds.  A real divergence,
    /// declared rather than guessed.
    Took,
    /// The peer did NOT take it — both tips hold, so the run has NOT diverged and every downstream
    /// assertion stays live.  This is the branch that buys back assertion coverage.
    NotTook,
}

/// One queued `send_chk` answer: the reply the CLIENT sees, plus — for a held reply — what the peer
/// actually did with the document (phase C-2).  The pair travels together so a truth can never be
/// mis-attributed to a different send than the one it was enqueued with.
type ScriptedSend = (Result<CheckAck, DpsError>, Option<PeerAcceptance>);

/// The tax service's latest check as `lastChk` returns it: the id it gave the check and the
/// check's signed content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestCheck {
    pub id: String,
    pub data_sign: Vec<u8>,
}

/// Fuzzer oracle by bytes (slice 1) — one `send_chk` as the tax service received it: which
/// document went out and what signed content it carried.
///
/// The real tax service lets the SAME signed bytes arrive any number of times and issues them one
/// fiscal id (E0, E10, E26); a REBUILT document — new bytes — is another document to it.  So what
/// a resend may change is exactly nothing, and that is what the oracle checks over this log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireSend {
    /// `fiscal_documents.document_id` (lower hex) of the document on the wire — the register's
    /// single `SENDING` row at wire time; `None` when the stub could not attribute the send (the
    /// `unresolved_sends` diagnostic).
    pub document_id: Option<String>,
    /// That document's `lnd`, for the failure message.
    pub lnd: Option<i64>,
    /// SHA-256 of the signed content handed over (`Check.check_sign`).
    pub sign_sha256: [u8; 32],
}

/// Fuzzer oracle by bytes (slice 1) — the tax service issuing its fiscal id for a document: an
/// accepting reply, or a held reply / a crashed call whose document the peer TOOK (it issued the
/// id although the client never saw it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireIssue {
    /// The document it was issued for (see [`WireSend::document_id`]).
    pub document_id: Option<String>,
    /// The fiscal id the tax service gave it.
    pub id: String,
}

// ─── Fuzzer-reality slice 2: the tax server's own rules, ALL OPT-IN ─────────────────────
//
// Audit 2026-12-13 (`fuzzer-reality-audit.md`, Table 1 rows 1, 2, 7, 8, 9, 14, 15, 22): the peer
// below models the tax server's CHAIN TIP only. The live tax server (TEST side, experiments of
// 2026-12-12/13 recorded in `docs/dps_protocol/LIVE_SERVER_BEHAVIOUR.md`) also keeps the
// register's shift, its offline session, the shift's signer, the offline codes already used and —
// across registers — which key holds an open shift where. `ServerRules` teaches the simulated
// server those rules, each behind its own flag.
//
// ALL OFF by default (`ServerRules::OFF` is the `Default`): with the rules off no reply is
// overridden and no extra query runs — the state kept below is bookkeeping nobody reads — so every
// lane and test built before this slice is unchanged byte for byte. One switch turns the whole
// realistic server on (`ServerRules::REALISTIC`); a lane whose model does not predict one rule yet
// switches exactly that one off with struct-update syntax
// (`ServerRules { chain_check: false, ..ServerRules::REALISTIC }`).
//
// Who decides the reply. The rules decide what the SERVER answers; the script still decides
// whether that answer REACHES the client. A scripted answer (an accept, or a refusal the server
// named) is replaced by the rule's refusal. A held leaf (transport loss, decode failure, `-4`, …)
// stays held — the refusal is lost with the answer — but the server provably did NOT take the
// document, so a `Took` annotation on it is overridden to `NotTook`.
//
// Order of the checks. Each experiment broke one rule, so the server's order when a document breaks
// several is NOT observed. The chain comes first here because the chain check is what refuses an
// exact copy (E0, E10, E26 round 7), and its `-12` naming our own document is the gateway's
// evidence that the server holds it; then the offline session, the codes, the shift, the signer and
// the key across registers.
//
// Signer identity. The server knows a document's signer by its key. The stub reads the cashier the
// gateway recorded for the document (`fiscal_documents.signed_by_cashier_id`), which stands for
// that cashier's key: production signs a named cashier's document with that cashier's own key
// (`OperatorBindings::signer_for`). A document with no cashier — the BEGIN and the END the
// gateway mints itself — is signed with the register's PRIMARY key, which the harness names with
// [`PeerLedger::set_primary_signer`]; left unnamed, its signer is unknown and the signer rules do
// not judge it (the stub never invents a refusal from a fact it does not have).

/// Which of the live tax server's rules this simulated server enforces (fuzzer-reality slice 2).
/// See the block comment above for the defaults, the reply discipline and the order of checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerRules {
    /// Rule 1 — the server keeps the register's shift (E17, 2026-12-12): a SHIFT_OPEN while a shift
    /// is open is refused `-2 "shift is already open"`; any other document of a shift (a sale, a
    /// service document, a Z) while no shift is open is refused `-15` with no text. The BEGIN and
    /// the END need no shift (E6: BEGIN, offline shift open, sale, Z, END on a closed shift — all
    /// accepted). An accepted SHIFT_OPEN opens the shift, an accepted Z closes it — online or
    /// drained, the server processes both alike (protocol 262576 §«Робота в офлайні»).
    pub shift_state: bool,
    /// Rule 2 — the server keeps the offline session from its accepted BEGIN to its accepted END
    /// (E12 a–c, E18, 2026-12-12): meanwhile an online-shaped document (no offline id) other than
    /// the END is refused `-16` with no text (E12a sale, E12c Z), a second BEGIN
    /// `-5 "go offline in offline mode"` (E12b), and a code request `-16` with no text and no codes
    /// (E18). The slice-3 rule for an offline document OUTSIDE a session (`-5 "offline id in online
    /// mode"`) stays its own switch, [`PeerLedger::enable_session_rejects`].
    pub offline_session: bool,
    /// Rule 3 — the chain check on EVERY document from the first send, not only after a divergence
    /// (`derive_rejects`): a previous hash other than the server's tip is refused
    /// `-12 "ERROR_BAD_HASH_PREV  store <tip> chk <presented>"`, `store` naming the server's real
    /// tip (E2b sale, E2 BEGIN). A resend of the byte-identical document the server already holds
    /// is that same case (E0 online, E10 offline, E26 round 7): its previous hash is its
    /// predecessor while the server's tip is the document itself, so `store` names OUR document —
    /// never an accept and never a second id. (E26's `-3` for a copy that arrives while the first is
    /// still being saved is not modelled.) A previous hash presented while the server holds nothing
    /// was never tried live and is not judged; the EMPTY previous hash is rule 5's.
    pub chain_check: bool,
    /// Rule 4 — `statusRro` answers from the server's state instead of the scripted queue: an open
    /// shift as the server holds it, `online` false while it holds an offline session (E19: "the
    /// server reported the register as not online all night" with a session left open; the
    /// production read of 2026-12-13 reported an open shift and an unfinished session), and the
    /// signer of the last document it accepted (E9b: after a Z by another cashier the server reports
    /// the Z's signer). A scripted transport error still wins: the link decides whether an answer
    /// arrives, the server what it says.
    pub status_from_server: bool,
    /// Rule 5 — genesis (E28, 2026-12-13): an EMPTY previous hash is accepted only while the server
    /// holds no document of the register; once it holds one, the empty hash is refused
    /// `-12 "ERROR_BAD_HASH_PREV  store <tip> chk "` (`chk` empty) and nothing changes. Also narrows
    /// [`PeerLedger::has_seen`]`(None)` to "the server still holds nothing", which is what the
    /// fuzzer's code-request leaves ask (audit row 15).
    pub genesis: bool,
    /// Rule 6 — offline codes are single-use (E13a, 2026-12-12: a second document with a code
    /// already used is refused `-16` with no text); their order and their batch do not matter
    /// (E13b, E13c — nothing else is checked).
    pub single_use_codes: bool,
    /// Rule 7a — one signer per shift, except its close (E9: a sale by another registered cashier,
    /// senior or ordinary, either way round, is refused `-2 "there can be only one signatory within
    /// a shift"`; E11b: a BEGIN by a non-opener, the same refusal; E9b: a Z by another registered
    /// cashier is accepted, in every role combination; E11: an offline Z by another cashier is
    /// accepted). The END is the other exception, and it MOVES the shift's signer (E40,
    /// 2026-12-13: an END signed by an ordinary non-opener inside the open shift was accepted, and
    /// from then on the opener's own sale was refused `-2 "there can be only one signatory within
    /// a shift"` until the Z — the server takes the END's signer as the shift's signer). Which key
    /// then counts as holding the shift for rule 7b was not observed; the opener's key keeps it
    /// here until the close.
    pub one_signer_per_shift: bool,
    /// Rule 7b — one open shift per key across registers (rehearsal 2026-12-13; protocol 262576
    /// line 39, text at line 127): a SHIFT_OPEN signed by a key that holds an open shift on another
    /// register is refused `-2 "this key opens a shift on another device fn <that register>"`.
    /// Needs the registers' simulated servers to share one [`KeyShiftRegistry`]
    /// ([`PeerLedger::share_key_registry`]).
    pub one_shift_per_key: bool,
    /// Rule 8 — a code request is answered with the register's WHOLE unused stock, topped up to the
    /// size asked for ([`PeerLedger::process_code_request`]; off: SIZE fresh codes). The observed
    /// facts are experiments E42, E45, E47 and E13a of the live TEST server, as this slice was given
    /// them (`LIVE_SERVER_BEHAVIOUR.md` itself has only the side observation "89 codes for 6 asked"
    /// and E13):
    /// - a stock larger than the size comes back whole (size 3, stock 96: all 96);
    /// - a smaller one is topped up to it (size 100, stock 96: the 96 and 4 new);
    /// - the same request again gives the identical list;
    /// - a code of a document the service REFUSED stays in the stock (a refused BEGIN's);
    /// - a code leaves the stock when a document carrying it is TAKEN (E13a: its second use is
    ///   refused) — whether or not the register heard so.
    ///
    /// AN ASSUMPTION, never tried live: a code the register has spent on an offline document not
    /// delivered yet is still in the stock — the service returns every code it has not seen used
    /// (E45, E51), and it cannot have seen an undelivered document.
    pub unused_code_stock: bool,
}

impl ServerRules {
    /// Every rule off — the simulated server of every lane built before slice 2 (the `Default`).
    pub const OFF: Self = Self {
        shift_state: false,
        offline_session: false,
        chain_check: false,
        status_from_server: false,
        genesis: false,
        single_use_codes: false,
        one_signer_per_shift: false,
        one_shift_per_key: false,
        unused_code_stock: false,
    };

    /// Every rule on — the tax server as the live experiments found it.
    pub const REALISTIC: Self = Self {
        shift_state: true,
        offline_session: true,
        chain_check: true,
        status_from_server: true,
        genesis: true,
        single_use_codes: true,
        one_signer_per_shift: true,
        one_shift_per_key: true,
        unused_code_stock: true,
    };

    /// Does any switched-on rule read the document's signer? Only then is it looked up.
    fn needs_signer(&self) -> bool {
        self.one_signer_per_shift || self.one_shift_per_key || self.status_from_server
    }
}

/// Rule 7b's server-wide fact: which key holds an open shift on which register. One instance is one
/// tax server — a harness with several registers hands the SAME instance to each register's peer
/// ([`PeerLedger::share_key_registry`]); a peer given none keeps a private one. Locking: a peer
/// takes its own lock, then this one; this one never calls back into a peer.
#[derive(Debug, Default)]
pub struct KeyShiftRegistry {
    /// signer → fiscal number of the register where that key's shift is open.
    open: Mutex<HashMap<String, String>>,
}

impl KeyShiftRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Declare that `signer`'s key holds an open shift on `fiscal_number` — what an accepted
    /// SHIFT_OPEN records, and what a harness seeds for a world that starts with a shift open.
    pub fn hold(&self, signer: &str, fiscal_number: &str) {
        self.open
            .lock()
            .unwrap()
            .insert(signer.to_string(), fiscal_number.to_string());
    }

    /// The register where `signer`'s key holds an open shift, if any.
    pub fn holder_of(&self, signer: &str) -> Option<String> {
        self.open.lock().unwrap().get(signer).cloned()
    }

    /// The shift `signer` opened on `fiscal_number` is closed (by whoever signed the Z).
    fn release(&self, signer: &str, fiscal_number: &str) {
        let mut open = self.open.lock().unwrap();
        if open.get(signer).map(String::as_str) == Some(fiscal_number) {
            open.remove(signer);
        }
    }
}

/// What the simulated server holds for one register beyond its chain tip (slice 2). Moved only by
/// documents the server TOOK (an accepted reply, or a held one annotated `Took`); read only by the
/// switched-on rules.
#[derive(Debug, Default)]
struct ServerState {
    shift_open: bool,
    /// The key that opened the open shift (`None`: unknown, or no shift) — the key rule 7b holds.
    shift_opener: Option<String>,
    /// The key rule 7a compares a document's signer with: the opener's, until an END signed by
    /// another key moves it (E40).
    shift_signer: Option<String>,
    session_open: bool,
    /// The signer of the last document the server accepted (`statusRro`'s `last_signer`).
    last_signer: Option<String>,
    /// Every offline code a document the server took carried.
    used_codes: HashSet<String>,
}

/// What the server reads off a document besides its chain link: the offline code its envelope
/// carries (empty: an online-shaped document) and the key that signed it (`None`: unknown — no
/// signer rule is on, or the gateway recorded no cashier and the harness named no primary).
#[derive(Debug, Clone, Default)]
struct SendFacts {
    code: String,
    signer: Option<String>,
}

fn server_refusal(code: i32, message: &str) -> DpsError {
    DpsError::Server {
        code,
        message: message.to_string(),
    }
}

/// The live `-12` shape (E2b, E28): two spaces after the code name, `store` = the server's tip,
/// `chk` = the previous hash the document presented — EMPTY when it presented none (E28 `chk `).
fn bad_hash_prev(store: &[u8], presented: Option<&[u8]>) -> DpsError {
    DpsError::Server {
        code: -12,
        message: format!(
            "ERROR_BAD_HASH_PREV  store {} chk {}",
            hex_lower(store),
            presented.map(hex_lower).unwrap_or_default(),
        ),
    }
}

/// A Z report (or an explicit shift close) — the one document of a shift another signer may sign
/// (E9b, E11), and the one that closes it.
fn closes_shift(doc_type: &str) -> bool {
    matches!(doc_type, "Z_REPORT" | "SHIFT_CLOSE")
}

/// One observed disagreement between the outgoing document's chain link and the
/// peer's tip, recorded on a run that had NOT yet diverged.
#[derive(Debug, Clone)]
pub struct PeerMismatch {
    pub lnd: i64,
    pub doc_type: String,
    pub doc_previous_hash: Option<String>,
    pub peer_tip: Option<String>,
}

#[derive(Debug, Default)]
struct PeerInner {
    /// The peer's chain tip: the `unsigned_xml_sha256` of the last document it
    /// accepted (`None` = genesis, which the fuzzer fixtures always start at —
    /// they never call `init_chain_seed`).
    tip: Option<Vec<u8>>,
    /// Mismatches observed while the run was still agreeing.  Non-empty ⇒ the
    /// movers table is wrong (or production regressed).
    mismatches: Vec<PeerMismatch>,
    /// Set once a legitimate divergence-creating event occurs; from then on the
    /// two tips MAY differ and mismatches stop being recorded.
    diverged: Option<String>,
    /// Sends the stub could not attribute to a row (diagnostic only — a growing
    /// count means the resolver needs work, not that production is wrong).
    unresolved_sends: usize,
    /// bd `PRRO_GATE-h7b` — every chain tip this peer has ACCEPTED or DECLARED, i.e. every value
    /// it would recognise if a later request embedded it.
    ///
    /// The distinction this set exists to make, and the one a naive "refuse whenever diverged"
    /// rule gets wrong: DPS treats a STALE-but-previously-seen tip differently from one it has
    /// never seen. On the stale one it ACCEPTS a fresh T=112 and re-bases (the [N=1] H2 capture —
    /// that is what makes a granted replenish a divergence-HEALING move). On a never-seen value it
    /// REFUSES `-12` and does not move (the live TEST-cabinet probe of 2026-08-01,
    /// `live_probe_knk_t112_foreign_mac.rs`). Both are live observations about DIFFERENT input
    /// classes, and neither may be restated as the general rule.
    ///
    /// Genesis (`None`) counts as seen: an empty `<MAC>` is what a fresh FN legitimately sends
    /// (with the slice-2 genesis rule on, only while the peer holds no document — `has_seen`).
    seen: HashSet<Vec<u8>>,
    /// Peer-tip axis PHASE C-2 — the document handed over on the LAST `send_chk`, kept so a
    /// `Crash(Send)` (which drops the future before any reply is popped, so `apply_reply` never
    /// runs) can still be told what the peer did with it.  The envelope was delivered; only the
    /// answer was lost.
    in_flight: Option<OutgoingDoc>,
    /// The signed bytes and the stub's document id of that same last `send_chk` — what the peer
    /// records as its latest check if it takes the document (see `latest_check`).
    in_flight_sign: Option<Vec<u8>>,
    in_flight_id: Option<String>,
    /// The tax service's LATEST CHECK — what `lastChk` answers when the stub is asked to answer
    /// from the peer (`ScriptedDps::answer_last_chk_from_peer`).
    ///
    /// The tax service records every check it processed, a fiscal document AND a request for
    /// offline codes (T=112), and `lastChk` returns the newest one: its id and its signed
    /// content (`data_sign`).  The code request is the case that matters: the register never
    /// learns its id, so only the content can tie it to our chain (live finding 2026-12-09).
    latest_check: Option<LatestCheck>,
    /// Fuzzer lane "read answers" — every document the peer took, in order, as `lastChk` shows it
    /// right after ([`PeerLedger::check_accepted_ago`]). Read by no other lane.
    taken: Vec<LatestCheck>,
    /// The signed envelope of the last code request that reached the peer.  Whether the peer
    /// PROCESSED it is not visible from the stub (a lost reply and a refusal are both `Err`); the
    /// interpreter decides and reports it through `converge_to` / `advance_without_us`, which
    /// promote this envelope to the latest check.
    pending_code_request: Option<Vec<u8>>,
    /// How many code requests became the latest check — mints their ids (never learned by us).
    code_requests: u64,
    /// The tip of a code request this peer PROCESSED while the register recorded nothing
    /// (`advance_without_us`), until a document chains onto it: then the register followed the
    /// request after all (its lost answer was settled before that document) and the two sides agree
    /// again — see `observe_send`.
    unfollowed_request: Option<Vec<u8>>,
    /// PHASE B — may the peer REFUSE a mismatched send with a derived `-12`?
    ///
    /// OFF by default, and that default is the phase boundary, not timidity. The
    /// fuzzer's model predicts wire outcomes independently and knows nothing about
    /// the peer; phase A's `mark_diverged` fires on every `OperatorComplete`, on
    /// held replies and on crashes — all routinely generative — so an always-on
    /// override would answer `-12` where the model expects an `Ack` and redden the
    /// differential across the suite. Teaching the model the peer IS phase C
    /// (spec §8, "this is a representation change"). Until then the directed pins
    /// opt in and generative runs are untouched, which is what keeps each phase
    /// independently green.
    derive_rejects: bool,
    /// Fuzzer slice 3 — is an OFFLINE SESSION open on the tax service's side?
    ///
    /// The real tax service opens one on the start-of-offline-session document (BEGIN, C T=109)
    /// and closes it on the end document (END, C T=110); an offline document (non-empty
    /// `id_offline`) that arrives while none is open is refused `-5 "offline id in online mode"`
    /// (2026-12-09 rehearsal, register 4001601370; the #457 stub
    /// `offline_session_begin_and_restart_drain.rs` models the same three rules).
    dps_offline_session_open: bool,
    /// Fuzzer slice 3 — does this peer enforce the offline-session rule (`-5`)? Opt-in, like
    /// `derive_rejects`: the interpreter's composition crashes (`Crash(Sign)` / `Crash(OfflineAck)`)
    /// stage an offline document DIRECTLY, past the write path's BEGIN hoist — a ledger production
    /// cannot make (an offline document of a session without its BEGIN), which the real tax
    /// service would refuse just the same. The lanes built before this rule drive that shape (and
    /// a directed B10 pin depends on it), so only the slice-3 lanes switch the rule on.
    session_rejects: bool,
    /// Whether the document handed over on the LAST `send_chk` carried an offline id — read from
    /// the envelope, the one thing the tax service itself sees.
    in_flight_offline: bool,
    /// Fuzzer oracle by bytes (slice 1) — the `document_id` of the document handed over on the
    /// LAST `send_chk`: the key under which an issue of a fiscal id is recorded.
    in_flight_doc_id: Option<String>,
    /// Fuzzer oracle by bytes — every `send_chk` this tax service received, in order.
    wire_sends: Vec<WireSend>,
    /// Fuzzer oracle by bytes — every fiscal id this tax service issued, in order.
    wire_issues: Vec<WireIssue>,
    /// Fuzzer-reality slice 2 — the server's rules this peer enforces (all off by default).
    rules: ServerRules,
    /// Fuzzer-reality slice 2 — what the server holds for this register beyond its tip.
    server: ServerState,
    /// Fuzzer-reality slice 2, rule 7b — the tax server's key → open-shift registry (private
    /// unless the harness shares one across registers).
    keys: Arc<KeyShiftRegistry>,
    /// Fuzzer-reality slice 2 — the register's primary key: the signer of a document the gateway
    /// recorded no cashier for (BEGIN, END). `None`: unknown.
    primary_signer: Option<String>,
    /// The offline code and signer of the document handed over on the LAST `send_chk` — for a
    /// `Crash(Send)` resolved out-of-band as `Took` (see `in_flight`).
    in_flight_facts: SendFacts,
    /// Fuzzer reality lane — who actually signed each document, by its canonical XML's SHA-256
    /// (= `unsigned_xml_sha256`), as the harness's recording keys wrote it down. When set, the
    /// signer rules read the signer from here — the key that really signed, the BEGIN and the END
    /// included — instead of inferring it from the document's cashier column.
    signature_book: Option<SignatureBook>,
    /// Fuzzer reality lane — every refusal a switched-on rule put in place of an answer that
    /// reached the client, as `"<code>:<text>"`, in order (drained by
    /// [`PeerLedger::take_rule_refusals`]): what the harness compares with the refusals its model
    /// predicted.
    rule_refusals: Vec<String>,
    /// How many accepting replies to come the service answers WITHOUT recording the document
    /// (no tip move, no latest check, no fiscal id issued) — a planted fault, armed only by
    /// [`PeerLedger::forget_next_acceptance`] (the stop-reason oracle's S2 pin). 0 by default.
    forget_acceptances: usize,
    /// Fuzzer link lane — every offline code this server gave the register, each once, in the order
    /// first given: the ones it is told of ([`PeerLedger::gave_codes_before`]) and the ones it
    /// mints itself ([`PeerLedger::process_code_request`]). Less the codes of the documents it took
    /// ([`ServerState::used_codes`]) this is the register's unused stock (rule 8).
    issued_codes: Vec<String>,
    /// Fuzzer link lane — the counter behind the codes this server mints (never one twice).
    next_code: u64,
    /// bd `PRRO_GATE-6ax5` — the server does not know the register any more
    /// ([`PeerLedger::strike_off`]): the calls made since, each answered `-13`.
    struck_off: Option<usize>,
}

/// Fuzzer reality lane — canonical XML SHA-256 → the operator id whose key signed it.
pub type SignatureBook = Arc<Mutex<HashMap<Vec<u8>, String>>>;

impl PeerInner {
    /// Fuzzer-reality slice 2 — the server TOOK a document: move the state the rules read. Pure
    /// bookkeeping, done whether or not a rule is on (nothing reads it while they are off).
    fn server_takes(&mut self, fiscal_number: &str, doc_type: &str, facts: &SendFacts) {
        let s = &mut self.server;
        match doc_type {
            "SHIFT_OPEN" => {
                s.shift_open = true;
                s.shift_opener = facts.signer.clone();
                s.shift_signer = facts.signer.clone();
                if let Some(key) = &facts.signer {
                    self.keys.hold(key, fiscal_number);
                }
            }
            t if closes_shift(t) => {
                s.shift_open = false;
                s.shift_signer = None;
                if let Some(opener) = s.shift_opener.take() {
                    self.keys.release(&opener, fiscal_number);
                }
            }
            "OFFLINE_SESSION_BEGIN" => s.session_open = true,
            "OFFLINE_SESSION_END" => {
                s.session_open = false;
                // E40 — an END inside the open shift makes its signer the shift's signer.
                if s.shift_open && facts.signer.is_some() {
                    s.shift_signer = facts.signer.clone();
                }
            }
            _ => {}
        }
        if !facts.code.is_empty() {
            s.used_codes.insert(facts.code.clone());
        }
        if facts.signer.is_some() {
            s.last_signer = facts.signer.clone();
        }
    }

    /// Rule 8 — the register's unused stock: every code given and not carried by a document this
    /// server took, in the order first given.
    fn unused_stock(&self) -> Vec<String> {
        (self.issued_codes.iter())
            .filter(|code| !self.server.used_codes.contains(*code))
            .cloned()
            .collect()
    }

    /// `n` new codes, never one twice.
    fn mint_codes(&mut self, fiscal_number: &str, n: usize) -> Vec<String> {
        let minted: Vec<String> = (0..n)
            .map(|_| {
                self.next_code += 1;
                format!("SRV-{fiscal_number}-{}", self.next_code)
            })
            .collect();
        self.issued_codes.extend(minted.iter().cloned());
        minted
    }

    /// The pending code request becomes the latest check, under an id we never learn.
    fn promote_code_request(&mut self) {
        if let Some(data_sign) = self.pending_code_request.take() {
            self.code_requests += 1;
            self.latest_check = Some(LatestCheck {
                id: format!("PEER-T112-{}", self.code_requests),
                data_sign,
            });
        }
    }

    /// The peer TOOK the document handed over on the last `send_chk` without telling us (a held
    /// reply or a crash inside the wire call): it is the latest check.
    ///
    /// Its id is the stub's document id — the fuzzer's tax service gives EVERY document the same
    /// server fiscal number (`interp.rs` `SERVER_FISCAL_NO`), so a taken document carries it too,
    /// although the client never saw it.  Kept constant on purpose for now (slice 1): a fresh id
    /// would make the next start's tip guard see an unknown id with unreadable content and block,
    /// while production would not even run the guard there (the boot delivery-reservation pass puts
    /// a crashed send into STOP_MODE first, which the fuzzer's reboot does not run until slice 2).
    fn record_taken_document(&mut self) {
        if let Some(data_sign) = self.in_flight_sign.clone() {
            self.latest_check = Some(LatestCheck {
                id: self
                    .in_flight_id
                    .clone()
                    .unwrap_or_else(|| "PEER-UNNAMED-DOCUMENT".to_string()),
                data_sign,
            });
            self.taken.extend(self.latest_check.clone());
        }
    }
}

/// Harness-side model of the DPS peer's chain tip (phase A: read-only observer).
pub struct PeerLedger {
    inner: Mutex<PeerInner>,
    pool: SqlitePool,
    fiscal_number: String,
    /// Fuzzer slice 3 — the wire counters and the document id of the stubs this peer is attached
    /// to (`ScriptedDps::with_peer` / `with_document_id` record them), so [`ScriptedDps::twin_for`]
    /// can build the SAME tax service the interpreter's own `new_dps()` builds for an op living
    /// outside the interpreter module.
    twin: Mutex<TwinParts>,
}

/// What [`ScriptedDps::twin_for`] needs to rebuild a register's stub: the shared send / lastChk
/// counters and the tax service's document id.
#[derive(Default)]
struct TwinParts {
    counters: Option<(Arc<AtomicUsize>, Arc<AtomicUsize>)>,
    document_id: Option<String>,
}

/// Fuzzer slice 3 — every live peer, keyed by its register's database file and fiscal number.
/// Weak: the registry never keeps a finished case's peer (or its pool) alive.
#[allow(clippy::type_complexity)]
static PEER_REGISTRY: Mutex<Vec<(std::path::PathBuf, String, std::sync::Weak<PeerLedger>)>> =
    Mutex::new(Vec::new());

fn db_file(pool: &SqlitePool) -> std::path::PathBuf {
    pool.connect_options().get_filename().to_path_buf()
}

impl PeerLedger {
    pub fn new(pool: SqlitePool, fiscal_number: String) -> Arc<Self> {
        let file = db_file(&pool);
        let peer = Arc::new(Self {
            inner: Mutex::new(PeerInner::default()),
            pool,
            fiscal_number: fiscal_number.clone(),
            twin: Mutex::new(TwinParts::default()),
        });
        let mut reg = PEER_REGISTRY.lock().unwrap();
        reg.retain(|(_, _, w)| w.strong_count() > 0);
        reg.push((file, fiscal_number, Arc::downgrade(&peer)));
        peer
    }

    /// Fuzzer slice 3 — the live peer of `fiscal_number` on the database behind `pool`, if any.
    pub fn lookup(pool: &SqlitePool, fiscal_number: &str) -> Option<Arc<Self>> {
        let file = db_file(pool);
        let reg = PEER_REGISTRY.lock().unwrap();
        reg.iter()
            .rev()
            .filter(|(f, fn_id, _)| *f == file && fn_id == fiscal_number)
            .find_map(|(_, _, w)| w.upgrade())
    }

    /// A planted fault (the stop-reason oracle's S2 pin): the next accepting reply is answered
    /// but the service records nothing of the document — "counted delivered, not held".
    pub fn forget_next_acceptance(&self) {
        self.inner.lock().unwrap().forget_acceptances += 1;
    }

    /// The registration is cancelled: every call from now on, of any kind, is answered
    /// `-13 ERROR_NOT_REGISTERED_RRO`, whatever the script says. A second time changes nothing.
    pub fn strike_off(&self) {
        self.inner.lock().unwrap().struck_off.get_or_insert(0);
    }

    /// How many calls were made since [`PeerLedger::strike_off`]; `None` before it.
    pub fn calls_since_struck_off(&self) -> Option<usize> {
        self.inner.lock().unwrap().struck_off
    }

    /// The answer of a server that does not know the register, counted; `None` while it does.
    fn struck_off_refusal(&self) -> Option<DpsError> {
        let mut inner = self.inner.lock().unwrap();
        let calls = inner.struck_off.as_mut()?;
        *calls += 1;
        Some(DpsError::Authorization {
            code: -13,
            kind: AuthorizationKind::FiscalNumberNotRegistered,
            message: "ERROR_NOT_REGISTERED_RRO".to_string(),
        })
    }

    /// Fuzzer slice 3 — is an offline session open on the tax service's side?
    pub fn dps_offline_session_open(&self) -> bool {
        self.inner.lock().unwrap().dps_offline_session_open
    }

    /// Fuzzer slice 3 — switch the offline-session rule (`-5`) on (see `session_rejects`).
    pub fn enable_session_rejects(&self) {
        self.inner.lock().unwrap().session_rejects = true;
    }

    /// Fuzzer slice 3 — the tax service's own refusal of an offline document that arrives while
    /// no offline session is open on its side: `-5 "offline id in online mode"`, the code and
    /// text the live tax service answered in the 2026-12-09 rehearsal.
    ///
    /// Only an offline document (the envelope carries an offline id) other than the session's own
    /// BEGIN, and only while the run has NOT diverged: before a divergence the peer's session
    /// state is exactly what the documents it accepted make it; after one (a held reply, a crash
    /// inside the wire call, an operator's claim) whether it took the BEGIN or the END is the
    /// unknowable thing, and a guess would manufacture refusals production never meets. The
    /// END (an online issuance, no offline id) is never refused here.
    fn session_reject(&self, resolved: &Option<OutgoingDoc>) -> Option<DpsError> {
        let g = self.inner.lock().unwrap();
        if !g.session_rejects
            || g.diverged.is_some()
            || !g.in_flight_offline
            || g.dps_offline_session_open
        {
            return None;
        }
        let (_, doc_type, _, _) = resolved.as_ref()?;
        if doc_type == "OFFLINE_SESSION_BEGIN" {
            return None;
        }
        Some(DpsError::Server {
            code: -5,
            message: "offline id in online mode".to_string(),
        })
    }

    /// Fuzzer-reality slice 2 — switch the server's rules (see [`ServerRules`]). Call it before the
    /// first send: the state the rules read is kept from the start, but a signer is looked up only
    /// while a rule that reads it is on.
    pub fn set_server_rules(&self, rules: ServerRules) {
        self.inner.lock().unwrap().rules = rules;
    }

    pub fn server_rules(&self) -> ServerRules {
        self.inner.lock().unwrap().rules
    }

    /// Fuzzer-reality slice 2, rule 7b — make this register's simulated server part of the tax
    /// server `registry` stands for, so a key's open shift on one register is seen from another.
    /// Call it before the first send (what the private registry recorded so far is not carried).
    pub fn share_key_registry(&self, registry: Arc<KeyShiftRegistry>) {
        self.inner.lock().unwrap().keys = registry;
    }

    pub fn key_registry(&self) -> Arc<KeyShiftRegistry> {
        Arc::clone(&self.inner.lock().unwrap().keys)
    }

    /// Fuzzer-reality slice 2 — name the register's primary key: the signer of the documents the
    /// gateway records no cashier for (the BEGIN and the END it mints itself), which production
    /// signs with the primary operator's key (`OperatorBindings::signer_for(None)`).
    pub fn set_primary_signer(&self, signer: &str) {
        self.inner.lock().unwrap().primary_signer = Some(signer.to_string());
    }

    /// Fuzzer-reality slice 2 — start the server with a shift open, opened by `opener` (`None`:
    /// unknown). The fuzzer's capstones start with a shift open locally and no SHIFT_OPEN document;
    /// with rule 1 on, the server must hold that shift too or the first sale is `-15`.
    pub fn seed_open_shift(&self, opener: Option<&str>) {
        let mut g = self.inner.lock().unwrap();
        g.server.shift_open = true;
        g.server.shift_opener = opener.map(str::to_string);
        g.server.shift_signer = opener.map(str::to_string);
        if let Some(key) = opener {
            g.keys.hold(key, &self.fiscal_number);
        }
    }

    /// Fuzzer reality lane — read every document's signer from `book` (see `signature_book`).
    pub fn set_signature_book(&self, book: SignatureBook) {
        self.inner.lock().unwrap().signature_book = Some(book);
    }

    /// Fuzzer reality lane — the rule refusals given since the last call (see `rule_refusals`).
    pub fn take_rule_refusals(&self) -> Vec<String> {
        std::mem::take(&mut self.inner.lock().unwrap().rule_refusals)
    }

    /// Fuzzer-reality slice 2 — does the server hold an open shift of this register?
    pub fn server_shift_open(&self) -> bool {
        self.inner.lock().unwrap().server.shift_open
    }

    /// Fuzzer-reality slice 2 — does the server hold an offline session of this register open?
    /// Moved by every document the server took, a held one annotated `Took` included (the slice-3
    /// [`Self::dps_offline_session_open`] moves only on an accepted reply).
    pub fn server_session_open(&self) -> bool {
        self.inner.lock().unwrap().server.session_open
    }

    /// Fuzzer-reality slice 2 — the refusal the server's switched-on rules give the outgoing
    /// document, or `None` (see [`ServerRules`] for each rule and its experiment).
    fn server_rule_reject(
        &self,
        resolved: &Option<OutgoingDoc>,
        facts: &SendFacts,
    ) -> Option<DpsError> {
        let g = self.inner.lock().unwrap();
        let rules = g.rules;
        if rules == ServerRules::OFF {
            return None;
        }
        let (_, doc_type, previous_hash, _) = resolved.as_ref()?;
        let doc_type = doc_type.as_str();
        let s = &g.server;
        // Rules 5 and 3 — the chain (E28; E2b, E2, E0, E10, E26 round 7).
        match (previous_hash.as_deref(), g.tip.as_deref()) {
            (None, Some(tip)) if rules.genesis => return Some(bad_hash_prev(tip, None)),
            (Some(prev), Some(tip)) if rules.chain_check && prev != tip => {
                return Some(bad_hash_prev(tip, Some(prev)))
            }
            _ => {}
        }
        let offline = !facts.code.is_empty();
        // Rule 2 — the offline session (E12 a–c).
        if rules.offline_session && s.session_open {
            if doc_type == "OFFLINE_SESSION_BEGIN" {
                return Some(server_refusal(-5, "go offline in offline mode"));
            }
            if !offline && doc_type != "OFFLINE_SESSION_END" {
                return Some(server_refusal(-16, ""));
            }
        }
        // Rule 6 — a code is single-use (E13a).
        if rules.single_use_codes && offline && s.used_codes.contains(&facts.code) {
            return Some(server_refusal(-16, ""));
        }
        // Rule 1 — the shift (E17; E6 for the BEGIN / END).
        if rules.shift_state {
            match doc_type {
                "SHIFT_OPEN" if s.shift_open => {
                    return Some(server_refusal(-2, "shift is already open"))
                }
                "SHIFT_OPEN" | "OFFLINE_SESSION_BEGIN" | "OFFLINE_SESSION_END" => {}
                _ if !s.shift_open => return Some(server_refusal(-15, "")),
                _ => {}
            }
        }
        // Rule 7a — one signer per shift, except its close and the END (E9, E11b; E9b, E11, E40).
        if rules.one_signer_per_shift
            && s.shift_open
            && doc_type != "SHIFT_OPEN"
            && doc_type != "OFFLINE_SESSION_END"
            && !closes_shift(doc_type)
        {
            if let (Some(shift_signer), Some(signer)) = (&s.shift_signer, &facts.signer) {
                if shift_signer != signer {
                    return Some(server_refusal(
                        -2,
                        "there can be only one signatory within a shift",
                    ));
                }
            }
        }
        // Rule 7b — one open shift per key across registers (rehearsal 2026-12-13; 262576:39).
        if rules.one_shift_per_key && doc_type == "SHIFT_OPEN" {
            if let Some(other) = facts.signer.as_deref().and_then(|k| g.keys.holder_of(k)) {
                if other != self.fiscal_number {
                    return Some(server_refusal(
                        -2,
                        &format!("this key opens a shift on another device fn {other}"),
                    ));
                }
            }
        }
        None
    }

    /// Fuzzer-reality slice 2 — put the server's own refusal in place of the scripted reply when the
    /// reply is one the server's answer would have reached the client as; a held reply stays held,
    /// but the server did not take the document (see the block comment above [`ServerRules`]).
    fn apply_server_rules(
        &self,
        resolved: &Option<OutgoingDoc>,
        facts: &SendFacts,
        reply: Result<CheckAck, DpsError>,
        truth: Option<PeerAcceptance>,
    ) -> ScriptedSend {
        let Some(refusal) = self.server_rule_reject(resolved, facts) else {
            return (reply, truth);
        };
        let answered = match &reply {
            Ok(_) => true,
            Err(e) => is_named_peer_verdict(e),
        };
        if answered {
            if let DpsError::Server { code, message } = &refusal {
                self.inner
                    .lock()
                    .unwrap()
                    .rule_refusals
                    .push(format!("{code}:{message}"));
            }
            (Err(refusal), truth)
        } else {
            (reply, Some(PeerAcceptance::NotTook))
        }
    }

    /// Fuzzer-reality slice 2, rule 4 — the `statusRro` answer derived from the server's state, or
    /// `None` while the rule is off.
    fn server_status(&self) -> Option<StatusSnapshot> {
        let g = self.inner.lock().unwrap();
        if !g.rules.status_from_server {
            return None;
        }
        Some(StatusSnapshot {
            open_shift: g.server.shift_open,
            online: !g.server.session_open,
            last_signer: g.server.last_signer.clone().unwrap_or_default(),
        })
    }

    /// Fuzzer-reality slice 2, rule 2 — a code request while the server holds an offline session is
    /// refused `-16` with no text and no codes (E18).
    fn code_request_reject(&self) -> Option<DpsError> {
        let g = self.inner.lock().unwrap();
        (g.rules.offline_session && g.server.session_open).then(|| server_refusal(-16, ""))
    }

    /// Fuzzer-reality slice 2 — the key that signed the outgoing document (see the block comment
    /// above [`ServerRules`]). Looked up only while a rule that reads it is on, so the default stub
    /// runs exactly the queries it ran before.
    async fn signer_of_outgoing(&self, resolved: &Option<OutgoingDoc>) -> Option<String> {
        let (needed, primary, book) = {
            let g = self.inner.lock().unwrap();
            (
                g.rules.needs_signer(),
                g.primary_signer.clone(),
                g.signature_book.clone(),
            )
        };
        if !needed {
            return None;
        }
        // Fuzzer reality lane: the key that really signed this document, when it was recorded.
        if let (Some(book), Some((_, _, _, Some(unsigned)))) = (book, resolved) {
            if let Some(signer) = book.lock().unwrap().get(unsigned).cloned() {
                return Some(signer);
            }
        }
        let rows: Vec<(Option<String>,)> = sqlx::query_as(
            "SELECT signed_by_cashier_id FROM fiscal_documents \
             WHERE fiscal_number = ? AND state = 'SENDING'",
        )
        .bind(self.fiscal_number.as_str())
        .fetch_all(&self.pool)
        .await
        .ok()?;
        match rows.as_slice() {
            [(cashier,)] => cashier.clone().or(primary),
            _ => None,
        }
    }

    /// Mark the run as legitimately diverged.  Callers: the interpreter, for the
    /// no-wire events that move OUR seed without the peer seeing anything
    /// (operator completions) and for a crash whose delivery is unknowable.
    pub fn mark_diverged(&self, reason: &str) {
        let mut g = self.inner.lock().unwrap();
        if g.diverged.is_none() {
            g.diverged = Some(reason.to_string());
        }
    }

    pub fn diverged(&self) -> Option<String> {
        self.inner.lock().unwrap().diverged.clone()
    }

    /// PHASE B — let the peer answer a mismatched send with a DERIVED `-12`.
    ///
    /// Opt-in; see `derive_rejects`. A directed pin calls this to model the DPS
    /// that actually exists: one that remembers its own chain tip and refuses a
    /// document that does not chain onto it, whatever the script had planned.
    /// Without it the harness models a peer that forgets its chain the moment it
    /// stops being told about it — which is why the corroborated-MacReseed
    /// success path had no generative coverage (bd PRRO_GATE-5hc).
    pub fn enable_derived_rejects(&self) {
        self.inner.lock().unwrap().derive_rejects = true;
    }

    /// The reply the peer would give on its own, or `None` to let the script
    /// stand. Called by the stub AFTER the scripted leaf is popped, so the queue
    /// stays in lockstep with the wire calls: one call consumes one leaf whether
    /// or not the peer overrides it. That is faithful — a real DPS would have
    /// refused regardless of what the generator intended for that send.
    ///
    /// Fires ONLY once the run has diverged. Before that, a mismatch is by
    /// construction a movers-table bug (spec §4), and phase A's assertion is what
    /// must surface it; converting it into a `-12` here would change the
    /// trajectory and bury the very error the axis exists to catch.
    fn derived_reject(&self, resolved: &Option<OutgoingDoc>) -> Option<DpsError> {
        let g = self.inner.lock().unwrap();
        if !g.derive_rejects || g.diverged.is_none() {
            return None;
        }
        let (_, _, previous_hash, _) = resolved.as_ref()?;
        if previous_hash.as_deref() == g.tip.as_deref() {
            return None;
        }
        // The live shape, byte-for-byte: two spaces after the code, `store` = the
        // tip this peer holds, `chk` = the link the client actually presented.
        // Unlike the forced leaf — which zero-fills `chk` because the stub cannot
        // know it — here the peer HAS the document in hand, so `chk` is real.
        Some(DpsError::Server {
            code: -12,
            message: format!(
                "ERROR_BAD_HASH_PREV  store {} chk {}",
                hex_lower(g.tip.as_deref().unwrap_or(&[0u8; 32])),
                hex_lower(previous_hash.as_deref().unwrap_or(&[0u8; 32])),
            ),
        })
    }

    /// A CONVERGENCE event: both sides land on the same fresh tip.
    ///
    /// The only instance today is a GRANTED T=112 — live-proven **[N=1]**: after
    /// an ambiguous replenish (peer moved, we did not) a FRESH T=112 was
    /// ACCEPTED and returned the same unused codes, i.e. DPS does not `-12` a
    /// replenish on a stale embedded tip — it accepts and re-bases, so the
    /// divergence HEALS.  Note the surface: T=112 rides `ask_offline_codes`, a
    /// separate stub queue that does not even increment `send_calls`, so the
    /// send-side observer cannot see it; the interpreter reports it here.
    pub fn converge_to(&self, tip: Option<Vec<u8>>) {
        let mut g = self.inner.lock().unwrap();
        if let Some(t) = tip.clone() {
            g.seen.insert(t);
        }
        g.tip = tip;
        // The granted code request is now the tax service's latest check.
        g.promote_code_request();
    }

    /// bd `PRRO_GATE-h7b` — would this peer RECOGNISE the chain tip a request embeds?
    ///
    /// `true` for genesis and for anything it has accepted or declared; `false` for a value it has
    /// never seen, which is the input class the live probe pinned as `-12 ERROR_BAD_HASH_PREV`.
    /// The caller decides what to do with the answer — the peer only states what it knows.
    ///
    /// Fuzzer-reality slice 2, rule 5 (E28): with the genesis rule on, the empty `<MAC>` is
    /// recognised only while the peer still holds no document (its tip is `None`); once it holds
    /// one, an empty `<MAC>` is the `-12` the live server gave a register with history.
    pub fn has_seen(&self, tip: Option<&[u8]>) -> bool {
        let g = self.inner.lock().unwrap();
        match tip {
            None => !g.rules.genesis || g.tip.is_none(),
            Some(t) => g.seen.contains(t),
        }
    }

    /// Peer-tip axis PHASE D — the peer moves and we do NOT: it processed a request whose reply we
    /// never received (an ambiguous T=112).
    ///
    /// The mirror image of `converge_to`, and deliberately a separate method rather than a flag on
    /// it: the two differ by whether the run has DIVERGED, which is the only thing that decides
    /// whether the next send earns a derived `-12`. Collapsing them into one call with a boolean is
    /// exactly how a caller ends up recording a convergence for a divergence.
    pub fn advance_without_us(&self, tip: Vec<u8>, reason: &str) {
        let mut g = self.inner.lock().unwrap();
        g.seen.insert(tip.clone());
        // Only a fork THIS request opened can be closed by following it.
        g.unfollowed_request = g.diverged.is_none().then(|| tip.clone());
        g.tip = Some(tip);
        if g.diverged.is_none() {
            g.diverged = Some(reason.to_string());
        }
        // The request the tax service processed is its latest check — the REAL envelope it
        // received, even though `tip` above is the interpreter's symbolic stand-in for its hash.
        g.promote_code_request();
    }

    /// Record the signed envelope of a code request that reached the peer (called by the stub's
    /// `ask_offline_codes`).  It becomes the latest check only once the interpreter says the peer
    /// processed it (`converge_to` / `advance_without_us`).
    pub fn observe_code_request(&self, check_sign: Vec<u8>) {
        self.inner.lock().unwrap().pending_code_request = Some(check_sign);
    }

    /// Fuzzer link lane — the server ANSWERS a code request from its own state (no scripted queue):
    /// opt-in, called by a channel that knows the request reached the server, whether or not its
    /// answer will arrive. `check_sign` is the request's signed envelope (an attached CMS).
    ///
    /// - an offline session open: `-16` with no text and no codes (rule 2, E18);
    /// - the request's `<MAC>` is a tip the server never held, or is empty while it holds a document
    ///   (rule 5): `-12` naming its tip (the probe of 2026-08-01). A tip it held before is accepted
    ///   ([N=1], see `seen`);
    /// - otherwise the request is a check like any other: the tip becomes its content's hash, it is
    ///   the latest check under an id the register never learns, and the answer carries the
    ///   register's whole unused stock, topped up to the size it asked for (rule 8,
    ///   [`ServerRules::unused_code_stock`]); with the rule off, as many fresh codes as it asked for.
    ///
    /// A refusal moves nothing. Whether the shift is open is not judged: never tried live.
    pub fn process_code_request(
        &self,
        check_sign: Vec<u8>,
    ) -> Result<OfflineCodesResponse, DpsError> {
        let content = prro_crypto::cms::signed_data::extract_econtent(&check_sign)
            .map_err(|e| DpsError::Internal(format!("server: a code request not signed: {e:?}")))?;
        let text = String::from_utf8_lossy(&content);
        let between = |from: &str, to: &str| -> Option<String> {
            let rest = text.split_once(from)?.1;
            Some(rest.split_once(to)?.0.to_string())
        };
        let mac = between("<MAC>", "</MAC>")
            .ok_or_else(|| DpsError::Internal("server: a code request with no <MAC>".into()))?;
        let size: usize = between("SIZE='", "'")
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| DpsError::Internal("server: a code request with no SIZE".into()))?;
        let presented: Option<Vec<u8>> = (!mac.is_empty())
            .then(|| {
                (0..mac.len() / 2)
                    .map(|i| u8::from_str_radix(&mac[i * 2..i * 2 + 2], 16))
                    .collect::<Result<Vec<u8>, _>>()
            })
            .transpose()
            .map_err(|_| DpsError::Internal("server: a code request's <MAC> is not hex".into()))?;
        if let Some(refusal) = self.code_request_reject() {
            return Err(refusal);
        }
        if !self.has_seen(presented.as_deref()) {
            let tip = self.tip().unwrap_or_default();
            return Err(bad_hash_prev(&tip, presented.as_deref()));
        }
        let hash = Sha256::digest(&content).to_vec();
        let mut g = self.inner.lock().unwrap();
        g.seen.insert(hash.clone());
        g.tip = Some(hash);
        g.pending_code_request = Some(check_sign);
        g.promote_code_request();
        let mut codes = if g.rules.unused_code_stock {
            g.unused_stock()
        } else {
            Vec::new()
        };
        let short = size.saturating_sub(codes.len());
        codes.extend(g.mint_codes(&self.fiscal_number, short));
        Ok(OfflineCodesResponse { codes })
    }

    /// Fuzzer link lane — the codes the register's pool starts with: given by this server before
    /// the case.
    pub fn gave_codes_before(&self, codes: &[String]) {
        let mut g = self.inner.lock().unwrap();
        g.issued_codes.extend(codes.iter().cloned());
    }

    /// Fuzzer link lane — every offline code this server gave the register, in the order first
    /// given (a code given again is not repeated).
    pub fn issued_codes(&self) -> Vec<String> {
        self.inner.lock().unwrap().issued_codes.clone()
    }

    /// Fuzzer link lane — the offline codes of the documents this server took.
    pub fn used_codes(&self) -> HashSet<String> {
        self.inner.lock().unwrap().server.used_codes.clone()
    }

    /// Adopt-register tests — the tax service already holds documents this client never sent
    /// (another program used the register, or our database was lost): its chain tip is `tip`
    /// and `lastChk` would return `(id, data_sign)`. Our side knows nothing of that history, so
    /// the run is diverged: with derived rejects on, a document that does not chain onto `tip`
    /// earns `-12`, as on the real tax service. Opt-in; no other caller.
    pub fn history_from_elsewhere(&self, id: &str, data_sign: Vec<u8>, tip: Vec<u8>) {
        let mut g = self.inner.lock().unwrap();
        g.seen.insert(tip.clone());
        g.tip = Some(tip);
        g.latest_check = Some(LatestCheck {
            id: id.to_string(),
            data_sign,
        });
        if g.diverged.is_none() {
            g.diverged = Some("the tax service holds documents from elsewhere".into());
        }
    }

    /// The tax service's latest check (`None` = it has processed no check of this register).
    pub fn latest_check(&self) -> Option<LatestCheck> {
        self.inner.lock().unwrap().latest_check.clone()
    }

    /// Fuzzer lane "read answers" — the latest check as it was `k` accepted DOCUMENTS ago (0: the
    /// newest document); `None` if the peer had taken no document of the register then. A request
    /// for offline codes is not a document and is not counted.
    pub fn check_accepted_ago(&self, k: usize) -> Option<LatestCheck> {
        let g = self.inner.lock().unwrap();
        let at = g.taken.len().checked_sub(k + 1)?;
        g.taken.get(at).cloned()
    }

    pub fn mismatches(&self) -> Vec<PeerMismatch> {
        self.inner.lock().unwrap().mismatches.clone()
    }

    pub fn unresolved_sends(&self) -> usize {
        self.inner.lock().unwrap().unresolved_sends
    }

    pub fn tip_hex(&self) -> Option<String> {
        self.inner.lock().unwrap().tip.as_deref().map(hex_lower)
    }

    /// The peer's tip as raw bytes — phase C projects it onto a document ordinal so the MODEL's
    /// independently-derived mirror can be compared against it.
    pub fn tip(&self) -> Option<Vec<u8>> {
        self.inner.lock().unwrap().tip.clone()
    }

    /// Resolve the document currently on the wire.
    ///
    /// By state, NOT by `local_number`: `build_send_envelope` hard-overrides
    /// `local_number = 0` for SHIFT_OPEN in both lanes, so an lnd lookup misses
    /// exactly the shift-lifecycle docs.  At wire time the doc is committed in
    /// `SENDING` (the 4-pre CAS), and the per-FN single-writer lease guarantees
    /// there is at most one — so "the FN's SENDING row" identifies every doc
    /// kind uniformly, online and drain alike.
    async fn resolve_outgoing(&self) -> Option<OutgoingDoc> {
        let rows: Vec<OutgoingDoc> = sqlx::query_as(
            "SELECT lnd, doc_type, previous_hash, unsigned_xml_sha256 \
             FROM fiscal_documents WHERE fiscal_number = ? AND state = 'SENDING'",
        )
        .bind(self.fiscal_number.as_str())
        .fetch_all(&self.pool)
        .await
        .ok()?;
        if rows.len() == 1 {
            rows.into_iter().next()
        } else {
            None
        }
    }

    /// Fuzzer oracle by bytes (slice 1) — the `document_id` (lower hex) of the document on the
    /// wire, resolved exactly as [`Self::resolve_outgoing`] resolves its row: the register's
    /// single `SENDING` row.
    async fn resolve_outgoing_id(&self) -> Option<String> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT lower(hex(document_id)) \
             FROM fiscal_documents WHERE fiscal_number = ? AND state = 'SENDING'",
        )
        .bind(self.fiscal_number.as_str())
        .fetch_all(&self.pool)
        .await
        .ok()?;
        if rows.len() == 1 {
            rows.into_iter().next()
        } else {
            None
        }
    }

    /// Fuzzer oracle by bytes (slice 1) — every `send_chk` this tax service received, in order.
    pub fn wire_sends(&self) -> Vec<WireSend> {
        self.inner.lock().unwrap().wire_sends.clone()
    }

    /// Fuzzer oracle by bytes (slice 1) — every fiscal id this tax service issued, in order.
    pub fn wire_issues(&self) -> Vec<WireIssue> {
        self.inner.lock().unwrap().wire_issues.clone()
    }

    /// Peer-tip axis PHASE C-2 — apply the generator's named peer truth to the document that is (or
    /// was) on the wire, and report whether the peer's tip moved.
    ///
    /// `Took` advances the peer onto the document and marks the run diverged: the peer holds a
    /// document we do not know it holds, which is a REAL divergence — the point is that it is now a
    /// KNOWN one, so the model can keep mirroring instead of falling silent.  `NotTook` moves
    /// nothing and, crucially, does NOT mark the run diverged: both sides still agree, so phase A's
    /// mismatch assertion and the model's mirror both keep their teeth for the rest of the run.
    fn apply_peer_truth(
        &self,
        doc: Option<&OutgoingDoc>,
        facts: &SendFacts,
        truth: PeerAcceptance,
    ) -> bool {
        let mut g = self.inner.lock().unwrap();
        match truth {
            PeerAcceptance::Took => {
                let Some((_, doc_type, _, Some(unsigned))) = doc else {
                    return false;
                };
                g.seen.insert(unsigned.clone());
                g.tip = Some(unsigned.clone());
                if g.diverged.is_none() {
                    g.diverged =
                        Some("peer TOOK a held document (phase C-2 leaf) — our side holds".into());
                }
                g.record_taken_document();
                // Taking it, the tax service issued its fiscal id for it (the one the stub gives
                // every document) — the client never saw it.
                let issue = WireIssue {
                    document_id: g.in_flight_doc_id.clone(),
                    id: g
                        .in_flight_id
                        .clone()
                        .unwrap_or_else(|| "PEER-UNNAMED-DOCUMENT".to_string()),
                };
                g.wire_issues.push(issue);
                g.server_takes(&self.fiscal_number, doc_type, facts);
                true
            }
            PeerAcceptance::NotTook => false,
        }
    }

    /// Peer-tip axis PHASE C-2 — resolve the truth of a document whose reply NEVER CAME (a
    /// `Crash(Send)`): the envelope was delivered and the future dropped before the pop, so the
    /// scripted leaf is provably never consumed and the choice has to arrive out-of-band.
    pub fn resolve_in_flight(&self, truth: PeerAcceptance) {
        let (doc, facts) = {
            let g = self.inner.lock().unwrap();
            (g.in_flight.clone(), g.in_flight_facts.clone())
        };
        self.apply_peer_truth(doc.as_ref(), &facts, truth);
    }

    /// Called by the stub BEFORE the reply is produced: compare the outgoing
    /// document's chain link against the peer tip.  Returns the resolved row so
    /// the caller can advance the tip once the reply is known, with what the server reads off the
    /// document besides (fuzzer-reality slice 2: its offline code and its signer).
    async fn observe_send(
        &self,
        check_sign: Vec<u8>,
        document_id: Option<String>,
        id_offline: String,
    ) -> (Option<OutgoingDoc>, SendFacts) {
        let resolved = self.resolve_outgoing().await;
        let doc_id = self.resolve_outgoing_id().await;
        let facts = SendFacts {
            signer: self.signer_of_outgoing(&resolved).await,
            code: id_offline,
        };
        let mut g = self.inner.lock().unwrap();
        g.wire_sends.push(WireSend {
            document_id: doc_id.clone(),
            lnd: resolved.as_ref().map(|(lnd, _, _, _)| *lnd),
            sign_sha256: Sha256::digest(&check_sign).into(),
        });
        g.in_flight_doc_id = doc_id;
        g.in_flight = resolved.clone();
        g.in_flight_sign = Some(check_sign);
        g.in_flight_id = document_id;
        g.in_flight_offline = !facts.code.is_empty();
        g.in_flight_facts = facts.clone();
        match &resolved {
            None => {
                g.unresolved_sends += 1;
            }
            Some((lnd, doc_type, previous_hash, _)) => {
                // The document chains onto the very request whose answer was lost: the register
                // settled it first, so the fork that request opened is closed and the mismatch
                // assertion has its teeth back.
                if g.unfollowed_request.is_some()
                    && g.unfollowed_request == g.tip
                    && *previous_hash == g.tip
                {
                    g.diverged = None;
                    g.unfollowed_request = None;
                }
                if g.diverged.is_none() && previous_hash.as_deref() != g.tip.as_deref() {
                    let record = PeerMismatch {
                        lnd: *lnd,
                        doc_type: doc_type.clone(),
                        doc_previous_hash: previous_hash.as_deref().map(hex_lower),
                        peer_tip: g.tip.as_deref().map(hex_lower),
                    };
                    g.mismatches.push(record);
                }
            }
        }
        (resolved, facts)
    }

    /// Called by the stub AFTER the reply is known.  Accepting reply ⇒ the peer
    /// took the document and its tip becomes that document's
    /// `unsigned_xml_sha256`.  This is the send-`Ack` moment, NOT the whole
    /// script: an `[Ack, NotFound]` tail is the K4 empty-quittance ("accepted,
    /// quittance lagging"), so the peer HAS taken it.
    fn apply_reply(
        &self,
        resolved: Option<OutgoingDoc>,
        facts: &SendFacts,
        reply: &Result<CheckAck, DpsError>,
        truth: Option<PeerAcceptance>,
    ) {
        // Peer-tip axis PHASE C-2 — an ANNOTATED held leaf answers the question the reply cannot,
        // so it takes precedence over the "unknowable" fallback below.  It applies only to the held
        // class: an accepting or `-12` reply says what the peer did all by itself, and letting an
        // annotation contradict a reply the client actually received would model a Byzantine peer
        // (excluded, spec §10).
        if let Some(truth) = truth {
            if matches!(reply, Err(e) if !is_named_peer_verdict(e)) {
                self.apply_peer_truth(resolved.as_ref(), facts, truth);
                return;
            }
        }
        let mut g = self.inner.lock().unwrap();
        match reply {
            // A planted fault for the stop-reason oracle's S2 pin (off unless armed): the service
            // answers this success and records nothing of it.
            Ok(_) if g.forget_acceptances > 0 => {
                g.forget_acceptances -= 1;
            }
            Ok(ack) => {
                // Fuzzer slice 3 — the accepted BEGIN opens the tax service's offline session,
                // the accepted END closes it.
                match resolved
                    .as_ref()
                    .map(|(_, doc_type, _, _)| doc_type.as_str())
                {
                    Some("OFFLINE_SESSION_BEGIN") => g.dps_offline_session_open = true,
                    Some("OFFLINE_SESSION_END") => g.dps_offline_session_open = false,
                    _ => {}
                }
                // Fuzzer-reality slice 2 — the server's own state (shift, session, codes, signer).
                if let Some((_, doc_type, _, _)) = &resolved {
                    g.server_takes(&self.fiscal_number, doc_type, facts);
                }
                if let Some((_, _, _, Some(unsigned))) = resolved {
                    g.seen.insert(unsigned.clone());
                    g.tip = Some(unsigned);
                }
                // The accepted document is the tax service's latest check, under the id it
                // answered with and with the signed bytes it received.
                if let Some(data_sign) = g.in_flight_sign.clone() {
                    let check = LatestCheck {
                        id: ack.id.clone(),
                        data_sign,
                    };
                    g.taken.push(check.clone());
                    g.latest_check = Some(check);
                }
                // Accepting it, the tax service issued that id for the document.
                let issue = WireIssue {
                    document_id: g.in_flight_doc_id.clone(),
                    id: ack.id.clone(),
                };
                g.wire_issues.push(issue);
            }
            // A `-12` is the peer NAMING its own tip in the `store` field.  Adopt
            // it and mark the run diverged: from here the two sides legitimately
            // disagree until an operator resolves it.
            Err(DpsError::Server { code: -12, message }) => {
                if let Some(store) = extract_store_hash(message) {
                    g.seen.insert(store.clone());
                    g.tip = Some(store);
                }
                if g.diverged.is_none() {
                    g.diverged = Some("peer declared its tip via -12".to_string());
                }
            }
            // A parsed business reject: the peer looked at it and refused — its
            // tip does not move, and the chains still agree.
            Err(DpsError::Server { .. }) => {}
            // A DEFINITE refusal by the peer's own verdict (an `Authorization` reject — the
            // document-level `-1`; `is_named_peer_verdict`) of an ONLINE-shaped document: the
            // peer refused it and holds nothing of it, and production does not count it issued
            // (a pre-SENT reject: `Sending → Rejected`, the seed not advanced — D2), so the two
            // sides still agree, exactly as for the `Server` reject above. Phase A's catch-all
            // below was written for the held class (transport, decode, indeterminate) and caught
            // this one by omission. An OFFLINE document refused in the drain stays a divergence:
            // the register counted it issued at its offline acknowledgement and chained on it.
            Err(e) if is_named_peer_verdict(e) && !g.in_flight_offline => {}
            // Anything else (transport, decode, indeterminate) is a HELD outcome:
            // whether the peer took it is exactly what we cannot know.  Phase A
            // does not guess — it stops asserting.
            Err(_) => {
                if g.diverged.is_none() {
                    g.diverged = Some("held / indeterminate reply — peer state unknowable".into());
                }
            }
        }
    }
}

/// Peer-tip axis PHASE C-2 — does this error carry the PEER's own verdict on the document?
///
/// A `Server` envelope (a business reject, a `-12` naming the peer's tip) and an `Authorization`
/// reject are the peer speaking: it parsed the document and refused it.  Everything else — transport
/// collapse, a decode failure, an unusable server fiscal id — is the HELD class, where the client
/// learns nothing and a generator annotation is the only thing that can say what happened.
fn is_named_peer_verdict(e: &DpsError) -> bool {
    matches!(e, DpsError::Server { .. } | DpsError::Authorization { .. })
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Extract the 64-hex value after the literal `store ` — the shape the live
/// capture pinned (`ERROR_BAD_HASH_PREV  store <64hex> chk <64hex>`, note the
/// two spaces).  Mirrors production's own extractor rather than importing it, so
/// a production regression in the extractor does not silently propagate here.
fn extract_store_hash(message: &str) -> Option<Vec<u8>> {
    let after = message.split("store ").nth(1)?;
    let hex: String = after
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    if hex.len() != 64 {
        return None;
    }
    (0..32)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok())
        .collect()
}

/// Scripted DPS stub: two response queues (`send_chk` / `last_chk`), call
/// counters held behind `Arc<AtomicUsize>` so they can be SHARED across a
/// pre-crash and a post-recovery instance (the kill-point "counted through the
/// restart" assertions), an ordered call log, and an optional per-method hang
/// hook for cancellation-injection.
pub struct ScriptedDps {
    /// Peer-tip axis PHASE C-2 — each send response carries an OPTIONAL peer truth, in the queue
    /// itself rather than in a parallel one.  A second queue would have to be kept in lockstep by
    /// hand at every `push_send` call site (ten test binaries' worth), and the first site that
    /// forgot would silently mis-attribute a truth to the wrong document.
    send_q: Mutex<VecDeque<ScriptedSend>>,
    last_q: Mutex<VecDeque<Result<CheckAck, DpsError>>>,
    send_calls: Arc<AtomicUsize>,
    last_calls: Arc<AtomicUsize>,
    send_reached: Mutex<Option<oneshot::Sender<()>>>,
    send_block: Mutex<Option<oneshot::Receiver<()>>>,
    last_reached: Mutex<Option<oneshot::Sender<()>>>,
    last_block: Mutex<Option<oneshot::Receiver<()>>>,
    /// `status_rro` response queue (the return-online probe's connectivity
    /// check).  Empty → a typed error, never a panic (same discipline as the
    /// send/last queues).  Added for the Task 2/3 `GoOnline` interpreter arm
    /// (`return_online_probe::run_tick_for_fn` calls `status_rro`).  Existing
    /// consumers never call `status_rro`, so this is behaviorally inert for them.
    status_q: Mutex<VecDeque<Result<StatusSnapshot, DpsError>>>,
    /// How many `status_rro` calls were made (read by [`ScriptedDps::status_calls`]). Counted
    /// apart from the call log so the log stays exactly what it was for every older consumer.
    status_calls: AtomicUsize,
    /// `info_rro` response queue (the registration question).  Empty → "no answer", as before.
    info_q: Mutex<VecDeque<Result<RroInfo, DpsError>>>,
    /// T=112 ASK_OFFLINE_CODES response queue.  Empty → `DpsError::Internal`
    /// (same over-call discipline as the other queues).
    ask_codes_q: Mutex<VecDeque<Result<OfflineCodesResponse, DpsError>>>,
    calls: Mutex<Vec<DpsCall>>,
    /// CS-3 Slice E oracle: OPTIONAL per-send observation OVERRIDE. When non-empty, the next
    /// `send_chk_observed` returns this REAL-decode `RawSendObservation` (from
    /// `scripted_raw_observation(gen::CheckResponse{status})`) instead of the faithful-from-legacy
    /// reconstruction — the ONLY way the fuzzer can drive an `UnknownStatus(-4/-17)` leaf (a legacy
    /// `Indeterminate` degrades to `NoResponse` in `observe_faithful_from_legacy`, losing the
    /// `ProbeRequired` classification). The wire STILL happens (send_chk counts/spies/hangs); only
    /// the OBSERVATION is overridden. Enqueued IN LOCKSTEP with a matching `push_send` legacy.
    send_obs_override_q: Mutex<VecDeque<prro::transports::dps::raw_reply::RawSendObservation>>,
    /// Peer-tip axis phase A.  `None` for every existing consumer — the stub is
    /// byte-for-byte unchanged without it; the fuzzer attaches one.
    peer: Option<Arc<PeerLedger>>,
    /// The id this tax service gives a document (fuzzer: one id for every document) — recorded
    /// with a document the peer takes without the client seeing the reply.  Peer-only.
    document_id: Option<String>,
    /// When set, `last_chk` answers from the peer's latest check instead of the `last_q` script
    /// (`answer_last_chk_from_peer`).  Peer-only; off by default.
    last_from_peer: std::sync::atomic::AtomicBool,
    /// When set, a `last_chk` made BEFORE this stub's first `send_chk` is answered from the peer's
    /// latest check (`answer_last_chk_before_send_from_peer`).  Peer-only; off by default.
    last_before_send_from_peer: std::sync::atomic::AtomicBool,
}

impl ScriptedDps {
    /// Shared counters so a phase-1 (pre-crash) and a phase-2 (recovery)
    /// instance count `send_chk` / `last_chk` THROUGH the simulated restart.
    pub fn new(send_calls: Arc<AtomicUsize>, last_calls: Arc<AtomicUsize>) -> Self {
        Self {
            send_q: Mutex::new(VecDeque::new()),
            last_q: Mutex::new(VecDeque::new()),
            send_calls,
            last_calls,
            send_reached: Mutex::new(None),
            send_block: Mutex::new(None),
            last_reached: Mutex::new(None),
            last_block: Mutex::new(None),
            status_q: Mutex::new(VecDeque::new()),
            status_calls: AtomicUsize::new(0),
            info_q: Mutex::new(VecDeque::new()),
            ask_codes_q: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
            send_obs_override_q: Mutex::new(VecDeque::new()),
            peer: None,
            document_id: None,
            last_from_peer: std::sync::atomic::AtomicBool::new(false),
            last_before_send_from_peer: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Attach the peer-tip observer (fuzzer only).  Builder-style so the ~25
    /// `new_dps()` call sites stay one expression and the 10 other test files
    /// that build a `ScriptedDps` are untouched.
    pub fn with_peer(mut self, peer: Arc<PeerLedger>) -> Self {
        {
            let mut twin = peer.twin.lock().unwrap();
            if twin.counters.is_none() {
                twin.counters = Some((Arc::clone(&self.send_calls), Arc::clone(&self.last_calls)));
            }
        }
        self.peer = Some(peer);
        self
    }

    /// The id this tax service gives every document — what the peer records for a document it
    /// takes on a held reply or a crash (the client never saw that reply).  Fuzzer only.
    pub fn with_document_id(mut self, id: &str) -> Self {
        if let Some(peer) = &self.peer {
            peer.twin.lock().unwrap().document_id = Some(id.to_string());
        }
        self.document_id = Some(id.to_string());
        self
    }

    /// Fuzzer slice 3 — the register's tax service as the interpreter's own `new_dps()` builds
    /// it: the SAME shared send / lastChk counters, the SAME peer, the SAME document id.  For an
    /// op that lives outside the (frozen) interpreter module.  `None` until the interpreter has
    /// built one stub for that register (the counters are recorded by `with_peer`).
    pub fn twin_for(pool: &SqlitePool, fiscal_number: &str) -> Option<(Self, Arc<PeerLedger>)> {
        let peer = PeerLedger::lookup(pool, fiscal_number)?;
        let (counters, document_id) = {
            let twin = peer.twin.lock().unwrap();
            (twin.counters.clone()?, twin.document_id.clone())
        };
        let mut dps = Self::new(counters.0, counters.1).with_peer(Arc::clone(&peer));
        if let Some(id) = document_id {
            dps = dps.with_document_id(&id);
        }
        Some((dps, peer))
    }

    /// Answer `last_chk` the way the real tax service does: with its LATEST CHECK (the peer's
    /// `latest_check`: the newest document or code request it processed, with its signed
    /// content), or `NotFound` when it has processed none — instead of the scripted `last_q`.
    ///
    /// Opt-in, and only meaningful with a peer attached: every scripted op keeps its queued
    /// answers.  The fuzzer's reboot switches it on for the start's tip checks (the boot tip guard
    /// and the recheck of a tip-guard block), which ask precisely "what is your latest check?".
    pub fn answer_last_chk_from_peer(&self) {
        self.last_from_peer.store(true, Ordering::SeqCst);
    }

    /// Answer from the peer only the questions asked BEFORE this stub's first `send_chk` — what the
    /// write path asks when it settles a lost code-request answer before an online document.  The
    /// document's own questions after its send keep their scripted answers, and so does the hang
    /// hook (it parks the document's own question, not this one).
    pub fn answer_last_chk_before_send_from_peer(&self) {
        self.last_before_send_from_peer
            .store(true, Ordering::SeqCst);
    }

    /// The tax service's own answer to `lastChk`: its latest check, `NotFound` when it holds none.
    fn latest_check_of(peer: &PeerLedger) -> Result<CheckAck, DpsError> {
        match peer.latest_check() {
            Some(LatestCheck { id, data_sign }) => Ok(CheckAck {
                id,
                id_sign: Vec::new(),
                data_sign,
            }),
            None => Err(DpsError::NotFound),
        }
    }

    pub fn push_send(&self, r: Result<CheckAck, DpsError>) {
        self.send_q.lock().unwrap().push_back((r, None));
    }

    /// Peer-tip axis PHASE C-2 — enqueue a HELD send response together with what the peer did with
    /// the document.  The reply the client sees is unchanged; the annotation only reaches the
    /// harness peer, which is the whole point: production must not be able to tell the difference.
    pub fn push_send_with_peer(&self, r: Result<CheckAck, DpsError>, truth: PeerAcceptance) {
        self.send_q.lock().unwrap().push_back((r, Some(truth)));
    }

    /// CS-3 Slice E: enqueue a REAL-decode observation OVERRIDE for the next `send_chk_observed`
    /// (used with an in-lockstep `push_send` legacy). Lets the fuzzer drive the `UnknownStatus` leaf
    /// through the production decode (`scripted_raw_observation`) instead of the degrading
    /// faithful-from-legacy path. The `send_chk` half still counts the wire + honours the hang hook.
    pub fn push_send_obs_override(
        &self,
        obs: prro::transports::dps::raw_reply::RawSendObservation,
    ) {
        self.send_obs_override_q.lock().unwrap().push_back(obs);
    }

    pub fn push_last(&self, r: Result<CheckAck, DpsError>) {
        self.last_q.lock().unwrap().push_back(r);
    }

    /// Enqueue a `status_rro` response (the return-online probe).
    pub fn push_status(&self, r: Result<StatusSnapshot, DpsError>) {
        self.status_q.lock().unwrap().push_back(r);
    }

    /// Enqueue an `info_rro` response (the registration question).
    pub fn push_info(&self, r: Result<RroInfo, DpsError>) {
        self.info_q.lock().unwrap().push_back(r);
    }

    /// Enqueue an `ask_offline_codes` response (T=112 ASK_OFFLINE_CODES).
    pub fn push_ask_codes(&self, r: Result<OfflineCodesResponse, DpsError>) {
        self.ask_codes_q.lock().unwrap().push_back(r);
    }

    /// Arm the `send_chk` await to hang.  `reached` fires when the await is
    /// entered (any prior committed envelope is durable by then); `block`
    /// is awaited and parks the call until it resolves (controlled release)
    /// or the surrounding future is dropped (the simulated "crash").
    pub fn hang_send(&self, reached: oneshot::Sender<()>, block: oneshot::Receiver<()>) {
        *self.send_reached.lock().unwrap() = Some(reached);
        *self.send_block.lock().unwrap() = Some(block);
    }

    /// Arm the `last_chk` await to hang (Sent already committed when reached).
    pub fn hang_last(&self, reached: oneshot::Sender<()>, block: oneshot::Receiver<()>) {
        *self.last_reached.lock().unwrap() = Some(reached);
        *self.last_block.lock().unwrap() = Some(block);
    }

    /// This server's [`PeerLedger::struck_off_refusal`].
    fn struck_off_refusal(&self) -> Option<DpsError> {
        self.peer.as_ref().and_then(|p| p.struck_off_refusal())
    }

    fn is_struck_off(&self) -> bool {
        let calls = self.peer.as_ref().and_then(|p| p.calls_since_struck_off());
        calls.is_some()
    }

    /// A snapshot of the ordered call log (the envelope spy).
    pub fn calls(&self) -> Vec<DpsCall> {
        self.calls.lock().unwrap().clone()
    }

    /// How many `status_rro` calls this stub answered (or refused for an empty queue).
    pub fn status_calls(&self) -> usize {
        self.status_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl DpsChannel for ScriptedDps {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.send_calls.fetch_add(1, Ordering::SeqCst);
        let check_sign = self.peer.as_ref().map(|_| envelope.check_sign.clone());
        let id_offline = envelope.id_offline.clone();
        self.calls.lock().unwrap().push(DpsCall::SendChk(envelope));
        // Peer-tip axis phase A: observe BEFORE the hang hook, so a `Crash(Send)`
        // (which drops the future while parked, never reaching the pop) still
        // records what the peer was handed.  Observation only — the reply below
        // is exactly what the script says.
        let (resolved, facts) = match &self.peer {
            Some(peer) => {
                peer.observe_send(
                    check_sign.unwrap_or_default(),
                    self.document_id.clone(),
                    id_offline,
                )
                .await
            }
            None => (None, SendFacts::default()),
        };
        let block = self.send_block.lock().unwrap().take();
        if let Some(block) = block {
            if let Some(reached) = self.send_reached.lock().unwrap().take() {
                let _ = reached.send(());
            }
            // Park until the block resolves (controlled release) or the
            // surrounding future is dropped (the "crash").
            let _ = block.await;
        }
        let popped = self.send_q.lock().unwrap().pop_front();
        let (reply, peer_truth) = popped.unwrap_or_else(|| {
            (
                Err(DpsError::Internal(
                    "ScriptedDps.send_chk: response queue empty (over-call / caller forgot to \
                     enqueue)"
                        .to_string(),
                )),
                None,
            )
        });
        // A server that does not know the register takes nothing, whatever the script says.
        let struck_off = self.struck_off_refusal();
        let peer_truth = peer_truth.filter(|_| struck_off.is_none());
        // Peer-tip axis phase B: the peer may refuse a document that does not
        // chain onto its tip, whatever the script said. The leaf is popped ABOVE
        // either way, so one wire call still consumes one leaf — a real DPS would
        // have refused regardless of what the generator intended for this send.
        // `apply_reply` then sees the reply that was actually returned, so the
        // tip bookkeeping never diverges from what the client observed.
        let (reply, peer_truth) = match &self.peer {
            // Fuzzer slice 3: and an offline document outside an offline session the peer
            // opened is refused `-5`. Disjoint from the derived `-12` (that one fires only once
            // the run has diverged, this one only before), so their order is immaterial.
            Some(peer) => match struck_off
                .or_else(|| peer.derived_reject(&resolved))
                .or_else(|| peer.session_reject(&resolved))
            {
                Some(refusal) => (Err(refusal), peer_truth),
                // Fuzzer-reality slice 2: the server's own rules (all off by default, and then
                // this is the scripted pair unchanged).
                None => peer.apply_server_rules(&resolved, &facts, reply, peer_truth),
            },
            None => (reply, peer_truth),
        };
        if let Some(peer) = &self.peer {
            peer.apply_reply(resolved, &facts, &reply, peer_truth);
        }
        reply
    }

    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::raw_reply::RawSendObservation,
    ) {
        // The wire happens HERE: `send_chk` counts the call, records the spy entry, honours the
        // hang hook (crash drop-injection), and pops the legacy result.
        let legacy = self.send_chk(envelope).await;
        // CS-3 Slice E: if a REAL-decode observation override is queued (an `UnknownStatus` leaf),
        // return it instead of the degrading `observe_faithful_from_legacy` reconstruction. The
        // `legacy` is the production decode's OWN legacy (pushed in lockstep), so the pair is
        // consistent — the wire is still counted, only the OBSERVATION is the real-decode one.
        if let Some(obs) = self.send_obs_override_q.lock().unwrap().pop_front() {
            if !self.is_struck_off() {
                return (legacy, obs);
            }
        }
        prro::transports::dps::dto::scripted_observation(legacy)
    }

    async fn last_chk(&self, fn_sign: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        self.last_calls.fetch_add(1, Ordering::SeqCst);
        self.calls
            .lock()
            .unwrap()
            .push(DpsCall::LastChk(fn_sign.clone()));
        if let Some(refusal) = self.struck_off_refusal() {
            return Err(refusal);
        }
        if self.last_before_send_from_peer.load(Ordering::SeqCst) {
            let sent = self
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, DpsCall::SendChk(_)));
            if let (false, Some(peer)) = (sent, &self.peer) {
                return Self::latest_check_of(peer);
            }
        }
        let block = self.last_block.lock().unwrap().take();
        if let Some(block) = block {
            if let Some(reached) = self.last_reached.lock().unwrap().take() {
                let _ = reached.send(());
            }
            let _ = block.await;
        }
        if self.last_from_peer.load(Ordering::SeqCst) {
            if let Some(peer) = &self.peer {
                return Self::latest_check_of(peer);
            }
        }
        let popped = self.last_q.lock().unwrap().pop_front();
        popped.unwrap_or_else(|| {
            Err(DpsError::Internal(
                "ScriptedDps.last_chk: response queue empty (over-call / caller forgot to enqueue)"
                    .to_string(),
            ))
        })
    }

    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        unreachable!("stub: ping not exercised");
    }

    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.status_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(refusal) = self.struck_off_refusal() {
            return Err(refusal);
        }
        let popped = self.status_q.lock().unwrap().pop_front();
        // Fuzzer-reality slice 2, rule 4: the answer comes from the server's state — unless the
        // script says the answer never arrived (a scripted error). The scripted leaf, if any, is
        // consumed either way, so the queue stays in lockstep with the calls.
        if let Some(snapshot) = self.peer.as_ref().and_then(|p| p.server_status()) {
            return match popped {
                Some(Err(e)) => Err(e),
                _ => Ok(snapshot),
            };
        }
        popped.unwrap_or_else(|| {
            Err(DpsError::Internal(
                "ScriptedDps.status_rro: response queue empty (over-call / caller forgot to enqueue)"
                    .to_string(),
            ))
        })
    }

    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        if let Some(refusal) = self.struck_off_refusal() {
            return Err(refusal);
        }
        // The registry's watch loop asks for a new register's operators (cashier roles). No list to
        // give: "no answer", as `StubDpsChannel` does, rather than a panic inside the loop.
        let popped = self.info_q.lock().unwrap().pop_front();
        popped.unwrap_or_else(|| {
            Err(DpsError::Transport(
                "stub: no operator list (info_rro)".into(),
            ))
        })
    }

    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        if let Some(refusal) = self.struck_off_refusal() {
            self.calls.lock().unwrap().push(DpsCall::AskCodes(envelope));
            return Err(refusal);
        }
        if let Some(peer) = &self.peer {
            peer.observe_code_request(envelope.check_sign.clone());
        }
        self.calls.lock().unwrap().push(DpsCall::AskCodes(envelope));
        let popped = self.ask_codes_q.lock().unwrap().pop_front();
        // Fuzzer-reality slice 2, rule 2 (E18): inside an offline session the server refuses the
        // request `-16` — in place of a scripted answer; a scripted loss stays a loss.
        if let Some(refusal) = self.peer.as_ref().and_then(|p| p.code_request_reject()) {
            let answered = match &popped {
                Some(Ok(_)) => true,
                Some(Err(e)) => is_named_peer_verdict(e),
                None => false,
            };
            if answered {
                return Err(refusal);
            }
        }
        popped.unwrap_or_else(|| {
            Err(DpsError::Internal(
                "ScriptedDps.ask_offline_codes: response queue empty (over-call / caller forgot to enqueue)"
                    .to_string(),
            ))
        })
    }
}
