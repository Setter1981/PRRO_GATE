//! Does the tax service still hold this register? (bd `PRRO_GATE-6ax5`.)
//!
//! ONE question (`infoRro`), ONE reading of its answer ([`read`]), ONE verdict over the readings
//! recorded in the ledger ([`conclude`]). Three callers: the loop (`runtime::registration_loop` —
//! on its schedule, or out of turn after any call was answered `-13`), a person's check
//! (`operator_actions::OperatorAction::CheckRegistration`) and a person's deregistration
//! ([`deregister`]).
//!
//! | reading | what follows |
//! |---|---|
//! | registered | a standing suspicion ends, and with it the hold of an offline ordered under it |
//! | not registered (`-13`), however many times and however far apart | a SUSPICION: "registration not confirmed" |
//! | says nothing (no answer, any other code, an answer that cannot be read) | nothing |
//!
//! The tax service's word alone never finishes a register: on 2026-12-28 its production server
//! answered `-13` to EVERY register for hours. A suspicion moves no node mode. While it stands
//! nothing is sent (the first send, a resend, a code request and the drain each ask
//! [`suspicion_stands`]), an online document is not minted ([`forbids_minting_on`]) and the register
//! does not return online (`going_online::go_online_tx`); it may work OFFLINE. Only a person
//! deregisters it ([`deregister`]).
//!
//! Every reading is a row of the ledger, so the verdict survives a restart; the time between two
//! readings is counted by SQLite's clock on those rows. A suspicion is derived from them
//! ([`suspicion_stands`]) and never stored.
//!
//! A register that version 0.2.5 left `BLOCKED` for a suspicion is let out at the start
//! ([`lift_block_of_older_version`]), or here when the tax service holds it after all.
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
use crate::services::offline_sync::{drain_interrupt, offline_hold};
use crate::services::reconciliation::tip_block::{self, BlockCause};
use crate::services::reconciliation::{boot_phase, RuntimeView};
use crate::services::write_path::stage_acquire;
use crate::services::write_path::types::Channel;
use crate::transports::dps::dto::RroInfo;
use crate::transports::dps::error::DpsError;
use crate::App;

/// The tax service must say "not registered" twice at least this far apart before a PERSON may
/// finish the register for good ([`deregister`]). Nobody can shorten it.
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
/// The register is registered after all: the block an older version put on it is lifted.
pub const LIFTED_EVENT: &str = "REGISTRATION_CONFIRMED_BLOCK_LIFTED";
/// The start let a register out of the block an older version put on it for a suspicion; the
/// suspicion itself stands.
pub const OLDER_VERSION_BLOCK_LIFTED_EVENT: &str = "REGISTRATION_BLOCK_OF_OLDER_VERSION_LIFTED";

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

/// The same of an answer's code alone ([`is_not_registered`]).
pub fn is_not_registered_code(code: Option<i32>) -> bool {
    code == Some(NOT_REGISTERED_CODE)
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
    /// A person confirms that the register is finished ([`deregister`]): the only asker whose
    /// "not registered" may deregister it.
    Deregistration,
}

impl AskedBy {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Schedule => "schedule",
            Self::OutOfTurn => "out_of_turn",
            Self::Operator => "operator",
            Self::Deregistration => "deregistration",
        }
    }
}

/// What one check came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Registered. `lifted_to` — the mode the register is in, when this answer moved it: a block for
    /// its suspicion was lifted, or the tip guard that runs at the end of a suspicion blocked it;
    /// `None` — the mode is as it was.
    Registered { lifted_to: Option<NodeMode> },
    /// Not registered. `mode` — the register's mode, unchanged; `confirm_in_secs` — how long until
    /// a person may confirm that the register is finished ([`deregister`]); 0 — now.
    Suspected {
        mode: NodeMode,
        confirm_in_secs: i64,
    },
    /// Not registered, confirmed by a person ([`AskedBy::Deregistration`]): the register is
    /// finished.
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
/// pace, the operator actions' refusal, the return online, the status and the page; and while it
/// stands nothing is sent (the drain does not run: `App::drain_under_reconcile_mutex`). What may be
/// minted meanwhile — [`forbids_minting_on`].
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

/// Does a suspicion forbid the register, in `mode`, to mint a document? A document of the OFFLINE
/// channel is minted as without the suspicion, by the ordinary limits and the codes the register
/// has; one of the online channel would have to be sent, and nothing is sent while the suspicion
/// stands. A register that issues nothing in `mode` is refused by the mode itself; it is "yes" here
/// too, so that nobody prepares a document for it. THE definition — the write path's guard
/// (`stage_acquire`, Step 3a′), what runs ahead of it (`inline::run_staged`,
/// `inline::run_z_dispatch`) and the automatic Z.
pub async fn forbids_minting_on(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    mode: NodeMode,
) -> sqlx::Result<bool> {
    Ok(stage_acquire::works_as(mode) != Some(Channel::Offline)
        && suspicion_stands_on(conn, fiscal_number).await?)
}

