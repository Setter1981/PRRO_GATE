//! Does the tax service still hold this register? (bd `PRRO_GATE-6ax5`.)
//!
//! ONE question (`infoRro`), ONE reading of its answer ([`read`]), ONE verdict over the readings
//! recorded in the ledger ([`conclude`]). Three callers: the loop (`runtime::registration_loop` —
//! on its schedule, or out of turn after any call was answered `-13`), and a person's action
//! (`operator_actions::OperatorAction::CheckRegistration`).
//!
//! | reading | what follows |
//! |---|---|
//! | registered | a standing suspicion ends; the block it caused is lifted |
//! | not registered (`-13`), the first | a SUSPICION: a register that may sell is `BLOCKED` |
//! | not registered again, [`DEREGISTRATION_CONFIRM_GAP_SECS`] or more after the first, none "registered" between | the register is deregistered (`deregistered::deregister_tx`) |
//! | says nothing (no answer, any other code, an answer that cannot be read) | nothing |
//!
//! Every reading is a row of the ledger, so the verdict survives a restart; the time between two
//! readings is counted by SQLite's clock on those rows. A suspicion is derived from them
//! ([`suspicion_stands`]) and never stored.
//!
//! The question is asked outside any transaction and before the register's lease; the verdict is one
//! transaction under both gates of a deregistration (`App::deregistration_gates`).

use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};
use sqlx::{SqliteConnection, SqlitePool};
use tokio::sync::OwnedMutexGuard;

use crate::db::models::enums::{NodeMode, Severity};
use crate::db::repositories::{audit_log, delivery_reservation, node_state};
use crate::db::tx::{with_immediate, WriteTxConn};
use crate::services::deregistered::{self, Deregistration, REGISTRATION_NOT_CONFIRMED};
use crate::services::offline_sync::drain_interrupt;
use crate::services::reconciliation::tip_block::{self, BlockCause};
use crate::services::reconciliation::{boot_phase, RuntimeView};
use crate::transports::dps::dto::RroInfo;
use crate::transports::dps::error::DpsError;
use crate::App;

/// The tax service must say "not registered" twice at least this far apart before the register is
/// finished for good. Nobody can shorten it.
pub const DEREGISTRATION_CONFIRM_GAP_SECS: i64 = 3600;

/// The tax service's code for "this register is not registered". `-14` (the register is not this
/// signer's) shares its [`DpsError`] kind and is NOT it: the code is read, never the kind.
const NOT_REGISTERED_CODE: i32 = -13;

/// A reading: the tax service holds the register.
pub const READ_REGISTERED_EVENT: &str = "REGISTRATION_CHECK_REGISTERED";
/// A reading: the tax service does not hold the register.
pub const READ_NOT_REGISTERED_EVENT: &str = "REGISTRATION_CHECK_NOT_REGISTERED";
/// A reading that concludes nothing.
pub const READ_SAYS_NOTHING_EVENT: &str = "REGISTRATION_CHECK_SAYS_NOTHING";
/// The first "not registered" of a register that was not selling anyway: the mode stays.
pub const SUSPECTED_OVER_STOP_EVENT: &str = "REGISTRATION_NOT_CONFIRMED_OVER_STOP";
/// The register is registered after all: the suspicion's block is lifted.
pub const LIFTED_EVENT: &str = "REGISTRATION_CONFIRMED_BLOCK_LIFTED";

/// Did the tax service answer that the register is not registered?
pub fn is_not_registered(e: &DpsError) -> bool {
    matches!(
        e,
        DpsError::Authorization {
            code: NOT_REGISTERED_CODE,
            ..
        } | DpsError::Server {
            code: NOT_REGISTERED_CODE,
            ..
        }
    )
}

/// What the tax service's answer says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reading {
    Registered,
    /// `-13`, with its words.
    NotRegistered(String),
    /// Nothing about the registration, with the reason.
    SaysNothing(String),
}

/// THE reading of the answer to `infoRro`.
pub fn read(answer: Result<RroInfo, DpsError>) -> Reading {
    match answer {
        Ok(_) => Reading::Registered,
        Err(e) if is_not_registered(&e) => Reading::NotRegistered(words(&e)),
        Err(e) => Reading::SaysNothing(words(&e)),
    }
}

fn words(e: &DpsError) -> String {
    e.to_string().chars().take(300).collect()
}

/// Who asked; goes into the reading's row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskedBy {
    Schedule,
    /// Some call was answered `-13` (`App::registration_wishes`).
    OutOfTurn,
    Operator,
}

impl AskedBy {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Schedule => "schedule",
            Self::OutOfTurn => "out_of_turn",
            Self::Operator => "operator",
        }
    }
}

