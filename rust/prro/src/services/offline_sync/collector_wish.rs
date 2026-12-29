//! The developer's collector sends a register offline for a term, or ends that term early
//! (`Advice::forced_offline` / `return_online`): the tax service answers, but wrongly, and nobody
//! is at the PC.
//!
//! * Going offline is the operator's own action ([`crate::operator_actions`], actor `collector`)
//!   with its own checks — codes, the monthly limit, a delivery in flight — and two more: the
//!   register's `offline_enabled`, and a person's standing hold, which the collector neither
//!   replaces nor ends.
//! * Returning only ends the hold ([`super::offline_hold`]): the ordinary probe then asks the tax
//!   service, and the register goes online when it answers. The collector never orders
//!   `go-online`.
//! * `[offline] collector_may_force = false` — every wish is refused, and nothing else.
//! * A wish has the collector's id, is repeated in its answers, and is carried out ONCE: one that
//!   is done is not done again, whatever happened to the register since. A refused one is tried
//!   at each repeat (a sale on its way ends, codes arrive), and recorded only when the answer to
//!   it changes. The last outcome per register is kept in `gateway_meta` and goes with every
//!   report.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use prro_telemetry_contract as c;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::admin::AdminError;
use crate::db::models::enums::Severity;
use crate::db::repositories::{audit_log, fiscal_number_config};
use crate::operator_actions::{ActionRunner, Entry, OperatorAction};
use crate::problems::store as meta;

use super::offline_hold;

/// Audit: a wish of the collector's was refused (WARN; `wish`, `code`) — once per answer that
/// differs from the last.
pub const REFUSED: &str = "COLLECTOR_OFFLINE_WISH_REFUSED";

/// The outcome of a wish carried out.
pub const DONE: &str = "DONE";
/// … of one this gateway's config does not take.
pub const NOT_ALLOWED: &str = "NOT_ALLOWED";

const KEYS: &str = "offline.collector_wish.";
/// The wishes read from one answer: more than any installation has registers.
const MOST: usize = 64;

/// The last wish for a register, and what came of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    wish: String,
    code: String,
    at: String,
}

enum Wanted {
    Offline { for_s: u32 },
    Return,
}

/// Carry out what the collector's answer wishes. `true` — something came of it that no report
/// has said yet.
pub async fn answer(runner: &Arc<ActionRunner>, advice: &c::Advice, now: DateTime<Utc>) -> bool {
    let returns = advice
        .return_online
        .iter()
        .map(|r| (&r.fiscal_number, &r.wish, Wanted::Return));
    let forced = advice.forced_offline.iter().map(|f| {
        (
            &f.fiscal_number,
            &f.wish,
            Wanted::Offline { for_s: f.for_s },
        )
    });
    let mut seen = HashSet::new();
    let mut news = false;
    for (fiscal_number, wish, wanted) in returns.chain(forced).take(MOST) {
        let readable = (1..=20).contains(&fiscal_number.len())
            && fiscal_number.bytes().all(|b| b.is_ascii_digit())
            && (1..=64).contains(&wish.len())
            // A term already over.
            && !matches!(wanted, Wanted::Offline { for_s: 0 });
        // One wish a register: a return beside a go-offline wins.
        if !readable || !seen.insert(fiscal_number) {
            continue;
        }
        match one(runner, fiscal_number, wish, wanted, now).await {
            Ok(said) => news |= said,
            Err(e) => tracing::warn!(
                target: "prro::offline",
                fiscal_number,
                error = %e,
                "the collector's offline wish could not be answered"
            ),
        }
    }
    news
}

