//! The offline sessions of a report ([`c::OfflineSessionTiming`]): when each stage of an outage
//! began and ended, read from the rows the ledger already holds. Read only — nothing on the
//! write path, the drain or the return probe writes anything for it, and a moment with no row is
//! absent.
//!
//! | Moment | The row that proves it |
//! |---|---|
//! | `opened_at`, `ended_at` | `offline_sessions.opened_at`; `closed_at` / `aborted_at` |
//! | `link_lost_at` | [`WENT_OFFLINE_AUTO`] / [`WENT_OFFLINE_OPERATOR`] naming the session |
//! | the failed probes | [`PROBE_FAILED`] in the session's span (not one that only lost a race for the mode) |
//! | `link_detected_at` | the first [`PROBE_SUCCESS`] in the span |
//! | `operator_go_online_at` | the first [`GO_ONLINE_OPERATOR`] in the span |
//! | `drain_started_at` | the first real send (`transport_trace`) of a document of the session |
//! | `drain_finished_at` | [`DOCUMENT_ACK`] of the session's END; a closed session without an END: of its last document |
//! | `node_online_at` | the drain's finalize row ([`DRAIN_FINALIZED`]) naming the session |
//! | `held_by`, `held_until` | the register's hold of this session, when one stands ([`offline_hold::shown`], asked by the report's builder) |
//!
//! The session's SPAN is the stretch of `audit_log` between its own `OFFLINE_SESSION_OPENED` and
//! `OFFLINE_SESSION_CLOSED` / `_ABORTED` rows (open-ended while it goes on): the probe's rows name
//! the register, not the session, and one register has at most one unfinished session at a time
//! (`ux_offline_active`). A session without its opening row (none is known) has no span, and what
//! needs one is absent.

use chrono::{DateTime, Utc};
use prro_telemetry_contract as c;
use sqlx::SqlitePool;

use super::rfc3339;
use crate::db::models::ids::{DocumentId, OfflineSessionId};
use crate::problems::{safe_code, store};
use crate::services::offline_sync::{offline_hold, session_end};

const WENT_OFFLINE_AUTO: &str = "AUTO_GO_OFFLINE";
const WENT_OFFLINE_OPERATOR: &str = "ADMIN_GO_OFFLINE";
const GO_ONLINE_OPERATOR: &str = "ADMIN_GO_ONLINE";
const PROBE_FAILED: &str = "RETURN_ONLINE_PROBE_FAILED";
const PROBE_SUCCESS: &str = "RETURN_ONLINE_PROBE_SUCCESS";
const DOCUMENT_ACK: &str = "STAGE_FINALIZE_ACK";
/// The three rows of a finalized drain: each written with the session's close and the node's
/// move to `ONLINE`, in one transaction.
const DRAIN_FINALIZED: [&str; 3] = [
    "OFFLINE_DRAIN_COMPLETED",
    "OFFLINE_DRAIN_RECOVERED_FINALIZE",
    "OFFLINE_DRAIN_EMPTY_SESSION_CLOSED",
];
/// The drain gave up for now and the register went back to selling offline.
const DRAIN_INTERRUPTED: &str = "OFFLINE_DRAIN_INTERRUPTED";
const DRAIN_PARTIAL: &str = "OFFLINE_DRAIN_PARTIAL";

/// The session's documents: those bound to it, and its END (bound to no session;
/// `session_end::of_session`, the last attempt). `?1` — the register, `?2` — the session, `?3` — the
/// END's request id.
const SESSION_DOCS: &str =
    "fd.fiscal_number = ?1 AND (fd.offline_session_id = ?2 OR fd.request_id = ?3)";

/// A ledger moment — SQLite's `CURRENT_TIMESTAMP` or RFC 3339 — as the report sends every
/// moment (UTC, whole seconds); a text that is neither is no moment.
fn moment(ts: &str) -> Option<String> {
    chrono::NaiveDateTime::parse_from_str(ts, store::TS_FORMAT)
        .ok()
        .map(|n| n.and_utc())
        .or_else(|| {
            DateTime::parse_from_rfc3339(ts)
                .ok()
                .map(|t| t.with_timezone(&Utc))
        })
        .map(rfc3339)
}

