//! The release of a shift out of `REQUIRES_MANUAL_RECONCILIATION` after the operator's
//! `NotAcceptedOffline` ruling — the senior cashier's close of such a shift (operator
//! decisions 2026-12-09).
//!
//! A drain reject of an offline document on an open shift escalates the shift to manual
//! reconciliation (edge 15) and stops the node. The operator's ruling
//! (`resolve-operator-pending --resolution not-accepted-offline`) rolls the offline tail back
//! for real (bd `PRRO_GATE-2nk`: successors cancelled, seed rewound, `chain_superseded_at`)
//! and returns the node to `GOING_ONLINE`; the shift then returns by itself
//! (`delivery_resume`) unless its own Z was among the cancelled documents: then it stays in
//! manual reconciliation, a state no whitelist edge leaves, and this release is its way out
//! (P10 permitting). The receipts the
//! tax service refused are re-issued online by the cashier; the shift itself is a normal open
//! shift again once it is proven that nothing of it is in flight or undelivered and that the
//! tax service and our ledger agree on the chain tip.
//!
//! [`release_after_ruling`] is that proof plus the release, one call:
//! 1. read-only preconditions P1–P8, P10 and P11 (fail-closed; a refusal writes a WARNING
//!    `SHIFT_RELEASE_REFUSED` row and nothing else);
//! 2. P9 — ONE `lastChk` outside any transaction (invariant #1). A lost code request is settled
//!    with this answer first, as the boot tip guard does; then the tax service's latest
//!    check must be our tip ([`boot_phase::tip_consistency`], the decision the boot tip guard
//!    and `admin recheck-tip` make); unreachable, or an answer that is behind or empty → refused,
//!    to be repeated;
//! 3. ONE `with_immediate` transaction that re-checks P1–P8 and P10 and then moves the shift
//!    `REQUIRES_MANUAL_RECONCILIATION → OPENED` (operator-only seam #3 in the `shifts`
//!    repository, with the projection mirror of `services::shift::transition`), aborts the
//!    register's offline session when none of its
//!    documents reached the tax service, moves the node `GOING_ONLINE`/`ONLINE → ONLINE`, and
//!    writes the CRITICAL `SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION` row listing the receipts
//!    to re-issue.
//!
//! The trigger is a `Z_REPORT` by a SENIOR cashier on such a shift
//! (`services::write_path::inline`): the release, then the normal Z, which closes the shift on
//! the tax service. The caller holds the register's write lease (invariant #2).
//!
//! [`boot_phase::tip_consistency`]: super::boot_phase::tip_consistency

use sqlx::{SqliteConnection, SqlitePool};

use super::boot_phase::{read_tip, tip_consistency, TipConsistency, Unanswered};
use super::tax_answer;
use super::tip_block::settles_nothing;
use crate::db::models::enums::{OfflineSessionState, Severity};
use crate::db::models::ids::{OfflineSessionId, ShiftId};
use crate::db::repositories::shifts::TransitionOutcome;
use crate::db::repositories::{audit_log, fiscal_documents, offline_sessions, shifts};
use crate::db::tx::with_immediate;
use crate::db::types::DbShiftId;
use crate::services::shift::transition;
use crate::services::write_path::types::hex_encode_lower as hex_lower;
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::CheckSignBlob;

/// `trigger` of the rows a lost code request is settled with here
/// (`offline_code_replenish::settle_with_latest_check`).
const TRIGGER_SHIFT_RELEASE: &str = "shift_release";

/// Why the release was refused — one per precondition. Each refusal is a stable `code()`
/// (the write path's refusal code, and the `SHIFT_RELEASE_REFUSED` audit's `code`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseRefused {
    /// P1 — `node_state.shift_state` and the current shift row are not both
    /// `REQUIRES_MANUAL_RECONCILIATION` (or there is no node_state / current shift).
    NotInManualReconciliation { observed: String },
    /// P2 — the node is not `GOING_ONLINE` / `ONLINE`.
    NodeMode { mode: String },
    /// P3 — an active or `PENDING_APPLY` delivery reservation exists for the register.
    DeliveryPending,
    /// P4 — the shift's `SHIFT_OPEN` is not accepted by the tax service ([`accepted_sql`]).
    ShiftOpenNotAccepted,
    /// P5 — a `Z_REPORT` / `SHIFT_CLOSE` of the shift exists that was not ruled out.
    CloseDocumentPresent { lnd: i64, state: String },
    /// P6 — a document of the shift is neither accepted nor ruled out (in flight, in the
    /// offline backlog, an online manual-reconciliation document, …).
    DocumentNotRuledOut {
        lnd: i64,
        doc_type: String,
        state: String,
    },
    /// P7 — no offline document of the shift is ruled out: no ruling left the shift here.
    NoRuling,
    /// P8 — the node's chain seed is not the active chain tip.
    SeedNotChainTip,
    /// P9 — the tax service's latest check is not our tip.
    TipDiverged {
        expected: String,
        dps_last_chk_id: String,
        /// What the check is (`tax_answer::Reading::name`): `"foreign"`, `"own_request"`, ….
        answer: &'static str,
    },
    /// P9 — the tax service could not be asked, or its answer is behind (or names no document).
    TaxServiceUnavailable { reason: String },
    /// P9 — the register has no submitted document to compare with.
    NoSubmittedTip,
    /// P10 — a document of the register's open offline session reached the tax service; a
    /// session the tax service knows about is not aborted by this release: the drain ends it first
    /// (`delivery_resume::session_to_finish_beside_the_shift`).
    SessionReachedTaxService { lnd: i64 },
    /// P10 — a document of the register's open offline session is still to be delivered.
    SessionUndelivered { lnd: i64, state: String },
    /// P11 — the register has a DETACHED shift (design "a new shift during a long outage",
    /// slice 3: a shift closed offline, not the current one, in any state): the current shift
    /// is never released while a detached one stays behind (operator's decision 3 — across a
    /// shift boundary the register stops until support).
    DetachedShiftPresent { count: usize },
}

