//! The attempts of the gateway's OWN requests: the automatic Z of a shift ([`super::auto_z`]), the
//! BEGIN of an offline session ([`super::inline`]) and its END
//! ([`crate::services::offline_sync::session_end`]). Nobody sends them again under a new key,
//! as a cash program does, so a request row closed without a live document would stand in the way
//! of its purpose for ever.
//!
//! The rule: a new attempt is made only when the previous one can no longer produce a document —
//! it has none (the row was refused, or left open by a process that died), or its document is
//! never owed to the tax service ([`never_owed`]). Otherwise the previous attempt STANDS: its
//! document is issued, on its way, held, or not decided yet, and no second one may exist.
//!
//! An attempt is the purpose's first key with an ordinal: `<key>`, `<key>#2`, `<key>#3`, … The
//! ordinal is read from the ledger — the lowest one with neither a request row nor a document —
//! never from memory, so a crash in the middle of an attempt meets the same attempt again.
//! An attempt is made while the one before it is dead, and a dead one never comes back (every
//! state [`never_owed`] names is terminal), so at most one attempt of a purpose stands.
//!
//! Single writer: every caller holds the register's write lease, so a row still `NEW` /
//! `PROCESSING` here without a document is nobody's work in progress. It is closed in the
//! transaction that makes the next attempt.

use sqlx::{SqliteConnection, SqlitePool};

use crate::db::models::enums::{DocState, Severity};
use crate::db::repositories::audit_log;
use crate::db::repositories::fiscal_documents;
use crate::db::repositories::ingress_inbox::{self, InboxInsertOutcome, InboxRow, NewInboxEntry};
use crate::db::tx::{with_immediate, WriteTxConn};
use crate::db::types::DbDocState;
use crate::services::write_path::types::hex_encode_lower;

/// How many attempts the gateway makes for one purpose by itself.
pub(crate) const MAX_ATTEMPTS: u32 = 5;

/// An attempt's request row found open with no live document and closed by the next attempt.
pub(crate) const STALE_CLOSED_EVENT: &str = "INTERNAL_REQUEST_LEFT_OPEN_CLOSED";

/// The idempotency key of attempt `ordinal` (from 1) of the purpose whose first key is `first_key`.
pub(crate) fn attempt_key(first_key: &str, ordinal: u32) -> String {
    if ordinal == 1 {
        first_key.to_string()
    } else {
        format!("{first_key}#{ordinal}")
    }
}

/// The request id of the request with this key: `sha256(key)[..16]`.
pub(crate) fn request_id_of(key: &str) -> [u8; 16] {
    let h: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(key.as_bytes()).into();
    let mut r = [0u8; 16];
    r.copy_from_slice(&h[..16]);
    r
}

/// Is a document of this state owed to the tax service by nobody, and never will be? A `REJECTED`
/// one only without a number of the tax service's, one in manual reconciliation only when a person
/// ruled it out ([`fiscal_documents::is_ruled_out`]).
pub(crate) fn never_owed(state: DocState, has_server_number: bool, superseded: bool) -> bool {
    match state {
        DocState::Aborted | DocState::Cancelled => true,
        DocState::Rejected => !has_server_number,
        DocState::RequiresManualReconciliation => {
            fiscal_documents::is_ruled_out(state.as_str(), superseded)
        }
        DocState::Prepared
        | DocState::Signed
        | DocState::Encrypted
        | DocState::Sending
        | DocState::Sent
        | DocState::Kvt1
        | DocState::Kvt2
        | DocState::Ack
        | DocState::OfflineLocalAck
        | DocState::ErrorRetryable => false,
    }
}

/// Where the attempts of a purpose stand.
pub(crate) enum LastAttempt {
    /// Attempt `ordinal` stands: its document, of `state`, is or may still become the real one.
    Stands { ordinal: u32, state: DocState },
    /// Every attempt made is dead; the next is `ordinal`.
    Free {
        ordinal: u32,
        /// The state of the last dead attempt's document, if any attempt had one.
        last_state: Option<DocState>,
        /// The last attempt's request row, if it is still open: `(request id, status)`.
        left_open: Option<([u8; 16], String)>,
    },
}

