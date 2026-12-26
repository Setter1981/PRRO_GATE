//! Adopt a register from the tax service — for a register whose ledger HERE never issued a
//! document (slice 1 of the design brief "adopt a register from the tax service", 2026-12-13).
//!
//! A register that already has documents on the tax service (it worked under another program,
//! or this gateway's database was lost) cannot start on an empty ledger: its first shift open is
//! signed with an empty previous hash, the tax service answers `-12`, and the node stops. This
//! is the exit: ONE operator action reads the tax service's latest document and continues our
//! chain from it. Run by the operator-action runner only (`prro admin adopt-register`, the
//! maintenance page's button), under the register's write lease.
//!
//! [`adopt`], in order, everything fail-closed:
//! 1. the local preconditions L0–L5 ([`Refused`]), read-only; a refusal asks the tax service
//!    nothing and writes one WARNING `REGISTER_ADOPT_REFUSED` row;
//! 2. ONE `statusRro` and ONE `lastChk`, outside every transaction (invariant #1), under the
//!    caller's write lease (invariant #2); a question not answered → [`Adoption::NotAsked`] and
//!    one WARNING `REGISTER_ADOPT_NOT_ASKED` row, nothing else;
//! 3. the checks on the tax service's answers (S2–S7), a pure decision ([`plan`]);
//! 4. ONE `with_immediate`: L0–L5 again on the transaction's connection, then the chain seed,
//!    its `chain_seed_transitions` witness (`ADOPTED`, only when the chain tip moves), the Z
//!    counter (only ever raised) and the CRITICAL `REGISTER_ADOPTED_FROM_TAX_SERVICE` row. When
//!    the chain is already in step, or the tax service holds no document, the Z counter is still
//!    raised by the same rule in its own write transaction (after the same re-check), with a
//!    CRITICAL `REGISTER_ADOPT_Z_COUNTER_RAISED` row — and nothing at all when it does not move.
//!
//! On a database the service has not started with yet (no `node_state` row and an empty ledger
//! — what boot branch (a) calls a fresh register) the register is taken in its initial state,
//! and the write transaction that adopts creates that row first, with the boot's own
//! initialiser (`boot_phase::initialise_fresh_node_state_tx`, its `NODE_STATE_INITIALISED`
//! row). A run that writes nothing else (a refusal, a question not answered, genesis without a
//! Z number) does not create it. A missing `node_state` with documents in the ledger is boot's
//! NC-03 rebuild, not this: refused (`ADOPT_NO_NODE_STATE`).
//!
//! **Re-adoption — a register WITH history here** (rehearsal 2, 2026-12-14: the gateway stood
//! while the shop worked in another program, or the database was restored from an older copy;
//! the start's tip guard blocks it, `TIP_GUARD_STALE_LEDGER`). The SAME operation, with the
//! operator's explicit consent ([`AdoptOptions::resume_after_other_program`], the command line's
//! [`RESUME_FLAG`], the admin page's confirmation) and only when everything here is settled:
//! the register `ONLINE` or `BLOCKED` by the tip guard on a MISMATCH
//! (`tip_block::block_cause`), no delivery in flight or awaiting a ruling, no document in
//! flight, no undelivered offline document ([`Refused::OfflineBacklog`]), no issued document
//! held for manual reconciliation that nobody ruled on ([`Refused::ManualReconciliation`]), no
//! offline session, the shift closed. Without the consent a ledger that issued documents is refused
//! (`ADOPT_LEDGER_HAS_ISSUED_DOCUMENTS`) before the tax service is asked. A tax service that
//! holds no document of a register with history is refused ([`Refused::NoDocumentOnServer`]).
//! The write is the one above, in the same transaction, plus the move `BLOCKED → ONLINE` of a
//! register the tip guard blocked and the removal of its unused offline codes (the other
//! program may hold the same ones — `drop_unused_offline_codes_tx`; no code request is sent
//! here); the adoption row records both. Local history stays as it is;
//! the local number counter continues (the tax service does not check local numbers, E16). The
//! witness's `lnd_at_write` is `next_lnd`, above every document here, so every reader of the
//! chain tip — the tip guard (`boot_phase::tip_consistency` through
//! `fiscal_documents::delivered_chain_tip_unsigned_xml_sha256`), NC-03, MacReseed guard-B and
//! `invariant_scan` — takes the adopted seed as the tip until our next document.
//!
//! [`dry_run`] (`--dry-run`) evaluates EVERY check — the local ones, the server's status, each
//! step of reading the latest document, the seed and the Z counter — and reports each, with the
//! verdict; it writes nothing and opens no write transaction. It prints no document content:
//! lengths, hashes, the parsed kind and numbers, the two register / taxpayer pairs.
//!
//! The seed is `sha256(eContent(lastChk.data_sign))` — the recipe the boot tip guard trusts
//! (`boot_phase::tip_consistency`) — and nothing else: the document's parsed fields
//! (`transports::dps::doc_summary`) only decide whose document it is, what kind, and its Z
//! number. Whatever is echoed from that document (the register and taxpayer numbers, the kind,
//! the time) is bounded first ([`bounded_number`]). `next_lnd` is not touched (operator decision
//! D1). No document, shift, offline-session or node-mode transition happens here.

use futures::TryStreamExt;
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

use super::tip_block::BlockCause;
use crate::db::models::enums::Severity;
use crate::db::repositories::delivery_reservation::ACTIVE_FENCE_STATE_PREDICATE;
use crate::db::repositories::{audit_log, chain_seed_transitions, fiscal_documents, node_state};
use crate::db::tx::with_immediate;
use crate::services::write_path::types::hex_encode_lower as hex_lower;
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::doc_summary::{parse_doc_summary, DocSummary};
use crate::transports::dps::dto::{CheckAck, CheckSignBlob, StatusSnapshot};
use crate::transports::dps::error::DpsError;

/// CRITICAL, in the write transaction: the chain now continues from the tax service's latest
/// document.
pub const ADOPTED_EVENT: &str = "REGISTER_ADOPTED_FROM_TAX_SERVICE";
/// CRITICAL, in the write transaction: the chain was already in step (or the tax service holds
/// no document) and only the Z counter was raised.
pub const Z_COUNTER_RAISED_EVENT: &str = "REGISTER_ADOPT_Z_COUNTER_RAISED";
/// WARNING: a precondition failed; nothing else was written.
pub const REFUSED_EVENT: &str = "REGISTER_ADOPT_REFUSED";
/// WARNING: the tax service could not be asked, or refused to answer; nothing else was written.
pub const NOT_ASKED_EVENT: &str = "REGISTER_ADOPT_NOT_ASKED";
/// CRITICAL, after a rolled-back write transaction (a breach of the register's write lease or
/// a database failure): nothing of the adoption was written.
pub const ABORTED_EVENT: &str = "REGISTER_ADOPT_ABORTED";
/// INFO: the tax service's latest document already is our chain seed; nothing was written.
pub const NOTHING_TO_DO_EVENT: &str = "REGISTER_ADOPT_NOTHING_TO_DO";
/// INFO, once per register: the tax service holds no document of the register.
pub const CHAIN_START_CONFIRMED_EVENT: &str = "REGISTER_CHAIN_START_CONFIRMED";

/// The non-issued states a document may rest in on a register that is adopted: the artifacts
/// of refusals (`REJECTED` / `ABORTED` / `CANCELLED`) and an online document in manual
/// reconciliation without a server number (`REQUIRES_MANUAL_RECONCILIATION` — ruled not accepted
/// before the ruling marked it, or left by a `MacReseed`; a MARKED one is settled before this list
/// is asked, `fiscal_documents::is_ruled_out`). Every other state is in flight or awaiting
/// something. An ISSUED document refuses on its own.
pub(super) const RESTING_NON_ISSUED_STATES: [&str; 4] = [
    "REJECTED",
    "ABORTED",
    "CANCELLED",
    "REQUIRES_MANUAL_RECONCILIATION",
];

/// The states an issued document rests in once the tax service settled it: accepted, or
/// refused / voided for good. Anything else issued is on its way or awaits a person.
const SETTLED_ISSUED_STATES: [&str; 4] = ["ACK", "REJECTED", "CANCELLED", "ABORTED"];

/// The states of a document issued offline that the tax service has not confirmed yet — the
/// backlog (`services::register_health`'s count).
const OFFLINE_BACKLOG_STATES: [&str; 6] = [
    "OFFLINE_LOCAL_ACK",
    "SENDING",
    "SENT",
    "KVT1",
    "KVT2",
    "ERROR_RETRYABLE",
];

/// The command line's consent for a register with history.
pub const RESUME_FLAG: &str = "--resume-after-other-program";

/// The longest number echoed from another program's document.
const ECHO_MAX: usize = 20;

/// A number taken from another program's document, as it may be echoed (audit rows, the
/// command line, the page): its ASCII digits only, at most [`ECHO_MAX`] of them.
pub fn bounded_number(raw: &str) -> String {
    raw.chars()
        .filter(char::is_ascii_digit)
        .take(ECHO_MAX)
        .collect()
}

/// A word taken from another program's document (its kind): printable ASCII only, at most 32
/// characters.
pub(super) fn bounded_word(raw: &str) -> String {
    raw.chars()
        .filter(char::is_ascii_graphic)
        .take(32)
        .collect()
}

/// The tax service the adoption asks: its channel, the register's signed query blob, and the
/// address the channel talks to (recorded, so a wrong address — the same register exists on
/// the test and the production server — is visible).
#[derive(Clone, Copy)]
pub struct TaxService<'a> {
    pub dps: &'a dyn DpsChannel,
    pub fn_sign: &'a CheckSignBlob,
    pub endpoint: Option<&'a str>,
}

/// The operator's input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdoptOptions {
    /// The number the register's NEXT Z report must carry at least (`--next-z-number`): from
    /// the last Z report the other program printed. The Z counter is only ever raised.
    pub next_z_number: Option<u32>,
    /// [`RESUME_FLAG`] (the admin page: its confirmation): the operator's consent to adopt a
    /// register that issued documents HERE. Without it such a register is refused.
    pub resume_after_other_program: bool,
}

/// The register's taxpayer numbers, from its configuration (`fiscal_number_config`): its tax
/// number and, when it has one, its VAT payer number. A document of the register carries EITHER
/// in its `<DAT TN>`: the gateway's own carry the VAT number when the register has one
/// (`fiscal_number_config::header_tn`), and the other program's (WebCheck's) always did — so a
/// tip naming either is this register's taxpayer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaxNumbers<'a> {
    pub tax_number: &'a str,
    /// `None` — the register has none (the column holds NULL or 12 digits: its CHECK in
    /// `001_baseline.sql`).
    pub vat_payer_inn: Option<&'a str>,
}