/// What one check came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Registered. `lifted_to` — the mode the register is in after its suspicion's block was
    /// lifted; `None` — there was none.
    Registered { lifted_to: Option<NodeMode> },
    /// Not registered, not confirmed yet. `mode` — the register's mode now; `confirm_in_secs` —
    /// how long until another "not registered" may finish the register.
    Suspected {
        mode: NodeMode,
        confirm_in_secs: i64,
    },
    /// Not registered, confirmed: the register is finished.
    Deregistered { undelivered: usize },
    /// The answer says nothing: nothing was concluded.
    SaysNothing { why: String },
    /// It was deregistered before: not asked about, nothing written.
    AlreadyDeregistered,
    /// The register has no state row: nothing written.
    NoNodeState,
}

/// The register's newest reading that says something: the event type; binds — the fiscal number,
/// [`READ_REGISTERED_EVENT`], [`READ_NOT_REGISTERED_EVENT`]. Asked for every document: a search of
/// `ix_audit_entity`, the register's own rows newest first, up to that reading.
// ordering-justified: `audit_id` is AUTOINCREMENT — unique and only growing, so the first row is the
// last reading written.
pub const LAST_WORD_SQL: &str = "SELECT event_type FROM audit_log \
     WHERE entity_type = 'node_state' AND entity_id = ? AND event_type IN (?, ?) \
     ORDER BY audit_id DESC LIMIT 1";