fn count(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

fn token(s: &str) -> String {
    safe_code(s).unwrap_or("OTHER").to_string()
}

/// The sessions of `fiscal_number` that belong in a report whose period began at `period_from`:
/// not finished, ended inside the period, or ended in the 24 hours before `now`. `hold` — the hold
/// that stands on the register.
pub async fn for_register(
    pool: &SqlitePool,
    fiscal_number: &str,
    register_ordinal: u32,
    period_from: &str,
    now: DateTime<Utc>,
    hold: Option<&offline_hold::Hold>,
) -> sqlx::Result<Vec<c::OfflineSessionTiming>> {
    let day_ago = rfc3339(now - chrono::Duration::hours(24));
    let rows: Vec<(Vec<u8>, String, String, Option<String>)> = sqlx::query_as(
        "SELECT offline_session_id, state, opened_at, ended_at FROM ( \
           SELECT offline_session_id, state, opened_at, \
                  CASE state WHEN 'CLOSED' THEN closed_at WHEN 'ABORTED' THEN aborted_at END \
                    AS ended_at \
           FROM offline_sessions WHERE fiscal_number = ?1) \
         WHERE state IN ('OPENING','OPEN','DRAINING') \
            OR julianday(ended_at) >= julianday(?2) \
            OR julianday(ended_at) >= julianday(?3) \
         ORDER BY julianday(opened_at), offline_session_id",
    )
    .bind(fiscal_number)
    .bind(period_from)
    .bind(&day_ago)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for (id, state, opened_at, ended_at) in rows {
        let Ok(id) = <[u8; 16]>::try_from(id.as_slice()) else {
            continue;
        };
        out.push(
            one(
                pool,
                fiscal_number,
                register_ordinal,
                OfflineSessionId::from_bytes(id),
                &state,
                &opened_at,
                ended_at.as_deref(),
                hold,
            )
            .await?,
        );
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)] // one row of `for_register`'s query
async fn one(
    pool: &SqlitePool,
    fiscal_number: &str,
    register_ordinal: u32,
    id: OfflineSessionId,
    state: &str,
    opened_at: &str,
    ended_at: Option<&str>,
    hold: Option<&offline_hold::Hold>,
) -> sqlx::Result<c::OfflineSessionTiming> {
    let hex: String = id.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
    let end = {
        let mut conn = pool.acquire().await?;
        session_end::of_session(&mut conn, fiscal_number, id).await?
    };
    let end_request = end.as_ref().map(|end| end.request_id.as_bytes().to_vec());
    let ended = matches!(state, "CLOSED" | "ABORTED");

    // The span of the session in the audit log.
    let (opened_row, ended_row): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT MIN(CASE WHEN event_type = 'OFFLINE_SESSION_OPENED' THEN audit_id END), \
                MIN(CASE WHEN event_type IN ('OFFLINE_SESSION_CLOSED','OFFLINE_SESSION_ABORTED') \
                    THEN audit_id END) \
         FROM audit_log WHERE entity_type = 'offline_session' AND entity_id = ?",
    )
    .bind(&hex)
    .fetch_one(pool)
    .await?;
    // A finished session without its ending row has no known end of its span: none, then.
    let span = match (opened_row, ended_row) {
        (Some(from), Some(to)) => Some((from, to)),
        (Some(from), None) if !ended => Some((from, i64::MAX)),
        _ => None,
    };
    // Where to look for the rows that name the session themselves.
    let from = opened_row.unwrap_or(0);

    // ordering-justified: `audit_log.audit_id` is `INTEGER PRIMARY KEY AUTOINCREMENT` — unique
    // and only growing, a total order on its own.
    let went_offline: Option<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT event_type, actor, created_at FROM audit_log \
         WHERE entity_type = 'fn' AND entity_id = ?1 AND audit_id > ?2 \
           AND event_type IN (?3, ?4) \
           AND CASE WHEN json_valid(event_payload_json) \
                 THEN json_extract(event_payload_json, '$.offline_session_id') END = ?5 \
         ORDER BY audit_id LIMIT 1",
    )
    .bind(fiscal_number)
    .bind(from)
    .bind(WENT_OFFLINE_AUTO)
    .bind(WENT_OFFLINE_OPERATOR)
    .bind(&hex)
    .fetch_optional(pool)
    .await?;

    let mut probes_failed = None;
    let mut last_failed_probe_at = None;
    let mut probe_success: Option<(i64, String)> = None;
    let mut go_online: Option<(i64, String)> = None;
    if let Some((from, to)) = span {
        let (n, last): (i64, Option<String>) = sqlx::query_as(
            "SELECT COUNT(*), MAX(created_at) FROM audit_log \
             WHERE entity_type = 'node_state' AND entity_id = ?1 AND audit_id > ?2 \
               AND audit_id < ?3 AND event_type = ?4 \
               AND COALESCE(CASE WHEN json_valid(event_payload_json) \
                 THEN json_extract(event_payload_json, '$.reason') END, '') \
                 <> 'cas_miss_concurrent_mode_change'",
        )
        .bind(fiscal_number)
        .bind(from)
        .bind(to)
        .bind(PROBE_FAILED)
        .fetch_one(pool)
        .await?;
        probes_failed = Some(count(n));
        last_failed_probe_at = last;
        probe_success =
            first_in_span(pool, "node_state", fiscal_number, PROBE_SUCCESS, from, to).await?;
        go_online = first_in_span(pool, "fn", fiscal_number, GO_ONLINE_OPERATOR, from, to).await?;
    }
    let returned_by = match (&probe_success, &go_online) {
        (Some((p, _)), Some((o, _))) => Some(if p < o { "probe" } else { "operator" }),
        (Some(_), None) => Some("probe"),
        (None, Some(_)) => Some("operator"),
        (None, None) => None,
    };

    let documents: Vec<(String, String, i64)> = sqlx::query_as(&format!(
        "SELECT fd.doc_type, fd.state, COUNT(*) FROM fiscal_documents fd \
         WHERE {SESSION_DOCS} GROUP BY fd.doc_type, fd.state ORDER BY fd.doc_type, fd.state"
    ))
    .bind(fiscal_number)
    .bind(&id.as_bytes()[..])
    .bind(&end_request)
    .fetch_all(pool)
    .await?;
    let drain_started: Option<String> = sqlx::query_scalar(
        "SELECT tt.started_at FROM transport_trace tt \
         JOIN fiscal_documents fd ON fd.document_id = tt.document_id \
         WHERE fd.fiscal_number = ? AND fd.offline_session_id = ? AND tt.is_probe = 0 \
         ORDER BY julianday(tt.started_at), tt.rowid LIMIT 1",
    )
    .bind(fiscal_number)
    .bind(&id.as_bytes()[..])
    .fetch_optional(pool)
    .await?;
    let drain_finished = drain_finished(
        pool,
        fiscal_number,
        id,
        end.map(|end| end.document_id),
        state == "CLOSED",
    )
    .await?;

    // The drain's own rows, each naming the session.
    // ordering-justified: `audit_id` is `audit_log`'s INTEGER PRIMARY KEY AUTOINCREMENT — unique.
    let node_online: Option<String> = sqlx::query_scalar(
        "SELECT created_at FROM audit_log \
         WHERE entity_type = 'node_state' AND entity_id = ?1 AND audit_id > ?2 \
           AND event_type IN (?3, ?4, ?5) \
           AND CASE WHEN json_valid(event_payload_json) \
                 THEN json_extract(event_payload_json, '$.session_id') END = ?6 \
         ORDER BY audit_id LIMIT 1",
    )
    .bind(fiscal_number)
    .bind(from)
    .bind(DRAIN_FINALIZED[0])
    .bind(DRAIN_FINALIZED[1])
    .bind(DRAIN_FINALIZED[2])
    .bind(&hex)
    .fetch_optional(pool)
    .await?;
    let (interrupts, partial): (i64, i64) = sqlx::query_as(
        "SELECT \
           COUNT(CASE WHEN event_type = ?3 AND json_valid(event_payload_json) \
             THEN CASE WHEN json_extract(event_payload_json, '$.offline_session_id') = ?5 \
               THEN 1 END END), \
           COUNT(CASE WHEN event_type = ?4 AND json_valid(event_payload_json) \
             THEN CASE WHEN json_extract(event_payload_json, '$.session_id') = ?5 \
               THEN 1 END END) \
         FROM audit_log WHERE entity_type = 'node_state' AND entity_id = ?1 AND audit_id > ?2 \
           AND event_type IN (?3, ?4)",
    )
    .bind(fiscal_number)
    .bind(from)
    .bind(DRAIN_INTERRUPTED)
    .bind(DRAIN_PARTIAL)
    .bind(&hex)
    .fetch_one(pool)
    .await?;

    // Held, now or before: an observed outcome `delivery_reservation::apply_outcome` does not
    // release by itself (its reservation row stays when the hold is resolved).
    let held: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM fiscal_documents fd \
           JOIN delivery_reservation dr ON dr.document_id = fd.document_id \
           WHERE {SESSION_DOCS} AND dr.fiscal_number = ?1 AND dr.state = 'OUTCOME_OBSERVED' \
             AND dr.evidence_kind NOT IN ('Accepted','PreconditionFailed','SigningFailed') \
             AND NOT (dr.evidence_kind = 'Rejected' AND fd.offline_fiscal_no IS NULL \
                      AND COALESCE(dr.node_effect, '') \
                        NOT IN ('MacReseedPending','OperatorEscalation') \
                      AND NOT (dr.evidence_text = 'NotRegisteredRro' \
                               AND fd.doc_type = 'OFFLINE_SESSION_END' \
                               AND fd.state <> 'REJECTED')))"
    ))
    .bind(fiscal_number)
    .bind(&id.as_bytes()[..])
    .bind(&end_request)
    .fetch_one(pool)
    .await?;

    let hold = hold.filter(|h| h.session == hex);

    Ok(c::OfflineSessionTiming {
        register_ordinal,
        session: hex,
        state: token(state),
        opened_at: moment(opened_at),
        ended_at: ended_at.and_then(moment),
        ended_as: ended.then(|| state.to_string()),
        link_lost_at: went_offline.as_ref().and_then(|(_, _, at)| moment(at)),
        went_offline_by: went_offline.map(|(event, actor, _)| {
            match (event == WENT_OFFLINE_AUTO, actor.as_deref()) {
                (true, _) => "auto",
                (false, Some(offline_hold::BY_COLLECTOR)) => "collector",
                (false, _) => "operator",
            }
            .to_string()
        }),
        held_by: hold.map(|h| h.by.clone()),
        held_until: hold.map(|h| rfc3339(h.until)),
        last_failed_probe_at: last_failed_probe_at.as_deref().and_then(moment),
        probes_failed,
        link_detected_at: probe_success.and_then(|(_, at)| moment(&at)),
        returned_by: returned_by.map(str::to_string),
        operator_go_online_at: go_online.and_then(|(_, at)| moment(&at)),
        drain_started_at: drain_started.as_deref().and_then(moment),
        drain_finished_at: drain_finished.as_deref().and_then(moment),
        node_online_at: node_online.as_deref().and_then(moment),
        documents: documents
            .into_iter()
            .map(|(t, s, n)| c::SessionDocCount {
                doc_type: token(&t),
                state: token(&s),
                count: count(n),
            })
            .collect(),
        drain_interrupts: count(interrupts),
        drain_passes_partial: count(partial),
        held,
    })
}

