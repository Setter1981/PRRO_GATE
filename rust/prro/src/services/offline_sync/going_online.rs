//! May this register go `OFFLINE → GOING_ONLINE` — asked and done in ONE place ([`go_online_tx`]),
//! for its two entrances: a person's "go online" (`admin::go_online_by`) and the return-online
//! probe ([`super::return_online_probe`]).
//!
//! The caller holds the register's write lease (`App::acquire_fn_gate`): a document in progress was
//! let through the offline gates and commits only on an `OFFLINE` register, so a move under it
//! refuses it. Everything is read again inside the caller's `BEGIN IMMEDIATE`, and the entrance's
//! audit row is written there too: moved with its row, or nothing changed. No network, no crypto.
//!
//! What stays different, on purpose:
//!
//! | | a person | the probe |
//! |---|---|---|
//! | takes `GOING_OFFLINE` | yes | no |
//! | the hold of an ordered offline | removes it, here | does not come here while one stands ([`offline_hold::AskAgain`], under the same lease) |

use crate::db::models::enums::{NodeMode, Severity};
use crate::db::repositories::{audit_log, delivery_reservation, node_state};
use crate::db::tx::WriteTxConn;
use crate::services::registration_check;

use super::offline_hold;

/// Who asks for the move, with what its audit row says.
pub(crate) enum Entrance<'a> {
    /// A person (`actor: None` — the command line): `ADMIN_GO_ONLINE`, Critical.
    Person {
        reason: &'a str,
        actor: Option<&'a str>,
    },
    /// The return-online probe: `RETURN_ONLINE_PROBE_SUCCESS`, Info, with this payload.
    Probe { payload: &'a serde_json::Value },
}

/// What came of it. Anything but `Moved`: nothing was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GoingOnline {
    Moved,
    /// An unresolved delivery reservation rests (bd `PRRO_GATE-e69` step 3, the S7-2 fence): only
    /// that hold's completion takes the register to `GOING_ONLINE`.
    DeliveryHeld,
    /// The tax service says the register is not registered (`registration_check`): nothing could be
    /// sent there, so it goes on offline until "registered".
    RegistrationNotConfirmed,
    /// Its mode is not one this entrance moves (or it has no `node_state` row).
    NotOffline,
}

/// THE move (module docs), inside the caller's `BEGIN IMMEDIATE`.
pub(crate) async fn go_online_tx(
    tx: &mut WriteTxConn<'_>,
    fiscal_number: &str,
    entrance: Entrance<'_>,
) -> anyhow::Result<GoingOnline> {
    // First: over a document held for the same answer, this is what a person can do something about.
    if registration_check::suspicion_stands_on(&mut *tx, fiscal_number).await? {
        return Ok(GoingOnline::RegistrationNotConfirmed);
    }
    if delivery_reservation::fn_fence_active_tx(tx, fiscal_number).await? {
        return Ok(GoingOnline::DeliveryHeld);
    }
    let mode: Option<String> =
        sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_optional(&mut **tx)
            .await?;
    let takes = |m: &str| {
        m == NodeMode::Offline.as_str()
            || (m == NodeMode::GoingOffline.as_str() && matches!(entrance, Entrance::Person { .. }))
    };
    let Some(mode_before) = mode.filter(|m| takes(m)) else {
        return Ok(GoingOnline::NotOffline);
    };
    if !node_state::set_mode_going_online_tx(tx, fiscal_number).await? {
        return Ok(GoingOnline::NotOffline);
    }
    match entrance {
        Entrance::Person { reason, actor } => {
            let payload = serde_json::json!({
                "fiscal_number": fiscal_number,
                "reason": reason,
                "mode_before": mode_before,
                "mode_after": NodeMode::GoingOnline.as_str(),
            });
            audit_log::append_tx(
                tx,
                "fn",
                fiscal_number,
                "ADMIN_GO_ONLINE",
                Severity::Critical,
                actor,
                Some(&payload.to_string()),
            )
            .await?;
            let by = actor.unwrap_or(offline_hold::BY_CLI);
            offline_hold::remove_tx(tx, fiscal_number, offline_hold::why::GO_ONLINE, Some(by))
                .await?;
        }
        Entrance::Probe { payload } => {
            audit_log::append_tx(
                tx,
                "node_state",
                fiscal_number,
                "RETURN_ONLINE_PROBE_SUCCESS",
                Severity::Info,
                None,
                Some(&payload.to_string()),
            )
            .await?;
        }
    }
    Ok(GoingOnline::Moved)
}