impl ReleaseRefused {
    /// The stable refusal code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotInManualReconciliation { .. } => "SHIFT_RELEASE_NOT_IN_MANUAL_RECONCILIATION",
            Self::NodeMode { .. } => "SHIFT_RELEASE_NODE_MODE",
            Self::DeliveryPending => "SHIFT_RELEASE_DELIVERY_PENDING",
            Self::ShiftOpenNotAccepted => "SHIFT_RELEASE_SHIFT_OPEN_NOT_ACCEPTED",
            Self::CloseDocumentPresent { .. } => "SHIFT_RELEASE_CLOSE_DOCUMENT_PRESENT",
            Self::DocumentNotRuledOut { .. } => "SHIFT_RELEASE_DOCUMENT_NOT_RULED_OUT",
            Self::NoRuling => "SHIFT_RELEASE_NO_RULING",
            Self::SeedNotChainTip => "SHIFT_RELEASE_SEED_NOT_CHAIN_TIP",
            Self::TipDiverged { .. } => "SHIFT_RELEASE_TIP_DIVERGED",
            Self::TaxServiceUnavailable { .. } => "SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE",
            Self::NoSubmittedTip => "SHIFT_RELEASE_NO_SUBMITTED_TIP",
            Self::SessionReachedTaxService { .. } => "SHIFT_RELEASE_SESSION_REACHED_TAX_SERVICE",
            Self::SessionUndelivered { .. } => "SHIFT_RELEASE_SESSION_UNDELIVERED",
            Self::DetachedShiftPresent { .. } => "SHIFT_RELEASE_DETACHED_SHIFT_PRESENT",
        }
    }

    /// What the operator reads.
    pub fn message(&self) -> String {
        match self {
            Self::NotInManualReconciliation { observed } => format!(
                "the shift is not in manual reconciliation ({observed}) — nothing to release"
            ),
            Self::NodeMode { mode } => format!(
                "the register is {mode}, not GOING_ONLINE/ONLINE — resolve that first \
                 (resolve-operator-pending / reset-stop-mode / recheck-tip)"
            ),
            Self::DeliveryPending => "a delivery reservation is open or awaits the operator's \
                 ruling — run resolve-operator-pending first"
                .to_string(),
            Self::ShiftOpenNotAccepted => "the shift's SHIFT_OPEN was not accepted by the tax \
                 service — this release covers an online-opened shift only"
                .to_string(),
            Self::CloseDocumentPresent { lnd, state } => {
                format!("the shift already has a closing document (lnd {lnd}, {state})")
            }
            Self::DocumentNotRuledOut {
                lnd,
                doc_type,
                state,
            } => format!(
                "document lnd {lnd} ({doc_type}, {state}) is neither accepted nor ruled out \
                 by the operator — the shift cannot be released over it"
            ),
            Self::NoRuling => "no offline document of the shift was ruled out by the operator \
                 (no chain_superseded_at) — run resolve-operator-pending first"
                .to_string(),
            Self::SeedNotChainTip => "the register's chain seed is not its chain tip — the \
                 ledger needs repair before the shift is released"
                .to_string(),
            Self::TipDiverged {
                expected,
                dps_last_chk_id,
                ..
            } => format!(
                "the tax service's latest check ({dps_last_chk_id}) is not our tip \
                 ({expected}) — the shift is not released"
            ),
            Self::TaxServiceUnavailable { reason } => format!(
                "our tip could not be checked with the tax service now ({reason}) — retry later"
            ),
            Self::NoSubmittedTip => {
                "the register has no submitted document — there is no tip to compare".to_string()
            }
            Self::SessionReachedTaxService { lnd } => format!(
                "the open offline session has a document the tax service accepted (lnd {lnd}): the \
                 gateway first ends that session with the tax service by itself — send the Z again \
                 when the register is ONLINE; if it stays GOING_ONLINE, contact support"
            ),
            Self::SessionUndelivered { lnd, state } => format!(
                "the open offline session still has a document to deliver (lnd {lnd}, {state})"
            ),
            Self::DetachedShiftPresent { count } => format!(
                "the register has {count} shift(s) closed offline before the current one and \
                 not closed yet — the current shift is not released while they stay; contact \
                 support"
            ),
        }
    }
}