/// Does a suspicion stand: the tax service's last word on the register's registration is "not
/// registered", and the register is not finished yet. THE definition — the verdict's, the loop's
/// pace, the operator actions' refusal, the status and the page; and while it stands no document of
/// the register is minted, whatever its mode (`stage_acquire`, Step 3a′; the drain, whose END passes
/// that guard by, does not run: `App::drain_under_reconcile_mutex`).
pub async fn suspicion_stands(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<bool> {
    let mut conn = pool.acquire().await?;
    suspicion_stands_on(&mut conn, fiscal_number).await
}

/// [`suspicion_stands`] on a connection (a transaction included).
pub async fn suspicion_stands_on(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<bool> {
    let last_word: Option<String> = sqlx::query_scalar(LAST_WORD_SQL)
        .bind(fiscal_number)
        .bind(READ_REGISTERED_EVENT)
        .bind(READ_NOT_REGISTERED_EVENT)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(last_word.as_deref() == Some(READ_NOT_REGISTERED_EVENT)
        && !deregistered::is_deregistered_on(conn, fiscal_number).await?)
}

/// Ask the tax service about `fiscal_number` and act on the answer. The caller holds neither gate:
/// the question is asked first, then both are taken. `view` — the register's own channel and key.
///
/// The future may be dropped at any await (a shutdown): the ledger then holds either all of the
/// verdict or none of it.
pub async fn check(
    app: &App,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
    asked_by: AskedBy,
    actor: Option<&str>,
) -> anyhow::Result<Verdict> {
    if deregistered::is_deregistered(app.db(), fiscal_number).await? {
        return Ok(Verdict::AlreadyDeregistered);
    }
    let reading = read(view.dps.info_rro(view.fn_sign).await);
    conclude(app, view, fiscal_number, reading, asked_by, actor).await
}

/// Record `reading` and act on it ([the table](self)).
async fn conclude(
    app: &App,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
    reading: Reading,
    asked_by: AskedBy,
    actor: Option<&str>,
) -> anyhow::Result<Verdict> {
    let answered = Instant::now();
    let (reconcile, gate) = app.deregistration_gates(fiscal_number).await;
    // Shared with the transaction so that the lease outlives its commit.
    let gate = Arc::new(gate);
    let verdict = {
        let gate = gate.clone();
        let fn_owned = fiscal_number.to_string();
        let actor = actor.map(str::to_string);
        with_immediate(app.db(), move |tx| {
            Box::pin(async move {
                conclude_tx(
                    tx,
                    &gate,
                    &fn_owned,
                    &reading,
                    asked_by,
                    actor.as_deref(),
                    answered,
                )
                .await
            })
        })
        .await?
    };
    match &verdict {
        // An answer that says nothing leaves the wish: it is asked again.
        Verdict::SaysNothing { .. } => {}
        _ => {
            app.registration_wishes().take(fiscal_number);
        }
    }
    if !matches!(verdict, Verdict::Registered { lifted_to: Some(_) }) {
        return Ok(verdict);
    }
    // A start passes the tip guard by for a blocked register, so the guard is due now — before the
    // register sells, under the same gates.
    if let Err(e) = boot_phase::run_boot_tip_guard(
        &reconcile,
        app.db(),
        fiscal_number,
        view,
        app.config().backup.tip_guard_enabled,
    )
    .await
    {
        tracing::error!(
            target: "prro::registration_check",
            fiscal_number,
            error = %e,
            "the tip guard failed after a lifted registration block"
        );
    }
    Ok(Verdict::Registered {
        lifted_to: node_state::get(app.db(), fiscal_number)
            .await?
            .map(|n| n.mode),
    })
}

async fn conclude_tx(
    tx: &mut WriteTxConn<'_>,
    gate: &OwnedMutexGuard<()>,
    fiscal_number: &str,
    reading: &Reading,
    asked_by: AskedBy,
    actor: Option<&str>,
    answered: Instant,
) -> anyhow::Result<Verdict> {
    let Some(node) = node_state::get_tx(tx, fiscal_number).await? else {
        return Ok(Verdict::NoNodeState);
    };
    if node.mode == NodeMode::Deregistered {
        return Ok(Verdict::AlreadyDeregistered);
    }
    let (event, severity, answer) = match reading {
        Reading::Registered => (READ_REGISTERED_EVENT, Severity::Info, None),
        Reading::NotRegistered(words) => {
            (READ_NOT_REGISTERED_EVENT, Severity::Warning, Some(words))
        }
        Reading::SaysNothing(why) => (READ_SAYS_NOTHING_EVENT, Severity::Info, Some(why)),
    };
    let row = json!({
        "fiscal_number": fiscal_number,
        "asked_by": asked_by.as_str(),
        "answer": answer,
    });
    let reading_id = audit_log::append_tx(
        tx,
        "node_state",
        fiscal_number,
        event,
        severity,
        actor,
        Some(&row.to_string()),
    )
    .await?;
    match reading {
        Reading::SaysNothing(why) => Ok(Verdict::SaysNothing { why: why.clone() }),
        Reading::Registered => Ok(Verdict::Registered {
            lifted_to: lift_tx(tx, fiscal_number, node.mode, actor).await?,
        }),
        Reading::NotRegistered(_) => {
            // The row says when the reading was written; it was given `waited` earlier.
            let waited = i64::try_from(answered.elapsed().as_secs()).unwrap_or(i64::MAX);
            let readings = standing_readings(tx, fiscal_number, reading_id).await?;
            let since_first = readings
                .first()
                .map_or(0, |r| r.before_last_secs)
                .saturating_sub(waited);
            if since_first >= DEREGISTRATION_CONFIRM_GAP_SECS {
                let grounds: Vec<Value> = readings.iter().map(StandingReading::as_json).collect();
                let actor = actor.or(Some("registration_check"));
                return Ok(
                    match deregistered::deregister_tx(tx, gate, fiscal_number, &grounds, actor)
                        .await?
                    {
                        Deregistration::Moved { undelivered, .. } => Verdict::Deregistered {
                            undelivered: undelivered.len(),
                        },
                        Deregistration::AlreadyDeregistered => Verdict::AlreadyDeregistered,
                        Deregistration::NoNodeState => Verdict::NoNodeState,
                    },
                );
            }
            let mode = suspect_tx(tx, fiscal_number, node.mode, readings.len() == 1, actor).await?;
            Ok(Verdict::Suspected {
                mode,
                confirm_in_secs: DEREGISTRATION_CONFIRM_GAP_SECS - since_first,
            })
        }
    }
}

struct StandingReading {
    audit_id: i64,
    at: String,
    before_last_secs: i64,
}

impl StandingReading {
    fn as_json(&self) -> Value {
        json!({
            "audit_id": self.audit_id,
            "at_utc": self.at,
            "code": NOT_REGISTERED_CODE,
        })
    }
}

/// The "not registered" readings since the last "registered" one, oldest first, the one just
/// written (`last`) included.
async fn standing_readings(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    last: i64,
) -> sqlx::Result<Vec<StandingReading>> {
    // ordering-justified: `audit_id` is AUTOINCREMENT — unique and only growing.
    let rows: Vec<(i64, String, i64)> = sqlx::query_as(
        "SELECT r.audit_id, r.created_at, \
                CAST(strftime('%s', l.created_at) AS INTEGER) \
                - CAST(strftime('%s', r.created_at) AS INTEGER) \
         FROM audit_log r JOIN audit_log l ON l.audit_id = ?1 \
         WHERE r.entity_type = 'node_state' AND r.entity_id = ?2 AND r.event_type = ?3 \
           AND r.audit_id > COALESCE((SELECT MAX(g.audit_id) FROM audit_log g \
                WHERE g.entity_type = 'node_state' AND g.entity_id = ?2 \
                  AND g.event_type = ?4), 0) \
         ORDER BY r.audit_id",
    )
    .bind(last)
    .bind(fiscal_number)
    .bind(READ_NOT_REGISTERED_EVENT)
    .bind(READ_REGISTERED_EVENT)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(audit_id, at, before_last_secs)| StandingReading {
            audit_id,
            at,
            before_last_secs,
        })
        .collect())
}

