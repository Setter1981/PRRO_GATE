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
//!    caller's write lease (invariant #2); an unanswered call → [`Adoption::Unavailable`],
//!    nothing written;
//! 3. the checks on the tax service's answers (S2–S7);
//! 4. ONE `with_immediate`: L0–L5 again on the transaction's connection, then the chain seed,
//!    its `chain_seed_transitions` witness (`ADOPTED`, only when the chain tip moves), the Z
//!    counter (only ever raised) and the CRITICAL `REGISTER_ADOPTED_FROM_TAX_SERVICE` row.
//!
//! The seed is `sha256(eContent(lastChk.data_sign))` — the recipe the boot tip guard trusts
//! (`boot_phase::tip_consistency`) — and nothing else: the document's parsed fields
//! (`transports::dps::doc_summary`) only decide whose document it is, what kind, and its Z
//! number. `next_lnd` is not touched (operator decision D1). No document, shift, offline-session
//! or node-mode transition happens here.

use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

use crate::db::models::enums::Severity;
use crate::db::repositories::delivery_reservation::ACTIVE_FENCE_STATE_PREDICATE;
use crate::db::repositories::{audit_log, chain_seed_transitions, fiscal_documents, node_state};
use crate::db::tx::with_immediate;
use crate::services::write_path::types::hex_encode_lower as hex_lower;
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::doc_summary::{parse_doc_summary, DocSummary};
use crate::transports::dps::dto::{CheckSignBlob, StatusSnapshot};
use crate::transports::dps::error::DpsError;

/// CRITICAL, in the write transaction: the chain now continues from the tax service's latest
/// document.
pub const ADOPTED_EVENT: &str = "REGISTER_ADOPTED_FROM_TAX_SERVICE";
/// WARNING: a precondition failed; nothing else was written.
pub const REFUSED_EVENT: &str = "REGISTER_ADOPT_REFUSED";
/// INFO: the tax service's latest document already is our chain seed; nothing was written.
pub const NOTHING_TO_DO_EVENT: &str = "REGISTER_ADOPT_NOTHING_TO_DO";
/// INFO, once per register: the tax service holds no document of the register.
pub const CHAIN_START_CONFIRMED_EVENT: &str = "REGISTER_CHAIN_START_CONFIRMED";

/// The non-issued states a document may rest in on a register that is adopted: the artifacts
/// of refusals (`REJECTED` / `ABORTED` / `CANCELLED`) and an online document the operator ruled
/// not accepted (`REQUIRES_MANUAL_RECONCILIATION` without a server number — what a refused first
/// shift open leaves after `resolve-operator-pending --resolution not-accepted`). Every other
/// state is in flight or awaiting something. An ISSUED document refuses on its own.
const RESTING_NON_ISSUED_STATES: [&str; 4] = [
    "REJECTED",
    "ABORTED",
    "CANCELLED",
    "REQUIRES_MANUAL_RECONCILIATION",
];

/// The operator's input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdoptOptions {
    /// The number the register's NEXT Z report must carry at least (`--next-z-number`): from
    /// the last Z report the other program printed. The Z counter is only ever raised.
    pub next_z_number: Option<u32>,
}