impl<'a> TaxNumbers<'a> {
    /// The configured number a document's `TN` digits name — the tax number, or the VAT payer
    /// number — compared on digits; `None` when they name neither (or the field is missing).
    fn named_by(&self, tn_digits: Option<&str>) -> Option<&'a str> {
        let found = tn_digits?;
        let digits = |s: &str| -> String { s.chars().filter(char::is_ascii_digit).collect() };
        if found == digits(self.tax_number) {
            return Some(self.tax_number);
        }
        self.vat_payer_inn.filter(|vat| found == digits(vat))
    }

    /// The numbers as echoed, bounded: the tax number, or `<tax number> or <VAT number>`.
    fn shown(&self) -> String {
        match self.vat_payer_inn {
            Some(vat) => format!(
                "{} or {}",
                bounded_number(self.tax_number),
                bounded_number(vat)
            ),
            None => bounded_number(self.tax_number),
        }
    }
}

/// A register WITH history here, as the adoption reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct History {
    /// Documents issued here (`fiscal_documents::is_issued`).
    pub issued: i64,
    /// The server fiscal number of our newest document the tax service took
    /// (`fiscal_documents::last_submitted_server_fiscal_no`).
    pub our_last_delivered: Option<String>,
    /// The id of the tax service's latest document, when known (its `lastChk`, bounded).
    pub tax_service_last: Option<String>,
}

impl History {
    /// What the operator reads.
    pub fn sentence(&self) -> String {
        format!(
            "a register WITH history: issued {} documents here; our last delivered: {}; the tax \
             service's last: {}",
            self.issued,
            self.our_last_delivered.as_deref().unwrap_or("none"),
            self.tax_service_last.as_deref().unwrap_or("not asked"),
        )
    }
}

/// Why the adoption was refused — one per precondition, each with a stable [`Refused::code`]
/// (the `REGISTER_ADOPT_REFUSED` row's `code`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// L0 — no `node_state` row while the ledger has documents: the node state was lost, and
    /// the service's start rebuilds it from the ledger (NC-03). (A fresh register — no row, no
    /// document — is adopted from its initial state.)
    NoNodeState,
    /// L1 — a delivery reservation is in flight or awaits the operator's ruling.
    DeliveryPending,
    /// L2 — a document is in flight or awaiting something (not one of the resting non-issued
    /// states).
    DocumentInFlight {
        lnd: i64,
        doc_type: String,
        state: String,
    },
    /// L2 — the ledger issued documents and the operator did not consent to adopting a register
    /// WITH history ([`RESUME_FLAG`]). `issued` — how many; `our_last_delivered` — the server
    /// fiscal number of our newest document the tax service took.
    LedgerHasIssuedDocuments {
        issued: i64,
        our_last_delivered: Option<String>,
    },
    /// L2b — a document issued offline has not reached the tax service yet: `count` of them,
    /// the first at `lnd`.
    OfflineBacklog { count: i64, lnd: i64 },
    /// L2c — an issued document is held for manual reconciliation (its fate at the tax service
    /// was never settled): `count` of them, the first at `lnd`.
    ManualReconciliation {
        count: i64,
        lnd: i64,
        doc_type: String,
    },
    /// L3 — an offline session of the register is `OPENING` / `OPEN` / `DRAINING`.
    OfflineSessionOpen { state: String },
    /// L4 — the register's shift is not closed here.
    ShiftOpen { observed: String },
    /// L5 — the node is not `ONLINE`, nor `BLOCKED` by the start's tip guard on a mismatch.
    NodeMode { mode: String },
    /// S2 — the register issued documents here, but the tax service holds none of it: the
    /// wrong tax service (test / production), or the register is not the one registered there.
    NoDocumentOnServer { issued: i64 },
    /// The operator's `--next-z-number` is below the register's next Z number.
    NextZNumberTooLow { given: u32, current: i64 },
    /// S5 — the tax service reports a shift open on the register (operator decision D3).
    ShiftOpenOnServer,
    /// S6 — the tax service reports the register offline, or its latest document is an offline
    /// session's BEGIN: another program's offline session is unfinished.
    OfflineSessionOnServer,
    /// S3 — the latest document cannot be read, at `stage`: `envelope` (the signed envelope
    /// itself) or `content` (the signed content is empty, or is not a fiscal document).
    TipUnreadable {
        dps_last_chk_id: String,
        stage: &'static str,
        reason: String,
    },
    /// S4 — the latest document is not of this register (its number differs; a differing
    /// taxpayer number alone is only noted — [`TaxpayerDiffers`]). `found_*` — what the
    /// document names (bounded, `None` when the field is missing); `expected_*` — this
    /// register's configuration.
    TipForeignRegister {
        dps_last_chk_id: String,
        found_fiscal_number: Option<String>,
        found_tn_digits: Option<String>,
        expected_fiscal_number: String,
        expected_tn_digits: String,
    },
}

impl Refused {
    /// The stable refusal code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoNodeState => "ADOPT_NO_NODE_STATE",
            Self::DeliveryPending => "ADOPT_DELIVERY_PENDING",
            Self::DocumentInFlight { .. } => "ADOPT_DOCUMENT_IN_FLIGHT",
            Self::LedgerHasIssuedDocuments { .. } => "ADOPT_LEDGER_HAS_ISSUED_DOCUMENTS",
            Self::OfflineBacklog { .. } => "ADOPT_OFFLINE_BACKLOG",
            Self::ManualReconciliation { .. } => "ADOPT_MANUAL_RECONCILIATION",
            Self::OfflineSessionOpen { .. } => "ADOPT_OFFLINE_SESSION_OPEN",
            Self::ShiftOpen { .. } => "ADOPT_SHIFT_OPEN",
            Self::NodeMode { .. } => "ADOPT_NODE_MODE",
            Self::NoDocumentOnServer { .. } => "ADOPT_NO_DOCUMENT_ON_SERVER",
            Self::NextZNumberTooLow { .. } => "ADOPT_NEXT_Z_NUMBER_TOO_LOW",
            Self::ShiftOpenOnServer => "ADOPT_SHIFT_OPEN_ON_SERVER",
            Self::OfflineSessionOnServer => "ADOPT_OFFLINE_SESSION_ON_SERVER",
            Self::TipUnreadable { .. } => "ADOPT_TIP_UNREADABLE",
            Self::TipForeignRegister { .. } => "ADOPT_TIP_FOREIGN_REGISTER",
        }
    }

    /// What the operator reads (the command line's sentence).
    pub fn message(&self) -> String {
        let shown = |v: &Option<String>| v.clone().unwrap_or_else(|| "<missing>".to_string());
        match self {
            Self::NoNodeState => "the register's node state is missing while its ledger has \
                 documents — start the service: it rebuilds the node state from the ledger and \
                 blocks the register for the operator (the lost-node-state recovery); \
                 adopt-register does not rebuild it"
                .to_string(),
            Self::DeliveryPending => "a document of the register is on its way to the tax \
                 service or awaits the operator's ruling — resolve it first (check-held / \
                 resolve-operator-pending)"
                .to_string(),
            Self::DocumentInFlight {
                lnd,
                doc_type,
                state,
            } => format!(
                "document lnd {lnd} ({doc_type}, {state}) is still in progress — let it finish or \
                 resolve it first"
            ),
            Self::LedgerHasIssuedDocuments {
                issued,
                our_last_delivered,
            } => format!(
                "this register issued {issued} documents here (our last delivered: {}) — to \
                 continue it from the tax service's latest document anyway (it worked in another \
                 program, or this database was restored from an older copy) run again with \
                 {RESUME_FLAG}; the dry run shows what it would do",
                our_last_delivered.as_deref().unwrap_or("none")
            ),
            Self::OfflineBacklog { count, lnd } => format!(
                "{count} document(s) issued offline here have not reached the tax service yet \
                 (the first: lnd {lnd}) — go-online and let them be delivered first"
            ),
            Self::ManualReconciliation {
                count,
                lnd,
                doc_type,
            } => format!(
                "{count} issued document(s) here are held for manual reconciliation (the first: \
                 lnd {lnd}, {doc_type}) — settle them first"
            ),
            Self::OfflineSessionOpen { state } => format!(
                "an offline session of the register is {state} — go-online and let its \
                 documents be delivered first"
            ),
            Self::ShiftOpen { observed } => {
                format!("the register's shift is {observed} here — close it first")
            }
            Self::NodeMode { mode } if mode == "BLOCKED" => "the register is BLOCKED, and not \
                 by the start's tip check on a mismatch with the tax service's latest document \
                 (the only block adopt-register lifts) — resolve that block first"
                .to_string(),
            Self::NodeMode { mode } => format!(
                "the register is {mode}, not ONLINE — resolve that first (resolve-operator-pending \
                 / reset-stop-mode / recheck-tip / go-online)"
            ),
            Self::NoDocumentOnServer { issued } => format!(
                "this register issued {issued} documents here, but the tax service holds no \
                 document of it — check the tax-service address (test or production) and the \
                 register number; nothing to continue from"
            ),
            Self::NextZNumberTooLow { given, current } => format!(
                "--next-z-number {given} is below the register's next Z number {current} — the Z \
                 counter is only ever raised"
            ),
            Self::ShiftOpenOnServer => "the tax service reports a shift open on this register — \
                 close the shift (Z report) in the program that opened it, then run \
                 adopt-register again"
                .to_string(),
            Self::OfflineSessionOnServer => "the tax service reports an unfinished offline \
                 session of this register — let the program that opened it deliver its offline \
                 documents and close the session (END) first"
                .to_string(),
            Self::TipUnreadable {
                dps_last_chk_id,
                stage,
                reason,
            } => format!(
                "the tax service's latest document ({dps_last_chk_id}) could not be read at the \
                 {stage} step ({reason})"
            ),
            Self::TipForeignRegister {
                dps_last_chk_id,
                found_fiscal_number,
                found_tn_digits,
                expected_fiscal_number,
                expected_tn_digits,
            } => format!(
                "the tax service's latest document ({dps_last_chk_id}) names register {} and \
                 taxpayer {}; this register is {expected_fiscal_number}, taxpayer \
                 {expected_tn_digits} — check the register's key, the tax-service address and \
                 the register number",
                shown(found_fiscal_number),
                shown(found_tn_digits),
            ),
        }
    }
}

/// Why a question to the tax service got no usable answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotAskedClass {
    /// The tax service could not be reached (or the answer was lost): try again later.
    Transport,
    /// The tax service answered, refusing (the key, the register's registration): trying
    /// again does not help.
    RefusedByServer,
    /// The answer could not be used (not decodable, an unexpected shape).
    UnusableAnswer,
}

impl NotAskedClass {
    pub fn code(self) -> &'static str {
        match self {
            Self::Transport => "TRANSPORT",
            Self::RefusedByServer => "REFUSED_BY_SERVER",
            Self::UnusableAnswer => "UNUSABLE_ANSWER",
        }
    }

    fn of(e: &DpsError) -> Self {
        match e {
            DpsError::Transport(_) | DpsError::Indeterminate { .. } => Self::Transport,
            DpsError::RemoteStatus { .. }
            | DpsError::Authorization { .. }
            | DpsError::Server { .. } => Self::RefusedByServer,
            _ => Self::UnusableAnswer,
        }
    }
}

