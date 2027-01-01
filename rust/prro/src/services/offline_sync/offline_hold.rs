//! The hold of an ordered offline: a register sent offline by a command (`prro admin go-offline`,
//! the admin page, the developer's collector) stays offline for the TERM the command gave, even
//! though the tax service answers — a service that answers wrongly is why it was sent. While the
//! hold stands, the return probe passes the register by BEFORE its question to the tax service
//! ([`probe_unless_held`]); one written while the question is asked stops the move that would
//! follow the answer ([`AskAgain`]). An automatic offline (`auto_entry`) has no hold.
//!
//! * One `gateway_meta` row per register ([`key`]), written in the go-offline's own transaction
//!   and bound to THAT offline session: a row of a session that is over holds nothing and is
//!   removed at the first look.
//! * ONE answer to "does a hold stand": [`judge`]'s. The return probe ([`standing`]), the
//!   collector's "return online" ([`end_for_collector`]), a new term in place of the old one
//!   (`admin::go_offline_by`), the admin page and the report ([`shown`]) all have it from there.
//!   [`Hold::until`] is only a text to show beside a hold that stands.
//! * The term: the row keeps its wall-clock end and its length. A running service counts by the
//!   monotonic clock ([`Deadlines`], one per App), from the command itself: setting the computer's
//!   clock changes nothing. The wall clock is read ONCE, at the first look of a run at a row it
//!   did not write — nothing else tells how long the service stood: what is left of the
//!   wall-clock end, never more than the term. So a clock set FORWARD past the end while the
//!   service stood ends the hold at the start, and one set BACK gives it at most the whole term
//!   again.
//! * Protective: a hold never outlives offline selling. When the write path itself would refuse the
//!   next sale for an offline limit — the session's 36 h or the month's 168 h
//!   ([`Budgets::admission_refusal`], as enforced), or too few codes left for the sale and the
//!   shift's close (`inline::next_offline_sale_lacks_codes`) — the hold is dropped.
//! * A hold ENDS only by letting the ordinary probe ask the tax service again; it moves no state.
//!   Ended by its term, a limit, the collector's "return online", a person's `go-online` (which
//!   moves the register as it always did), the tax service's "registered" when it was ordered under
//!   a suspicion about the registration ([`drop_ordered_since_tx`]), or the end of its session.
//!   Audited: [`REMOVED`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::cashier_keys::Lease;
use crate::db::models::enums::Severity;
use crate::db::repositories::{audit_log, node_state};
use crate::db::tx::{with_immediate, WriteTxConn};
use crate::problems::store as meta;
use crate::services::time_budget::{self, Budgets, Clock, EnforcementToggles};
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::CheckSignBlob;
use crate::App;

use super::return_online_probe::{look, skip_unless_offline, SkipReason, TickOutcome};

/// The term every entrance offers: two hours, seconds. There is no upper bound: the offline limits
/// end the hold in time.
pub const DEFAULT_S: u32 = 2 * 3600;

/// The hold set by the collector's wish (the others: [`BY_CLI`], [`crate::admin_ui::AUDIT_ACTOR`]).
pub const BY_COLLECTOR: &str = "collector";
pub const BY_CLI: &str = "cli";

/// Audit: the term of a standing hold was replaced (INFO; who, the new term). The first term is
/// in the go-offline's own row (`hold_for_s`).
pub const REPLACED: &str = "OFFLINE_HOLD_REPLACED";
/// Audit: the hold was removed (INFO; `why`, whose it was).
pub const REMOVED: &str = "OFFLINE_HOLD_REMOVED";

/// [`REMOVED`]'s `why`; a limit's own code otherwise.
pub mod why {
    pub const TERM_ENDED: &str = "TERM_ENDED";
    pub const SESSION_OVER: &str = "SESSION_OVER";
    pub const RETURN_WISHED: &str = "RETURN_WISHED";
    pub const GO_ONLINE: &str = "GO_ONLINE";
    pub const TOO_FEW_CODES: &str = "OFFLINE_CODE_RESERVE_HELD";
    /// Ordered while the tax service said "not registered"; it says "registered" now.
    pub const REGISTRATION_CONFIRMED: &str = "REGISTRATION_CONFIRMED";
}

