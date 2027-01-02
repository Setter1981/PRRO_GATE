//! THE END of an offline session (`OFFLINE_SESSION_END`, doc type 10) — which document it is, and
//! when it may be made again (bd `PRRO_GATE-ljsc`).
//!
//! The END is a request of the gateway's own, so it is made in attempts by the one rule of those
//! ([`internal_attempts`]): the first key is one per OFFLINE SESSION (not per register — a later
//! session's END would meet the first one's request id — and not per shift), the next ones carry
//! their ordinal. A new attempt is a NEW document, and is made only when the previous one can no
//! longer be the real END: the cashier's key did not sign it (`ABORTED`, never issued), the tax
//! service definitely refused it before it had a number, or a person ruled it "not accepted".
//! Otherwise the previous attempt stands and there is no second END.
//!
//! The END's row carries no `offline_session_id` (it is an online issuance), so whoever asks "which
//! document is this session's END" asks [`of_session`]. The key is this file's own.
//!
//! Who makes the next attempt:
//! * a person, at once and as often as they like — «Передати ще раз»
//!   (`reconciliation::delivery_retry`);
//! * the drain by itself, only while fewer than [`internal_attempts::MAX_ATTEMPTS`] were made in all
//!   ([`due`]): after an END the tax service refused (or a person ruled out) not sooner than
//!   [`RETRY_GAP_SECS`]; after one nobody signed as soon as the cashier's key signs again — the
//!   register sells nothing meanwhile, and there is nothing to wait for but the key.
//!
//! Between a dead END and the next attempt a drain tick writes nothing. After a refused one it only
//! reads; after one nobody signed it also asks the key, outside any transaction
//! (`stage_sign::key_signs`).

use sqlx::{SqliteConnection, SqlitePool};

use crate::db::models::enums::DocState;
use crate::db::models::ids::{DocumentId, OfflineSessionId, RequestId};
use crate::db::repositories::fiscal_documents;
use crate::db::tx::{with_immediate, WriteTxConn};
use crate::db::types::{DbDocState, DbDocumentId, DbOfflineSessionId};
use crate::services::write_path::internal_attempts::{self, LastAttempt, Purpose};
use crate::services::write_path::types::hex_encode_lower;

/// How long the drain waits after a refused END before it makes the next one by itself.
pub(crate) const RETRY_GAP_SECS: i64 = 3600;

/// One row per refused END (entity `offline_session`): the attempt, the document, the tax
/// service's code and words.
pub(crate) const REFUSED_EVENT: &str = "OFFLINE_SESSION_END_REFUSED";
/// One row per END the cashier's key did not sign (entity `offline_session`), written with its
/// abort: the attempt, the document, its `lnd`, the signer's error.
pub(crate) const NOT_SIGNED_EVENT: &str = "OFFLINE_SESSION_END_NOT_SIGNED";
/// The drain's own attempts at a session's END are used up (entity `offline_session`), once.
pub(crate) const ATTEMPTS_EXHAUSTED_EVENT: &str = "OFFLINE_END_ATTEMPTS_EXHAUSTED";

/// The idempotency key of a session's first END.
fn first_key(fiscal_number: &str, session: OfflineSessionId) -> String {
    format!(
        "b10-end-{fiscal_number}-{}",
        hex_encode_lower(session.as_bytes())
    )
}

/// The request id of a session's first END, for the unit tests that seed one.
#[cfg(test)]
pub(crate) fn first_request_id(fiscal_number: &str, session: OfflineSessionId) -> RequestId {
    RequestId::from_bytes(internal_attempts::request_id_of(&first_key(
        fiscal_number,
        session,
    )))
}

/// The END of a session: its standing attempt, else the last dead one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionEnd {
    pub(crate) request_id: RequestId,
    pub(crate) document_id: DocumentId,
    pub(crate) lnd: i64,
    pub(crate) state: DocState,
    /// From 1.
    pub(crate) attempt: u32,
    /// [`fiscal_documents::is_issued`]: the tax service took it.
    pub(crate) issued: bool,
    /// It can no longer be the session's END: only a new attempt can.
    pub(crate) dead: bool,
}

impl SessionEnd {
    /// It stands and nobody has decided it yet: on its way, held, or waiting for a person's ruling
    /// (in manual reconciliation, also with a number: a check that was not ours came back for it).
    pub(crate) fn undecided(&self) -> bool {
        !self.dead && (!self.issued || self.state == DocState::RequiresManualReconciliation)
    }