/// Why the adoption was refused — one per precondition, each with a stable [`Refused::code`]
/// (the `REGISTER_ADOPT_REFUSED` row's `code`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// L0 — no `node_state` row (the service has not started with the register yet).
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
    /// L2 — the ledger issued a document: this slice adopts only a ledger that never did.
    LedgerHasIssuedDocuments {
        lnd: i64,
        doc_type: String,
        state: String,
    },
    /// L3 — an offline session of the register is `OPENING` / `OPEN` / `DRAINING`.
    OfflineSessionOpen { state: String },
    /// L4 — the register's shift is not closed here.
    ShiftOpen { observed: String },
    /// L5 — the node is not `ONLINE`.
    NodeMode { mode: String },
    /// The operator's `--next-z-number` is below the register's next Z number.
    NextZNumberTooLow { given: u32, current: i64 },
    /// S5 — the tax service reports a shift open on the register (operator decision D3).
    ShiftOpenOnServer,
    /// S6 — the tax service reports the register offline, or its latest document is an offline
    /// session's BEGIN: another program's offline session is unfinished.
    OfflineSessionOnServer,
    /// S3 — the latest document's signed content cannot be read.
    TipUnreadable {
        dps_last_chk_id: String,
        reason: String,
    },
    /// S4 — the latest document is not of this register and taxpayer.
    TipForeignRegister {
        dps_last_chk_id: String,
        fiscal_number: Option<String>,
        tn_digits: Option<String>,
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
            Self::OfflineSessionOpen { .. } => "ADOPT_OFFLINE_SESSION_OPEN",
            Self::ShiftOpen { .. } => "ADOPT_SHIFT_OPEN",
            Self::NodeMode { .. } => "ADOPT_NODE_MODE",
            Self::NextZNumberTooLow { .. } => "ADOPT_NEXT_Z_NUMBER_TOO_LOW",
            Self::ShiftOpenOnServer => "ADOPT_SHIFT_OPEN_ON_SERVER",
            Self::OfflineSessionOnServer => "ADOPT_OFFLINE_SESSION_ON_SERVER",
            Self::TipUnreadable { .. } => "ADOPT_TIP_UNREADABLE",
            Self::TipForeignRegister { .. } => "ADOPT_TIP_FOREIGN_REGISTER",
        }
    }

    /// What the operator reads (the command line's sentence).
    pub fn message(&self) -> String {
        match self {
            Self::NoNodeState => "the register has no node state yet — start the service once \
                 with the register, then run adopt-register"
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
                lnd,
                doc_type,
                state,
            } => format!(
                "this ledger already issued document lnd {lnd} ({doc_type}, {state}) — \
                 adopt-register is for a register that never issued a document here"
            ),
            Self::OfflineSessionOpen { state } => format!(
                "an offline session of the register is {state} — go-online and let its \
                 documents be delivered first"
            ),
            Self::ShiftOpen { observed } => {
                format!("the register's shift is {observed} here — close it first")
            }
            Self::NodeMode { mode } => format!(
                "the register is {mode}, not ONLINE — resolve that first (resolve-operator-pending \
                 / reset-stop-mode / recheck-tip / go-online)"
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
                reason,
            } => format!(
                "the tax service's latest document ({dps_last_chk_id}) could not be read \
                 ({reason})"
            ),
            Self::TipForeignRegister {
                dps_last_chk_id,
                fiscal_number,
                tn_digits,
            } => format!(
                "the tax service's latest document ({dps_last_chk_id}) is of register \
                 {fiscal_number:?} and taxpayer {tn_digits:?}, not of this register and \
                 taxpayer — check the register's key, the tax-service address and the register \
                 number"
            ),
        }
    }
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
    /// The latest document's kind in words (`DocSummary::kind`).
    pub tip_kind: String,
    /// Whether a `chain_seed_transitions` row was written (the chain tip moved).
    pub witness_written: bool,
    /// `node_state.next_z_report_number` before and after, and why: `tip_document` /
    /// `operator` / `unchanged`.
    pub z_before: i64,
    pub z_after: i64,
    pub z_source: &'static str,
}

/// What [`adopt`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Adoption {
    /// The chain now continues from the tax service's latest document.
    Adopted(Adopted),
    /// The tax service's latest document already is our chain seed — nothing written but an
    /// INFO row.
    AlreadyInStep { dps_last_chk_id: String },
    /// The tax service holds no document of the register — nothing to adopt.
    Genesis,
    /// A precondition failed; a WARNING row is the only write.
    Refused(Refused),
    /// The tax service could not be asked or answered with an error; nothing written.
    Unavailable { reason: String },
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

/// What the preconditions read.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Facts {
    seed: Option<[u8; 32]>,
    next_lnd: i64,
    next_z: i64,
    documents: usize,
    max_lnd: Option<i64>,
}

type NodeRow = (String, String, i64, Option<Vec<u8>>, i64, Option<Vec<u8>>);
type DocRow = (i64, String, String, Option<i64>, Option<String>);

