//! "Перевірити зв'язок з ДПС" — the READ-ONLY live check of one register, run INSIDE the
//! running service (the admin page's "Діагностика"). It asks the tax service what
//! `prro doctor --live` asks — `statusRro`, `lastChk`, `infoRro` — with the register's
//! already-loaded key instead of a key named by environment variables, and compares the
//! answers with the local ledger ([`crate::doctor::live::collect_live`], the doctor's own
//! collector, and its verdict functions).
//!
//! **Read-only.** Nothing the tax service counts as a document is sent; nothing is written to
//! the ledger. The one write is the audit row of the check itself ([`DPS_LIVE_CHECK_EVENT`]),
//! after the requests, outside any transaction.
//!
//! **Under the register's write lease** — taken by
//! [`crate::operator_actions::ActionRunner::probe_dps`] the way every operator action takes
//! it — so the check never interleaves with a sale, a drain or a resolver of the same register
//! (invariant #2). The lease is a `tokio::sync::Mutex`, not a transaction: the wire calls run
//! outside every write transaction (invariant #1).
//!
//! **Refused** ([`refusal`], read under the lease, before anything is sent) while:
//! - the register is moving between offline and online (`GOING_OFFLINE` / `GOING_ONLINE`) —
//!   the service's own loops are talking to the tax service for it, and a comparison of the
//!   last documents taken in the middle of a drain means nothing;
//! - a send is on the wire or its outcome is not recorded (a document in `SENDING`, or a
//!   delivery reservation `RESERVED_NOT_STARTED` / `CALL_STARTED`) — boot recovery and the
//!   held-send resolver own that document, and a "last documents differ" read now would
//!   invite a wrong manual ruling;
//! - a document is held for a decision (`OUTCOME_OBSERVED` + `PENDING_APPLY`) — the tool for
//!   it is "Обслуговування → Перевірити в ДПС" (`check-held`), whose rulings are irreversible
//!   and must not be taken on this check's word.
//!
//! **Bounded**: the whole check (lease wait included) gives up after the caller's timeout
//! ([`PROBE_TIMEOUT`] on the admin page); the admin page allows one check per register per
//! [`COOLDOWN_SECONDS`].

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use crate::admin::AdminError;
use crate::doctor::live::{
    self, classify_cert_window, classify_key_role, CertWindowVerdict, KeyRoleVerdict,
    LedgerSyncVerdict, LiveFacts, ServerTip,
};
use crate::runtime::bindings::OperatorBindings;
use crate::transports::dps::dto::{CheckSignBlob, DpsOperator};
use crate::transports::dps::error::DpsError;

/// The longest a check may take, the wait for the register's lease included.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// One check per register per this many seconds (the admin page enforces it).
pub const COOLDOWN_SECONDS: i64 = 30;
/// The audit event of every check (who asked, how it ended).
pub const DPS_LIVE_CHECK_EVENT: &str = "DPS_LIVE_CHECK";

/// Why the check is not run now — nothing was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// `GOING_OFFLINE` / `GOING_ONLINE`.
    Transition { mode: String },
    /// A document in `SENDING`, or a reservation `RESERVED_NOT_STARTED` / `CALL_STARTED`.
    SendInFlight,
    /// Reservations `OUTCOME_OBSERVED` + `PENDING_APPLY`.
    Held { count: i64 },
}

/// The state that refuses the check (module docs), read under the lease.
pub async fn refusal(pool: &SqlitePool, fiscal_number: &str) -> sqlx::Result<Option<Refusal>> {
    let mode: Option<String> =
        sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_optional(pool)
            .await?;
    if let Some(mode) = mode.filter(|m| matches!(m.as_str(), "GOING_OFFLINE" | "GOING_ONLINE")) {
        return Ok(Some(Refusal::Transition { mode }));
    }
    // A held document first: its own row usually still rests in `SENDING`, and the person
    // needs the tool for it, not "a send is in flight".
    let held: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_reservation WHERE fiscal_number = ? \
         AND state = 'OUTCOME_OBSERVED' AND apply_state = 'PENDING_APPLY'",
    )
    .bind(fiscal_number)
    .fetch_one(pool)
    .await?;
    if held > 0 {
        return Ok(Some(Refusal::Held { count: held }));
    }
    let in_flight: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM fiscal_documents WHERE fiscal_number = ? AND state = 'SENDING') \
             OR EXISTS(SELECT 1 FROM delivery_reservation WHERE fiscal_number = ? \
                        AND state IN ('RESERVED_NOT_STARTED', 'CALL_STARTED'))",
    )
    .bind(fiscal_number)
    .bind(fiscal_number)
    .fetch_one(pool)
    .await?;
    Ok(in_flight.then_some(Refusal::SendInFlight))
}