/// The row's key.
pub fn key(fiscal_number: &str) -> String {
    format!("offline.hold.{fiscal_number}")
}

/// A term as typed: `90s`, `30m`, `2h` (a bare number — hours, as the admin page's field).
pub fn parse_term(text: &str) -> Result<u32, String> {
    let t = text.trim();
    let (digits, unit) = match t.chars().last() {
        Some('s') => (&t[..t.len() - 1], 1),
        Some('m') => (&t[..t.len() - 1], 60),
        Some('h') => (&t[..t.len() - 1], 3600),
        _ => (t, 3600),
    };
    digits
        .parse::<u32>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("{text:?} is not a term: 90s, 30m, 2h"))
}

/// The hold as it is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    /// The offline session it holds (32 hex digits).
    pub session: String,
    /// Who ordered it: [`BY_COLLECTOR`], [`BY_CLI`], `admin_ui`.
    pub by: String,
    pub until: DateTime<Utc>,
    /// The term, seconds.
    pub for_s: u32,
}

impl Hold {
    pub fn new(session: &str, by: &str, for_s: u32, now: DateTime<Utc>) -> Self {
        Self {
            session: session.to_string(),
            by: by.to_string(),
            until: now + chrono::Duration::seconds(i64::from(for_s)),
            for_s,
        }
    }

    pub fn by_a_person(&self) -> bool {
        self.by != BY_COLLECTOR
    }

    /// What is left of it by the wall clock: never more than the term.
    fn left(&self, now: DateTime<Utc>) -> std::time::Duration {
        let left = (self.until - now).num_seconds();
        std::time::Duration::from_secs(left.clamp(0, i64::from(self.for_s)) as u64)
    }
}

/// The stored row — its exact text, and what it says. A row that cannot be read as a hold holds
/// nothing.
async fn stored(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> sqlx::Result<Option<(String, Option<Hold>)>> {
    Ok(meta::meta_get(pool, &key(fiscal_number))
        .await?
        .map(|text| {
            let hold = serde_json::from_str(&text).ok();
            (text, hold)
        }))
}

/// Is the hold's own session still the register's open offline session?
async fn session_open(
    db: impl sqlx::SqliteExecutor<'_>,
    fiscal_number: &str,
    hold: &Hold,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM offline_sessions WHERE fiscal_number = ? \
           AND lower(hex(offline_session_id)) = ? AND state IN ('OPENING','OPEN'))",
    )
    .bind(fiscal_number)
    .bind(&hold.session)
    .fetch_one(db)
    .await
}

/// The hold that stands on the register now ([`judge`]) — for a page, a report or another command.
/// Changes nothing.
pub async fn shown(
    pool: &SqlitePool,
    deadlines: &Deadlines,
    clock: &dyn Clock,
    toggles: EnforcementToggles,
    fiscal_number: &str,
) -> anyhow::Result<Option<Hold>> {
    let mono = clock.monotonic();
    match judge(pool, deadlines, clock, mono, toggles, fiscal_number).await? {
        Judged::Stands(hold) => Ok(Some(hold)),
        Judged::None | Judged::Over { .. } => Ok(None),
    }
}

/// Write `hold` inside the caller's transaction.
pub(crate) async fn put_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    hold: &Hold,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO gateway_meta (key, value) VALUES (?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = CURRENT_TIMESTAMP",
    )
    .bind(key(fiscal_number))
    .bind(serde_json::to_string(hold).expect("a hold serializes"))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Replace a standing hold by `hold` (the caller holds the register's lease).
pub(crate) async fn replace(
    pool: &SqlitePool,
    fiscal_number: &str,
    was: &Hold,
    hold: Hold,
    reason: &str,
) -> anyhow::Result<()> {
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "reason": reason,
        "offline_session_id": hold.session,
        "hold_by": hold.by,
        "hold_until": hold.until,
        "hold_for_s": hold.for_s,
        "was_by": was.by,
        "was_until": was.until,
    })
    .to_string();
    let fiscal_number = fiscal_number.to_string();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            put_tx(tx, &fiscal_number, &hold).await?;
            audit_log::append_tx(
                tx,
                "fn",
                &fiscal_number,
                REPLACED,
                Severity::Info,
                Some(&hold.by),
                Some(&payload),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
}