/// L0–L5 on `conn` (a pool connection before the wire, the write transaction's after it).
async fn check(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Result<Facts, Refused>> {
    // L0 — the node state.
    let node: Option<NodeRow> = sqlx::query_as(
        "SELECT mode, shift_state, next_lnd, last_known_unsigned_xml_sha256, \
                next_z_report_number, active_delivery_reservation_id \
         FROM node_state WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((mode, shift_state, next_lnd, seed_raw, next_z, active_pointer)) = node else {
        return Ok(Err(Refused::NoNodeState));
    };
    // L5 — ONLINE only.
    if mode != "ONLINE" {
        return Ok(Err(Refused::NodeMode { mode }));
    }
    // L1 — no delivery in flight or awaiting the operator (the shared fence predicate).
    let fenced: i64 = sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM delivery_reservation \
         WHERE fiscal_number = ? AND ({ACTIVE_FENCE_STATE_PREDICATE}))"
    ))
    .bind(fiscal_number)
    .fetch_one(&mut *conn)
    .await?;
    if fenced == 1 || active_pointer.is_some() {
        return Ok(Err(Refused::DeliveryPending));
    }
    // L2 — no issued document, none in flight.
    // ordering-justified: `ux_fd_fn_lnd(fiscal_number, lnd)` is UNIQUE and the query is scoped to
    // one register, so `lnd` is a total order — the first offending document is always the same.
    let docs: Vec<DocRow> = sqlx::query_as(
        "SELECT lnd, doc_type, state, offline_fiscal_no, server_fiscal_no \
         FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd ASC",
    )
    .bind(fiscal_number)
    .fetch_all(&mut *conn)
    .await?;
    for (lnd, doc_type, state, offline_fiscal_no, server_fiscal_no) in &docs {
        if fiscal_documents::is_issued(state, *offline_fiscal_no, server_fiscal_no.as_deref()) {
            return Ok(Err(Refused::LedgerHasIssuedDocuments {
                lnd: *lnd,
                doc_type: doc_type.clone(),
                state: state.clone(),
            }));
        }
        if !RESTING_NON_ISSUED_STATES.contains(&state.as_str()) {
            return Ok(Err(Refused::DocumentInFlight {
                lnd: *lnd,
                doc_type: doc_type.clone(),
                state: state.clone(),
            }));
        }
    }
    // L3 — no offline session.
    let session: Option<String> = sqlx::query_scalar(
        "SELECT state FROM offline_sessions \
         WHERE fiscal_number = ? AND state IN ('OPENING','OPEN','DRAINING') LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(state) = session {
        return Ok(Err(Refused::OfflineSessionOpen { state }));
    }
    // L4 — the shift closed: the projection AND every shift row (a dead `ERROR` shift aside).
    if shift_state != "CLOSED" {
        return Ok(Err(Refused::ShiftOpen {
            observed: shift_state,
        }));
    }
    let unclosed: Option<String> = sqlx::query_scalar(
        "SELECT state FROM shifts \
         WHERE fiscal_number = ? AND state NOT IN ('CLOSED','ERROR') LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(observed) = unclosed {
        return Ok(Err(Refused::ShiftOpen { observed }));
    }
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
    Ok(Ok(Facts {
        seed,
        next_lnd,
        next_z,
        documents: docs.len(),
        max_lnd: docs.last().map(|d| d.0),
    }))
}

/// What the tax service said, for the audit rows.
struct Answers<'a> {
    status: &'a StatusSnapshot,
    dps_last_chk_id: Option<&'a str>,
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
    answers: Option<&Answers<'_>>,
) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "code": refusal.code(),
        "message": refusal.message(),
    });
    if let Some(a) = answers {
        payload["server_status"] = status_json(a.status);
        payload["dps_last_chk_id"] = serde_json::json!(a.dps_last_chk_id);
    }
    payload
}