/// The release failed: refused by a precondition, or a database / internal fault.
#[derive(Debug, thiserror::Error)]
pub enum ReleaseError {
    #[error("shift release refused ({}): {}", .0.code(), .0.message())]
    Refused(ReleaseRefused),
    #[error("shift release: {0}")]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for ReleaseError {
    fn from(e: sqlx::Error) -> Self {
        Self::Internal(e.into())
    }
}

/// One line of a receipt the tax service did not accept.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ReceiptLine {
    pub name: String,
    pub quantity_thousandths: i64,
    pub price_kop: i64,
    pub sum_kop: i64,
}

/// A receipt the tax service did not accept — to be re-issued online by the cashier.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RuledOutReceipt {
    pub lnd: i64,
    pub doc_type: String,
    pub state: String,
    /// Our internal ordinal of the consumed offline code — never shown as a number.
    pub offline_fiscal_no: Option<i64>,
    /// The offline fiscal number the cashier and the customer see: the code the tax service
    /// issued (`offline_codes.dps_code`), e.g. `Bh9nYI-5zwI`.
    pub offline_code: Option<String>,
    pub business_ts: Option<String>,
    pub total_sum_kop: Option<i64>,
    pub items: Vec<ReceiptLine>,
}

/// A successful release.
#[derive(Debug, Clone)]
pub struct Released {
    pub shift_id_hex: String,
    pub mode_before: String,
    /// The offline session aborted in the release, if any (hex id).
    pub aborted_session: Option<String>,
    pub expected_tip: String,
    pub dps_last_chk_id: String,
    pub matched_by: &'static str,
    /// The receipts to re-issue online.
    pub ruled_out: Vec<RuledOutReceipt>,
}

/// The receipts to re-issue, as the operator reads them.
pub fn render_ruled_out(fiscal_number: &str, released: &Released) -> String {
    let mut out = format!(
        "register {fiscal_number}: shift {} released from manual reconciliation (mode ONLINE).\n\
         Receipts the tax service did not accept — re-issue them online:\n",
        released.shift_id_hex
    );
    if released.ruled_out.is_empty() {
        out.push_str("  (none)\n");
    }
    for r in &released.ruled_out {
        out.push_str(&format!(
            "  lnd {} {} [{}] offline code {} at {} total {}\n",
            r.lnd,
            r.doc_type,
            r.state,
            r.offline_code.as_deref().unwrap_or("-"),
            r.business_ts.as_deref().unwrap_or("-"),
            r.total_sum_kop.map_or_else(|| "-".to_string(), format_kop),
        ));
        for line in &r.items {
            out.push_str(&format!(
                "    {} x {}.{:03} @ {} = {}\n",
                line.name,
                line.quantity_thousandths / 1000,
                line.quantity_thousandths % 1000,
                format_kop(line.price_kop),
                format_kop(line.sum_kop),
            ));
        }
    }
    out
}

fn format_kop(kop: i64) -> String {
    let sign = if kop < 0 { "-" } else { "" };
    let abs = kop.unsigned_abs();
    format!("{sign}{}.{:02}", abs / 100, abs % 100)
}

/// `node_state` columns the preconditions read: mode, shift state, current shift id, chain seed.
type NodeRow = (String, String, Option<Vec<u8>>, Option<Vec<u8>>);

/// A shift document as the receipt listing reads it: lnd, type, state, offline ordinal, the
/// tax service's offline code, business time, total, payload.
type ReceiptRow = (
    i64,
    String,
    String,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<i64>,
    String,
);

/// What the read-only preconditions established.
pub(crate) struct Facts {
    shift_id: ShiftId,
    mode: String,
    /// The register's open offline session (`OPENING` / `OPEN` / `DRAINING`) to abort.
    session: Option<(OfflineSessionId, OfflineSessionState)>,
}

/// The tax service has the document: `ACK` with its number, or issued ONLINE, answered with a number
/// and waiting for the confirmation alone (`fiscal_documents::awaits_only_confirmation`). The
/// confirmation is not waited for: the convergence that fetches it passes by a register whose shift
/// is in manual reconciliation, so it would never come while the shift waits for this release.
fn accepted_sql() -> String {
    format!(
        "((state = 'ACK' AND COALESCE(server_fiscal_no, '') != '') OR {})",
        fiscal_documents::AWAITS_ONLY_CONFIRMATION_SQL
    )
}

/// A dead document of the shift neither counts nor blocks: never owed to the tax service, or
/// ruled out by a person, online or offline (the shared table, `fiscal_documents::is_ruled_out`).
/// Shared with `delivery_resume` ("the shift has no live document").
pub(crate) fn dead_sql() -> String {
    format!(
        "({} OR {})",
        fiscal_documents::NEVER_OWED_SQL,
        fiscal_documents::RULED_OUT_SQL
    )
}