/// Remove the register's hold inside the caller's transaction, whosever it is. `false` — none.
pub(crate) async fn remove_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    why: &str,
    by: Option<&str>,
) -> anyhow::Result<bool> {
    remove_row_tx(tx, fiscal_number, None, why, by).await
}

/// The tax service holds the register after all (`registration_check`): remove the hold if it was
/// ordered while the suspicion stood — by a row not older than the suspicion's first reading, the
/// audit row `first_reading`. The rows are compared, not the clocks. A hold ordered before stays.
pub(crate) async fn drop_ordered_since_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    first_reading: i64,
    by: Option<&str>,
) -> anyhow::Result<bool> {
    // The newest order of a hold: the go-offline's own row, or a replaced term. `audit_id` is
    // AUTOINCREMENT — unique and only growing.
    let ordered: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(audit_id) FROM audit_log WHERE entity_type = 'fn' AND entity_id = ? \
           AND (event_type = ? OR (event_type = 'ADMIN_GO_OFFLINE' \
                AND json_extract(event_payload_json, '$.hold_for_s') IS NOT NULL))",
    )
    .bind(fiscal_number)
    .bind(REPLACED)
    .fetch_one(&mut **tx)
    .await?;
    if ordered.is_none_or(|ordered| ordered < first_reading) {
        return Ok(false);
    }
    remove_tx(tx, fiscal_number, why::REGISTRATION_CONFIRMED, by).await
}

/// … only the row whose text is `text`, when given: one written since stays.
async fn remove_row_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    text: Option<&str>,
    why: &str,
    by: Option<&str>,
) -> anyhow::Result<bool> {
    let was: Option<String> = sqlx::query_scalar(
        "DELETE FROM gateway_meta WHERE key = ?1 AND (?2 IS NULL OR value = ?2) RETURNING value",
    )
    .bind(key(fiscal_number))
    .bind(text)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(was) = was else {
        return Ok(false);
    };
    let hold: Option<Hold> = serde_json::from_str(&was).ok();
    let payload = serde_json::json!({
        "fiscal_number": fiscal_number,
        "why": why,
        "offline_session_id": hold.as_ref().map(|h| &h.session),
        "was_by": hold.as_ref().map(|h| &h.by),
        "was_until": hold.as_ref().map(|h| h.until),
    });
    audit_log::append_tx(
        tx,
        "fn",
        fiscal_number,
        REMOVED,
        Severity::Info,
        by,
        Some(&payload.to_string()),
    )
    .await?;
    Ok(true)
}

/// Remove the hold in a transaction of its own.
pub(crate) async fn remove(
    pool: &SqlitePool,
    fiscal_number: &str,
    text: Option<&str>,
    why: &'static str,
    by: Option<&str>,
) -> anyhow::Result<bool> {
    let (fiscal_number, text, by) = (
        fiscal_number.to_string(),
        text.map(str::to_string),
        by.map(str::to_string),
    );
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            remove_row_tx(tx, &fiscal_number, text.as_deref(), why, by.as_deref()).await
        })
    })
    .await
}

/// The collector ends the hold early (the caller holds the register's lease). A standing hold of
/// a person at this PC is not the collector's to end: it is returned, and stays.
pub(crate) async fn end_for_collector(
    pool: &SqlitePool,
    deadlines: &Deadlines,
    clock: &dyn Clock,
    toggles: EnforcementToggles,
    fiscal_number: &str,
) -> anyhow::Result<Option<Hold>> {
    let mono = clock.monotonic();
    let Some(hold) = settled(pool, deadlines, clock, mono, toggles, fiscal_number).await? else {
        return Ok(None);
    };
    if hold.by_a_person() {
        return Ok(Some(hold));
    }
    remove(
        pool,
        fiscal_number,
        None,
        why::RETURN_WISHED,
        Some(BY_COLLECTOR),
    )
    .await?;
    Ok(None)
}