/// A suspicion: a register that may sell is blocked — a later reading blocks it again if something
/// has let it go meanwhile; any other mode stays, with one row for the first reading. The mode
/// after.
async fn suspect_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    mode: NodeMode,
    first: bool,
    actor: Option<&str>,
) -> anyhow::Result<NodeMode> {
    let (event, mode_after) = match mode {
        NodeMode::Online | NodeMode::GoingOffline | NodeMode::Offline | NodeMode::GoingOnline => {
            anyhow::ensure!(
                node_state::set_mode_blocked_tx(tx, fiscal_number).await?,
                "node_state row of {fiscal_number} vanished while it was being blocked"
            );
            (REGISTRATION_NOT_CONFIRMED, NodeMode::Blocked)
        }
        NodeMode::Blocked | NodeMode::StopMode | NodeMode::CryptoDegraded if first => {
            (SUSPECTED_OVER_STOP_EVENT, mode)
        }
        NodeMode::Blocked
        | NodeMode::StopMode
        | NodeMode::CryptoDegraded
        | NodeMode::Deregistered => return Ok(mode),
    };
    let payload = json!({
        "fiscal_number": fiscal_number,
        "mode_before": mode.as_str(),
        "mode_after": mode_after.as_str(),
        "confirm_gap_secs": DEREGISTRATION_CONFIRM_GAP_SECS,
    });
    audit_log::append_tx(
        tx,
        "node_state",
        fiscal_number,
        event,
        Severity::Error,
        actor,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(mode_after)
}

/// The register is registered: lift the block IF the newest block of the register is this module's.
/// The mode after; `None` — nothing to lift.
///
/// An unresolved delivery reservation (the register sold offline over a held document, or was
/// blocked with one) goes to the stop it belongs to, by the interrupted drain's own rule; otherwise
/// the tip block's rule.
async fn lift_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    mode: NodeMode,
    actor: Option<&str>,
) -> anyhow::Result<Option<NodeMode>> {
    if mode != NodeMode::Blocked
        || tip_block::block_cause(tx, fiscal_number).await?
            != BlockCause::Other(REGISTRATION_NOT_CONFIRMED.to_string())
    {
        return Ok(None);
    }
    if delivery_reservation::fn_fence_active_tx(tx, fiscal_number).await? {
        sqlx::query(
            "UPDATE node_state SET mode = 'OFFLINE' WHERE fiscal_number = ? AND mode = 'BLOCKED'",
        )
        .bind(fiscal_number)
        .execute(&mut **tx)
        .await?;
        if !drain_interrupt::restore_stop_tx(tx, fiscal_number, "registration_check").await? {
            // Not a hold of an interrupted drain: stopped all the same — nothing is sold over a
            // delivery nobody has resolved.
            node_state::set_mode_stop_mode_tx(tx, fiscal_number).await?;
        }
    } else {
        tip_block::lift_block_tx(tx, fiscal_number).await?;
    }
    let mode_after = node_state::get_tx(tx, fiscal_number)
        .await?
        .map(|n| n.mode)
        .ok_or_else(|| anyhow::anyhow!("node_state row of {fiscal_number} vanished"))?;
    let payload = json!({
        "fiscal_number": fiscal_number,
        "mode_before": mode.as_str(),
        "mode_after": mode_after.as_str(),
    });
    audit_log::append_tx(
        tx,
        "node_state",
        fiscal_number,
        LIFTED_EVENT,
        Severity::Info,
        actor,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(Some(mode_after))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transports::dps::error::AuthorizationKind;

    fn refused(code: i32) -> DpsError {
        DpsError::Authorization {
            code,
            kind: AuthorizationKind::FiscalNumberNotRegistered,
            message: "ERROR".into(),
        }
    }

    /// `-14` has the kind of `-13` and is not it.
    #[test]
    fn only_the_code_minus_13_is_not_registered() {
        assert!(matches!(read(Err(refused(-13))), Reading::NotRegistered(_)));
        assert!(matches!(
            read(Err(DpsError::Server {
                code: -13,
                message: "ERROR".into()
            })),
            Reading::NotRegistered(_)
        ));
        for code in [-14, -12, -3, -4, 0, 13] {
            assert!(
                matches!(read(Err(refused(code))), Reading::SaysNothing(_)),
                "{code}"
            );
            let server = DpsError::Server {
                code,
                message: "ERROR".into(),
            };
            assert!(
                matches!(read(Err(server)), Reading::SaysNothing(_)),
                "{code}"
            );
        }
    }
}