async fn refuse(
    pool: &SqlitePool,
    fiscal_number: &str,
    actor: Option<&str>,
    refusal: Refused,
    answers: Option<&Answers<'_>>,
) -> anyhow::Result<Adoption> {
    let payload = refusal_payload(fiscal_number, &refusal, answers);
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

/// Continue the chain of `fiscal_number` from the tax service's latest document (module docs).
///
/// The caller holds the register's write lease (`operator_actions::ActionRunner`).
/// `tax_number` — the register's taxpayer number (`fiscal_number_config`); `actor` — `None` for
/// the command line, the admin page's name for the page. `Err` only for a database failure, or
/// for a chain seed that moved while the tax service was asked (a breach of the lease, nothing
/// written).
pub async fn adopt(
    pool: &SqlitePool,
    fiscal_number: &str,
    tax_number: &str,
    dps: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    actor: Option<&str>,
    opts: AdoptOptions,
) -> anyhow::Result<Adoption> {
    // (1) The local preconditions, read-only; a refusal asks the tax service nothing.
    let facts = {
        let mut conn = pool.acquire().await?;
        check(&mut conn, fiscal_number).await?
    };
    let facts = match facts {
        Ok(f) => f,
        Err(refusal) => return refuse(pool, fiscal_number, actor, refusal, None).await,
    };
    if let Some(given) = opts.next_z_number {
        if i64::from(given) < facts.next_z {
            let refusal = Refused::NextZNumberTooLow {
                given,
                current: facts.next_z,
            };
            return refuse(pool, fiscal_number, actor, refusal, None).await;
        }
    }

    // (2) ONE statusRro and ONE lastChk, outside every transaction (invariant #1).
    let mut held = pool.acquire().await?;
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *held).await?;
    let status = match dps.status_rro(fn_sign).await {
        Ok(s) => s,
        Err(e) => {
            return Ok(Adoption::Unavailable {
                reason: format!("statusRro: {e}"),
            })
        }
    };
    let last = match dps.last_chk(fn_sign).await {
        Ok(ack) => Some(ack),
        Err(DpsError::NotFound) => None,
        Err(e) => {
            return Ok(Adoption::Unavailable {
                reason: format!("lastChk: {e}"),
            })
        }
    };
    sqlx::query("ROLLBACK").execute(&mut *held).await?;
    drop(held);
    let answers = Answers {
        status: &status,
        dps_last_chk_id: last.as_ref().map(|a| a.id.as_str()),
    };

    // (3) The tax service's answers.
    // S5 — no shift open there (operator decision D3).
    if status.open_shift {
        let refusal = Refused::ShiftOpenOnServer;
        return refuse(pool, fiscal_number, actor, refusal, Some(&answers)).await;
    }
    // S6 — the register online there (an offline session it took the BEGIN of is unfinished).
    if !status.online {
        let refusal = Refused::OfflineSessionOnServer;
        return refuse(pool, fiscal_number, actor, refusal, Some(&answers)).await;
    }
    // S2 — no document there at all: nothing to adopt.
    let Some(ack) = last.as_ref().filter(|a| !a.data_sign.is_empty()) else {
        let dps_last_chk_id = last.as_ref().map(|a| a.id.clone());
        confirm_chain_start(pool, fiscal_number, actor, &facts, dps_last_chk_id).await?;
        return Ok(Adoption::Genesis);
    };
    // S3 — its signed content readable.
    let content = match prro_crypto::cms::signed_data::extract_econtent(&ack.data_sign) {
        Ok(c) => c,
        Err(e) => {
            let refusal = Refused::TipUnreadable {
                dps_last_chk_id: ack.id.clone(),
                reason: e.to_string(),
            };
            return refuse(pool, fiscal_number, actor, refusal, Some(&answers)).await;
        }
    };
    let summary = parse_doc_summary(&content);
    // S4 — this register's and this taxpayer's document.
    let our_tn: String = tax_number.chars().filter(char::is_ascii_digit).collect();
    if summary.fiscal_number.as_deref() != Some(fiscal_number)
        || summary.tn_digits.as_deref() != Some(our_tn.as_str())
    {
        let refusal = Refused::TipForeignRegister {
            dps_last_chk_id: ack.id.clone(),
            fiscal_number: summary.fiscal_number.clone(),
            tn_digits: summary.tn_digits.clone(),
        };
        return refuse(pool, fiscal_number, actor, refusal, Some(&answers)).await;
    }
    // S6 — the latest document not an offline session's BEGIN.
    if summary.c_type.as_deref() == Some("109") {
        let refusal = Refused::OfflineSessionOnServer;
        return refuse(pool, fiscal_number, actor, refusal, Some(&answers)).await;
    }
    // The seed: the hash of the raw signed content, nothing parsed.
    let seed: [u8; 32] = Sha256::digest(&content).into();
    // S7 — already our seed: nothing to do.
    if facts.seed == Some(seed) {
        let payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "dps_last_chk_id": ack.id,
            "matched_by": "CHAIN_TIP_CONTENT",
            "seed": hex_lower(&seed),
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
            dps_last_chk_id: ack.id.clone(),
        });
    }

    // (4) ONE write transaction: re-check, seed, witness, Z counter, audit.
    let fn_owned = fiscal_number.to_string();
    let actor_owned = actor.map(str::to_string);
    let seed_before = facts.seed;
    let dps_last_chk_id = ack.id.clone();
    let data_sign_sha256: [u8; 32] = Sha256::digest(&ack.data_sign).into();
    let status_value = status_json(&status);
    let next_z_number = opts.next_z_number;
    let written = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let facts = match check(tx, &fn_owned).await? {
                Ok(f) => f,
                Err(refusal) => {
                    // The state moved while the tax service was asked: refused, as before it.
                    let mut payload = refusal_payload(&fn_owned, &refusal, None);
                    payload["server_status"] = status_value;
                    payload["dps_last_chk_id"] = serde_json::Value::String(dps_last_chk_id.clone());
                    audit_log::append_tx(
                        tx,
                        "node_state",
                        &fn_owned,
                        REFUSED_EVENT,
                        Severity::Warning,
                        actor_owned.as_deref(),
                        Some(&payload.to_string()),
                    )
                    .await?;
                    return Ok(Err(refusal));
                }
            };
            anyhow::ensure!(
                facts.seed == seed_before,
                "adopt-register: the chain seed of {fn_owned} moved while the tax service was \
                 asked — nothing was changed"
            );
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
            let (z_after, z_source) = z_counter_after(facts.next_z, summary.z_no, next_z_number);
            if z_after != facts.next_z {
                let moved = sqlx::query(
                    "UPDATE node_state SET next_z_report_number = ? \
                     WHERE fiscal_number = ? AND next_z_report_number = ?",
                )
                .bind(z_after)
                .bind(&fn_owned)
                .bind(facts.next_z)
                .execute(&mut **tx)
                .await?
                .rows_affected();
                anyhow::ensure!(
                    moved == 1,
                    "adopt-register: the Z counter of {fn_owned} moved — nothing was changed"
                );
            }
            let adopted = Adopted {
                dps_last_chk_id,
                adopted_seed: seed,
                previous_seed: facts.seed,
                tip_kind: summary.kind(),
                witness_written,
                z_before: facts.next_z,
                z_after,
                z_source,
            };
            let payload = adopted_payload(
                &fn_owned,
                &adopted,
                &summary,
                &data_sign_sha256,
                status_value,
                &facts,
            );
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
    .await?;
    Ok(match written {
        Ok(adopted) => Adoption::Adopted(adopted),
        Err(refusal) => Adoption::Refused(refusal),
    })
}