/// P3: the register has a delivery reservation in flight (`RESERVED_NOT_STARTED` /
/// `CALL_STARTED`) or awaiting the operator's ruling (`PENDING_APPLY`). The one check, shared
/// with `delivery_resume` (its D4). Reads only.
pub(crate) async fn delivery_pending(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<bool> {
    let reservation: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM delivery_reservation WHERE fiscal_number = ? \
           AND (state IN ('RESERVED_NOT_STARTED','CALL_STARTED') OR apply_state = 'PENDING_APPLY') \
         LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(reservation.is_some())
}

/// P10's first half: the first document (lnd) of the offline session `session_id` that the tax
/// service accepted, `None` when nothing of it reached the tax service. Shared with
/// `delivery_resume` (what it says about a shift whose own document was cancelled). Reads only.
pub(crate) async fn session_reached_tax_service(
    conn: &mut SqliteConnection,
    session_id: &[u8],
) -> sqlx::Result<Option<i64>> {
    // ordering-justified: `lnd` is unique per register — a total order.
    sqlx::query_scalar(
        "SELECT lnd FROM fiscal_documents WHERE offline_session_id = ? \
           AND COALESCE(server_fiscal_no, '') != '' ORDER BY lnd LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(&mut *conn)
    .await
}

/// P1–P8 and P10, in that order, on one connection (a pool connection before the network
/// check, the write transaction's connection inside it). Reads only. `delivery_resume` asks it too:
/// whether the senior cashier's Z is the way out it may name.
pub(crate) async fn check(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Result<Facts, ReleaseRefused>> {
    // P1 — node_state and the current shift row both in manual reconciliation.
    let node: Option<NodeRow> = sqlx::query_as(
        "SELECT mode, shift_state, current_shift_id, last_known_unsigned_xml_sha256 \
         FROM node_state WHERE fiscal_number = ?",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((mode, node_shift_state, current, seed)) = node else {
        return Ok(Err(ReleaseRefused::NotInManualReconciliation {
            observed: "no node_state row".into(),
        }));
    };
    let shift_id = current
        .and_then(|b| <[u8; 16]>::try_from(b).ok())
        .map(ShiftId::from_bytes);
    let shift_state: Option<String> = match shift_id {
        Some(id) => {
            sqlx::query_scalar("SELECT state FROM shifts WHERE shift_id = ? AND fiscal_number = ?")
                .bind(DbShiftId(id))
                .bind(fiscal_number)
                .fetch_optional(&mut *conn)
                .await?
        }
        None => None,
    };
    let rmr = "REQUIRES_MANUAL_RECONCILIATION";
    let Some(shift_id) =
        shift_id.filter(|_| node_shift_state == rmr && shift_state.as_deref() == Some(rmr))
    else {
        return Ok(Err(ReleaseRefused::NotInManualReconciliation {
            observed: format!(
                "node_state {node_shift_state}, current shift {}",
                shift_state.as_deref().unwrap_or("none")
            ),
        }));
    };

    // P2 — the node is GOING_ONLINE / ONLINE.
    if mode != "GOING_ONLINE" && mode != "ONLINE" {
        return Ok(Err(ReleaseRefused::NodeMode { mode }));
    }

    // P3 — no active and no pending-apply delivery reservation.
    if delivery_pending(&mut *conn, fiscal_number).await? {
        return Ok(Err(ReleaseRefused::DeliveryPending));
    }

    // P4 — the shift's SHIFT_OPEN is accepted (`accepted_sql`).
    let accepted = accepted_sql();
    let opened: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND shift_id = ? \
           AND doc_type = 'SHIFT_OPEN' AND {accepted}"
    ))
    .bind(fiscal_number)
    .bind(DbShiftId(shift_id))
    .fetch_one(&mut *conn)
    .await?;
    if opened == 0 {
        return Ok(Err(ReleaseRefused::ShiftOpenNotAccepted));
    }

    // P5 — no closing document of the shift other than a dead one.
    // ordering-justified: `lnd` is unique per register (`ux_fd_fn_lnd`) — a total order.
    let dead = dead_sql();
    let close: Option<(i64, String)> = sqlx::query_as(&format!(
        "SELECT lnd, state FROM fiscal_documents WHERE fiscal_number = ? AND shift_id = ? \
           AND doc_type IN ('Z_REPORT','SHIFT_CLOSE') AND NOT {dead} \
         ORDER BY lnd LIMIT 1"
    ))
    .bind(fiscal_number)
    .bind(DbShiftId(shift_id))
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((lnd, state)) = close {
        return Ok(Err(ReleaseRefused::CloseDocumentPresent { lnd, state }));
    }

    // P6 — every document of the shift is accepted (`accepted_sql`) or dead.
    // ordering-justified: `lnd` is unique per register — a total order.
    let open_doc: Option<(i64, String, String)> = sqlx::query_as(&format!(
        "SELECT lnd, doc_type, state FROM fiscal_documents \
         WHERE fiscal_number = ? AND shift_id = ? AND NOT ({accepted} OR {dead}) \
         ORDER BY lnd LIMIT 1"
    ))
    .bind(fiscal_number)
    .bind(DbShiftId(shift_id))
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((lnd, doc_type, state)) = open_doc {
        return Ok(Err(ReleaseRefused::DocumentNotRuledOut {
            lnd,
            doc_type,
            state,
        }));
    }

    // P7 — the ruling that leaves a shift here happened: an OFFLINE document of the shift is ruled
    // out. A ruling on an online document never sends a shift to manual reconciliation, so it does
    // not explain why this one is there.
    let ruled: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM fiscal_documents WHERE fiscal_number = ? AND shift_id = ? \
           AND offline_fiscal_no IS NOT NULL AND {}",
        fiscal_documents::RULED_OUT_SQL
    ))
    .bind(fiscal_number)
    .bind(DbShiftId(shift_id))
    .fetch_one(&mut *conn)
    .await?;
    if ruled == 0 {
        return Ok(Err(ReleaseRefused::NoRuling));
    }

    // P8 — the seed is the active chain tip (the one projection every consumer reads).
    let tip =
        fiscal_documents::active_chain_tip_unsigned_xml_sha256(&mut *conn, fiscal_number).await?;
    if seed.is_none() || tip != seed {
        return Ok(Err(ReleaseRefused::SeedNotChainTip));
    }

    // P10 — the register's open offline session: none of its documents reached the tax
    // service, and none is still to be delivered.
    let sessions: Vec<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT offline_session_id, state FROM offline_sessions \
         WHERE fiscal_number = ? AND state IN ('OPENING','OPEN','DRAINING') ORDER BY rowid",
    )
    .bind(fiscal_number)
    .fetch_all(&mut *conn)
    .await?;
    let mut session = None;
    for (id, state) in sessions {
        if let Some(lnd) = session_reached_tax_service(&mut *conn, &id).await? {
            return Ok(Err(ReleaseRefused::SessionReachedTaxService { lnd }));
        }
        // ordering-justified: a session is one register's, `lnd` is unique per register
        // (`ux_fd_fn_lnd`) — a total order.
        let undelivered: Option<(i64, String)> = sqlx::query_as(&format!(
            "SELECT lnd, state FROM fiscal_documents WHERE offline_session_id = ? \
               AND NOT {dead} ORDER BY lnd LIMIT 1"
        ))
        .bind(&id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((lnd, state)) = undelivered {
            return Ok(Err(ReleaseRefused::SessionUndelivered { lnd, state }));
        }
        let state = match state.as_str() {
            "OPENING" => OfflineSessionState::Opening,
            "OPEN" => OfflineSessionState::Open,
            _ => OfflineSessionState::Draining,
        };
        let id = <[u8; 16]>::try_from(id)
            .map_err(|_| sqlx::Error::Decode("offline_session_id is not 16 bytes".into()))?;
        if session.is_some() {
            // Two open sessions on one register is a ledger fault, not a release.
            return Ok(Err(ReleaseRefused::SessionUndelivered {
                lnd: -1,
                state: "a second open offline session".into(),
            }));
        }
        session = Some((OfflineSessionId::from_bytes(id), state));
    }

    // P11 — no detached shift (design "a new shift during a long outage", slice 3): a shift
    // closed offline before the current one, in any state, is never left behind by the release
    // of the current one. Unreachable through the write path today (P7 needs a
    // `NotAcceptedOffline` ruling, which is refused while a detached shift exists); kept so the
    // current shift cannot be released while a detached one stays in manual reconciliation.
    let detached = shifts::detached_for_fn(&mut *conn, fiscal_number).await?;
    if !detached.is_empty() {
        return Ok(Err(ReleaseRefused::DetachedShiftPresent {
            count: detached.len(),
        }));
    }

    Ok(Ok(Facts {
        shift_id,
        mode,
        session,
    }))
}