/// A question the tax service did not answer usably.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotAsked {
    /// `statusRro` or `lastChk`.
    pub question: &'static str,
    pub class: NotAskedClass,
    /// The error, cut at 300 characters.
    pub error: String,
}

impl NotAsked {
    pub(super) fn new(question: &'static str, e: &DpsError) -> Self {
        Self {
            question,
            class: NotAskedClass::of(e),
            error: e.to_string().chars().take(300).collect(),
        }
    }

    /// What the operator reads.
    pub fn message(&self) -> String {
        let (question, error) = (self.question, &self.error);
        match self.class {
            NotAskedClass::Transport => format!(
                "the tax service could not be reached ({question}: {error}) — try again later"
            ),
            NotAskedClass::RefusedByServer => format!(
                "the tax service refused to answer ({question}: {error}) — check the register's \
                 key and that the register is registered with the tax service at this address; \
                 trying again will not help"
            ),
            NotAskedClass::UnusableAnswer => format!(
                "the tax service's answer could not be used ({question}: {error}) — try again \
                 later; if it repeats, report it"
            ),
        }
    }

    /// The command line's exit code: 77 (EX_NOPERM) for a refusal by the server, 75
    /// (EX_TEMPFAIL) otherwise.
    pub fn exit_code(&self) -> i32 {
        match self.class {
            NotAskedClass::RefusedByServer => 77,
            NotAskedClass::Transport | NotAskedClass::UnusableAnswer => 75,
        }
    }
}

/// A move of the Z counter: before, after, and why (`tip_document` / `operator` /
/// `unchanged`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZMove {
    pub before: i64,
    pub after: i64,
    pub source: &'static str,
}

/// The adoption that wrote something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adopted {
    /// The id the tax service gave its latest document.
    pub dps_last_chk_id: String,
    /// The new chain seed: `sha256` of that document's signed content.
    pub adopted_seed: [u8; 32],
    /// The seed before (`None` — genesis).
    pub previous_seed: Option<[u8; 32]>,
    /// The latest document's kind in words (`DocSummary::kind`, bounded).
    pub tip_kind: String,
    /// Whether a `chain_seed_transitions` row was written (the chain tip moved).
    pub witness_written: bool,
    /// `node_state.next_z_report_number` before and after, and why: `tip_document` /
    /// `operator` / `unchanged`.
    pub z_before: i64,
    pub z_after: i64,
    pub z_source: &'static str,
    /// The latest document's taxpayer number is neither of the register's configured ones (its
    /// tax number, its VAT payer number — [`TaxNumbers`]) — not a refusal (the question is
    /// asked by the register's number with its own key; older programs wrote `0` there),
    /// recorded and said in words.
    pub taxpayer_differs: Option<TaxpayerDiffers>,
    /// The register issued documents here (a re-adoption, with the operator's consent).
    pub history: Option<History>,
    /// The register was `BLOCKED` by the start's tip guard and is `ONLINE` now.
    pub block_lifted: bool,
    /// Re-adoption only: the offline codes not consumed here, removed — the other program may
    /// have been given and used the same codes (`drop_unused_offline_codes_tx`). `None` for a
    /// register that never issued a document here (nothing dropped).
    pub offline_codes_dropped: Option<DroppedCodes>,
}

/// The offline codes a re-adoption removed: how many, and the first and last code (by the
/// pool's order; `None` for a code row without the tax service's code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedCodes {
    pub count: i64,
    pub first: Option<String>,
    pub last: Option<String>,
}

/// Re-adoption: remove the register's offline codes not consumed here, in the caller's write
/// transaction. While the register worked past the gateway, the other program asked the tax
/// service for codes and was given the very codes this pool holds as unused (seen live
/// 2026-12-14), then used some; the pool's next offline session would take those, and the
/// drain would be refused (a code is used once). The rows are DELETED, not marked: a kept row
/// would make the next request's `INSERT OR IGNORE` (`offline_sessions::insert_dps_codes_tx`,
/// unique `(fiscal_number, dps_code)`) skip the same code for ever. Consumed codes — and the
/// documents bound to them — stay. New codes come from `request-offline-codes` (the command, the
/// maintenance page) or the service's automatic request; none is asked for here.
///
/// Every unused row, not only the usable ones (`offline_sessions::usable_codes`): the question here
/// is what rows to remove, not what a document can take, and an ordinal-only row goes with the rest.
async fn drop_unused_offline_codes_tx(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    fiscal_number: &str,
) -> anyhow::Result<DroppedCodes> {
    // ordering-justified: `(fiscal_number, code_lnd)` is the table's PRIMARY KEY, so `code_lnd`
    // is unique within one register — a total order (the order the pool hands codes out).
    let (first, last): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT (SELECT dps_code FROM offline_codes \
                  WHERE fiscal_number = ?1 AND consumed_at IS NULL ORDER BY code_lnd ASC LIMIT 1), \
                (SELECT dps_code FROM offline_codes \
                  WHERE fiscal_number = ?1 AND consumed_at IS NULL ORDER BY code_lnd DESC LIMIT 1)",
    )
    .bind(fiscal_number)
    .fetch_one(&mut **tx)
    .await?;
    let count =
        sqlx::query("DELETE FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NULL")
            .bind(fiscal_number)
            .execute(&mut **tx)
            .await?
            .rows_affected();
    Ok(DroppedCodes {
        count: i64::try_from(count)?,
        first,
        last,
    })
}

/// The latest document's taxpayer number (bounded, digits only; `None` — missing) and the
/// register's configured ones ([`TaxNumbers`], `<tax number> or <VAT number>` when it has both),
/// when the document names neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaxpayerDiffers {
    pub document: Option<String>,
    pub configured: String,
}

impl TaxpayerDiffers {
    /// What the operator reads.
    pub fn message(&self) -> String {
        format!(
            "the latest document carries taxpayer number {}, this register is configured with {} \
             — check that it is the same taxpayer",
            self.document.as_deref().unwrap_or("<missing>"),
            self.configured
        )
    }
}

/// What [`adopt`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Adoption {
    /// The chain now continues from the tax service's latest document.
    Adopted(Adopted),
    /// The tax service's latest document already is our chain seed. `z_raised` — the Z counter
    /// raised by the operator's number or the tax service's last Z (CRITICAL row); `None` —
    /// nothing written but an INFO row.
    AlreadyInStep {
        dps_last_chk_id: String,
        z_raised: Option<ZMove>,
    },
    /// The tax service holds no document of the register — nothing to adopt; `z_raised` as for
    /// [`Adoption::AlreadyInStep`] (only the operator's number can raise it here).
    Genesis { z_raised: Option<ZMove> },
    /// A precondition failed; a WARNING row is the only write.
    Refused(Refused),
    /// A question got no usable answer; a WARNING row is the only write.
    NotAsked(NotAsked),
}

/// The latest document as far as it was read, bounded for echoing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TipView {
    pub dps_last_chk_id: String,
    pub kind: String,
    pub fiscal_number: Option<String>,
    pub tn_digits: Option<String>,
    pub di: Option<u32>,
}

/// How one check of the dry run came out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// Passed; what was found.
    Ok(String),
    /// Not a refusal, but worth the operator's look (the taxpayer number differs).
    Note(String),
    /// The adoption would be refused for this.
    WouldRefuse(Refused),
    /// The question got no usable answer.
    NotAnswered(NotAsked),
    /// Could not be evaluated because an earlier step failed; why.
    NotEvaluated(String),
}

/// One line of the dry run: the check's name and how it came out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DryRunCheck {
    pub check: &'static str,
    pub outcome: CheckOutcome,
}

/// The dry run's final verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DryRunVerdict {
    WouldAdopt,
    AlreadyInStep,
    Genesis,
    /// The codes of every refusing check, in order, each once.
    WouldRefuse(Vec<&'static str>),
    /// Nothing refused, but a question got no usable answer.
    NotAnswered(NotAsked),
}

/// What [`dry_run`] found — every check and the verdict. Nothing was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DryRun {
    pub checks: Vec<DryRunCheck>,
    pub verdict: DryRunVerdict,
    /// The register issued documents here (`None` — it never did, or its node state is lost).
    pub history: Option<History>,
}

impl DryRun {
    /// The exit code of the real run with this verdict: 0, 64 for a refusal, 75 / 77 for a
    /// question not answered.
    pub fn exit_code(&self) -> i32 {
        match &self.verdict {
            DryRunVerdict::WouldAdopt | DryRunVerdict::AlreadyInStep | DryRunVerdict::Genesis => 0,
            DryRunVerdict::WouldRefuse(_) => 64,
            DryRunVerdict::NotAnswered(not_asked) => not_asked.exit_code(),
        }
    }
}

/// The Z counter after adoption — only ever raised: to the tax service's last Z number + 1
/// when its latest document is a Z report, to the operator's number when given, whichever is
/// higher; anything not above `current` leaves it. `(after, source)`, `source` one of
/// `tip_document` / `operator` / `unchanged`.
pub fn z_counter_after(
    current: i64,
    tip_z_no: Option<u32>,
    operator: Option<u32>,
) -> (i64, &'static str) {
    let mut after = current;
    let mut source = "unchanged";
    if let Some(z_no) = tip_z_no {
        let next = i64::from(z_no) + 1;
        if next > after {
            after = next;
            source = "tip_document";
        }
    }
    if let Some(given) = operator {
        let given = i64::from(given);
        if given > after {
            after = given;
            source = "operator";
        }
    }
    (after, source)
}

fn z_move(current: i64, tip_z_no: Option<u32>, operator: Option<u32>) -> ZMove {
    let (after, source) = z_counter_after(current, tip_z_no, operator);
    ZMove {
        before: current,
        after,
        source,
    }
}

/// What the preconditions read — the register's state, or its initial state when it is fresh.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Facts {
    seed: Option<[u8; 32]>,
    next_lnd: i64,
    next_z: i64,
    documents: i64,
    max_lnd: Option<i64>,
    /// No `node_state` row yet (a fresh register): the write transaction creates it first.
    fresh: bool,
    /// `node_state.mode` (`ONLINE` for a fresh register): `ONLINE`, or `BLOCKED` by the tip
    /// guard on a mismatch — every other mode is refused before facts are taken.
    mode: String,
    /// The register issued documents here.
    history: Option<History>,
}

/// The register's `node_state`, as found.
pub(super) enum NodeObs {
    Present {
        mode: String,
        shift_state: String,
        next_lnd: i64,
        seed: Option<[u8; 32]>,
        next_z: i64,
        pointer: bool,
    },
    /// No row and an empty ledger: the fresh register boot branch (a) initialises.
    Fresh,
    /// No row while the ledger has documents: boot's NC-03 rebuild.
    MissingWithLedger,
}