/// The register's first `event` row inside a session's span: its place and its moment.
async fn first_in_span(
    pool: &SqlitePool,
    entity_type: &str,
    fiscal_number: &str,
    event: &str,
    from: i64,
    to: i64,
) -> sqlx::Result<Option<(i64, String)>> {
    // ordering-justified: `audit_id` is `audit_log`'s INTEGER PRIMARY KEY AUTOINCREMENT — unique.
    sqlx::query_as(
        "SELECT audit_id, created_at FROM audit_log \
         WHERE entity_type = ? AND entity_id = ? AND audit_id > ? AND audit_id < ? \
           AND event_type = ? ORDER BY audit_id LIMIT 1",
    )
    .bind(entity_type)
    .bind(fiscal_number)
    .bind(from)
    .bind(to)
    .bind(event)
    .fetch_optional(pool)
    .await
}

/// When the tax service had the session's whole backlog: its END's `ACK`; in a CLOSED session
/// that has no END, the latest `ACK` of its documents; else not known.
async fn drain_finished(
    pool: &SqlitePool,
    fiscal_number: &str,
    id: OfflineSessionId,
    end: Option<DocumentId>,
    closed: bool,
) -> sqlx::Result<Option<String>> {
    let docs: Vec<Vec<u8>> = match end {
        Some(end) => vec![end.as_bytes().to_vec()],
        None if closed => {
            sqlx::query_scalar(
                "SELECT document_id FROM fiscal_documents \
                 WHERE fiscal_number = ? AND offline_session_id = ?",
            )
            .bind(fiscal_number)
            .bind(&id.as_bytes()[..])
            .fetch_all(pool)
            .await?
        }
        None => vec![],
    };
    let mut latest: Option<(i64, String)> = None;
    for doc in docs {
        let Ok(doc) = <[u8; 16]>::try_from(doc.as_slice()) else {
            continue;
        };
        // ordering-justified: `audit_id` is `audit_log`'s INTEGER PRIMARY KEY AUTOINCREMENT — unique.
        let row: Option<(i64, String)> = sqlx::query_as(
            "SELECT audit_id, created_at FROM audit_log \
             WHERE entity_type = 'fiscal_document' AND entity_id = ? AND event_type = ? \
             ORDER BY audit_id DESC LIMIT 1",
        )
        // The entity id the finalize stage writes.
        .bind(format!("{:?}", DocumentId::from_bytes(doc)))
        .bind(DOCUMENT_ACK)
        .fetch_optional(pool)
        .await?;
        latest = latest.max(row);
    }
    Ok(latest.map(|(_, at)| at))
}