    /// Why it is dead: the cashier's key did not sign it, so the tax service never saw it. Any other
    /// dead END the tax service refused, or a person ruled out.
    pub(crate) fn never_signed(&self) -> bool {
        self.state == DocState::Aborted
    }
}

/// "Which document is the END of offline session `session`" — the ONE answer; `None`: none was
/// ever made. Reads only.
pub(crate) async fn of_session(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    session: OfflineSessionId,
) -> sqlx::Result<Option<SessionEnd>> {
    let first = first_key(fiscal_number, session);
    let (attempt, dead) = match internal_attempts::last_attempt(&mut *conn, &first).await? {
        LastAttempt::Stands { ordinal, .. } => (ordinal, false),
        LastAttempt::Free { ordinal: 1, .. } => return Ok(None),
        LastAttempt::Free { ordinal, .. } => (ordinal - 1, true),
    };
    let request_id =
        internal_attempts::request_id_of(&internal_attempts::attempt_key(&first, attempt));
    // An online document: it has no offline number.
    let row: Option<(DbDocumentId, i64, DbDocState, Option<String>)> = sqlx::query_as(
        "SELECT document_id, lnd, state, server_fiscal_no \
         FROM fiscal_documents WHERE request_id = ?",
    )
    .bind(&request_id[..])
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|(document_id, lnd, state, server_no)| SessionEnd {
        request_id: RequestId::from_bytes(request_id),
        document_id: document_id.0,
        lnd,
        state: state.0,
        attempt,
        issued: fiscal_documents::is_issued(state.0.as_str(), None, server_no.as_deref()),
        dead,
    }))
}

/// The attempt to go on with, judged in the caller's transaction.
pub(crate) enum Attempt {
    /// There is a standing END: this one.
    Stands(RequestId),
    /// A new one is to be written under this identity.
    New {
        request_id: RequestId,
        idempotency_key: String,
    },
}

/// The attempt to go on with; a dead attempt's request row left open is closed. The caller holds
/// the register's lease or the App's reconcile mutex, and has asked [`due`] unless a person ordered
/// the attempt.
pub(crate) async fn claim_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    session: OfflineSessionId,
) -> anyhow::Result<Attempt> {
    let first = first_key(fiscal_number, session);
    let id_of = |key: &str| RequestId::from_bytes(internal_attempts::request_id_of(key));
    Ok(match internal_attempts::last_attempt(tx, &first).await? {
        LastAttempt::Stands { ordinal, .. } => {
            Attempt::Stands(id_of(&internal_attempts::attempt_key(&first, ordinal)))
        }
        LastAttempt::Free {
            ordinal, left_open, ..
        } => {
            if let Some((request_id, status)) = left_open {
                internal_attempts::close_left_open_tx(
                    tx,
                    &request_id,
                    &status,
                    fiscal_number,
                    crate::db::models::enums::DocType::OfflineSessionEnd.as_str(),
                )
                .await?;
            }
            let idempotency_key = internal_attempts::attempt_key(&first, ordinal);
            Attempt::New {
                request_id: id_of(&idempotency_key),
                idempotency_key,
            }
        }
    })
}

/// May the drain make the attempt after a dead END by itself? [`due`]'s answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Due {
    Now,
    /// Now, if the cashier's key signs (`stage_sign::key_signs`, the caller's to ask: it is crypto).
    IfTheKeySigns,
    NotYet,
}