/// What the documents here say, read in one walk in chain order.
#[derive(Debug, Default)]
pub(super) struct DocStats {
    /// Documents issued here (`fiscal_documents::is_issued`).
    pub(super) issued: i64,
    /// The first document in flight or awaiting something, the offline backlog aside.
    pub(super) in_flight: Option<Refused>,
    /// The offline backlog: how many, the first one's lnd.
    pub(super) backlog: Option<(i64, i64)>,
    /// Issued documents held for manual reconciliation that nobody ruled on
    /// (`fiscal_documents::is_undecided`): how many, the first one's lnd and type.
    pub(super) manual: Option<(i64, i64, String)>,
}

impl DocStats {
    /// One more document, in chain order.
    fn add(
        &mut self,
        lnd: i64,
        doc_type: String,
        state: String,
        offline_fiscal_no: Option<i64>,
        server_fiscal_no: Option<&str>,
        chain_superseded: bool,
    ) {
        let issued = fiscal_documents::is_issued(&state, offline_fiscal_no, server_fiscal_no);
        if issued {
            self.issued += 1;
        }
        // Settled by a person's ruling, online or offline: nothing waits for anything.
        if fiscal_documents::is_ruled_out(&state, chain_superseded) {
            return;
        }
        if offline_fiscal_no.is_some() && OFFLINE_BACKLOG_STATES.contains(&state.as_str()) {
            self.backlog = Some(match self.backlog {
                None => (1, lnd),
                Some((count, first)) => (count + 1, first),
            });
            return;
        }
        if issued && fiscal_documents::is_undecided(&state, chain_superseded) {
            self.manual = Some(match self.manual.take() {
                None => (1, lnd, doc_type),
                Some((count, first, first_type)) => (count + 1, first, first_type),
            });
            return;
        }
        // Settled: an issued document the tax service took or refused for good; a non-issued
        // artifact of a refusal (and an online document in manual reconciliation).
        let settled = if issued {
            SETTLED_ISSUED_STATES.contains(&state.as_str())
        } else {
            RESTING_NON_ISSUED_STATES.contains(&state.as_str())
        };
        if !settled && self.in_flight.is_none() {
            self.in_flight = Some(Refused::DocumentInFlight {
                lnd,
                doc_type,
                state,
            });
        }
    }
}

/// Everything L0–L5 look at, read on one connection. Also what the check before
/// deregistration reads (`deregistration_check`).
pub(super) struct Local {
    pub(super) node: NodeObs,
    /// The cause of the register's block — read only for a `BLOCKED` register.
    block: Option<BlockCause>,
    pub(super) fenced: bool,
    pub(super) docs: DocStats,
    /// `fiscal_documents::last_submitted_server_fiscal_no`.
    our_last_delivered: Option<String>,
    /// The register's offline codes not consumed here.
    unused_codes: i64,
    pub(super) session: Option<String>,
    pub(super) unclosed_shift: Option<String>,
    pub(super) documents: i64,
    max_lnd: Option<i64>,
}

type NodeRow = (String, String, i64, Option<Vec<u8>>, i64, Option<Vec<u8>>);
type DocRow = (i64, String, String, Option<i64>, Option<String>, bool);

/// Read what L0–L5 look at, on `conn` (a pool connection before the wire, the write
/// transaction's after it). Read-only.
pub(super) async fn observe(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Local> {
    // The ledger's size; `MAX(lnd)` over every state is boot's "fresh register" test
    // (`fiscal_documents::max_lnd_any_state`).
    let (documents, max_lnd): (i64, Option<i64>) =
        sqlx::query_as("SELECT COUNT(*), MAX(lnd) FROM fiscal_documents WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_one(&mut *conn)
            .await?;
    let node: Option<NodeRow> = sqlx::query_as(
        "SELECT mode, shift_state, next_lnd, last_known_unsigned_xml_sha256, \
                next_z_report_number, active_delivery_reservation_id \
         FROM node_state WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut *conn)
    .await?;
    let node = match node {
        Some((mode, shift_state, next_lnd, seed_raw, next_z, pointer)) => {
            let seed = match seed_raw {
                None => None,
                Some(raw) => Some(<[u8; 32]>::try_from(raw.as_slice()).map_err(|_| {
                    sqlx::Error::Decode(
                        format!(
                            "node_state.last_known_unsigned_xml_sha256: expected 32 bytes, got {}",
                            raw.len()
                        )
                        .into(),
                    )
                })?),
            };
            NodeObs::Present {
                mode,
                shift_state,
                next_lnd,
                seed,
                next_z,
                pointer: pointer.is_some(),
            }
        }
        None if max_lnd.is_none() => NodeObs::Fresh,
        None => NodeObs::MissingWithLedger,
    };
    let fenced: i64 = sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM delivery_reservation \
         WHERE fiscal_number = ? AND ({ACTIVE_FENCE_STATE_PREDICATE}))"
    ))
    .bind(fiscal_number)
    .fetch_one(&mut *conn)
    .await?;
    // L2 — every document, in chain order: how many were issued (a register WITH history), the
    // first in flight, the offline backlog, the issued ones held for manual reconciliation.
    let mut docs = DocStats::default();
    {
        // ordering-justified: `ux_fd_fn_lnd(fiscal_number, lnd)` is UNIQUE and the query is
        // scoped to one register, so `lnd` is a total order — the first offending document is
        // always the same.
        let mut rows = sqlx::query_as::<_, DocRow>(
            "SELECT lnd, doc_type, state, offline_fiscal_no, server_fiscal_no, \
                    chain_superseded_at IS NOT NULL \
             FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd ASC",
        )
        .bind(fiscal_number)
        .fetch(&mut *conn);
        while let Some((
            lnd,
            doc_type,
            state,
            offline_fiscal_no,
            server_fiscal_no,
            chain_superseded,
        )) = rows.try_next().await?
        {
            docs.add(
                lnd,
                doc_type,
                state,
                offline_fiscal_no,
                server_fiscal_no.as_deref(),
                chain_superseded,
            );
        }
    }
    let our_last_delivered =
        fiscal_documents::last_submitted_server_fiscal_no(&mut *conn, fiscal_number).await?;
    // The rows the adoption would delete (`drop_unused_offline_codes_tx`), usable or not.
    let unused_codes: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NULL",
    )
    .bind(fiscal_number)
    .fetch_one(&mut *conn)
    .await?;
    // Only a BLOCKED register's block is looked up (the audit journal is read for it).
    let block = match &node {
        NodeObs::Present { mode, .. } if mode == "BLOCKED" => {
            Some(super::tip_block::block_cause(&mut *conn, fiscal_number).await?)
        }
        _ => None,
    };
    let session: Option<String> = sqlx::query_scalar(
        "SELECT state FROM offline_sessions \
         WHERE fiscal_number = ? AND state IN ('OPENING','OPEN','DRAINING') LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut *conn)
    .await?;
    let unclosed_shift: Option<String> =
        crate::db::repositories::shifts::unclosed_shift_state_for_fn(&mut *conn, fiscal_number)
            .await?;
    Ok(Local {
        node,
        block,
        fenced: fenced == 1,
        docs,
        our_last_delivered,
        unused_codes,
        session,
        unclosed_shift,
        documents,
        max_lnd,
    })
}

impl Local {
    /// The register WITH history here, or `None` (it never issued a document).
    fn history(&self) -> Option<History> {
        (self.docs.issued > 0).then(|| History {
            issued: self.docs.issued,
            our_last_delivered: self.our_last_delivered.clone(),
            tax_service_last: None,
        })
    }

    /// L0–L5, in the order the real run refuses: every check and how it came out.
    fn evaluate(&self, opts: AdoptOptions) -> Vec<DryRunCheck> {
        let line = |check: &'static str, outcome: CheckOutcome| DryRunCheck { check, outcome };
        let no_node = || CheckOutcome::NotEvaluated("no node state".to_string());
        let mut out = Vec::new();
        // L0 — the node state.
        out.push(line(
            "node state",
            match &self.node {
                NodeObs::Present { .. } => CheckOutcome::Ok("present".to_string()),
                NodeObs::Fresh => CheckOutcome::Ok(
                    "none yet and no document: the register's initial state (ONLINE, shift \
                     closed, next local number 1, no seed) — the adoption creates it"
                        .to_string(),
                ),
                NodeObs::MissingWithLedger => CheckOutcome::WouldRefuse(Refused::NoNodeState),
            },
        ));
        // L5 — ONLINE, or BLOCKED by the start's tip guard on a mismatch (re-adoption lifts it).
        out.push(line(
            "mode",
            match (&self.node, &self.block) {
                (
                    NodeObs::Present { mode, .. },
                    Some(BlockCause::TipMismatch {
                        dps_last_chk_id,
                        expected_server_fiscal_no,
                    }),
                ) if mode == "BLOCKED" => CheckOutcome::Ok(format!(
                    "BLOCKED by the start's tip check (the tax service's latest document {}, \
                     ours {}) — the adoption lifts the block",
                    dps_last_chk_id.as_deref().unwrap_or("unknown"),
                    expected_server_fiscal_no.as_deref().unwrap_or("unknown"),
                )),
                (NodeObs::Present { mode, .. }, _) if mode != "ONLINE" => {
                    CheckOutcome::WouldRefuse(Refused::NodeMode { mode: mode.clone() })
                }
                (NodeObs::Present { .. } | NodeObs::Fresh, _) => {
                    CheckOutcome::Ok("ONLINE".to_string())
                }
                (NodeObs::MissingWithLedger, _) => no_node(),
            },
        ));
        // L1 — no delivery in flight or awaiting the operator (the shared fence predicate and
        // the node's pointer).
        let pointer = matches!(self.node, NodeObs::Present { pointer: true, .. });
        out.push(line(
            "delivery",
            if self.fenced || pointer {
                CheckOutcome::WouldRefuse(Refused::DeliveryPending)
            } else {
                CheckOutcome::Ok("none in flight or awaiting a ruling".to_string())
            },
        ));
        // L2 — none in flight.
        out.push(line(
            "documents",
            match &self.docs.in_flight {
                Some(refusal) => CheckOutcome::WouldRefuse(refusal.clone()),
                None if self.docs.issued == 0 => CheckOutcome::Ok(format!(
                    "{} here, none issued, none in flight",
                    self.documents
                )),
                None => CheckOutcome::Ok(format!(
                    "{} here, {} issued, none in flight",
                    self.documents, self.docs.issued
                )),
            },
        ));
        // L2a — a register WITH history: only with the operator's consent.
        out.push(line(
            "history (here)",
            match self.history() {
                None => CheckOutcome::Ok("none — no document was issued here".to_string()),
                Some(history) if opts.resume_after_other_program => CheckOutcome::Ok(format!(
                    "issued {} documents here; our last delivered: {} — {RESUME_FLAG} given",
                    history.issued,
                    history.our_last_delivered.as_deref().unwrap_or("none"),
                )),
                Some(history) => CheckOutcome::WouldRefuse(Refused::LedgerHasIssuedDocuments {
                    issued: history.issued,
                    our_last_delivered: history.our_last_delivered,
                }),
            },
        ));
        // L2b — nothing issued offline is still on its way.
        out.push(line(
            "offline backlog (here)",
            match self.docs.backlog {
                Some((count, lnd)) => {
                    CheckOutcome::WouldRefuse(Refused::OfflineBacklog { count, lnd })
                }
                None => CheckOutcome::Ok("none".to_string()),
            },
        ));
        // L2c — no issued document awaits manual reconciliation.
        out.push(line(
            "manual reconciliation (here)",
            match &self.docs.manual {
                Some((count, lnd, doc_type)) => {
                    CheckOutcome::WouldRefuse(Refused::ManualReconciliation {
                        count: *count,
                        lnd: *lnd,
                        doc_type: doc_type.clone(),
                    })
                }
                None => CheckOutcome::Ok("none".to_string()),
            },
        ));
        // L3 — no offline session.
        out.push(line(
            "offline session (here)",
            match &self.session {
                Some(state) => CheckOutcome::WouldRefuse(Refused::OfflineSessionOpen {
                    state: state.clone(),
                }),
                None => CheckOutcome::Ok("none".to_string()),
            },
        ));
        // L4 — the shift closed: the projection AND every shift row (a dead `ERROR` shift aside).
        out.push(line(
            "shift (here)",
            match (&self.node, &self.unclosed_shift) {
                (NodeObs::Present { shift_state, .. }, _) if shift_state != "CLOSED" => {
                    CheckOutcome::WouldRefuse(Refused::ShiftOpen {
                        observed: shift_state.clone(),
                    })
                }
                (_, Some(observed)) => CheckOutcome::WouldRefuse(Refused::ShiftOpen {
                    observed: observed.clone(),
                }),
                (NodeObs::MissingWithLedger, None) => no_node(),
                _ => CheckOutcome::Ok("closed".to_string()),
            },
        ));
        out
    }