/// When each hold ends by the monotonic clock of this run of the service: by register, the row's
/// text it was taken from and the moment. Empty at a start. One per App (`App::offline_holds`;
/// a clone is the same one): everybody who asks counts from the same first look.
#[derive(Debug, Default, Clone)]
pub struct Deadlines(Arc<Mutex<HashMap<String, (String, Instant)>>>);

impl Deadlines {
    /// As at a start of the service: nothing counted yet.
    #[cfg(any(test, feature = "test-support"))]
    pub fn forget_for_testing(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// The end of the hold stored as `text`: as first seen by this run — then what was left by
    /// the wall clock.
    fn of(
        &self,
        fiscal_number: &str,
        text: &str,
        hold: &Hold,
        now: DateTime<Utc>,
        mono: Instant,
    ) -> Instant {
        let mut seen = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match seen.get(fiscal_number) {
            Some((of, end)) if of == text => *end,
            _ => {
                let end = mono + hold.left(now);
                seen.insert(fiscal_number.to_string(), (text.to_string(), end));
                end
            }
        }
    }
}

/// Why offline selling stops on this register now, by the write path's own judges; `None` — it
/// does not. The shift's 24 h is no offline limit: past it the register sells no more online
/// either.
async fn selling_stops(
    pool: &SqlitePool,
    clock: &dyn Clock,
    toggles: EnforcementToggles,
    fiscal_number: &str,
) -> anyhow::Result<Option<&'static str>> {
    let budgets = Budgets {
        shift_seconds: None,
        ..time_budget::compute_budgets_for_fn(pool, clock, fiscal_number).await?
    };
    if let Some(limit) = budgets.admission_refusal(toggles) {
        return Ok(Some(limit.code()));
    }
    let short =
        crate::services::write_path::inline::next_offline_sale_lacks_codes(pool, fiscal_number)
            .await?;
    Ok(short.then_some(why::TOO_FEW_CODES))
}

/// What [`judge`] finds.
enum Judged {
    /// No row.
    None,
    /// A row — its exact text — that holds nothing any more, and why.
    Over {
        text: String,
        why: &'static str,
    },
    Stands(Hold),
}

/// Does a hold stand on the register now? The ONE answer (the module docs): not of a session that
/// is over, not past its term — by the monotonic clock, [`Deadlines`] — and not where offline
/// selling stops. Changes nothing in the database.
async fn judge(
    pool: &SqlitePool,
    deadlines: &Deadlines,
    clock: &dyn Clock,
    mono: Instant,
    toggles: EnforcementToggles,
    fiscal_number: &str,
) -> anyhow::Result<Judged> {
    let Some((text, hold)) = stored(pool, fiscal_number).await? else {
        return Ok(Judged::None);
    };
    let over = match &hold {
        None => Some(why::SESSION_OVER),
        Some(hold) if !session_open(pool, fiscal_number, hold).await? => Some(why::SESSION_OVER),
        Some(hold) if mono >= deadlines.of(fiscal_number, &text, hold, clock.now_utc(), mono) => {
            Some(why::TERM_ENDED)
        }
        Some(_) => selling_stops(pool, clock, toggles, fiscal_number).await?,
    };
    Ok(match (hold, over) {
        (Some(hold), None) => Judged::Stands(hold),
        (_, over) => Judged::Over {
            text,
            why: over.unwrap_or(why::SESSION_OVER),
        },
    })
}