/// The attempts made for the purpose whose first key is `first_key`. Reads only; whoever makes the
/// next attempt judges in the transaction that writes it.
pub(crate) async fn last_attempt(
    conn: &mut SqliteConnection,
    first_key: &str,
) -> sqlx::Result<LastAttempt> {
    let mut ordinal = 1;
    let mut last_state = None;
    let mut left_open = None;
    loop {
        let request_id = request_id_of(&attempt_key(first_key, ordinal));
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM ingress_inbox WHERE request_id = ?")
                .bind(&request_id[..])
                .fetch_optional(&mut *conn)
                .await?;
        let document: Option<(DbDocState, bool, bool)> = sqlx::query_as(
            "SELECT state, COALESCE(server_fiscal_no, '') != '', chain_superseded_at IS NOT NULL \
             FROM fiscal_documents WHERE request_id = ?",
        )
        .bind(&request_id[..])
        .fetch_optional(&mut *conn)
        .await?;
        if status.is_none() && document.is_none() {
            return Ok(LastAttempt::Free {
                ordinal,
                last_state,
                left_open,
            });
        }
        if let Some((DbDocState(state), has_server_number, superseded)) = document {
            if !never_owed(state, has_server_number, superseded) {
                return Ok(LastAttempt::Stands { ordinal, state });
            }
            last_state = Some(state);
        }
        left_open = status
            .filter(|s| matches!(s.as_str(), "NEW" | "PROCESSING"))
            .map(|s| (request_id, s));
        ordinal += 1;
    }
}

/// What the gateway makes a request of its own for.
pub(crate) struct Purpose {
    /// The first attempt's idempotency key.
    pub first_key: String,
    /// The audit entity the exhausted attempts are recorded on, once.
    pub entity_type: &'static str,
    pub entity_id: String,
    pub exhausted_event: &'static str,
}

/// The attempt to go on with.
pub(crate) enum Claim {
    /// A new attempt, its request row just written (`NEW`).
    New(Box<InboxRow>),
    /// The last attempt stands; its request row, as stored.
    Stands(Box<InboxRow>),
    /// A new attempt was due and `refuse_new` refused it: nothing written.
    Refused(&'static str),
    /// [`MAX_ATTEMPTS`] were made and are dead: the gateway makes no more by itself.
    Exhausted,
    /// Another request has the key.
    Conflict,
}

/// The attempt to go on with for `purpose` — the standing one, or a new one written in the
/// transaction that judged the previous (and closed its row, if a dead process left it open).
/// `entry` is the request; its key and id are the attempt's. `refuse_new`: the code of a refusal
/// a new attempt would meet anyway — then none is made. The caller holds the register's write
/// lease.
pub(crate) async fn claim(
    pool: &SqlitePool,
    purpose: Purpose,
    entry: NewInboxEntry,
    refuse_new: Option<&'static str>,
) -> anyhow::Result<Claim> {
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let mut entry = entry;
            let ordinal = match last_attempt(tx, &purpose.first_key).await? {
                LastAttempt::Stands { ordinal, .. } => ordinal,
                LastAttempt::Free {
                    ordinal, left_open, ..
                } => {
                    if let Some(code) = refuse_new {
                        return Ok(Claim::Refused(code));
                    }
                    if let Some((request_id, status)) = left_open {
                        let (fiscal_number, operation) =
                            (&entry.fiscal_number, &entry.operation_type);
                        close_left_open_tx(tx, &request_id, &status, fiscal_number, operation)
                            .await?;
                    }
                    if ordinal > MAX_ATTEMPTS {
                        record_exhausted_tx(tx, &purpose, &entry.fiscal_number).await?;
                        return Ok(Claim::Exhausted);
                    }
                    ordinal
                }
            };
            entry.idempotency_key = attempt_key(&purpose.first_key, ordinal);
            entry.request_id = request_id_of(&entry.idempotency_key);
            Ok(match ingress_inbox::insert_tx(tx, &entry).await? {
                InboxInsertOutcome::Created(row) => Claim::New(Box::new(row)),
                InboxInsertOutcome::Replay(row) => Claim::Stands(Box::new(row)),
                InboxInsertOutcome::Conflict { .. } => Claim::Conflict,
            })
        })
    })
    .await
}