/// The receipts of the shift the tax service did not accept: the ruled-out document(s), online or
/// offline, and the successors a ruling cancelled (not the session's own opening/closing
/// documents).
async fn ruled_out_receipts(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    shift_id: ShiftId,
) -> sqlx::Result<Vec<RuledOutReceipt>> {
    // ordering-justified: `lnd` is unique per register — a total order.
    let rows: Vec<ReceiptRow> = sqlx::query_as(&format!(
        "SELECT lnd, doc_type, state, offline_fiscal_no, \
                    (SELECT c.dps_code FROM offline_codes c \
                      WHERE c.consumed_by_document_id = fiscal_documents.document_id), \
                    business_ts, total_sum_kop, payload_json \
             FROM fiscal_documents WHERE fiscal_number = ? AND shift_id = ? \
               AND doc_type NOT IN ('OFFLINE_SESSION_BEGIN','OFFLINE_SESSION_END') \
               AND ( state = 'CANCELLED' OR {} ) \
             ORDER BY lnd",
        fiscal_documents::RULED_OUT_SQL
    ))
    .bind(fiscal_number)
    .bind(DbShiftId(shift_id))
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                lnd,
                doc_type,
                state,
                offline_fiscal_no,
                offline_code,
                business_ts,
                total_sum_kop,
                payload,
            )| {
                let items = serde_json::from_str::<serde_json::Value>(&payload)
                    .ok()
                    .and_then(|v| v["items"].as_array().cloned())
                    .unwrap_or_default()
                    .iter()
                    .map(|i| ReceiptLine {
                        name: i["name"].as_str().unwrap_or("").to_string(),
                        quantity_thousandths: i["quantity_thousandths"].as_i64().unwrap_or(0),
                        price_kop: i["price_kop"].as_i64().unwrap_or(0),
                        sum_kop: i["sum_kop"].as_i64().unwrap_or(0),
                    })
                    .collect();
                RuledOutReceipt {
                    lnd,
                    doc_type,
                    state,
                    offline_fiscal_no,
                    offline_code,
                    business_ts,
                    total_sum_kop,
                    items,
                }
            },
        )
        .collect())
}