fn adopted_payload(
    fiscal_number: &str,
    adopted: &Adopted,
    tip: &DocSummary,
    data_sign_sha256: &[u8; 32],
    server_status: serde_json::Value,
    facts: &Facts,
) -> serde_json::Value {
    serde_json::json!({
        "fiscal_number": fiscal_number,
        "asked_by": "operator",
        "dps_last_chk_id": adopted.dps_last_chk_id,
        "adopted_seed": hex_lower(&adopted.adopted_seed),
        "previous_seed": adopted.previous_seed.as_ref().map(|s| hex_lower(&s[..])),
        "data_sign_sha256": hex_lower(data_sign_sha256),
        "tip_document": {
            "kind": adopted.tip_kind,
            "di": tip.di,
            "z_no": tip.z_no,
            "ts": tip.ts,
            "offline": tip.mac_id.is_some(),
        },
        "server_status": server_status,
        "ledger": {
            "documents": facts.documents,
            "max_lnd": facts.max_lnd,
            "lnd_at_write": facts.next_lnd,
        },
        "witness_written": adopted.witness_written,
        "z_counter": {
            "before": adopted.z_before,
            "after": adopted.z_after,
            "source": adopted.z_source,
        },
        "mode_before": "ONLINE",
        "mode_after": "ONLINE",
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
/// everything.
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
    let docs: Vec<(String, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT state, offline_fiscal_no, server_fiscal_no FROM fiscal_documents \
         WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_all(pool)
    .await?;
    Ok(!docs
        .iter()
        .any(|(state, ofn, sfn)| fiscal_documents::is_issued(state, *ofn, sfn.as_deref())))
}