async fn one(
    runner: &Arc<ActionRunner>,
    fiscal_number: &str,
    wish: &str,
    wanted: Wanted,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let pool = runner.app().db();
    let key = format!("{KEYS}{fiscal_number}");
    let kept: Option<Kept> = meta::meta_get(pool, &key)
        .await?
        .and_then(|text| serde_json::from_str(&text).ok());
    let kept = kept.filter(|k| k.wish == wish);
    if kept.as_ref().is_some_and(|k| k.code == DONE) {
        return Ok(false);
    }
    let command = match wanted {
        Wanted::Offline { .. } => "go-offline",
        Wanted::Return => "end-offline-hold",
    };
    let answered = if !runner.app().config().offline.collector_may_force {
        Err((
            NOT_ALLOWED.to_string(),
            "[offline] collector_may_force = false".to_string(),
        ))
    } else {
        match wanted {
            Wanted::Offline { for_s } => go_offline(runner, fiscal_number, wish, for_s).await,
            Wanted::Return => end_hold(runner, fiscal_number).await,
        }
        .map_err(|e| (code(&e), e.to_string()))
    };
    let said = match &answered {
        Ok(()) => DONE,
        Err((code, _)) => code.as_str(),
    };
    if kept.is_some_and(|k| k.code == said) {
        return Ok(false);
    }
    meta::meta_set(
        pool,
        &key,
        &serde_json::to_string(&Kept {
            wish: wish.to_string(),
            code: said.to_string(),
            at: crate::telemetry::rfc3339(now),
        })?,
    )
    .await?;
    match &answered {
        Ok(()) => {
            crate::operator_actions::record_call(pool, Entry::Collector, command, fiscal_number, 0)
                .await;
        }
        Err((code, why)) => {
            tracing::info!(target: "prro::offline", fiscal_number, code, "the collector's offline wish is refused: {why}");
            audit_log::append(
                pool,
                "fn",
                fiscal_number,
                REFUSED,
                Severity::Warning,
                Some(offline_hold::BY_COLLECTOR),
                Some(
                    &serde_json::json!({
                        "fiscal_number": fiscal_number,
                        "wish": wish,
                        "command": command,
                        "code": code,
                        "why": why,
                    })
                    .to_string(),
                ),
            )
            .await?;
        }
    }
    Ok(true)
}

async fn register(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> Result<fiscal_number_config::FnConfig, AdminError> {
    fiscal_number_config::get(pool, fiscal_number)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("read the register: {e}")))?
        .ok_or_else(|| AdminError::FiscalNumberNotInConfig(fiscal_number.to_string()))
}

async fn go_offline(
    runner: &Arc<ActionRunner>,
    fiscal_number: &str,
    wish: &str,
    for_s: u32,
) -> Result<(), AdminError> {
    if !register(runner.app().db(), fiscal_number)
        .await?
        .offline_enabled
    {
        return Err(AdminError::OfflineDisabled {
            fiscal_number: fiscal_number.to_string(),
        });
    }
    let action = OperatorAction::GoOffline {
        fiscal_number: fiscal_number.to_string(),
        reason: format!("the collector's wish {wish}"),
        for_s,
    };
    runner
        .run_unrecorded(action, Entry::Collector)
        .await
        .map(|_| ())
}

async fn end_hold(runner: &ActionRunner, fiscal_number: &str) -> Result<(), AdminError> {
    register(runner.app().db(), fiscal_number).await?;
    let _lease = runner.app().acquire_fn_gate(fiscal_number).await;
    let persons = runner
        .end_hold_for_collector(fiscal_number)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("end the offline hold: {e:#}")))?;
    match persons {
        None => Ok(()),
        Some(hold) => Err(AdminError::HeldByAPerson {
            fiscal_number: fiscal_number.to_string(),
            by: hold.by,
            until: hold.until,
        }),
    }
}

/// The refusal's code, for the report.
fn code(e: &AdminError) -> String {
    match e {
        AdminError::FiscalNumberNotInConfig(_) | AdminError::FiscalNumberNotFound(_) => {
            "UNKNOWN_REGISTER".to_string()
        }
        AdminError::OfflineDisabled { .. } => "OFFLINE_DISABLED".to_string(),
        AdminError::HeldByAPerson { .. } => "HELD_BY_A_PERSON".to_string(),
        AdminError::NoOfflineCodes { .. } => "NO_OFFLINE_CODES".to_string(),
        AdminError::MonthLimitReached { .. } => "MONTH_LIMIT_REACHED".to_string(),
        AdminError::DeliveryInFlight { .. } => "DELIVERY_IN_FLIGHT".to_string(),
        AdminError::RegisterDeregistered(_) => {
            crate::services::deregistered::REGISTER_DEREGISTERED.to_string()
        }
        AdminError::NotInExpectedMode { observed_mode, .. } => format!("MODE_{observed_mode}"),
        _ => "FAILED".to_string(),
    }
}

/// What came of the last wish for each register, for a report.
pub async fn for_report(pool: &SqlitePool) -> sqlx::Result<Vec<c::OfflineWishOutcome>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT substr(key, length(?1) + 1), value FROM gateway_meta \
         WHERE substr(key, 1, length(?1)) = ?1 ORDER BY key",
    )
    .bind(KEYS)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(fiscal_number, text)| {
            let kept: Kept = serde_json::from_str(&text).ok()?;
            Some(c::OfflineWishOutcome {
                fiscal_number,
                wish: kept.wish,
                code: kept.code,
                at: kept.at,
            })
        })
        .collect())
}