    /// The facts the write needs: the node state, or the fresh register's initial state.
    fn facts(&self) -> Option<Facts> {
        match &self.node {
            NodeObs::Present {
                mode,
                next_lnd,
                seed,
                next_z,
                ..
            } => Some(Facts {
                seed: *seed,
                next_lnd: *next_lnd,
                next_z: *next_z,
                documents: self.documents,
                max_lnd: self.max_lnd,
                fresh: false,
                mode: mode.clone(),
                history: self.history(),
            }),
            // What `boot_phase::initialise_fresh_node_state_tx` writes (`next_z_report_number`
            // takes the column's DEFAULT 1).
            NodeObs::Fresh => Some(Facts {
                seed: None,
                next_lnd: 1,
                next_z: 1,
                documents: self.documents,
                max_lnd: self.max_lnd,
                fresh: true,
                mode: "ONLINE".to_string(),
                history: None,
            }),
            NodeObs::MissingWithLedger => None,
        }
    }
}

/// The operator's Z number against the counter: refused when below it.
fn z_number_check(facts: Option<&Facts>, opts: AdoptOptions) -> CheckOutcome {
    match (opts.next_z_number, facts) {
        (None, _) => CheckOutcome::Ok("none given".to_string()),
        (Some(_), None) => CheckOutcome::NotEvaluated("no node state".to_string()),
        (Some(given), Some(facts)) if i64::from(given) < facts.next_z => {
            CheckOutcome::WouldRefuse(Refused::NextZNumberTooLow {
                given,
                current: facts.next_z,
            })
        }
        (Some(given), Some(facts)) => {
            CheckOutcome::Ok(format!("{given}, not below the counter {}", facts.next_z))
        }
    }
}

/// L0–L5 on `conn`, stopping at the first refusal (the real run).
async fn check(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    opts: AdoptOptions,
) -> sqlx::Result<Result<Facts, Refused>> {
    let local = observe(conn, fiscal_number).await?;
    for line in local.evaluate(opts) {
        if let CheckOutcome::WouldRefuse(refusal) = line.outcome {
            return Ok(Err(refusal));
        }
    }
    Ok(local.facts().ok_or(Refused::NoNodeState))
}

/// The local preconditions and the operator's Z number, read-only, on a pool connection.
async fn check_local(
    pool: &SqlitePool,
    fiscal_number: &str,
    opts: AdoptOptions,
) -> sqlx::Result<Result<Facts, Refused>> {
    let facts = {
        let mut conn = pool.acquire().await?;
        check(&mut conn, fiscal_number, opts).await?
    };
    let facts = match facts {
        Ok(f) => f,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if let CheckOutcome::WouldRefuse(refusal) = z_number_check(Some(&facts), opts) {
        return Ok(Err(refusal));
    }
    Ok(Ok(facts))
}

/// The two questions, outside every transaction (invariant #1).
async fn ask(tax: TaxService<'_>) -> Result<(StatusSnapshot, Option<CheckAck>), NotAsked> {
    let status = tax
        .dps
        .status_rro(tax.fn_sign)
        .await
        .map_err(|e| NotAsked::new("statusRro", &e))?;
    let last = match tax.dps.last_chk(tax.fn_sign).await {
        Ok(ack) => Some(ack),
        Err(DpsError::NotFound) => None,
        Err(e) => return Err(NotAsked::new("lastChk", &e)),
    };
    Ok((status, last))
}

/// What the answers decide (S2–S7). Pure.
enum Plan {
    Refuse(Refused),
    Genesis,
    InStep {
        tip: TipView,
        tip_z_no: Option<u32>,
    },
    Adopt {
        tip: TipView,
        summary: Box<DocSummary>,
        seed: [u8; 32],
        data_sign_sha256: [u8; 32],
        taxpayer_differs: Option<TaxpayerDiffers>,
    },
}

fn plan(
    fiscal_number: &str,
    numbers: TaxNumbers<'_>,
    facts: &Facts,
    status: &StatusSnapshot,
    last: Option<&CheckAck>,
) -> Plan {
    // S5 — no shift open there (operator decision D3).
    if status.open_shift {
        return Plan::Refuse(Refused::ShiftOpenOnServer);
    }
    // S6 — the register online there (an offline session it took the BEGIN of is unfinished).
    if !status.online {
        return Plan::Refuse(Refused::OfflineSessionOnServer);
    }
    // S2 — no document there at all: nothing to adopt — and for a register that issued
    // documents here, the wrong tax service (or register).
    let Some(ack) = last.filter(|a| !a.data_sign.is_empty()) else {
        return match &facts.history {
            Some(history) => Plan::Refuse(Refused::NoDocumentOnServer {
                issued: history.issued,
            }),
            None => Plan::Genesis,
        };
    };
    // S3 — the signed envelope, then its content, readable.
    let read = match read_tip(ack) {
        TipRead::Unreadable(refusal) => return Plan::Refuse(refusal),
        TipRead::Read(read) => read,
    };
    // S6 — the latest document not an offline session's BEGIN — before S4, so a BEGIN is
    // reported as the unfinished offline session it is, never as a foreign register.
    if read.summary.c_type.as_deref() == Some("109") {
        return Plan::Refuse(Refused::OfflineSessionOnServer);
    }
    // S4 — this register's document (its number, compared on the raw field). The taxpayer
    // number is not a refusal: the other program writes the VAT number or `0` there.
    let (fn_ok, _) = read.ours(fiscal_number, numbers);
    if !fn_ok {
        return Plan::Refuse(read.foreign(fiscal_number, numbers));
    }
    // S7 — already our seed.
    if facts.seed == Some(read.seed) {
        return Plan::InStep {
            tip_z_no: read.summary.z_no,
            tip: read.tip,
        };
    }
    Plan::Adopt {
        taxpayer_differs: read.taxpayer_differs(fiscal_number, numbers),
        tip: read.tip,
        summary: Box::new(read.summary),
        seed: read.seed,
        data_sign_sha256: Sha256::digest(&ack.data_sign).into(),
    }
}

/// The latest document, read.
pub(super) struct Read {
    content_len: usize,
    /// The seed it gives: `sha256` of the raw signed content, nothing parsed.
    pub(super) seed: [u8; 32],
    pub(super) summary: DocSummary,
    pub(super) tip: TipView,
}

pub(super) enum TipRead {
    /// The envelope, or its content, cannot be read (`TipUnreadable` with the stage).
    Unreadable(Refused),
    Read(Read),
}

/// S3 — read the latest document: the signed envelope (`envelope`), its content (`content`:
/// non-empty, a fiscal document), then the fields.
pub(super) fn read_tip(ack: &CheckAck) -> TipRead {
    let dps_last_chk_id = bounded_word(&ack.id);
    let content = match prro_crypto::cms::signed_data::extract_econtent(&ack.data_sign) {
        Ok(c) => c,
        Err(e) => {
            return TipRead::Unreadable(Refused::TipUnreadable {
                dps_last_chk_id,
                stage: "envelope",
                reason: e.to_string().chars().take(200).collect(),
            })
        }
    };
    if content.is_empty() || !String::from_utf8_lossy(&content).contains("<DAT") {
        return TipRead::Unreadable(Refused::TipUnreadable {
            dps_last_chk_id,
            stage: "content",
            reason: format!(
                "{} bytes of signed content, no fiscal document in it",
                content.len()
            ),
        });
    }
    let summary = parse_doc_summary(&content);
    let tip = TipView {
        dps_last_chk_id,
        kind: bounded_word(&summary.kind()),
        fiscal_number: summary.fiscal_number.as_deref().map(bounded_number),
        tn_digits: summary.tn_digits.as_deref().map(bounded_number),
        di: summary.di,
    };
    TipRead::Read(Read {
        content_len: content.len(),
        seed: Sha256::digest(&content).into(),
        summary,
        tip,
    })
}

impl Read {
    /// S4 — (the register matches, the taxpayer matches — EITHER of its numbers,
    /// [`TaxNumbers`]), on the raw fields.
    fn ours(&self, fiscal_number: &str, numbers: TaxNumbers<'_>) -> (bool, bool) {
        (
            self.summary.fiscal_number.as_deref() == Some(fiscal_number),
            numbers
                .named_by(self.summary.tn_digits.as_deref())
                .is_some(),
        )
    }

    /// The taxpayer numbers, when the document names neither of the register's (bounded).
    fn taxpayer_differs(
        &self,
        fiscal_number: &str,
        numbers: TaxNumbers<'_>,
    ) -> Option<TaxpayerDiffers> {
        let (_, tn_ok) = self.ours(fiscal_number, numbers);
        (!tn_ok).then(|| TaxpayerDiffers {
            document: self.tip.tn_digits.clone(),
            configured: numbers.shown(),
        })
    }

    /// S4's refusal: both pairs, bounded.
    fn foreign(&self, fiscal_number: &str, numbers: TaxNumbers<'_>) -> Refused {
        Refused::TipForeignRegister {
            dps_last_chk_id: self.tip.dps_last_chk_id.clone(),
            found_fiscal_number: self.tip.fiscal_number.clone(),
            found_tn_digits: self.tip.tn_digits.clone(),
            expected_fiscal_number: bounded_number(fiscal_number),
            expected_tn_digits: numbers.shown(),
        }
    }
}

fn status_json(status: &StatusSnapshot) -> serde_json::Value {
    serde_json::json!({
        "open_shift": status.open_shift,
        "online": status.online,
        "last_signer": status.last_signer,
    })
}

fn refusal_payload(
    fiscal_number: &str,
    refusal: &Refused,
    endpoint: Option<&str>,
    answers: Option<(&StatusSnapshot, Option<&str>)>,
) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "code": refusal.code(),
        "message": refusal.message(),
        "endpoint": endpoint,
    });
    if let Some((status, dps_last_chk_id)) = answers {
        payload["server_status"] = status_json(status);
        payload["dps_last_chk_id"] = serde_json::json!(dps_last_chk_id);
    }
    payload
}