/// [`forbids_minting_on`] in `mode`, on the pool.
pub async fn forbids_minting(
    pool: &SqlitePool,
    fiscal_number: &str,
    mode: NodeMode,
) -> sqlx::Result<bool> {
    let mut conn = pool.acquire().await?;
    forbids_minting_on(&mut conn, fiscal_number, mode).await
}

/// How long until a person may confirm that the register is finished ([`deregister`]), by SQLite's
/// clock: `Some(0)` — now; `None` — no suspicion stands.
pub async fn person_may_confirm_in_secs(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<i64>> {
    let mut conn = pool.acquire().await?;
    if !suspicion_stands_on(&mut conn, fiscal_number).await? {
        return Ok(None);
    }
    let readings = standing_readings(&mut conn, fiscal_number).await?;
    Ok(readings.first().map(|r| confirm_in_secs(r.age_secs)))
}

fn confirm_in_secs(since_first: i64) -> i64 {
    (DEREGISTRATION_CONFIRM_GAP_SECS - since_first).max(0)
}

/// Why a person's deregistration was refused ([`deregister`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotDeregistered {
    /// The tax service's last word is not "not registered": there is nothing to confirm.
    NoSuspicion,
    /// The first "not registered" is younger than [`DEREGISTRATION_CONFIRM_GAP_SECS`].
    TooEarly {
        wait_secs: i64,
    },
    /// Asked now, the tax service says the register IS registered: the suspicion is over.
    IsRegistered,
    /// The tax service did not answer the question asked now, or its answer says nothing.
    CheckUnavailable {
        why: String,
    },
    AlreadyDeregistered,
    NoNodeState,
}

impl NotDeregistered {
    /// The refusal's stable name.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoSuspicion => "DEREGISTRATION_NOT_SUSPECTED",
            Self::TooEarly { .. } => "DEREGISTRATION_TOO_EARLY",
            Self::IsRegistered => "REGISTER_IS_REGISTERED",
            Self::CheckUnavailable { .. } => "DEREGISTRATION_CHECK_UNAVAILABLE",
            Self::AlreadyDeregistered => deregistered::REGISTER_DEREGISTERED,
            Self::NoNodeState => "NO_NODE_STATE",
        }
    }

    /// The command line's exit code: 75 — nobody could say, ask again; 65 — the answer is no.
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::CheckUnavailable { .. } => 75,
            Self::NoSuspicion
            | Self::TooEarly { .. }
            | Self::IsRegistered
            | Self::AlreadyDeregistered
            | Self::NoNodeState => 65,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::NoSuspicion => {
                "the tax service's last word is not \"not registered\" — there is \
                 nothing to confirm (`prro admin check-registration` asks now)"
                    .to_string()
            }
            Self::TooEarly { wait_secs } => format!(
                "the first \"not registered\" is not {DEREGISTRATION_CONFIRM_GAP_SECS} s old yet — \
                 the tax service's faults pass by themselves; wait {wait_secs} s more"
            ),
            Self::IsRegistered => {
                "asked now, the tax service says the register IS registered; the \
                 suspicion is over"
                    .to_string()
            }
            Self::CheckUnavailable { why } => {
                format!("the tax service could not be asked now ({why}) — repeat the command later")
            }
            Self::AlreadyDeregistered => deregistered::REFUSAL.to_string(),
            Self::NoNodeState => "the register has no state here".to_string(),
        }
    }
}