/// Close the request row a dead process left open, with its audit row — so that the inbox reaper
/// does not meet it later and call for a person.
pub(crate) async fn close_left_open_tx(
    tx: &mut WriteTxConn<'_>,
    request_id: &[u8; 16],
    status: &str,
    fiscal_number: &str,
    operation_type: &str,
) -> anyhow::Result<()> {
    let closed = if status == "NEW" {
        ingress_inbox::mark_rejected_if_new_tx(tx, request_id).await?
    } else {
        ingress_inbox::mark_rejected_if_processing_tx(tx, request_id).await?
    };
    anyhow::ensure!(closed, "the open request row changed in the transaction");
    let id_hex = hex_encode_lower(request_id);
    let payload = serde_json::json!({
        "request_id": id_hex,
        "fiscal_number": fiscal_number,
        "operation_type": operation_type,
        "prior_status": status,
    })
    .to_string();
    audit_log::append_tx(
        tx,
        "ingress_inbox",
        &id_hex,
        STALE_CLOSED_EVENT,
        Severity::Info,
        None,
        Some(&payload),
    )
    .await?;
    Ok(())
}

/// One CRITICAL row per purpose: the gateway gave up and a person is needed.
pub(crate) async fn record_exhausted_tx(
    tx: &mut WriteTxConn<'_>,
    purpose: &Purpose,
    fiscal_number: &str,
) -> anyhow::Result<()> {
    let recorded: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM audit_log \
         WHERE entity_type = ? AND entity_id = ? AND event_type = ? LIMIT 1",
    )
    .bind(purpose.entity_type)
    .bind(&purpose.entity_id)
    .bind(purpose.exhausted_event)
    .fetch_optional(&mut **tx)
    .await?;
    if recorded.is_some() {
        return Ok(());
    }
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "attempts": MAX_ATTEMPTS,
    })
    .to_string();
    audit_log::append_tx(
        tx,
        purpose.entity_type,
        &purpose.entity_id,
        purpose.exhausted_event,
        Severity::Critical,
        None,
        Some(&payload),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first attempt keeps the purpose's own key (existing ledgers), the later ones carry
    /// their ordinal; every attempt has its own request id.
    #[test]
    fn an_attempts_key_carries_its_ordinal_from_the_second_on() {
        let keys: Vec<String> = (1..=3).map(|n| attempt_key("autoz-4000-ab", n)).collect();
        assert_eq!(
            keys,
            ["autoz-4000-ab", "autoz-4000-ab#2", "autoz-4000-ab#3"]
        );
        assert_ne!(request_id_of(&keys[0]), request_id_of(&keys[1]));
        assert_ne!(request_id_of(&keys[1]), request_id_of(&keys[2]));
    }

    /// The table, every document state of it.
    #[test]
    fn a_document_is_never_owed_only_when_it_can_no_longer_be_the_real_one() {
        use DocState::*;
        for number in [false, true] {
            for superseded in [false, true] {
                for state in [Aborted, Cancelled] {
                    assert!(never_owed(state, number, superseded), "{state:?}");
                }
                for state in [
                    Prepared,
                    Signed,
                    Encrypted,
                    Sending,
                    Sent,
                    Kvt1,
                    Kvt2,
                    Ack,
                    OfflineLocalAck,
                    ErrorRetryable,
                ] {
                    assert!(!never_owed(state, number, superseded), "{state:?}");
                }
                assert_eq!(never_owed(Rejected, number, superseded), !number);
                assert_eq!(
                    never_owed(RequiresManualReconciliation, number, superseded),
                    superseded
                );
            }
        }
    }
}