/// One cashier's key, checked.
#[derive(Debug)]
pub struct CashierKey {
    pub cashier_id: String,
    pub primary: bool,
    /// The certificate's validity window; `None` — the certificate could not be read.
    pub window: Option<CertWindowVerdict>,
    /// Where the tax service's list puts this key; `None` — the list was not read, or the
    /// key's identifiers could not be computed.
    pub role: Option<KeyRoleVerdict>,
}

/// What one check found.
#[derive(Debug)]
pub struct ProbeReport {
    /// `statusRro`, `lastChk`, the local tip and the offline pool (the doctor's collector).
    pub facts: LiveFacts,
    /// `infoRro`'s list of the register's cashiers.
    pub operators: Result<Vec<DpsOperator>, DpsError>,
    /// Every loaded key of the register (primary first).
    pub keys: Vec<CashierKey>,
}

impl ProbeReport {
    /// Did any request reach the tax service (an answer, or an error the service returned)?
    pub fn reachable(&self) -> bool {
        let answered = |e: &DpsError| !matches!(e, DpsError::Transport(_));
        self.facts.status.as_ref().err().is_none_or(answered)
            || match &self.facts.tip {
                ServerTip::Failed(e) => answered(e),
                ServerTip::Doc { .. } | ServerTip::NotFound => true,
            }
            || self.operators.as_ref().err().is_none_or(answered)
    }

    /// The server's last document against ours; `None` — one of them could not be read.
    pub fn ledger(&self) -> Option<LedgerSyncVerdict> {
        let local = self.facts.local_tip.as_ref().ok()?.clone();
        match &self.facts.tip {
            ServerTip::Doc { id, .. } => Some(live::classify_ledger_sync(local, id)),
            ServerTip::NotFound => Some(match local {
                None => LedgerSyncVerdict::NoLocalState,
                Some(local) => LedgerSyncVerdict::Diverged {
                    local,
                    server: String::new(),
                },
            }),
            ServerTip::Failed(_) => None,
        }
    }
}

/// Run the requests and read the ledger for `fiscal_number` with its loaded `binding` and
/// `fn_sign`; `codes` — the gateway's offline-code numbers. The caller holds the register's lease
/// and has checked [`refusal`].
pub async fn run(
    pool: &SqlitePool,
    codes: &crate::services::offline_sync::auto_replenish::Settings,
    binding: &OperatorBindings,
    fn_sign: &CheckSignBlob,
    fiscal_number: &str,
    now: DateTime<Utc>,
) -> ProbeReport {
    let channel = binding.dps.as_ref();
    let facts = live::collect_live(pool, codes, channel, fn_sign, fiscal_number).await;
    let operators = channel.info_rro(fn_sign).await.map(|info| info.operators);
    let primary = binding.primary_operator_id().to_string();
    let keys = binding
        .loaded_operator_certs()
        .into_iter()
        .map(|(cashier_id, der)| {
            let window = prro_crypto::cms::envelope::parse_cert_basic_fields(&der)
                .ok()
                .map(|f| classify_cert_window(&f.valid_to, now));
            let role = match (&operators, live::local_key_ids(&der)) {
                (Ok(ops), Ok(ids)) => Some(classify_key_role(ops, &ids)),
                _ => None,
            };
            CashierKey {
                primary: cashier_id == primary,
                cashier_id,
                window,
                role,
            }
        })
        .collect();
    ProbeReport {
        facts,
        operators,
        keys,
    }
}

/// How a check ended.
#[derive(Debug)]
pub enum ProbeOutcome {
    Done(Box<ProbeReport>),
    /// Refused by the register's state — nothing was sent.
    Refused(Refusal),
    /// The register cannot be checked (unknown, no loaded key, a read failed) — nothing sent.
    Unavailable(AdminError),
    /// The check did not finish in time (it may have sent its read requests).
    TimedOut(Duration),
}

impl ProbeOutcome {
    /// Could a request have gone to the tax service? (What the cooldown counts.)
    pub fn may_have_sent(&self) -> bool {
        matches!(self, ProbeOutcome::Done(_) | ProbeOutcome::TimedOut(_))
    }