/// May the drain make the attempt after the dead `end` by itself now? Once the attempts are used up:
/// never, with one [`ATTEMPTS_EXHAUSTED_EVENT`] row. After an END nobody signed: as soon as the key
/// signs. After any other: not sooner than [`RETRY_GAP_SECS`] after it died, by SQLite's clock on the
/// dead row's `updated_at` (its last write is the refusal or the ruling: a dead document is not
/// written again, and a restart does not touch it).
pub(crate) async fn due(
    pool: &SqlitePool,
    fiscal_number: &str,
    session: OfflineSessionId,
    end: &SessionEnd,
) -> anyhow::Result<Due> {
    if end.attempt >= internal_attempts::MAX_ATTEMPTS {
        let session_hex = hex_encode_lower(session.as_bytes());
        // Read first: a tick after the row was written opens no write transaction.
        let recorded: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM audit_log WHERE entity_type = 'offline_session' \
             AND entity_id = ? AND event_type = ?)",
        )
        .bind(&session_hex)
        .bind(ATTEMPTS_EXHAUSTED_EVENT)
        .fetch_one(pool)
        .await?;
        if !recorded {
            let purpose = Purpose {
                first_key: first_key(fiscal_number, session),
                entity_type: "offline_session",
                entity_id: session_hex,
                exhausted_event: ATTEMPTS_EXHAUSTED_EVENT,
            };
            let fiscal_number = fiscal_number.to_string();
            with_immediate(pool, move |tx| {
                Box::pin(async move {
                    internal_attempts::record_exhausted_tx(tx, &purpose, &fiscal_number).await
                })
            })
            .await?;
        }
        return Ok(Due::NotYet);
    }
    if end.never_signed() {
        return Ok(Due::IfTheKeySigns);
    }
    let waited: bool = sqlx::query_scalar(
        "SELECT COALESCE(CAST(strftime('%s', 'now') AS INTEGER) \
                         - CAST(strftime('%s', updated_at) AS INTEGER) >= ?, 0) \
         FROM fiscal_documents WHERE document_id = ?",
    )
    .bind(RETRY_GAP_SECS)
    .bind(DbDocumentId(end.document_id))
    .fetch_one(pool)
    .await?;
    Ok(if waited { Due::Now } else { Due::NotYet })
}

/// The dead END of the session being delivered, and no other in its place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RefusedEnd {
    pub(crate) session: OfflineSessionId,
    /// Refused, or never signed: [`SessionEnd::never_signed`].
    pub(crate) end: SessionEnd,
    /// The tax service's code, when its answer carried one.
    pub(crate) code: Option<i64>,
}

/// The register's session being delivered (`DRAINING`) and its END, when one was made. Reads only.
pub(crate) async fn of_the_session_delivered(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Option<(OfflineSessionId, SessionEnd)>> {
    // `ux_offline_active` allows one live session per register.
    let session: Option<DbOfflineSessionId> = sqlx::query_scalar(
        "SELECT offline_session_id FROM offline_sessions \
         WHERE fiscal_number = ? AND state = 'DRAINING'",
    )
    .bind(fiscal_number)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(DbOfflineSessionId(session)) = session else {
        return Ok(None);
    };
    let end = of_session(&mut *conn, fiscal_number, session).await?;
    Ok(end.map(|end| (session, end)))
}

/// "The register's session cannot be closed because its END was refused, or never signed": the
/// register's `DRAINING` session whose END's last attempt is dead. Derived, never stored: it is gone when an attempt
/// stands or the session is closed. Read by the status, the maintenance page and «Передати ще раз».
pub(crate) async fn refused_end(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Option<RefusedEnd>> {
    let Some((session, end)) = of_the_session_delivered(&mut *conn, fiscal_number)
        .await?
        .filter(|(_, end)| end.dead)
    else {
        return Ok(None);
    };
    // ordering-justified: `(document_id, attempt_no)` is the table's primary key.
    let code: Option<Option<i64>> = sqlx::query_scalar(
        "SELECT server_status_code FROM transport_trace \
         WHERE document_id = ? AND is_probe = 0 ORDER BY attempt_no DESC LIMIT 1",
    )
    .bind(DbDocumentId(end.document_id))
    .fetch_optional(&mut *conn)
    .await?;
    Ok(Some(RefusedEnd {
        session,
        end,
        code: code.flatten(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only this file knows the key: every reader asks [`of_session`].
    #[test]
    fn nobody_else_derives_the_ends_key() {
        fn walk(dir: &std::path::Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let code = text.lines().filter(|l| !l.trim_start().starts_with("//"));
                    if code.into_iter().any(|l| l.contains("b10-end-")) {
                        found.push(path.file_name().unwrap().to_string_lossy().into_owned());
                    }
                }
            }
        }
        let mut found = Vec::new();
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        walk(&src, &mut found);
        assert_eq!(found, ["session_end.rs"]);
    }

    /// The first END keeps the key and the request id it has in every existing ledger.
    #[test]
    fn the_first_key_is_the_one_in_existing_ledgers() {
        let session = OfflineSessionId::from_bytes([0xAB; 16]);
        assert_eq!(
            first_key("4000000001", session),
            format!("b10-end-4000000001-{}", "ab".repeat(16))
        );
    }
}