async fn refuse(
    pool: &SqlitePool,
    fiscal_number: &str,
    actor: Option<&str>,
    refusal: Refused,
    payload: serde_json::Value,
) -> anyhow::Result<Adoption> {
    audit_log::append(
        pool,
        "node_state",
        fiscal_number,
        REFUSED_EVENT,
        Severity::Warning,
        actor,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(Adoption::Refused(refusal))
}

/// A rolled-back write transaction (a breach of the lease, or a database failure) leaves a
/// CRITICAL row, best effort: when the database itself fails, the row may not be written and
/// the error is what the caller reports.
async fn record_abort(
    pool: &SqlitePool,
    fiscal_number: &str,
    actor: Option<&str>,
    endpoint: Option<&str>,
    error: &anyhow::Error,
) {
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "error": format!("{error:#}").chars().take(500).collect::<String>(),
        "endpoint": endpoint,
    });
    if let Err(e) = audit_log::append(
        pool,
        "node_state",
        fiscal_number,
        ABORTED_EVENT,
        Severity::Critical,
        actor,
        Some(&payload.to_string()),
    )
    .await
    {
        tracing::error!(fiscal_number, error = %e, "adopt-register: could not record an aborted adoption");
    }
}

/// Continue the chain of `fiscal_number` from the tax service's latest document (module docs).
///
/// The caller holds the register's write lease (`operator_actions::ActionRunner`).
/// `numbers` — the register's taxpayer numbers (`fiscal_number_config`: the tax number and the
/// VAT payer number); `actor` — `None` for the command line, the admin page's name for the page.
/// `Err` only for a database failure, or for a chain seed that moved while the tax service was
/// asked (a breach of the lease, nothing written but the CRITICAL `REGISTER_ADOPT_ABORTED` row).
pub async fn adopt(
    pool: &SqlitePool,
    fiscal_number: &str,
    numbers: TaxNumbers<'_>,
    tax: TaxService<'_>,
    actor: Option<&str>,
    opts: AdoptOptions,
) -> anyhow::Result<Adoption> {
    let endpoint = tax.endpoint;
    // (1) The local preconditions, read-only; a refusal asks the tax service nothing.
    let facts = match check_local(pool, fiscal_number, opts).await? {
        Ok(f) => f,
        Err(refusal) => {
            let payload = refusal_payload(fiscal_number, &refusal, endpoint, None);
            return refuse(pool, fiscal_number, actor, refusal, payload).await;
        }
    };

    // (2) ONE statusRro and ONE lastChk, outside every transaction (invariant #1).
    let (status, last) = match ask(tax).await {
        Ok(answers) => answers,
        Err(not_asked) => {
            let payload = serde_json::json!({
                "fiscal_number": fiscal_number,
                "question": not_asked.question,
                "class": not_asked.class.code(),
                "error": not_asked.error,
                "endpoint": endpoint,
            });
            audit_log::append(
                pool,
                "node_state",
                fiscal_number,
                NOT_ASKED_EVENT,
                Severity::Warning,
                actor,
                Some(&payload.to_string()),
            )
            .await?;
            return Ok(Adoption::NotAsked(not_asked));
        }
    };
    let dps_last_chk_id = last.as_ref().map(|a| bounded_word(&a.id));

    // (3) The tax service's answers.
    match plan(fiscal_number, numbers, &facts, &status, last.as_ref()) {
        Plan::Refuse(refusal) => {
            let payload = refusal_payload(
                fiscal_number,
                &refusal,
                endpoint,
                Some((&status, dps_last_chk_id.as_deref())),
            );
            refuse(pool, fiscal_number, actor, refusal, payload).await
        }
        Plan::Genesis => {
            confirm_chain_start(pool, fiscal_number, actor, &facts, dps_last_chk_id).await?;
            let z = z_move(facts.next_z, None, opts.next_z_number);
            if z.after == z.before {
                return Ok(Adoption::Genesis { z_raised: None });
            }
            let context = serde_json::json!({ "matched_by": "GENESIS" });
            match raise_z_counter(
                pool,
                fiscal_number,
                actor,
                endpoint,
                &facts,
                None,
                opts,
                context,
            )
            .await?
            {
                Ok(z_raised) => Ok(Adoption::Genesis { z_raised }),
                Err(refusal) => Ok(Adoption::Refused(refusal)),
            }
        }
        Plan::InStep { tip, tip_z_no } => {
            let z = z_move(facts.next_z, tip_z_no, opts.next_z_number);
            if z.after == z.before {
                let payload = serde_json::json!({
                    "fiscal_number": fiscal_number,
                    "dps_last_chk_id": tip.dps_last_chk_id,
                    "matched_by": "CHAIN_TIP_CONTENT",
                    "seed": facts.seed.as_ref().map(|s| hex_lower(&s[..])),
                    "endpoint": endpoint,
                });
                audit_log::append(
                    pool,
                    "node_state",
                    fiscal_number,
                    NOTHING_TO_DO_EVENT,
                    Severity::Info,
                    actor,
                    Some(&payload.to_string()),
                )
                .await?;
                return Ok(Adoption::AlreadyInStep {
                    dps_last_chk_id: tip.dps_last_chk_id,
                    z_raised: None,
                });
            }
            let context = serde_json::json!({
                "matched_by": "CHAIN_TIP_CONTENT",
                "dps_last_chk_id": tip.dps_last_chk_id,
            });
            match raise_z_counter(
                pool,
                fiscal_number,
                actor,
                endpoint,
                &facts,
                tip_z_no,
                opts,
                context,
            )
            .await?
            {
                Ok(z_raised) => Ok(Adoption::AlreadyInStep {
                    dps_last_chk_id: tip.dps_last_chk_id,
                    z_raised,
                }),
                Err(refusal) => Ok(Adoption::Refused(refusal)),
            }
        }
        Plan::Adopt {
            tip,
            summary,
            seed,
            data_sign_sha256,
            taxpayer_differs,
        } => {
            write_adoption(
                pool,
                fiscal_number,
                actor,
                endpoint,
                &facts,
                &status,
                tip,
                *summary,
                seed,
                data_sign_sha256,
                taxpayer_differs,
                opts,
            )
            .await
        }
    }
}

/// The re-check inside a write transaction: L0–L5 again, and the seed still the one read before
/// the questions. A refusal writes its WARNING row in the transaction and is returned; a moved
/// seed is an error (the lease was breached) and rolls the transaction back.
async fn recheck_in_tx(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    fiscal_number: &str,
    actor: Option<&str>,
    seed_before: Option<[u8; 32]>,
    opts: AdoptOptions,
    refusal_context: serde_json::Value,
) -> anyhow::Result<Result<Facts, Refused>> {
    let facts = match check(tx, fiscal_number, opts).await? {
        Ok(f) => f,
        Err(refusal) => {
            // The state moved while the tax service was asked: refused, as before it.
            let mut payload = refusal_context;
            payload["code"] = serde_json::json!(refusal.code());
            payload["message"] = serde_json::json!(refusal.message());
            audit_log::append_tx(
                tx,
                "node_state",
                fiscal_number,
                REFUSED_EVENT,
                Severity::Warning,
                actor,
                Some(&payload.to_string()),
            )
            .await?;
            return Ok(Err(refusal));
        }
    };
    anyhow::ensure!(
        facts.seed == seed_before,
        "adopt-register: the chain seed of {fiscal_number} moved while the tax service was \
         asked — nothing was changed"
    );
    // A fresh register (the service never started with it): its initial node state, by the
    // boot's own initialiser, in this transaction — before anything is written onto it.
    if facts.fresh {
        super::boot_phase::initialise_fresh_node_state_tx(tx, fiscal_number).await?;
    }
    Ok(Ok(facts))
}

/// Raise the Z counter only (the chain in step, or no document there): one write transaction,
/// after the same re-check; a CRITICAL row when it moves, nothing when it does not.
#[allow(clippy::too_many_arguments)]
async fn raise_z_counter(
    pool: &SqlitePool,
    fiscal_number: &str,
    actor: Option<&str>,
    endpoint: Option<&str>,
    facts: &Facts,
    tip_z_no: Option<u32>,
    opts: AdoptOptions,
    context: serde_json::Value,
) -> anyhow::Result<Result<Option<ZMove>, Refused>> {
    let fn_owned = fiscal_number.to_string();
    let actor_owned = actor.map(str::to_string);
    let endpoint_owned = endpoint.map(str::to_string);
    let seed_before = facts.seed;
    let refusal_context = serde_json::json!({
        "fiscal_number": fiscal_number,
        "endpoint": endpoint,
        "dps_last_chk_id": context.get("dps_last_chk_id").cloned(),
    });
    let result = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let facts = match recheck_in_tx(
                tx,
                &fn_owned,
                actor_owned.as_deref(),
                seed_before,
                opts,
                refusal_context,
            )
            .await?
            {
                Ok(f) => f,
                Err(refusal) => return Ok(Err(refusal)),
            };
            let z = z_move(facts.next_z, tip_z_no, opts.next_z_number);
            if z.after == z.before {
                return Ok(Ok(None));
            }
            move_z_counter(tx, &fn_owned, z).await?;
            let mut payload = context;
            payload["fiscal_number"] = serde_json::json!(fn_owned);
            payload["endpoint"] = serde_json::json!(endpoint_owned);
            payload["z_counter"] = z_json(z);
            audit_log::append_tx(
                tx,
                "node_state",
                &fn_owned,
                Z_COUNTER_RAISED_EVENT,
                Severity::Critical,
                actor_owned.as_deref(),
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<Result<Option<ZMove>, Refused>, anyhow::Error>(Ok(Some(z)))
        })
    })
    .await;
    if let Err(e) = &result {
        record_abort(pool, fiscal_number, actor, endpoint, e).await;
    }
    result
}

fn z_json(z: ZMove) -> serde_json::Value {
    serde_json::json!({ "before": z.before, "after": z.after, "source": z.source })
}