    /// The audit payload: how it ended, in stable words; no secret, no address.
    pub fn audit_payload(&self, via: &str) -> serde_json::Value {
        match self {
            ProbeOutcome::Done(r) => {
                let tip = match r.ledger() {
                    Some(LedgerSyncVerdict::InSync { .. }) => "in_sync",
                    Some(LedgerSyncVerdict::Diverged { .. }) => "diverged",
                    Some(LedgerSyncVerdict::NoLocalState) => "no_local_state",
                    None => "unknown",
                };
                let not_listed = r
                    .keys
                    .iter()
                    .filter(|k| {
                        matches!(
                            k.role,
                            Some(KeyRoleVerdict::NotListed | KeyRoleVerdict::NoOperators)
                        )
                    })
                    .count();
                let expired = r
                    .keys
                    .iter()
                    .filter(|k| matches!(k.window, Some(CertWindowVerdict::Expired { .. })))
                    .count();
                serde_json::json!({
                    "via": via,
                    "outcome": "done",
                    "reachable": r.reachable(),
                    "tip": tip,
                    "keys_not_listed": not_listed,
                    "keys_expired": expired,
                })
            }
            ProbeOutcome::Refused(why) => serde_json::json!({
                "via": via,
                "outcome": "refused",
                "reason": match why {
                    Refusal::Transition { .. } => "mode_transition",
                    Refusal::SendInFlight => "send_in_flight",
                    Refusal::Held { .. } => "held_document",
                },
            }),
            ProbeOutcome::Unavailable(e) => serde_json::json!({
                "via": via,
                "outcome": "unavailable",
                "reason": match e {
                    AdminError::FiscalNumberNotInConfig(_) => "unknown_register",
                    AdminError::NoOperatorKey(_) => "no_key",
                    _ => "infrastructure",
                },
            }),
            ProbeOutcome::TimedOut(d) => serde_json::json!({
                "via": via,
                "outcome": "timeout",
                "timeout_seconds": d.as_secs(),
            }),
        }
    }
}

/// Record one check: a [`DPS_LIVE_CHECK_EVENT`] row of the register. Best-effort — a failure
/// to record is logged and does not change the outcome.
pub async fn record(
    pool: &SqlitePool,
    actor: Option<&str>,
    via: &str,
    fiscal_number: &str,
    outcome: &ProbeOutcome,
) {
    let payload = outcome.audit_payload(via).to_string();
    if let Err(e) = crate::db::repositories::audit_log::append(
        pool,
        "fn",
        fiscal_number,
        DPS_LIVE_CHECK_EVENT,
        crate::db::models::enums::Severity::Info,
        actor,
        Some(&payload),
    )
    .await
    {
        tracing::error!(target: "prro::dps_probe", error = %e, "could not record a DPS live check");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transports::dps::dto::StatusSnapshot;

    fn down() -> DpsError {
        DpsError::Transport("connection refused".into())
    }

    fn refused() -> DpsError {
        DpsError::Server {
            code: -2,
            message: "the server says no".into(),
        }
    }

    fn status_ok() -> Result<StatusSnapshot, DpsError> {
        Ok(StatusSnapshot {
            open_shift: false,
            online: true,
            last_signer: String::new(),
        })
    }

    fn report(
        status: Result<StatusSnapshot, DpsError>,
        tip: ServerTip,
        operators: Result<Vec<DpsOperator>, DpsError>,
    ) -> ProbeReport {
        ProbeReport {
            facts: LiveFacts {
                status,
                tip,
                local_tip: Ok(None),
                pool: None,
            },
            operators,
            keys: Vec::new(),
        }
    }

    /// "Did any request reach the tax service": ONE answer of the three is enough (each of
    /// the three in turn, the other two connection failures); an error the server returned is
    /// an answer too; only three connection failures mean unreachable.
    #[test]
    fn reachable_when_any_one_request_got_an_answer() {
        let doc = || ServerTip::Doc {
            id: "7000000001".into(),
            data_sign_len: 0,
            chain_mac: Ok(None),
        };
        let cases = [
            (
                "only statusRro answered",
                report(status_ok(), ServerTip::Failed(down()), Err(down())),
                true,
            ),
            (
                "only lastChk answered, with a document",
                report(Err(down()), doc(), Err(down())),
                true,
            ),
            (
                "only lastChk answered, no document",
                report(Err(down()), ServerTip::NotFound, Err(down())),
                true,
            ),
            (
                "only infoRro answered",
                report(Err(down()), ServerTip::Failed(down()), Ok(Vec::new())),
                true,
            ),
            (
                "statusRro refused by the server, the rest unreachable",
                report(Err(refused()), ServerTip::Failed(down()), Err(down())),
                true,
            ),
            (
                "lastChk refused by the server, the rest unreachable",
                report(Err(down()), ServerTip::Failed(refused()), Err(down())),
                true,
            ),
            (
                "infoRro refused by the server, the rest unreachable",
                report(Err(down()), ServerTip::Failed(down()), Err(refused())),
                true,
            ),
            (
                "no connection at all",
                report(Err(down()), ServerTip::Failed(down()), Err(down())),
                false,
            ),
        ];
        for (case, r, want) in cases {
            assert_eq!(r.reachable(), want, "{case}");
        }
    }
}
