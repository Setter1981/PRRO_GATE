//! RS-3 inbox-reaper — stale-`NEW`/`PROCESSING` inbox sweep.
//!
//! Closes ruling-2 (the 202-hang from a structural-breach `PROCESSING` row with
//! no terminal ledger doc) + audit finding-1 (a pre-lease binding failure leaves
//! the row `NEW`-forever). It converges those stuck rows to a terminal inbox
//! status so a replay answers an honest terminal instead of `202 IN_PROGRESS`
//! forever.
//!
//! **D-R1 — TERMINALISE-ONLY, NEVER re-drive.** The reaper NEVER re-fiscalizes a
//! stuck row. A cashier who saw a visible failure re-rings the receipt with a
//! NEW idempotency key by hand; an auto re-drive behind their back would phantom
//! a SECOND fiscal check for ONE physical sale (the idempotency key stops a
//! same-key dupe, not a re-ring dupe). Fiscal reality > liveness: the client
//! gets an honest terminal `INBOX_REJECTED` and re-submits with a new key. The
//! A-H1 identity fields stay on the row — the re-drive path is not burned, just
//! not built here.
//!
//! **D-R2 — inbox + audit ONLY.** The reaper writes ONLY `ingress_inbox.status`
//! (+ `audit_log`). ZERO writes to `fiscal_documents` / `node_state` / `shifts`
//! → the per-FN write gate is NOT needed (invariant #2 untouched), the document
//! state machine is never entered (invariant #8), and there is no schema change
//! (the statuses already exist).
//!
//! **D-R3 — SSOT classification.** Each row's doc is classified with the SAME
//! [`is_accepted`] / [`is_terminally_failed`] fns `resolve_replay` uses — the
//! reaper and replay cannot diverge by construction. A document in manual
//! reconciliation failed only once a person ruled it out; until then its request
//! stays open (`summary.in_flight_skipped`), as an in-flight document's does.
//!
//! **Age-gate.** The boot sweep ([`sweep_at_start`]) has none — it runs AFTER boot
//! reconciliation and BEFORE `bind_rest_ingress`/`serve`, so no live fiscalize
//! can race it. The runtime tick passes `min_age = Some(REAPER_STALE_THRESHOLD)`
//! — only rows whose lease/arrival is older than the threshold are touched, so a
//! live in-flight fiscalize (leased seconds ago, doc not yet minted) is never
//! reaped mid-flight. The per-row CAS guard (`WHERE status = <prior>`) makes a
//! lost race a clean no-op, and so does the document's state read again in the
//! same transaction: a document no longer in the state it was judged by is left
//! to the next pass.

use std::fmt::Write as _;
use std::time::Duration;

use sqlx::SqlitePool;

use crate::db::models::enums::{DocState, Severity};
use crate::db::repositories::{audit_log, fiscal_documents, ingress_inbox};
use crate::db::tx::with_immediate;
use crate::runtime::ingress::replay::{is_accepted, is_terminally_failed};

/// Stale threshold for the RUNTIME tick.  A `NEW`/`PROCESSING` row whose
/// lease/arrival (`COALESCE(processed_at, received_at)`) is older than this with
/// no terminal-or-in-flight doc is reaped.  Hardcoded — NO config knob (D6).
pub const REAPER_STALE_THRESHOLD: Duration = Duration::from_secs(15 * 60);

/// How often the supervisor runtime tick runs the age-gated sweep.  Hardcoded —
/// NO config knob (D6).  A stale row is reaped within one tick after it crosses
/// [`REAPER_STALE_THRESHOLD`].
pub const REAPER_TICK_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Per-sweep outcome counters (operator log surface).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReaperSummary {
    /// Candidate rows the age-gated SELECT returned this sweep.
    pub scanned: usize,
    /// `NEW`/`PROCESSING` + NO doc → `REJECTED` (Critical audit; at the start a
    /// Warning, [`sweep_at_start`]) — the ruling-2 / finding-1 core (a structural breach or
    /// pre-lease failure).
    pub no_doc_terminalised: usize,
    /// `PROCESSING` + accepted doc (ACK / OFFLINE_LOCAL_ACK) → `DONE` (Warning)
    /// — accounting convergence for a finalize that crashed pre inbox-DONE.
    pub accepted_converged_done: usize,
    /// row + terminally-failed doc → `REJECTED` (Warning).
    pub failed_terminalised: usize,
    /// row + IN-FLIGHT doc, or one waiting for a person's ruling → UNTOUCHED
    /// (recon / the person owns the doc; zero writes).
    pub in_flight_skipped: usize,
    /// Nothing was written — the row's status, or its document's state, changed
    /// under us (a live worker won the race).  No-op, not an error.
    pub raced: usize,
}