/// The hold that stands on the register now ([`judge`]). One that has ended is removed here, and
/// audited.
async fn settled(
    pool: &SqlitePool,
    deadlines: &Deadlines,
    clock: &dyn Clock,
    mono: Instant,
    toggles: EnforcementToggles,
    fiscal_number: &str,
) -> anyhow::Result<Option<Hold>> {
    let (text, over) = match judge(pool, deadlines, clock, mono, toggles, fiscal_number).await? {
        Judged::None => return Ok(None),
        Judged::Stands(hold) => return Ok(Some(hold)),
        Judged::Over { text, why } => (text, why),
    };
    remove(pool, fiscal_number, Some(&text), over, None).await?;
    tracing::info!(
        target: "prro::offline",
        fiscal_number,
        why = over,
        "the register is held offline no more: the return probe asks the tax service again"
    );
    Ok(None)
}

/// Does a hold stand on the register now ([`settled`])?
pub async fn standing(
    pool: &SqlitePool,
    deadlines: &Deadlines,
    clock: &dyn Clock,
    mono: Instant,
    toggles: EnforcementToggles,
    fiscal_number: &str,
) -> anyhow::Result<bool> {
    Ok(
        settled(pool, deadlines, clock, mono, toggles, fiscal_number)
            .await?
            .is_some(),
    )
}

/// [`standing`], to be asked by the probe a second time, after the tax service's answer: under the
/// register's lease, just BEFORE the move's transaction. Not inside it — the end of a hold is in
/// this run's memory and the limits are judged by pool reads. Every writer of a hold holds the same
/// lease, so none is written between the two.
pub(crate) struct AskAgain<'a> {
    pub deadlines: &'a Deadlines,
    pub clock: &'a dyn Clock,
    /// The moment of the first look; now, if it is later.
    pub mono: Instant,
    pub toggles: EnforcementToggles,
}

impl AskAgain<'_> {
    pub(crate) async fn standing(
        &self,
        pool: &SqlitePool,
        fiscal_number: &str,
    ) -> anyhow::Result<bool> {
        let mono = self.clock.monotonic().max(self.mono);
        standing(
            pool,
            self.deadlines,
            self.clock,
            mono,
            self.toggles,
            fiscal_number,
        )
        .await
    }
}

/// The return probe's look at one register ([`look`]), unless it is held offline: then nothing is
/// asked and nothing written. What the supervisor's loop calls. A move it makes is made under the
/// register's write lease, taken after the tax service's answer.
#[allow(clippy::too_many_arguments)] // two clocks, explicit for the tests that move them
pub async fn probe_unless_held(
    app: &App,
    deadlines: &Deadlines,
    clock: &dyn Clock,
    mono: Instant,
    toggles: EnforcementToggles,
    dps: &dyn DpsChannel,
    fiscal_number: &str,
    fn_sign: &CheckSignBlob,
) -> anyhow::Result<TickOutcome> {
    let pool = app.db();
    // The mode FIRST, then the hold: a register sent offline between the two reads is left for the
    // next look, never probed past a hold just written. (One written later still is met before the
    // move, [`AskAgain`].)
    let not_offline = match node_state::get(pool, fiscal_number).await? {
        Some(ns) => skip_unless_offline(ns.mode),
        None => Some(SkipReason::NodeStateMissing),
    };
    let skip = match not_offline {
        Some(reason) => Some(reason),
        None => standing(pool, deadlines, clock, mono, toggles, fiscal_number)
            .await?
            .then_some(SkipReason::HeldOffline),
    };
    if let Some(reason) = skip {
        return Ok(TickOutcome::Skipped {
            fiscal_number: fiscal_number.to_string(),
            reason,
        });
    }
    let hold = AskAgain {
        deadlines,
        clock,
        mono,
        toggles,
    };
    look(
        pool,
        &app.watch_registration(fiscal_number, dps),
        fiscal_number,
        fn_sign,
        Lease::Take(app),
        Some(hold),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_term_as_typed() {
        for (text, s) in [("90s", 90), ("30m", 1_800), ("2h", 7_200), (" 3 ", 10_800)] {
            assert_eq!(parse_term(text), Ok(s), "{text}");
        }
        for bad in ["", "0", "0h", "-1h", "1.5h", "2d", "h", "2000000h", "дві"] {
            assert!(parse_term(bad).is_err(), "{bad}");
        }
    }
}