/// `UPDATE … next_z_report_number` from `z.before` to `z.after` — exactly one row, or an error.
async fn move_z_counter(
    tx: &mut crate::db::tx::WriteTxConn<'_>,
    fiscal_number: &str,
    z: ZMove,
) -> anyhow::Result<()> {
    let moved = sqlx::query(
        "UPDATE node_state SET next_z_report_number = ? \
         WHERE fiscal_number = ? AND next_z_report_number = ?",
    )
    .bind(z.after)
    .bind(fiscal_number)
    .bind(z.before)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    anyhow::ensure!(
        moved == 1,
        "adopt-register: the Z counter of {fiscal_number} moved — nothing was changed"
    );
    Ok(())
}

/// Step 4 of an adoption that moves the seed (module docs).
#[allow(clippy::too_many_arguments)]
async fn write_adoption(
    pool: &SqlitePool,
    fiscal_number: &str,
    actor: Option<&str>,
    endpoint: Option<&str>,
    facts: &Facts,
    status: &StatusSnapshot,
    tip: TipView,
    summary: DocSummary,
    seed: [u8; 32],
    data_sign_sha256: [u8; 32],
    taxpayer_differs: Option<TaxpayerDiffers>,
    opts: AdoptOptions,
) -> anyhow::Result<Adoption> {
    let fn_owned = fiscal_number.to_string();
    let actor_owned = actor.map(str::to_string);
    let endpoint_owned = endpoint.map(str::to_string);
    let seed_before = facts.seed;
    let status_value = status_json(status);
    let refusal_context = serde_json::json!({
        "fiscal_number": fiscal_number,
        "endpoint": endpoint,
        "server_status": status_value,
        "dps_last_chk_id": tip.dps_last_chk_id,
    });
    let written = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let facts = match recheck_in_tx(
                tx,
                &fn_owned,
                actor_owned.as_deref(),
                seed_before,
                opts,
                refusal_context,
            )
            .await?
            {
                Ok(f) => f,
                Err(refusal) => return Ok(Err(refusal)),
            };
            // The seed.
            let updated = node_state::update_last_known_xml_sha_tx(tx, &fn_owned, &seed).await?;
            anyhow::ensure!(
                updated,
                "adopt-register: node_state of {fn_owned} vanished — nothing was changed"
            );
            // The witness — only when the chain tip the projection reads actually moves (after a
            // lost node_state the earlier adoption's witness already holds this seed).
            let projected =
                fiscal_documents::active_chain_tip_unsigned_xml_sha256(&mut **tx, &fn_owned)
                    .await?;
            let witness_written = projected.as_deref() != Some(&seed[..]);
            if witness_written {
                chain_seed_transitions::insert_seed_transition_tx(
                    tx,
                    &fn_owned,
                    facts.next_lnd,
                    &seed,
                    chain_seed_transitions::SOURCE_ADOPTED,
                )
                .await?;
            }
            // The Z counter — only ever raised.
            let z = z_move(facts.next_z, summary.z_no, opts.next_z_number);
            if z.after != z.before {
                move_z_counter(tx, &fn_owned, z).await?;
            }
            // Re-adoption only: the codes this pool holds as unused may be the other program's
            // by now — removed; nothing is asked for here.
            let offline_codes_dropped = match facts.history {
                Some(_) => Some(drop_unused_offline_codes_tx(tx, &fn_owned).await?),
                None => None,
            };
            // The block the start's tip guard put on the mismatch this adoption resolves
            // (re-checked above: a BLOCKED register passes only with that cause, and with no
            // offline session — so ONLINE, as `tip_block` lifts a session-less register).
            let block_lifted = facts.mode == "BLOCKED";
            if block_lifted {
                let moved = sqlx::query(
                    "UPDATE node_state SET mode = 'ONLINE' \
                     WHERE fiscal_number = ? AND mode = 'BLOCKED'",
                )
                .bind(&fn_owned)
                .execute(&mut **tx)
                .await?
                .rows_affected();
                anyhow::ensure!(
                    moved == 1,
                    "adopt-register: {fn_owned} left BLOCKED while it was adopted — nothing was \
                     changed"
                );
            }
            let history = facts.history.clone().map(|h| History {
                tax_service_last: Some(tip.dps_last_chk_id.clone()),
                ..h
            });
            let adopted = Adopted {
                dps_last_chk_id: tip.dps_last_chk_id.clone(),
                adopted_seed: seed,
                previous_seed: facts.seed,
                tip_kind: tip.kind.clone(),
                witness_written,
                z_before: z.before,
                z_after: z.after,
                z_source: z.source,
                taxpayer_differs,
                history,
                block_lifted,
                offline_codes_dropped,
            };
            let payload = serde_json::json!({
                "fiscal_number": fn_owned,
                "asked_by": "operator",
                "endpoint": endpoint_owned,
                "dps_last_chk_id": adopted.dps_last_chk_id,
                "adopted_seed": hex_lower(&adopted.adopted_seed),
                "previous_seed": adopted.previous_seed.as_ref().map(|s| hex_lower(&s[..])),
                "data_sign_sha256": hex_lower(&data_sign_sha256),
                "tip_document": {
                    "kind": tip.kind,
                    "di": tip.di,
                    "z_no": summary.z_no,
                    "ts": summary.ts.as_deref().map(bounded_number),
                    "offline": summary.mac_id.is_some(),
                },
                "server_status": status_value,
                "ledger": {
                    "documents": facts.documents,
                    "max_lnd": facts.max_lnd,
                    "lnd_at_write": facts.next_lnd,
                },
                "witness_written": adopted.witness_written,
                // `null` when the taxpayer numbers are the same.
                "taxpayer_differs": adopted.taxpayer_differs.as_ref().map(|t| serde_json::json!({
                    "document": t.document,
                    "configured": t.configured,
                    "note": t.message(),
                })),
                "z_counter": z_json(z),
                "mode_before": facts.mode,
                "mode_after": "ONLINE",
                "tip_block_cleared": adopted.block_lifted,
                // A register WITH history (re-adoption, with the operator's consent); `null`
                // for one that never issued a document here.
                "with_history": adopted.history.is_some(),
                "history": adopted.history.as_ref().map(|h| serde_json::json!({
                    "issued_here": h.issued,
                    "our_last_delivered": h.our_last_delivered,
                    "tax_service_last": h.tax_service_last,
                    "consent": "resume_after_other_program",
                })),
                // Re-adoption only (`null` otherwise): the unused offline codes removed.
                "offline_codes_dropped": adopted.offline_codes_dropped.as_ref().map(|d| {
                    serde_json::json!({
                        "count": d.count,
                        "first": d.first,
                        "last": d.last,
                        "refill": "request-offline-codes, or the service's automatic request",
                    })
                }),
            });
            audit_log::append_tx(
                tx,
                "node_state",
                &fn_owned,
                ADOPTED_EVENT,
                Severity::Critical,
                actor_owned.as_deref(),
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<Result<Adopted, Refused>, anyhow::Error>(Ok(adopted))
        })
    })
    .await;
    match written {
        Ok(Ok(adopted)) => Ok(Adoption::Adopted(adopted)),
        Ok(Err(refusal)) => Ok(Adoption::Refused(refusal)),
        Err(e) => {
            record_abort(pool, fiscal_number, actor, endpoint, &e).await;
            Err(e)
        }
    }
}

/// The latest document in the dry run.
enum DryDoc {
    NotAnswered,
    Genesis,
    Unreadable,
    Read(Box<Read>),
}