async fn refuse(
    pool: &SqlitePool,
    fiscal_number: &str,
    requested_by: &str,
    refusal: ReleaseRefused,
) -> Result<Released, ReleaseError> {
    audit_log::append(
        pool,
        "node_state",
        fiscal_number,
        "SHIFT_RELEASE_REFUSED",
        Severity::Warning,
        Some(requested_by),
        Some(&refusal_payload(fiscal_number, &refusal).to_string()),
    )
    .await?;
    Err(ReleaseError::Refused(refusal))
}

fn refusal_payload(fiscal_number: &str, refusal: &ReleaseRefused) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "code": refusal.code(),
        "message": refusal.message(),
    });
    if let ReleaseRefused::TipDiverged { answer, .. } = refusal {
        payload["answer"] = serde_json::json!(answer);
    }
    payload
}

/// Release a shift out of manual reconciliation after the operator's ruling (module docs).
///
/// `requested_by` is the senior cashier whose Z triggers it (the audit's actor); the caller
/// holds the register's write lease. `Err(Refused)` — refused, a WARNING
/// `SHIFT_RELEASE_REFUSED` row written, nothing else changed. `Err(Internal)` — a database
/// fault; the transaction (if reached) rolled back. The aborted session's `aborted_at` is
/// `clock`'s now — the write path's gate clock, the one the offline limits are judged by.
pub async fn release_after_ruling(
    pool: &SqlitePool,
    fiscal_number: &str,
    requested_by: &str,
    dps: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    clock: &dyn crate::services::time_budget::Clock,
) -> Result<Released, ReleaseError> {
    // (1) The read-only preconditions.
    let facts = {
        let mut conn = pool.acquire().await?;
        check(&mut conn, fiscal_number).await?
    };
    if let Err(refusal) = facts {
        return refuse(pool, fiscal_number, requested_by, refusal).await;
    }

    // (2) P9 — ONE lastChk, outside any transaction (invariant #1).
    let Some(expected) =
        fiscal_documents::last_submitted_server_fiscal_no(pool, fiscal_number).await?
    else {
        return refuse(
            pool,
            fiscal_number,
            requested_by,
            ReleaseRefused::NoSubmittedTip,
        )
        .await;
    };
    let asked = tax_answer::ask_whole(dps, fn_sign).await;
    // A lost code request is settled with THIS answer first, as the boot tip guard does: the tax
    // service holding it moves our tip to it. The caller holds the register's write lease; the
    // transaction below re-checks every precondition on the ledger it left.
    if let Some(returned) = asked.as_probe() {
        crate::services::offline_sync::offline_code_replenish::settle_with_latest_check(
            pool,
            fiscal_number,
            &returned,
            TRIGGER_SHIFT_RELEASE,
        )
        .await;
    }
    let reading = read_tip(pool, fiscal_number, &asked, "shift_release").await?;
    if let Some(unanswered) = Unanswered::of(reading, &asked) {
        let refusal = ReleaseRefused::TaxServiceUnavailable {
            reason: unanswered.reason,
        };
        return refuse(pool, fiscal_number, requested_by, refusal).await;
    }
    let (dps_last_chk_id, matched_by) = match tip_consistency(reading, &asked.raw, &expected) {
        TipConsistency::Consistent {
            dps_last_chk_id,
            matched_by,
        } => (dps_last_chk_id, matched_by.as_str()),
        // Not a divergence: the answer says nothing about our tip — repeat later.
        verdict @ (TipConsistency::AnswerBehind { .. } | TipConsistency::EmptyAnswer) => {
            let refusal = ReleaseRefused::TaxServiceUnavailable {
                reason: settles_nothing(&verdict).unwrap_or_default().to_string(),
            };
            return refuse(pool, fiscal_number, requested_by, refusal).await;
        }
        // The release needs OUR tip confirmed: our own code request, or another document of ours,
        // is not it either.
        verdict => {
            let refusal = ReleaseRefused::TipDiverged {
                expected,
                dps_last_chk_id: verdict.dps_last_chk_id().to_string(),
                answer: reading.name(),
            };
            return refuse(pool, fiscal_number, requested_by, refusal).await;
        }
    };

    // (3) The release: re-check, then shift + session + mode + audit in ONE envelope.
    let fn_owned = fiscal_number.to_string();
    let actor = requested_by.to_string();
    let expected_owned = expected.clone();
    let id_owned = dps_last_chk_id.clone();
    let now = clock.now_utc();
    let outcome = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let facts = match check(tx, &fn_owned).await? {
                Ok(f) => f,
                Err(refusal) => {
                    audit_log::append_tx(
                        tx,
                        "node_state",
                        &fn_owned,
                        "SHIFT_RELEASE_REFUSED",
                        Severity::Warning,
                        Some(&actor),
                        Some(&refusal_payload(&fn_owned, &refusal).to_string()),
                    )
                    .await?;
                    return Ok(Err(refusal));
                }
            };
            let ruled_out = ruled_out_receipts(tx, &fn_owned, facts.shift_id).await?;
            let shift_id_hex = hex_lower(facts.shift_id.as_bytes());

            // The shift: operator-only seam #3 + the projection mirror.
            let moved =
                transition::release_shift_from_manual_reconciliation(tx, &fn_owned, facts.shift_id)
                    .await?;
            anyhow::ensure!(
                moved == TransitionOutcome::Applied,
                "shift release: the shift moved while it was released ({moved:?}) — nothing \
                 was changed"
            );

            // The offline session none of whose documents reached the tax service.
            let mut aborted_session = None;
            if let Some((session_id, from)) = facts.session {
                let reason_abort = "shift released after the operator's ruling: no document \
                                    of the session reached the tax service";
                let aborted = offline_sessions::transition_state_at(
                    tx,
                    session_id,
                    from,
                    OfflineSessionState::Aborted,
                    Some(reason_abort),
                    now,
                )
                .await
                .map_err(|e| anyhow::anyhow!("abort the offline session: {e}"))?;
                anyhow::ensure!(
                    matches!(aborted, fiscal_documents::TransitionOutcome::Applied),
                    "shift release: the offline session moved while it was aborted \
                     ({aborted:?}) — nothing was changed"
                );
                let session_hex = hex_lower(session_id.as_bytes());
                audit_log::append_tx(
                    tx,
                    "offline_session",
                    &session_hex,
                    "OFFLINE_SESSION_ABORTED",
                    Severity::Warning,
                    Some(&actor),
                    Some(
                        &serde_json::json!({
                            "offline_session_id": session_hex,
                            "from": from.as_str(),
                            "to": "ABORTED",
                            "reason_abort": reason_abort,
                        })
                        .to_string(),
                    ),
                )
                .await?;
                aborted_session = Some(session_hex);
            }

            // The node: GOING_ONLINE / ONLINE → ONLINE.
            let mode_moved = sqlx::query(
                "UPDATE node_state SET mode = 'ONLINE' \
                 WHERE fiscal_number = ? AND mode IN ('GOING_ONLINE','ONLINE')",
            )
            .bind(&fn_owned)
            .execute(&mut **tx)
            .await?
            .rows_affected();
            anyhow::ensure!(
                mode_moved == 1,
                "shift release: the node left GOING_ONLINE/ONLINE while the shift was released \
                 (rows moved: {mode_moved}) — nothing was changed"
            );

            // The next Z, previewed: what it will count (only what the tax service accepted).
            let preview: Vec<(String, i64, i64)> = sqlx::query_as(
                "SELECT doc_type, COUNT(*), COALESCE(SUM(total_sum_kop), 0) \
                 FROM fiscal_documents WHERE fiscal_number = ? AND shift_id = ? \
                   AND state = 'ACK' AND doc_type IN ('SELL','RETURN') \
                 GROUP BY doc_type ORDER BY doc_type",
            )
            .bind(&fn_owned)
            .bind(DbShiftId(facts.shift_id))
            .fetch_all(&mut **tx)
            .await?;
            let preview: serde_json::Map<String, serde_json::Value> = preview
                .into_iter()
                .map(|(t, n, sum)| (t, serde_json::json!({ "receipts": n, "sum_kop": sum })))
                .collect();

            let payload = serde_json::json!({
                "fiscal_number": fn_owned,
                "shift_id": shift_id_hex,
                "requested_by": actor,
                "reason": "Z_REPORT by a senior cashier after the operator's NotAcceptedOffline ruling",
                "shift_before": "REQUIRES_MANUAL_RECONCILIATION",
                "shift_after": "OPENED",
                "mode_before": facts.mode,
                "mode_after": "ONLINE",
                "aborted_offline_session": aborted_session,
                "tax_service_tip": {
                    "expected_server_fiscal_no": expected_owned,
                    "dps_last_chk_id": id_owned,
                    "matched_by": matched_by,
                },
                "ruled_out_receipts": ruled_out,
                "next_z_preview": preview,
            });
            audit_log::append_tx(
                tx,
                "shift",
                &shift_id_hex,
                "SHIFT_RELEASED_FROM_MANUAL_RECONCILIATION",
                Severity::Critical,
                Some(&actor),
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<_, anyhow::Error>(Ok(Released {
                shift_id_hex,
                mode_before: facts.mode,
                aborted_session,
                expected_tip: expected_owned,
                dps_last_chk_id: id_owned,
                matched_by,
                ruled_out,
            }))
        })
    })
    .await?;
    outcome.map_err(ReleaseError::Refused)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_print_as_hryvnias_with_the_sign_kept() {
        assert_eq!(format_kop(100), "1.00");
        assert_eq!(format_kop(15_005), "150.05");
        assert_eq!(format_kop(0), "0.00");
        assert_eq!(format_kop(-50), "-0.50");
        assert_eq!(format_kop(-1_250), "-12.50");
    }

    #[test]
    fn the_listing_names_each_receipt_by_the_tax_services_code_with_its_items() {
        let released = Released {
            shift_id_hex: "89ff".into(),
            mode_before: "GOING_ONLINE".into(),
            aborted_session: None,
            expected_tip: "SFN-1".into(),
            dps_last_chk_id: "SFN-1".into(),
            matched_by: "SERVER_FISCAL_NO",
            ruled_out: vec![RuledOutReceipt {
                lnd: 46,
                doc_type: "SELL".into(),
                state: "REQUIRES_MANUAL_RECONCILIATION".into(),
                offline_fiscal_no: Some(4),
                offline_code: Some("Bh9nYI-5zwI".into()),
                business_ts: Some("2026-12-09T18:14:11Z".into()),
                total_sum_kop: Some(100),
                items: vec![ReceiptLine {
                    name: "Тестовий товар".into(),
                    quantity_thousandths: 1_500,
                    price_kop: 100,
                    sum_kop: 150,
                }],
            }],
        };
        let text = render_ruled_out("4001601370", &released);
        assert!(
            text.contains("register 4001601370: shift 89ff released"),
            "{text}"
        );
        assert!(
            text.contains("lnd 46 SELL [REQUIRES_MANUAL_RECONCILIATION]"),
            "{text}"
        );
        assert!(text.contains("offline code Bh9nYI-5zwI"), "{text}");
        assert!(
            !text.contains("offline code 4 "),
            "the internal ordinal is not a number: {text}"
        );
        assert!(text.contains("total 1.00"), "{text}");
        assert!(
            text.contains("Тестовий товар x 1.500 @ 1.00 = 1.50"),
            "{text}"
        );
        let none = Released {
            ruled_out: vec![],
            ..released
        };
        assert!(render_ruled_out("4001601370", &none).contains("(none)"));
    }

    #[test]
    fn every_refusal_says_what_stops_the_release() {
        let cases: Vec<(ReleaseRefused, &str)> = vec![
            (
                ReleaseRefused::NotInManualReconciliation {
                    observed: "node_state OPENED".into(),
                },
                "not in manual reconciliation (node_state OPENED)",
            ),
            (
                ReleaseRefused::NodeMode {
                    mode: "STOP_MODE".into(),
                },
                "the register is STOP_MODE",
            ),
            (ReleaseRefused::DeliveryPending, "delivery reservation"),
            (
                ReleaseRefused::ShiftOpenNotAccepted,
                "SHIFT_OPEN was not accepted",
            ),
            (
                ReleaseRefused::CloseDocumentPresent {
                    lnd: 7,
                    state: "SENT".into(),
                },
                "closing document (lnd 7, SENT)",
            ),
            (
                ReleaseRefused::NoRuling,
                "no offline document of the shift was ruled out",
            ),
            (
                ReleaseRefused::SeedNotChainTip,
                "chain seed is not its chain tip",
            ),
            (ReleaseRefused::NoSubmittedTip, "no submitted document"),
            (
                ReleaseRefused::SessionReachedTaxService { lnd: 9 },
                "accepted (lnd 9)",
            ),
            (
                ReleaseRefused::SessionUndelivered {
                    lnd: 11,
                    state: "OFFLINE_LOCAL_ACK".into(),
                },
                "(lnd 11, OFFLINE_LOCAL_ACK)",
            ),
        ];
        for (refusal, expected) in cases {
            let message = refusal.message();
            assert!(
                message.contains(expected),
                "{}: {message:?} does not say {expected:?}",
                refusal.code()
            );
        }
    }

    /// P11 (design "a new shift during a long outage", slice 3): the refusal over a detached
    /// shift names it and what to do, under its own stable code.
    #[test]
    fn a_detached_shift_refusal_says_what_stops_the_release() {
        let refusal = ReleaseRefused::DetachedShiftPresent { count: 2 };
        assert_eq!(refusal.code(), "SHIFT_RELEASE_DETACHED_SHIFT_PRESENT");
        let message = refusal.message();
        assert!(
            message.contains("2 shift(s) closed offline before the current one")
                && message.contains("contact support"),
            "{message:?}"
        );
    }
}