/// A PERSON confirms that the tax service no longer holds the register: it is finished for good
/// (`deregistered::deregister_tx`; `actor` — that person, for its Critical row). The only way there.
///
/// All of it must hold: a suspicion stands; its first reading is at least
/// [`DEREGISTRATION_CONFIRM_GAP_SECS`] old; and the tax service, asked NOW ([`check`]), says "not
/// registered" once more. The first two are looked at before the question, so that a person who
/// comes too early asks nothing, and again with its answer, in the verdict's transaction. The
/// number of documents left undelivered.
pub async fn deregister(
    app: &App,
    view: &RuntimeView<'_>,
    fiscal_number: &str,
    actor: &str,
) -> anyhow::Result<Result<usize, NotDeregistered>> {
    let too_early = match person_may_confirm_in_secs(app.db(), fiscal_number).await? {
        Some(0) => None,
        Some(wait_secs) => Some(NotDeregistered::TooEarly { wait_secs }),
        None if deregistered::is_deregistered(app.db(), fiscal_number).await? => {
            Some(NotDeregistered::AlreadyDeregistered)
        }
        None => Some(NotDeregistered::NoSuspicion),
    };
    if let Some(refused) = too_early {
        return Ok(Err(refused));
    }
    let asked = check(
        app,
        view,
        fiscal_number,
        AskedBy::Deregistration,
        Some(actor),
    )
    .await?;
    Ok(match asked {
        Verdict::Deregistered { undelivered } => Ok(undelivered),
        Verdict::Registered { .. } => Err(NotDeregistered::IsRegistered),
        // "Registered" and a new "not registered" came between the look and the answer.
        Verdict::Suspected {
            confirm_in_secs, ..
        } => Err(NotDeregistered::TooEarly {
            wait_secs: confirm_in_secs,
        }),
        Verdict::SaysNothing { why } => Err(NotDeregistered::CheckUnavailable { why }),
        Verdict::AlreadyDeregistered => Err(NotDeregistered::AlreadyDeregistered),
        Verdict::NoNodeState => Err(NotDeregistered::NoNodeState),
    })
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
    let (verdict, suspicion_ended) = {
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
    if !suspicion_ended {
        return Ok(verdict);
    }
    // Over a resting hold the guard does not judge (a start restores the stop first and passes it by
    // too): the tax service's latest check may be the held document itself. The held resolver asks
    // the same `lastChk` before anything else of the register is sent.
    if drain_interrupt::hold_rests_offline_now(app.db(), fiscal_number).await? {
        return Ok(verdict);
    }
    // A start under the suspicion got no answer about the tip (`-13`), or passed the guard by for a
    // blocked register, so the guard is due now — before the register sends, under the same gates.
    let mode_now = || async {
        let node = node_state::get(app.db(), fiscal_number).await?;
        Ok::<_, anyhow::Error>(node.map(|n| n.mode))
    };
    let before_the_guard = mode_now().await?;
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
            "the tip guard failed after a suspicion about the registration ended"
        );
    }
    let after_the_guard = mode_now().await?;
    // The mode as it is, whoever moved it: a block lifted here, or the guard's own.
    if after_the_guard == before_the_guard
        && matches!(verdict, Verdict::Registered { lifted_to: None })
    {
        return Ok(verdict);
    }
    Ok(Verdict::Registered {
        lifted_to: after_the_guard,
    })
}

/// The verdict, and whether a suspicion that stood before this reading is over.
async fn conclude_tx(
    tx: &mut WriteTxConn<'_>,
    gate: &OwnedMutexGuard<()>,
    fiscal_number: &str,
    reading: &Reading,
    asked_by: AskedBy,
    actor: Option<&str>,
    answered: Instant,
) -> anyhow::Result<(Verdict, bool)> {
    let Some(node) = node_state::get_tx(tx, fiscal_number).await? else {
        return Ok((Verdict::NoNodeState, false));
    };
    if node.mode == NodeMode::Deregistered {
        return Ok((Verdict::AlreadyDeregistered, false));
    }
    // The suspicion that stood before this reading, by its first "not registered".
    let stood = standing_readings(tx, fiscal_number)
        .await?
        .into_iter()
        .next();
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
    audit_log::append_tx(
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
        Reading::SaysNothing(why) => Ok((Verdict::SaysNothing { why: why.clone() }, false)),
        Reading::Registered => {
            if let Some(first) = &stood {
                // An offline ordered because of the suspicion has lost its reason; the ordinary
                // probe returns the register. One ordered before it stands.
                offline_hold::drop_ordered_since_tx(tx, fiscal_number, first.audit_id, actor)
                    .await?;
            }
            let lifted_to = lift_tx(tx, fiscal_number, node.mode, LIFTED_EVENT, actor).await?;
            Ok((Verdict::Registered { lifted_to }, stood.is_some()))
        }
        Reading::NotRegistered(_) => {
            // The row says when the reading was written; it was given `waited` earlier.
            let waited = i64::try_from(answered.elapsed().as_secs()).unwrap_or(i64::MAX);
            let since_first = stood
                .as_ref()
                .map_or(0, |first| first.age_secs)
                .saturating_sub(waited);
            // Only a person's own action finishes the register; any other asker's reading is one
            // more reading, whenever it comes.
            if asked_by == AskedBy::Deregistration && since_first >= DEREGISTRATION_CONFIRM_GAP_SECS
            {
                let grounds: Vec<Value> = standing_readings(tx, fiscal_number)
                    .await?
                    .iter()
                    .map(StandingReading::as_json)
                    .collect();
                let done =
                    deregistered::deregister_tx(tx, gate, fiscal_number, &grounds, actor).await?;
                let verdict = match done {
                    Deregistration::Moved { undelivered, .. } => Verdict::Deregistered {
                        undelivered: undelivered.len(),
                    },
                    Deregistration::AlreadyDeregistered => Verdict::AlreadyDeregistered,
                    Deregistration::NoNodeState => Verdict::NoNodeState,
                };
                return Ok((verdict, false));
            }
            if stood.is_none() {
                suspect_tx(tx, fiscal_number, node.mode, actor).await?;
            }
            let verdict = Verdict::Suspected {
                mode: node.mode,
                confirm_in_secs: confirm_in_secs(since_first),
            };
            Ok((verdict, false))
        }
    }
}