/// `--dry-run` (module docs): EVERY check and the verdict — it does not stop at the first
/// refusal. Writes NOTHING (no node state, no seed, no witness, no Z counter, no audit row) and
/// opens no write transaction; it asks the tax service its two questions with the register's
/// key, each whatever the other answered. `Err` only for a database failure.
pub async fn dry_run(
    pool: &SqlitePool,
    fiscal_number: &str,
    numbers: TaxNumbers<'_>,
    tax: TaxService<'_>,
    opts: AdoptOptions,
) -> anyhow::Result<DryRun> {
    let line = |check: &'static str, outcome: CheckOutcome| DryRunCheck { check, outcome };
    let not_evaluated = |why: &str| CheckOutcome::NotEvaluated(why.to_string());
    let local = {
        let mut conn = pool.acquire().await?;
        observe(&mut conn, fiscal_number).await?
    };
    let facts = local.facts();
    let mut history = local.history();
    let mut checks = local.evaluate(opts);
    checks.push(line(
        "next Z number given",
        z_number_check(facts.as_ref(), opts),
    ));

    // The two questions.
    let status = tax
        .dps
        .status_rro(tax.fn_sign)
        .await
        .map_err(|e| NotAsked::new("statusRro", &e));
    let last = match tax.dps.last_chk(tax.fn_sign).await {
        Ok(ack) => Ok(Some(ack)),
        Err(DpsError::NotFound) => Ok(None),
        Err(e) => Err(NotAsked::new("lastChk", &e)),
    };
    match &status {
        Ok(s) => {
            checks.push(line("statusRro", CheckOutcome::Ok("answered".to_string())));
            checks.push(line(
                "shift (tax service)",
                if s.open_shift {
                    CheckOutcome::WouldRefuse(Refused::ShiftOpenOnServer)
                } else {
                    CheckOutcome::Ok("closed".to_string())
                },
            ));
            checks.push(line(
                "offline (tax service)",
                if s.online {
                    CheckOutcome::Ok("online".to_string())
                } else {
                    CheckOutcome::WouldRefuse(Refused::OfflineSessionOnServer)
                },
            ));
        }
        Err(not_asked) => {
            checks.push(line(
                "statusRro",
                CheckOutcome::NotAnswered(not_asked.clone()),
            ));
            checks.push(line(
                "shift (tax service)",
                not_evaluated("statusRro not answered"),
            ));
            checks.push(line(
                "offline (tax service)",
                not_evaluated("statusRro not answered"),
            ));
        }
    }

    // The latest document, step by step.
    const DOCUMENT_STEPS: [&str; 6] = [
        "envelope",
        "content",
        "fields",
        "latest document kind",
        "register (FN)",
        "taxpayer (TN)",
    ];
    let doc = match &last {
        Err(not_asked) => {
            checks.push(line(
                "lastChk",
                CheckOutcome::NotAnswered(not_asked.clone()),
            ));
            for step in DOCUMENT_STEPS {
                checks.push(line(step, not_evaluated("lastChk not answered")));
            }
            DryDoc::NotAnswered
        }
        Ok(last) => match last.as_ref().filter(|a| !a.data_sign.is_empty()) {
            None => {
                checks.push(line(
                    "lastChk",
                    match &history {
                        Some(h) => CheckOutcome::WouldRefuse(Refused::NoDocumentOnServer {
                            issued: h.issued,
                        }),
                        None => {
                            CheckOutcome::Ok("no document of this register (genesis)".to_string())
                        }
                    },
                ));
                for step in DOCUMENT_STEPS {
                    checks.push(line(step, not_evaluated("no document")));
                }
                DryDoc::Genesis
            }
            Some(ack) => {
                if let Some(h) = history.as_mut() {
                    h.tax_service_last = Some(bounded_word(&ack.id));
                }
                checks.push(line(
                    "lastChk",
                    CheckOutcome::Ok(format!(
                        "document {}, signed envelope {} bytes",
                        bounded_word(&ack.id),
                        ack.data_sign.len()
                    )),
                ));
                match read_tip(ack) {
                    TipRead::Unreadable(refusal) => {
                        let at_envelope = matches!(
                            refusal,
                            Refused::TipUnreadable {
                                stage: "envelope",
                                ..
                            }
                        );
                        if at_envelope {
                            checks.push(line("envelope", CheckOutcome::WouldRefuse(refusal)));
                            checks.push(line("content", not_evaluated("envelope unreadable")));
                        } else {
                            checks.push(line("envelope", CheckOutcome::Ok("readable".to_string())));
                            checks.push(line("content", CheckOutcome::WouldRefuse(refusal)));
                        }
                        for step in DOCUMENT_STEPS.into_iter().skip(2) {
                            checks.push(line(step, not_evaluated("no readable content")));
                        }
                        DryDoc::Unreadable
                    }
                    TipRead::Read(read) => {
                        checks.push(line("envelope", CheckOutcome::Ok("readable".to_string())));
                        checks.push(line(
                            "content",
                            CheckOutcome::Ok(format!(
                                "{} bytes, sha256 {}",
                                read.content_len,
                                hex_lower(&read.seed)
                            )),
                        ));
                        let shown = |v: Option<String>| v.unwrap_or_else(|| "-".to_string());
                        checks.push(line(
                            "fields",
                            CheckOutcome::Ok(format!(
                                "kind {}, Z number {}, local number {}, date {}",
                                read.tip.kind,
                                shown(read.summary.z_no.map(|n| n.to_string())),
                                shown(read.tip.di.map(|n| n.to_string())),
                                shown(read.summary.ts.as_deref().map(bounded_number)),
                            )),
                        ));
                        checks.push(line(
                            "latest document kind",
                            if read.summary.c_type.as_deref() == Some("109") {
                                CheckOutcome::WouldRefuse(Refused::OfflineSessionOnServer)
                            } else {
                                CheckOutcome::Ok("not an offline session's BEGIN".to_string())
                            },
                        ));
                        let (fn_ok, _) = read.ours(fiscal_number, numbers);
                        let pair = |found: &Option<String>, ours: String| {
                            format!("{} = this register's {ours}", shown(found.clone()))
                        };
                        checks.push(line(
                            "register (FN)",
                            if fn_ok {
                                CheckOutcome::Ok(pair(
                                    &read.tip.fiscal_number,
                                    bounded_number(fiscal_number),
                                ))
                            } else {
                                CheckOutcome::WouldRefuse(read.foreign(fiscal_number, numbers))
                            },
                        ));
                        checks.push(line(
                            "taxpayer (TN)",
                            match read.taxpayer_differs(fiscal_number, numbers) {
                                // The number it names: the tax number or the VAT payer number.
                                None => CheckOutcome::Ok(pair(
                                    &read.tip.tn_digits,
                                    bounded_number(
                                        numbers
                                            .named_by(read.summary.tn_digits.as_deref())
                                            .unwrap_or(numbers.tax_number),
                                    ),
                                )),
                                Some(differs) => CheckOutcome::Note(differs.message()),
                            },
                        ));
                        DryDoc::Read(Box::new(read))
                    }
                }
            }
        },
    };

    // What the seed and the Z counter would become.
    let seed_now = facts
        .as_ref()
        .map(|f| {
            f.seed
                .as_ref()
                .map(|s| hex_lower(&s[..]))
                .unwrap_or_else(|| "none".into())
        })
        .unwrap_or_else(|| "no node state".into());
    let in_step = matches!((&doc, &facts), (DryDoc::Read(r), Some(f)) if f.seed == Some(r.seed));
    checks.push(line(
        "seed",
        match &doc {
            DryDoc::Read(read) if in_step => {
                CheckOutcome::Ok(format!("already {} — in step", hex_lower(&read.seed)))
            }
            DryDoc::Read(read) => CheckOutcome::Ok(format!(
                "would become {} (now {seed_now})",
                hex_lower(&read.seed)
            )),
            DryDoc::Genesis => CheckOutcome::Ok(format!("stays {seed_now} — nothing to adopt")),
            DryDoc::NotAnswered | DryDoc::Unreadable => not_evaluated("no readable document"),
        },
    ));
    let tip_z_no = match &doc {
        DryDoc::Read(read) => read.summary.z_no,
        _ => None,
    };
    checks.push(line(
        "Z counter",
        match &facts {
            None => not_evaluated("no node state"),
            Some(f) => {
                let z = z_move(f.next_z, tip_z_no, opts.next_z_number);
                CheckOutcome::Ok(if z.after == z.before {
                    format!("stays {}", z.before)
                } else {
                    format!(
                        "would become {} (now {}, from the {})",
                        z.after, z.before, z.source
                    )
                })
            }
        },
    ));
    // Re-adoption drops the pool's unused offline codes (`drop_unused_offline_codes_tx`).
    let unused = local.unused_codes;
    checks.push(line(
        "offline codes (here)",
        match (&history, &doc) {
            (None, _) => CheckOutcome::Ok(format!(
                "{unused} unused here, kept — no document was issued here"
            )),
            (Some(_), DryDoc::Read(_)) if in_step => {
                CheckOutcome::Ok(format!("{unused} unused here, kept — nothing to adopt"))
            }
            (Some(_), DryDoc::Read(_)) => CheckOutcome::Ok(format!(
                "{unused} unused offline codes here will be dropped; new ones are requested \
                 after the adoption"
            )),
            (Some(_), _) => not_evaluated("no readable document"),
        },
    ));

    // The verdict.
    let mut codes: Vec<&'static str> = Vec::new();
    for check in &checks {
        if let CheckOutcome::WouldRefuse(refusal) = &check.outcome {
            if !codes.contains(&refusal.code()) {
                codes.push(refusal.code());
            }
        }
    }
    let verdict = if !codes.is_empty() {
        DryRunVerdict::WouldRefuse(codes)
    } else if let Err(not_asked) = status.as_ref().and(last.as_ref().map(|_| ())) {
        DryRunVerdict::NotAnswered(not_asked.clone())
    } else {
        match doc {
            DryDoc::Genesis => DryRunVerdict::Genesis,
            DryDoc::Read(_) if in_step => DryRunVerdict::AlreadyInStep,
            DryDoc::Read(_) => DryRunVerdict::WouldAdopt,
            // Not reached: an unreadable document has its refusing line, an unanswered
            // question is handled above.
            DryDoc::Unreadable | DryDoc::NotAnswered => {
                DryRunVerdict::WouldRefuse(vec!["ADOPT_TIP_UNREADABLE"])
            }
        }
    };
    Ok(DryRun {
        checks,
        verdict,
        history,
    })
}

/// S2 — the tax service holds no document of the register: one INFO row, once per register.
async fn confirm_chain_start(
    pool: &SqlitePool,
    fiscal_number: &str,
    actor: Option<&str>,
    facts: &Facts,
    dps_last_chk_id: Option<String>,
) -> anyhow::Result<()> {
    let recorded: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log \
         WHERE entity_type = 'node_state' AND entity_id = ? AND event_type = ?)",
    )
    .bind(fiscal_number)
    .bind(CHAIN_START_CONFIRMED_EVENT)
    .fetch_one(pool)
    .await?;
    if recorded == 1 {
        return Ok(());
    }
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "dps_last_chk_id": dps_last_chk_id,
        "node_seed": facts.seed.as_ref().map(|s| hex_lower(&s[..])),
    });
    audit_log::append(
        pool,
        "node_state",
        fiscal_number,
        CHAIN_START_CONFIRMED_EVENT,
        Severity::Info,
        actor,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(())
}

/// Whether the maintenance page offers the adoption: the register is `ONLINE`, its shift is
/// closed here, and its ledger never issued a document. Read-only; the action itself re-checks
/// everything. Reads only the rows that CAN be issued (an offline number or a server number) and
/// stops at the first issued one.
pub async fn offered(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<bool> {
    let node: Option<(String, String)> =
        sqlx::query_as("SELECT mode, shift_state FROM node_state WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_optional(pool)
            .await?;
    let Some((mode, shift_state)) = node else {
        return Ok(false);
    };
    if mode != "ONLINE" || shift_state != "CLOSED" {
        return Ok(false);
    }
    // `is_issued` needs an offline number or a non-empty server number: only those rows can be.
    let mut candidates = sqlx::query_as::<_, (String, Option<i64>, Option<String>)>(
        "SELECT state, offline_fiscal_no, server_fiscal_no FROM fiscal_documents \
         WHERE fiscal_number = ? AND (offline_fiscal_no IS NOT NULL \
               OR (server_fiscal_no IS NOT NULL AND server_fiscal_no <> ''))",
    )
    .bind(fiscal_number)
    .fetch(pool);
    while let Some((state, offline_fiscal_no, server_fiscal_no)) = candidates.try_next().await? {
        if fiscal_documents::is_issued(&state, offline_fiscal_no, server_fiscal_no.as_deref()) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A register the start's tip guard blocked on a mismatch, as the pages show it: what happened
/// (the two ids) and whether re-adoption is possible now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readoption {
    /// The documents issued here; `tax_service_last` — the tax service's latest document as
    /// the block's row names it.
    pub history: History,
    /// The first local condition that does not hold (`None` — re-adoption is possible; the
    /// action itself asks the tax service and re-checks everything).
    pub unmet: Option<Refused>,
    /// The offline codes not consumed here — the re-adoption drops them.
    pub unused_codes: i64,
}

/// [`Readoption`] of `fiscal_number`: `None` unless the register is `BLOCKED` and its newest
/// block event is the tip guard's on a MISMATCH. The local checks are the action's own
/// (`Local::evaluate`, with the consent the page's confirmation gives). Read-only; the
/// register's documents are read only for such a register.
pub async fn readoption(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<Readoption>> {
    let mode: Option<String> =
        sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_optional(pool)
            .await?;
    if mode.as_deref() != Some("BLOCKED") {
        return Ok(None);
    }
    let mut conn = pool.acquire().await?;
    let local = observe(&mut conn, fiscal_number).await?;
    let Some(BlockCause::TipMismatch {
        dps_last_chk_id, ..
    }) = &local.block
    else {
        return Ok(None);
    };
    let consent = AdoptOptions {
        next_z_number: None,
        resume_after_other_program: true,
    };
    let unmet = local
        .evaluate(consent)
        .into_iter()
        .find_map(|line| match line.outcome {
            CheckOutcome::WouldRefuse(refusal) => Some(refusal),
            _ => None,
        });
    Ok(Some(Readoption {
        history: History {
            issued: local.docs.issued,
            our_last_delivered: local.our_last_delivered.clone(),
            tax_service_last: dps_last_chk_id.as_deref().map(bounded_word),
        },
        unmet,
        unused_codes: local.unused_codes,
    }))
}