/// What the reaper will do to one stale row (computed OUTSIDE the tx from the
/// SSOT classification, then applied under a CAS guard inside a small tx).
struct ReapAction {
    /// `true` → CAS to `DONE` (accepted doc); `false` → CAS to `REJECTED`.
    to_done: bool,
    /// The event_type + severity for the audit row written iff the CAS marks.
    event: &'static str,
    severity: Severity,
    /// The doc's state for the audit payload (`None` = no doc).
    doc_state: Option<DocState>,
}

/// Which pass met the row: it decides only how a request WITHOUT a document is recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// Before the service serves anybody: see [`sweep_at_start`].
    Start,
    /// The live process: nobody finished the request and nobody died — our fault, Critical
    /// `INBOX_REAPER_NO_DOC_TERMINALISED`.
    Live,
}

/// The start's pass, before the service serves anybody: closes the rows [`sweep`] with no age gate
/// closes, but a request without a document is no fault here — the process that took it stopped
/// before anything fiscal existed (killed while it asked the tax service a question ahead of the
/// sale, say): Warning `INBOX_REAPER_STOPPED_BEFORE_DOCUMENT` (bd `PRRO_GATE-dc34`).
pub async fn sweep_at_start(pool: &SqlitePool) -> anyhow::Result<ReaperSummary> {
    sweep_pass(pool, None, Pass::Start).await
}

/// The live process's pass.
pub async fn sweep(pool: &SqlitePool, min_age: Option<Duration>) -> anyhow::Result<ReaperSummary> {
    sweep_pass(pool, min_age, Pass::Live).await
}