struct StandingReading {
    audit_id: i64,
    at: String,
    /// How long ago it was written, by SQLite's clock.
    age_secs: i64,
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

/// The standing suspicion's readings: every "not registered" since the last "registered", oldest
/// first. Empty — no suspicion stands.
async fn standing_readings(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Vec<StandingReading>> {
    // ordering-justified: `audit_id` is AUTOINCREMENT — unique and only growing.
    let rows: Vec<(i64, String, i64)> = sqlx::query_as(
        "SELECT r.audit_id, r.created_at, \
                CAST(strftime('%s', 'now') AS INTEGER) \
                - CAST(strftime('%s', r.created_at) AS INTEGER) \
         FROM audit_log r \
         WHERE r.entity_type = 'node_state' AND r.entity_id = ?1 AND r.event_type = ?2 \
           AND r.audit_id > COALESCE((SELECT MAX(g.audit_id) FROM audit_log g \
                WHERE g.entity_type = 'node_state' AND g.entity_id = ?1 \
                  AND g.event_type = ?3), 0) \
         ORDER BY r.audit_id",
    )
    .bind(fiscal_number)
    .bind(READ_NOT_REGISTERED_EVENT)
    .bind(READ_REGISTERED_EVENT)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(audit_id, at, age_secs)| StandingReading {
            audit_id,
            at,
            age_secs,
        })
        .collect())
}

/// A suspicion begins: ONE row, whatever the mode; the mode stays. A register that was selling and
/// one that was stopped anyway are told apart by the kind of the row.
async fn suspect_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    mode: NodeMode,
    actor: Option<&str>,
) -> anyhow::Result<()> {
    let event = match mode {
        NodeMode::Online | NodeMode::GoingOffline | NodeMode::Offline | NodeMode::GoingOnline => {
            REGISTRATION_NOT_CONFIRMED
        }
        NodeMode::Blocked | NodeMode::StopMode | NodeMode::CryptoDegraded => {
            SUSPECTED_OVER_STOP_EVENT
        }
        NodeMode::Deregistered => return Ok(()),
    };
    // `mode_after` is said because an older version's row of this kind did move the mode
    // (`tip_block::block_cause` reads it).
    let payload = json!({
        "fiscal_number": fiscal_number,
        "mode_before": mode.as_str(),
        "mode_after": mode.as_str(),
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
    Ok(())
}

/// The start: a register that an older version left `BLOCKED` for a suspicion that still stands is
/// let out ([`lift_tx`]) — a suspicion blocks nothing now. The suspicion itself stays. The mode
/// after; `None` — the register is not such a one, nothing written. Under the register's write
/// lease, asking nobody.
pub async fn lift_block_of_older_version(
    app: &App,
    fiscal_number: &str,
) -> anyhow::Result<Option<NodeMode>> {
    let _gate = app.acquire_fn_gate(fiscal_number).await;
    let fn_owned = fiscal_number.to_string();
    with_immediate(app.db(), move |tx| {
        Box::pin(async move {
            let Some(node) = node_state::get_tx(tx, &fn_owned).await? else {
                return Ok(None);
            };
            if !suspicion_stands_on(&mut *tx, &fn_owned).await? {
                return Ok(None);
            }
            lift_tx(
                tx,
                &fn_owned,
                node.mode,
                OLDER_VERSION_BLOCK_LIFTED_EVENT,
                None,
            )
            .await
        })
    })
    .await
}

/// Lift the block IF the newest block of the register is a suspicion's (an older version's: a
/// suspicion blocks nothing now), with an Info row `event`. The mode after; `None` — nothing to
/// lift.
///
/// An unresolved delivery reservation (the register sold offline over a held document, or was
/// blocked with one) goes to the stop it belongs to, by the interrupted drain's own rule; otherwise
/// the tip block's rule.
async fn lift_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    mode: NodeMode,
    event: &str,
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
        event,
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