async fn sweep_pass(
    pool: &SqlitePool,
    min_age: Option<Duration>,
    pass: Pass,
) -> anyhow::Result<ReaperSummary> {
    // The age modifier: `None` (boot) → `+0 seconds` (all NEW/PROCESSING rows,
    // safe because boot runs before `serve` — no live fiscalize); `Some(d)`
    // (runtime tick) → only rows whose lease/arrival is older than `d`.
    let modifier = match min_age {
        Some(d) => format!("-{} seconds", d.as_secs()),
        None => "+0 seconds".to_string(),
    };

    // SELECT-first: candidate rows. Age anchor is `processed_at` (stamped by
    // `acquire_lease` at NEW→PROCESSING) with `received_at` fallback for a
    // still-`NEW` row (which has no `processed_at`).
    let rows: Vec<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT request_id, status FROM ingress_inbox \
         WHERE status IN ('NEW','PROCESSING') \
           AND COALESCE(processed_at, received_at) <= datetime('now', ?)",
    )
    .bind(&modifier)
    .fetch_all(pool)
    .await?;

    let mut summary = ReaperSummary {
        scanned: rows.len(),
        ..Default::default()
    };

    for (rid_vec, prior_status) in rows {
        let Ok(request_id) = <[u8; 16]>::try_from(rid_vec.as_slice()) else {
            // Malformed request_id blob (schema CHECK makes this unreachable).
            continue;
        };

        // Doc-join + SSOT classification (D-R3 — the SAME truth `resolve_replay`
        // answers with).  The read is pool-bound (outside any write-tx, INV #1);
        // a between-read-and-CAS change, of the row or of the document, is caught
        // inside `apply_reap`'s transaction.
        let doc = fiscal_documents::terminal_outcome_by_request_id(pool, &request_id).await?;

        let action = match &doc {
            // IN-FLIGHT (neither accepted nor terminally-failed) → UNTOUCHED.
            // Recon owns the doc; a terminalise here would lie (a durably-`Sent`
            // doc must NOT replay as failed).  ZERO writes — load-bearing.
            // So is an UNDECIDED document (manual reconciliation nobody ruled on):
            // its request waits for the person's ruling, however old it is.
            Some(o) if !is_accepted(o.state) && !is_terminally_failed(o) => {
                summary.in_flight_skipped += 1;
                continue;
            }
            // Accepted (ACK / OFFLINE_LOCAL_ACK) → DONE (accounting convergence
            // for a finalize that crashed before inbox-DONE).
            Some(o) if is_accepted(o.state) => ReapAction {
                to_done: true,
                event: "INBOX_REAPER_ACCEPTED_CONVERGED_DONE",
                severity: Severity::Warning,
                doc_state: Some(o.state),
            },
            // Terminally-failed doc (a ruled-out one included) → REJECTED.
            Some(o) => ReapAction {
                to_done: false,
                event: "INBOX_REAPER_FAILED_DOC_TERMINALISED",
                severity: Severity::Warning,
                doc_state: Some(o.state),
            },
            // No doc at all → REJECTED — the ruling-2 / finding-1 core: a
            // structural-breach `PROCESSING` or a pre-lease-failed `NEW`; at the
            // start, a request the stop cut short ([`Pass`]).
            None => {
                let (event, severity) = match pass {
                    Pass::Start => ("INBOX_REAPER_STOPPED_BEFORE_DOCUMENT", Severity::Warning),
                    Pass::Live => ("INBOX_REAPER_NO_DOC_TERMINALISED", Severity::Critical),
                };
                ReapAction {
                    to_done: false,
                    event,
                    severity,
                    doc_state: None,
                }
            }
        };

        let marked = apply_reap(pool, request_id, &prior_status, action).await?;
        if !marked {
            // The status or the document changed under us (a live worker won the
            // race, or a concurrent sweep already reaped it).
            summary.raced += 1;
            continue;
        }
        match &doc {
            None => summary.no_doc_terminalised += 1,
            Some(o) if is_accepted(o.state) => summary.accepted_converged_done += 1,
            Some(_) => summary.failed_terminalised += 1,
        }
    }

    Ok(summary)
}

/// Apply one reap under a CAS guard, atomically with its audit row (D-R2: the
/// ONLY writes are `ingress_inbox.status` + `audit_log`; INV #1 short tx).
/// The document is read again here: no longer in the state `action` was decided by
/// → the row is left alone and nothing is written.
/// Returns whether the guarded CAS actually marked a row.
async fn apply_reap(
    pool: &SqlitePool,
    request_id: [u8; 16],
    prior_status: &str,
    action: ReapAction,
) -> anyhow::Result<bool> {
    let from_new = prior_status == "NEW";
    let entity = hex_lower(&request_id);
    let payload = format!(
        r#"{{"request_id":"{}","prior_status":"{}","doc_state":{}}}"#,
        entity,
        prior_status,
        match action.doc_state {
            Some(d) => format!(r#""{}""#, d.as_str()),
            None => "null".to_string(),
        }
    );
    let ReapAction {
        to_done,
        event,
        severity,
        doc_state: judged_by,
    } = action;

    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let now = fiscal_documents::terminal_outcome_by_request_id_on(tx, &request_id).await?;
            if now.map(|o| o.state) != judged_by {
                return Ok(false);
            }
            let marked = if to_done {
                ingress_inbox::mark_done_tx(tx, &request_id).await?
            } else if from_new {
                ingress_inbox::mark_rejected_if_new_tx(tx, &request_id).await?
            } else {
                ingress_inbox::mark_rejected_if_processing_tx(tx, &request_id).await?
            };
            if marked {
                audit_log::append_tx(
                    tx,
                    "ingress_inbox",
                    &entity,
                    event,
                    severity,
                    None,
                    Some(&payload),
                )
                .await?;
            }
            Ok::<bool, anyhow::Error>(marked)
        })
    })
    .await
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}
