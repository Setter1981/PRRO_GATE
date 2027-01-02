//! Operator actions that change the LEDGER — one implementation, every entry.
//!
//! The actions: `reset-stop-mode`, `recheck-tip`, `recheck-document`, `check-held`, `resolve-operator-pending`,
//! `resume-delivery`, `retry-delivery`, `go-offline`, `go-online`, `request-offline-codes`, `adopt-register`,
//! `check-registration`, `deregister`, and the READ-ONLY
//! `check-before-deregistration` (writes nothing, sends no document). Each is run by
//! [`ActionRunner::execute`] and by nothing else:
//!
//! - **the admin page** (its "Обслуговування" page) — inside the running service, through
//!   [`ActionRunner::run_in_service`], actor [`crate::admin_ui::AUDIT_ACTOR`];
//! - **the command line while the service runs** — `prro admin <command>` sends the request
//!   to the service's control channel ([`crate::runtime::control`]), which runs it the same
//!   way, actor `None` (the command line's, as it always was);
//! - **the command line while the service is stopped** — [`run_command`] boots the app
//!   itself (the singleton lock: nobody else is on the database) and calls the same
//!   [`ActionRunner::execute`];
//! - **the developer's collector** — `go-offline` only, by its answer to a report
//!   (`offline_sync::collector_wish`): inside the running service, actor `collector`, with two
//!   checks of its own before the action's.
//!
//! Same checks, same refusals, same audit rows in all of them; the outcome is printed by ONE
//! function ([`report`]) — what the command line prints is what the channel answers.
//!
//! **One writer per register (invariant #2).** Inside the service every action runs under the
//! register's write lease ([`crate::App::acquire_fn_gate`]) — the lease every sale, the
//! held-send resolver, the online convergence, the auto-Z and the offline-code request take —
//! so it never interleaves with a write of the same register. The lease is a
//! `tokio::sync::Mutex`, not a database transaction: the actions' wire calls (`lastChk`, the
//! offline-code request) run under it but outside every write transaction (invariant #1), as
//! they always did. `check-held`, `request-offline-codes`, `check-registration` and `deregister`
//! take the lease inside their own cores (`App::resolve_held_for_fn`, `OfflineCodeReplenishService`,
//! `services::registration_check`). The lease is taken only
//! for a register the database knows (the lease map is never pruned — a name from a request
//! must not grow it); an unknown register is refused by the action's own first check, before
//! anything is written.
//!
//! **A caller that goes away does not cut an action short.** [`ActionRunner::run_in_service`]
//! runs the action in its own task: a browser closing its tab or the command line being
//! interrupted leaves the action to finish (or to refuse) exactly as it would have.

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::admin::{
    self, AdminError, AdoptRegisterOutcome, CheckHeldOutcome, GoOfflineOutcome, GoOnlineOutcome,
    RecheckTipOutcome, ReplenishOutcome, ResetOutcome, ResolveOutcome,
};
use crate::db::models::ids::DocumentId;
use crate::db::repositories::delivery_reservation::{OperatorResolution, ReservationId};
use crate::runtime::bindings::{BindingsRegistry, RegistryHandle};
use crate::services::offline_sync::auto_entry::{DpsReachability, TcpReachability};
use crate::services::offline_sync::{auto_replenish, offline_hold};
use crate::transports::dps::dto::CheckSignBlob;
use crate::App;

/// The audit event recorded for every action run inside the service (from the admin page or
/// through the control channel): who asked, through which entry, and how it ended.
pub const OPERATOR_ACTION_EVENT: &str = "OPERATOR_ACTION";

/// The address `request-offline-codes` uses with the service stopped when `--host` is not
/// given (unchanged from before; with the service running, the service asks with the
/// register's own key and address).
pub const LEGACY_CODES_HOST: &str = "https://cabinet.tax.gov.ua:9443";

// ───────────────────────────── the request ─────────────────────────────

/// A ledger action as the command line (and the admin page) puts it: the command's own
/// arguments, not yet checked. It is also the control channel's request body (JSON, the
/// `command` field names the action as the command line does).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ActionRequest {
    ResetStopMode {
        fiscal_number: String,
        reason: String,
    },
    RecheckTip {
        fiscal_number: String,
    },
    /// «Перевірити в ДПС ще раз»: a document the `SENT` probe sent to manual reconciliation goes
    /// back to `SENT` and the same probe asks once more; nothing is sent
    /// (`services::reconciliation::document_recheck`).
    RecheckDocument {
        fiscal_number: String,
        /// The document's id, 32 hex characters.
        document_id: String,
    },
    CheckHeld {
        fiscal_number: String,
    },
    ResolveOperatorPending {
        fiscal_number: String,
        reservation_id: String,
        resolution: String,
        #[serde(default)]
        accepted_fiscal_number: Option<String>,
        #[serde(default)]
        mac_seed: Option<String>,
    },
    /// After the operator's ruling on the held document of an offline drain's stop:
    /// the register's shifts back to their states before the stop
    /// (`services::reconciliation::delivery_resume`).
    ResumeDelivery {
        fiscal_number: String,
    },
    /// «Передати ще раз»: an offline document the drain holds, or an online one held after a lost
    /// answer, the tax service not holding it, sent once more — the same stored bytes
    /// (`services::reconciliation::delivery_retry`).
    RetryDelivery {
        fiscal_number: String,
    },
    GoOffline {
        fiscal_number: String,
        reason: String,
        /// `--for`, seconds: the register is held offline for so long, whatever the tax service
        /// answers (`offline_sync::offline_hold`); `0` — not held.
        #[serde(default = "default_hold_s")]
        for_s: u32,
    },
    GoOnline {
        fiscal_number: String,
        reason: String,
    },
    RequestOfflineCodes {
        fiscal_number: String,
        #[serde(default)]
        size: Option<u32>,
        di: u32,
    },
    AdoptRegister {
        fiscal_number: String,
        /// `--next-z-number`, as typed (checked by [`ActionRequest::parse`]).
        #[serde(default)]
        next_z_number: Option<String>,
        /// `--dry-run`: every check and the verdict, nothing written.
        #[serde(default)]
        dry_run: bool,
        /// `--resume-after-other-program`: the operator's consent to adopt a register that
        /// issued documents here (the admin page: «Прийняти касу заново» and its confirmation).
        #[serde(default)]
        resume_after_other_program: bool,
    },
    /// READ-ONLY: may the register be taken off the tax service's books
    /// (`services::reconciliation::deregistration_check`)? Nothing is written, no document sent.
    CheckBeforeDeregistration {
        fiscal_number: String,
    },
    /// «Перевірити реєстрацію каси»: does the tax service still hold the register? The question the
    /// service asks on its own schedule, put now (`services::registration_check`). It never ends a
    /// register: that is [`Self::Deregister`].
    CheckRegistration {
        fiscal_number: String,
    },
    /// A person confirms that the tax service no longer holds the register: it is finished here for
    /// good (`services::registration_check::deregister`).
    Deregister {
        fiscal_number: String,
        /// `--i-am-sure` (the page: the register's number typed in). Without it nothing is done.
        #[serde(default)]
        i_am_sure: bool,
    },
}

/// A go-offline that names no term (a command line older than the term).
fn default_hold_s() -> u32 {
    crate::services::offline_sync::offline_hold::DEFAULT_S
}

impl ActionRequest {
    /// The command's name, as typed after `prro admin`.
    pub fn command(&self) -> &'static str {
        match self {
            Self::ResetStopMode { .. } => "reset-stop-mode",
            Self::RecheckTip { .. } => "recheck-tip",
            Self::RecheckDocument { .. } => "recheck-document",
            Self::CheckHeld { .. } => "check-held",
            Self::ResolveOperatorPending { .. } => "resolve-operator-pending",
            Self::ResumeDelivery { .. } => "resume-delivery",
            Self::RetryDelivery { .. } => "retry-delivery",
            Self::GoOffline { .. } => "go-offline",
            Self::GoOnline { .. } => "go-online",
            Self::RequestOfflineCodes { .. } => "request-offline-codes",
            Self::AdoptRegister { .. } => "adopt-register",
            Self::CheckBeforeDeregistration { .. } => "check-before-deregistration",
            Self::CheckRegistration { .. } => "check-registration",
            Self::Deregister { .. } => "deregister",
        }
    }

    pub fn fiscal_number(&self) -> &str {
        match self {
            Self::ResetStopMode { fiscal_number, .. }
            | Self::RecheckTip { fiscal_number }
            | Self::RecheckDocument { fiscal_number, .. }
            | Self::CheckHeld { fiscal_number }
            | Self::ResolveOperatorPending { fiscal_number, .. }
            | Self::ResumeDelivery { fiscal_number }
            | Self::RetryDelivery { fiscal_number }
            | Self::GoOffline { fiscal_number, .. }
            | Self::GoOnline { fiscal_number, .. }
            | Self::RequestOfflineCodes { fiscal_number, .. }
            | Self::AdoptRegister { fiscal_number, .. }
            | Self::CheckBeforeDeregistration { fiscal_number }
            | Self::CheckRegistration { fiscal_number }
            | Self::Deregister { fiscal_number, .. } => fiscal_number,
        }
    }

    /// Check the arguments: the typed action, or the usage error the command line prints
    /// (exit 64). Nothing is read or written.
    pub fn parse(&self) -> Result<OperatorAction, String> {
        Ok(match self.clone() {
            Self::ResetStopMode {
                fiscal_number,
                reason,
            } => OperatorAction::ResetStopMode {
                fiscal_number,
                reason,
            },
            Self::RecheckTip { fiscal_number } => OperatorAction::RecheckTip { fiscal_number },
            Self::RecheckDocument {
                fiscal_number,
                document_id,
            } => OperatorAction::RecheckDocument {
                fiscal_number,
                document_id: DocumentId::from_bytes(parse_hex_fixed::<16>(
                    &document_id,
                    "--document",
                )?),
            },
            Self::CheckHeld { fiscal_number } => OperatorAction::CheckHeld { fiscal_number },
            Self::ResolveOperatorPending {
                fiscal_number,
                reservation_id,
                resolution,
                accepted_fiscal_number,
                mac_seed,
            } => OperatorAction::ResolveOperatorPending {
                fiscal_number,
                reservation_id: parse_hex_fixed::<16>(&reservation_id, "--reservation-id")?,
                resolution: build_operator_resolution(
                    &resolution,
                    accepted_fiscal_number.as_deref(),
                    mac_seed.as_deref(),
                )?,
            },
            Self::ResumeDelivery { fiscal_number } => {
                OperatorAction::ResumeDelivery { fiscal_number }
            }
            Self::RetryDelivery { fiscal_number } => {
                OperatorAction::RetryDelivery { fiscal_number }
            }
            Self::GoOffline {
                fiscal_number,
                reason,
                for_s,
            } => OperatorAction::GoOffline {
                fiscal_number,
                reason,
                for_s,
            },
            Self::GoOnline {
                fiscal_number,
                reason,
            } => OperatorAction::GoOnline {
                fiscal_number,
                reason,
            },
            Self::RequestOfflineCodes {
                fiscal_number,
                size,
                di,
            } => OperatorAction::RequestOfflineCodes {
                fiscal_number,
                size,
                di,
            },
            Self::AdoptRegister {
                fiscal_number,
                next_z_number,
                dry_run,
                resume_after_other_program,
            } => OperatorAction::AdoptRegister {
                fiscal_number,
                next_z_number: parse_next_z_number(next_z_number.as_deref())?,
                dry_run,
                resume_after_other_program,
            },
            Self::CheckBeforeDeregistration { fiscal_number } => {
                OperatorAction::CheckBeforeDeregistration { fiscal_number }
            }
            Self::CheckRegistration { fiscal_number } => {
                OperatorAction::CheckRegistration { fiscal_number }
            }
            Self::Deregister {
                fiscal_number,
                i_am_sure,
            } => {
                if !i_am_sure {
                    return Err(
                        "this cannot be undone: the register never issues a document here again; \
                         repeat the command with --i-am-sure"
                            .to_string(),
                    );
                }
                OperatorAction::Deregister { fiscal_number }
            }
        })
    }
}

/// `--next-z-number`: a whole number, 1 or more; absent or blank → `None`.
fn parse_next_z_number(value: Option<&str>) -> Result<Option<u32>, String> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) => match v.parse::<u32>() {
            Ok(n) if n >= 1 => Ok(Some(n)),
            _ => Err(format!(
                "--next-z-number must be a whole number, 1 or more (got {v:?})"
            )),
        },
    }
}

/// Parse an exact-length hex string into `[u8; N]` (N bytes ⇒ 2·N hex characters).
pub fn parse_hex_fixed<const N: usize>(s: &str, what: &str) -> Result<[u8; N], String> {
    let s = s.trim();
    if !s.is_ascii() {
        return Err(format!("{what} contains a non-hex character"));
    }
    if s.len() != N * 2 {
        return Err(format!(
            "{what} must be {} hex characters ({N} bytes), got {}",
            N * 2,
            s.len()
        ));
    }
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
            .map_err(|_| format!("{what} contains a non-hex character"))?;
    }
    Ok(out)
}

/// The typed `OperatorResolution` from the `--resolution` kind + its optional payload.
pub fn build_operator_resolution(
    kind: &str,
    accepted_fiscal_number: Option<&str>,
    mac_seed: Option<&str>,
) -> Result<OperatorResolution, String> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "accepted" => {
            let f = accepted_fiscal_number
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("--resolution accepted requires a non-empty --accepted-fiscal-number")?;
            Ok(OperatorResolution::Accepted {
                fiscal_number: f.to_string(),
            })
        }
        "not-accepted" => Ok(OperatorResolution::NotAccepted),
        "not-accepted-offline" => Ok(OperatorResolution::NotAcceptedOffline),
        "not-accepted-offline-deliver-rest" => {
            Ok(OperatorResolution::NotAcceptedOfflineDeliverRest)
        }
        "mac-reseed" => {
            let hex = mac_seed
                .ok_or("--resolution mac-reseed requires --mac-seed (64 hex characters)")?;
            let seed = parse_hex_fixed::<32>(hex, "--mac-seed")?;
            Ok(OperatorResolution::MacReseed { seed })
        }
        other => Err(format!(
            "unknown --resolution {other:?} (expected: accepted | not-accepted | \
             not-accepted-offline | not-accepted-offline-deliver-rest | mac-reseed)"
        )),
    }
}

/// A checked ledger action.
#[derive(Debug, Clone)]
pub enum OperatorAction {
    ResetStopMode {
        fiscal_number: String,
        reason: String,
    },
    RecheckTip {
        fiscal_number: String,
    },
    RecheckDocument {
        fiscal_number: String,
        document_id: DocumentId,
    },
    CheckHeld {
        fiscal_number: String,
    },
    ResolveOperatorPending {
        fiscal_number: String,
        reservation_id: ReservationId,
        resolution: OperatorResolution,
    },
    ResumeDelivery {
        fiscal_number: String,
    },
    RetryDelivery {
        fiscal_number: String,
    },
    GoOffline {
        fiscal_number: String,
        reason: String,
        /// How long the register is held offline, seconds; `0` — not held.
        for_s: u32,
    },
    GoOnline {
        fiscal_number: String,
        reason: String,
    },
    RequestOfflineCodes {
        fiscal_number: String,
        size: Option<u32>,
        di: u32,
    },
    AdoptRegister {
        fiscal_number: String,
        next_z_number: Option<u32>,
        dry_run: bool,
        /// The consent to adopt a register WITH history here (`--resume-after-other-program`).
        resume_after_other_program: bool,
    },
    /// READ-ONLY: may the register be taken off the tax service's books?
    CheckBeforeDeregistration {
        fiscal_number: String,
    },
    CheckRegistration {
        fiscal_number: String,
    },
    /// A person's own; the consent was checked by [`ActionRequest::parse`].
    Deregister {
        fiscal_number: String,
    },
}

impl OperatorAction {
    /// An action that rules on what the register sent, or lets it go on after a stop: refused while
    /// the tax service's "not registered" waits for its confirmation
    /// ([`AdminError::RegistrationNotConfirmed`]).
    fn needs_confirmed_registration(&self) -> bool {
        match self {
            Self::ResetStopMode { .. }
            | Self::ResolveOperatorPending { .. }
            | Self::ResumeDelivery { .. }
            | Self::RetryDelivery { .. } => true,
            Self::RecheckTip { .. }
            | Self::RecheckDocument { .. }
            | Self::CheckHeld { .. }
            | Self::GoOffline { .. }
            | Self::GoOnline { .. }
            | Self::RequestOfflineCodes { .. }
            | Self::AdoptRegister { .. }
            | Self::CheckBeforeDeregistration { .. }
            | Self::CheckRegistration { .. }
            | Self::Deregister { .. } => false,
        }
    }

    /// An action that writes nothing at all (`adopt-register --dry-run`,
    /// `check-before-deregistration`): run without the `OPERATOR_ACTION` row an action run inside
    /// the service otherwise leaves.
    pub fn writes_nothing(&self) -> bool {
        matches!(
            self,
            Self::AdoptRegister { dry_run: true, .. } | Self::CheckBeforeDeregistration { .. }
        )
    }

    pub fn command(&self) -> &'static str {
        match self {
            Self::ResetStopMode { .. } => "reset-stop-mode",
            Self::RecheckTip { .. } => "recheck-tip",
            Self::RecheckDocument { .. } => "recheck-document",
            Self::CheckHeld { .. } => "check-held",
            Self::ResolveOperatorPending { .. } => "resolve-operator-pending",
            Self::ResumeDelivery { .. } => "resume-delivery",
            Self::RetryDelivery { .. } => "retry-delivery",
            Self::GoOffline { .. } => "go-offline",
            Self::GoOnline { .. } => "go-online",
            Self::RequestOfflineCodes { .. } => "request-offline-codes",
            Self::AdoptRegister { .. } => "adopt-register",
            Self::CheckBeforeDeregistration { .. } => "check-before-deregistration",
            Self::CheckRegistration { .. } => "check-registration",
            Self::Deregister { .. } => "deregister",
        }
    }

    pub fn fiscal_number(&self) -> &str {
        match self {
            Self::ResetStopMode { fiscal_number, .. }
            | Self::RecheckTip { fiscal_number }
            | Self::RecheckDocument { fiscal_number, .. }
            | Self::CheckHeld { fiscal_number }
            | Self::ResolveOperatorPending { fiscal_number, .. }
            | Self::ResumeDelivery { fiscal_number }
            | Self::RetryDelivery { fiscal_number }
            | Self::GoOffline { fiscal_number, .. }
            | Self::GoOnline { fiscal_number, .. }
            | Self::RequestOfflineCodes { fiscal_number, .. }
            | Self::AdoptRegister { fiscal_number, .. }
            | Self::CheckBeforeDeregistration { fiscal_number }
            | Self::CheckRegistration { fiscal_number }
            | Self::Deregister { fiscal_number } => fiscal_number,
        }
    }
}

// ───────────────────────────── the outcome ─────────────────────────────

/// What a successful action did.
#[derive(Debug)]
pub enum ActionOutcome {
    StopModeReset(ResetOutcome),
    TipRechecked(RecheckTipOutcome),
    /// `recheck-document`: the question was put once more, or left to the offline delivery; what it
    /// came to.
    DocumentRechecked(crate::services::reconciliation::document_recheck::Rechecked),
    HeldChecked(CheckHeldOutcome),
    PendingResolved(ResolveOutcome),
    /// `resume-delivery`: the register's shifts back to their states before the drain's stop.
    DeliveryResumed(crate::services::reconciliation::delivery_resume::Resumed),
    /// `retry-delivery`: the held document accepted with the tax service's id (sent once more, or
    /// found already there), then delivery resumed (an offline one) or the document confirmed to
    /// the end (an online one).
    DeliveryRetried(crate::services::reconciliation::delivery_retry::Retried),
    WentOffline(GoOfflineOutcome),
    WentOnline(GoOnlineOutcome),
    CodesRequested(ReplenishOutcome),
    RegisterAdopted(AdoptRegisterOutcome),
    /// `check-before-deregistration`: every line and the verdict; nothing was written.
    DeregistrationChecked(crate::services::reconciliation::deregistration_check::Checked),
    /// `check-registration`: what the tax service said of the register, and what followed.
    RegistrationChecked {
        fiscal_number: String,
        verdict: crate::services::registration_check::Verdict,
    },
    /// `deregister`: the register is finished here; what it left undelivered.
    Deregistered {
        fiscal_number: String,
        undelivered: usize,
    },
}

/// What the command line prints for an action, and its exit code — the control channel's
/// answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionReport {
    pub exit_code: i32,
    pub stdout: Vec<String>,
    pub stderr: Vec<String>,
}

impl ActionReport {
    /// A usage error: exit 64, nothing done.
    pub fn usage(command: &str, message: &str) -> Self {
        Self {
            exit_code: 64,
            stdout: Vec::new(),
            stderr: vec![format!("prro admin {command}: {message}")],
        }
    }

    /// Print it (stdout, then stderr), as the command line always has.
    pub fn print(&self) {
        for line in &self.stdout {
            println!("{line}");
        }
        for line in &self.stderr {
            eprintln!("{line}");
        }
    }
}

/// What `prro admin <command>` prints for `result` — byte for byte what each command printed
/// before the actions moved here.
pub fn report(command: &str, result: &Result<ActionOutcome, AdminError>) -> ActionReport {
    use crate::db::repositories::fiscal_documents::ProbeEscalation;
    use crate::services::reconciliation::document_recheck::{
        RecheckVerdict, SECOND_RECEIPT_WARNING,
    };
    use crate::services::reconciliation::held_resolution::{
        own_request_stands_before, HeldOutcome, HeldRefusal,
    };
    let ok = |lines: Vec<String>| ActionReport {
        exit_code: 0,
        stdout: lines,
        stderr: Vec::new(),
    };
    let outcome = match result {
        Ok(o) => o,
        Err(err) => {
            return ActionReport {
                exit_code: err.exit_code(),
                stdout: Vec::new(),
                stderr: vec![format!("prro admin {command}: {err}")],
            }
        }
    };
    match outcome {
        ActionOutcome::StopModeReset(o) => ok(vec![format!(
            "ADMIN_STOP_MODE_RESET OK fiscal_number={} mode_after={} docs_reset_count={}",
            o.fiscal_number, o.mode_after, o.docs_reset_count
        )]),
        ActionOutcome::TipRechecked(RecheckTipOutcome::Lifted {
            fiscal_number,
            expected_server_fiscal_no,
            dps_last_chk_id,
            matched_by,
            mode_after,
        }) => ok(vec![format!(
            "ADMIN_RECHECK_TIP OK fiscal_number={fiscal_number} \
             expected_server_fiscal_no={expected_server_fiscal_no} \
             dps_last_chk_id={dps_last_chk_id} matched_by={matched_by} \
             mode_after={mode_after}"
        )]),
        ActionOutcome::TipRechecked(RecheckTipOutcome::Kept {
            fiscal_number,
            expected_server_fiscal_no,
            dps_last_chk_id,
        }) => ActionReport {
            // EX_DATAERR: the tax service's tip does not match the ledger.
            exit_code: 65,
            stdout: vec![format!(
                "ADMIN_RECHECK_TIP KEPT fiscal_number={fiscal_number} \
                 expected_server_fiscal_no={expected_server_fiscal_no} \
                 dps_last_chk_id={dps_last_chk_id} — the tax service's latest check is \
                 not our tip; the register stays BLOCKED"
            )],
            stderr: Vec::new(),
        },
        ActionOutcome::DocumentRechecked(o) => {
            let line = |word: &str, tail: String| {
                format!(
                    "ADMIN_RECHECK_DOCUMENT {word} fiscal_number={} lnd={} server_fiscal_no={} {tail}",
                    o.fiscal_number,
                    o.lnd,
                    o.server_fiscal_no.as_deref().unwrap_or("-")
                )
            };
            match &o.verdict {
                RecheckVerdict::Confirmed { state } => {
                    let mut lines = vec![line(
                        "CONFIRMED",
                        format!("document_state={}", state.as_str()),
                    )];
                    if o.may_be_a_second_receipt() {
                        lines.push(SECOND_RECEIPT_WARNING.to_string());
                    }
                    ok(lines)
                }
                RecheckVerdict::NotYet(why) => ok(vec![line(
                    "NOT_YET",
                    format!(
                        "document_state=SENT reason={} — {}; the gateway asks again by itself",
                        why.as_str(),
                        why.message()
                    ),
                )]),
                RecheckVerdict::NotConfirmed(why) => ActionReport {
                    // EX_DATAERR: the tax service does not show the document.
                    exit_code: 65,
                    stdout: vec![line(
                        "NOT_CONFIRMED",
                        match why {
                            ProbeEscalation::Mismatch { named: Some(id) } => format!(
                                "dps_last_chk_id={id} — the tax service's latest check is not this \
                                 document"
                            ),
                            ProbeEscalation::Mismatch { named: None } => {
                                "dps_last_chk_id=- — the tax service named no document".to_string()
                            }
                            ProbeEscalation::NotFound => "dps_last_chk_id=- — the tax service did \
                                 not find the document; the register is stopped"
                                .to_string(),
                        } + "; the document stays in manual reconciliation",
                    )],
                    stderr: Vec::new(),
                },
            }
        }
        ActionOutcome::HeldChecked(CheckHeldOutcome::NothingHeld { fiscal_number }) => {
            ok(vec![format!(
                "ADMIN_CHECK_HELD NOTHING_HELD fiscal_number={fiscal_number}"
            )])
        }
        ActionOutcome::HeldChecked(CheckHeldOutcome::Ran {
            fiscal_number,
            resolution,
        }) => match &resolution.outcome {
            HeldOutcome::Accepted {
                server_fiscal_no,
                document_state,
            } => ok(vec![format!(
                "ADMIN_CHECK_HELD ACCEPTED fiscal_number={fiscal_number} \
                 lnd={} server_fiscal_no={server_fiscal_no} \
                 document_state={document_state}",
                resolution.evidence.lnd
            )]),
            HeldOutcome::Refused {
                refusal: HeldRefusal::BehindOwnRequest,
            } => ok(vec![format!(
                "ADMIN_CHECK_HELD REFUSED fiscal_number={fiscal_number} lnd={} \
                 document_state=REJECTED — the tax service did not register it: it holds this \
                 register's own request for offline codes (its answer was lost) before it; the \
                 register is out of the stop, make the receipt again",
                resolution.evidence.lnd
            )]),
            other => ActionReport {
                exit_code: 65,
                stdout: vec![format!(
                    "ADMIN_CHECK_HELD KEPT fiscal_number={fiscal_number} lnd={} \
                     probe={:?} outcome={other:?} wire_attempts={}/{} last_resend={} — the \
                     hold stays for the operator{}",
                    resolution.evidence.lnd,
                    resolution.evidence.verdict,
                    resolution.wire_attempts,
                    crate::services::reconciliation::held_resolution::HELD_RESEND_MAX_WIRE_ATTEMPTS,
                    resolution.last_resend_verdict.as_deref().unwrap_or("none"),
                    match other {
                        HeldOutcome::Kept(reason) => own_request_stands_before(reason),
                        _ => None,
                    }
                    .map(|said| format!(": {}", said.en))
                    .unwrap_or_default()
                )],
                stderr: Vec::new(),
            },
        },
        ActionOutcome::PendingResolved(o) => {
            let mut r = ok(vec![format!(
                "ADMIN_RESOLVE_OPERATOR_PENDING OK fiscal_number={} reservation_id={} \
                 applied={} mode_target={} seed_advanced={} server_fiscal_no={} \
                 cancelled_cohort={} orphaned_shift_escalated={} \
                 document_state_after={}",
                o.fiscal_number,
                o.reservation_id_hex,
                o.applied,
                o.mode_target,
                o.seed_advanced,
                o.server_fiscal_no.as_deref().unwrap_or("-"),
                o.cancelled_cohort_count,
                o.orphaned_shift_escalated,
                o.document_state_after.as_deref().unwrap_or("-"),
            )]);
            if o.kept_tail_count > 0 {
                r.stdout.push(format!(
                    "ADMIN_RESOLVE_OPERATOR_PENDING KEPT fiscal_number={} documents={} — the \
                     offline documents behind it stay to be delivered; the service re-chains them \
                     before it sends the first one",
                    o.fiscal_number, o.kept_tail_count
                ));
            }
            if o.accepted_but_unconfirmed() {
                r.stderr.push(
                    "prro admin resolve-operator-pending: the accepted document could \
                     not be confirmed with the tax service now; the service confirms \
                     it once it runs"
                        .to_string(),
                );
            }
            // bd `PRRO_GATE-frt` — the ruling's post-step; the ruling itself stands (exit 0).
            resume_lines(
                &mut r,
                "resolve-operator-pending",
                o.delivery_resume.as_ref(),
            );
            r
        }
        ActionOutcome::DeliveryResumed(resumed) => ok(vec![resumed.report_line()]),
        ActionOutcome::DeliveryRetried(retried) => {
            let mut r = ok(vec![retried.report_line()]);
            if retried.accepted_but_unconfirmed() {
                r.stderr.push(
                    "prro admin retry-delivery: the accepted document could not be confirmed \
                     with the tax service now; the service confirms it once it runs"
                        .to_string(),
                );
            }
            resume_lines(&mut r, "retry-delivery", retried.delivery_resume.as_ref());
            r
        }
        ActionOutcome::WentOffline(o) => {
            let mut lines = vec![format!(
                "ADMIN_GO_OFFLINE OK fiscal_number={} offline_session_id={}",
                o.fiscal_number, o.offline_session_id
            )];
            if o.hold_for_s > 0 {
                lines.push(format!(
                    "ADMIN_GO_OFFLINE HELD for_s={}{} — then the service asks the tax service \
                     again and goes online by itself; earlier: prro admin go-online, or when an \
                     offline limit or the codes run out",
                    o.hold_for_s,
                    if o.hold_replaced {
                        " (the register was offline and held already: the term is replaced)"
                    } else {
                        ""
                    }
                ));
            }
            ok(lines)
        }
        ActionOutcome::WentOnline(o) => ok(vec![format!(
            "ADMIN_GO_ONLINE OK fiscal_number={}",
            o.fiscal_number
        )]),
        ActionOutcome::CodesRequested(o) => ok(vec![
            // Echo request_xml for audit (no secrets; FN/TN are public).
            format!("ADMIN_REQUEST_OFFLINE_CODES request_xml={}", o.request_xml),
            format!(
                "ADMIN_REQUEST_OFFLINE_CODES OK \
                 fiscal_number={} tax_number={} \
                 codes_received={} inserted={} deduped={} \
                 new_seed_hex={}",
                o.fiscal_number,
                o.tax_number,
                o.codes_received,
                o.inserted,
                o.deduped,
                o.new_seed_hex,
            ),
        ]),
        ActionOutcome::RegisterAdopted(AdoptRegisterOutcome::Adopted {
            fiscal_number,
            adopted,
            codes_after,
        }) => {
            use crate::services::write_path::types::hex_encode_lower as hex;
            let mut lines = vec![format!(
                "ADMIN_ADOPT_REGISTER OK fiscal_number={fiscal_number} dps_last_chk_id={} \
                 tip={} adopted_seed={} previous_seed={} witness_written={} \
                 next_z_report_number={} z_source={}",
                adopted.dps_last_chk_id,
                adopted.tip_kind,
                hex(&adopted.adopted_seed),
                adopted
                    .previous_seed
                    .map(|s| hex(&s))
                    .unwrap_or_else(|| "-".to_string()),
                adopted.witness_written,
                adopted.z_after,
                adopted.z_source,
            )];
            if let Some(differs) = &adopted.taxpayer_differs {
                lines.push(format!("ADMIN_ADOPT_REGISTER NOTE {}", differs.message()));
            }
            if let Some(history) = &adopted.history {
                lines.push(format!(
                    "ADMIN_ADOPT_REGISTER NOTE {}; the history here is kept as it is{}",
                    history.sentence(),
                    if adopted.block_lifted {
                        "; the start's tip-check block is lifted: BLOCKED → ONLINE"
                    } else {
                        ""
                    }
                ));
            }
            if let Some(words) = codes_after_adoption_words(
                adopted.offline_codes_dropped.as_ref(),
                codes_after.as_ref(),
            ) {
                lines.push(format!("ADMIN_ADOPT_REGISTER NOTE {}", words.command_line));
            }
            ok(lines)
        }
        ActionOutcome::RegisterAdopted(AdoptRegisterOutcome::AlreadyInStep {
            fiscal_number,
            dps_last_chk_id,
            z_raised,
        }) => ok(vec![match z_raised {
            None => format!(
                "ADMIN_ADOPT_REGISTER ALREADY_IN_STEP fiscal_number={fiscal_number} \
                 dps_last_chk_id={dps_last_chk_id} — the chain already continues from the tax \
                 service's latest document; nothing was changed"
            ),
            Some(z) => format!(
                "ADMIN_ADOPT_REGISTER ALREADY_IN_STEP fiscal_number={fiscal_number} \
                 dps_last_chk_id={dps_last_chk_id} next_z_report_number={} (raised from {}, \
                 z_source={}) — the chain already continues from the tax service's latest \
                 document; only the Z number was raised",
                z.after, z.before, z.source
            ),
        }]),
        ActionOutcome::RegisterAdopted(AdoptRegisterOutcome::Genesis {
            fiscal_number,
            z_raised,
        }) => ok(vec![match z_raised {
            None => format!(
                "ADMIN_ADOPT_REGISTER GENESIS fiscal_number={fiscal_number} — the tax service \
                 holds no document of this register; nothing to adopt"
            ),
            Some(z) => format!(
                "ADMIN_ADOPT_REGISTER GENESIS fiscal_number={fiscal_number} \
                 next_z_report_number={} (raised from {}, z_source={}) — the tax service holds \
                 no document of this register; only the Z number was raised",
                z.after, z.before, z.source
            ),
        }]),
        ActionOutcome::RegisterAdopted(AdoptRegisterOutcome::DryRun {
            fiscal_number,
            endpoint,
            report,
        }) => dry_run_report(fiscal_number, endpoint.as_deref(), report),
        ActionOutcome::DeregistrationChecked(checked) => deregistration_report(checked),
        ActionOutcome::RegistrationChecked {
            fiscal_number,
            verdict,
        } => registration_report(fiscal_number, verdict),
        ActionOutcome::Deregistered {
            fiscal_number,
            undelivered,
        } => ok(vec![format!(
            "ADMIN_DEREGISTER DEREGISTERED fiscal_number={fiscal_number} \
             undelivered_documents={undelivered} — {}",
            crate::services::deregistered::REFUSAL
        )]),
    }
}

/// `check-registration`: exit 0 — registered; 65 — the tax service says the register is not; 75 —
/// it gave no answer that says.
fn registration_report(
    fiscal_number: &str,
    verdict: &crate::services::registration_check::Verdict,
) -> ActionReport {
    use crate::services::registration_check::Verdict;
    let (exit_code, line) = match verdict {
        Verdict::Registered { lifted_to } => (
            0,
            format!(
                "REGISTERED fiscal_number={fiscal_number} mode_after={}",
                lifted_to.map_or("unchanged", |mode| mode.as_str())
            ),
        ),
        Verdict::Suspected {
            mode,
            confirm_in_secs,
        } => (
            65,
            format!(
                "NOT_CONFIRMED fiscal_number={fiscal_number} mode={} confirm_in_secs={} — the tax \
                 service answered that the register is not registered; nothing is sent there until \
                 it says it is, meanwhile the register may work offline (`prro admin go-offline`); \
                 the service asks again by itself and never ends the register: a person may, after \
                 that time (`prro admin deregister`)",
                mode.as_str(),
                confirm_in_secs
            ),
        ),
        Verdict::Deregistered { undelivered } => (
            65,
            format!(
                "DEREGISTERED fiscal_number={fiscal_number} undelivered_documents={undelivered} — \
                 {}",
                crate::services::deregistered::REFUSAL
            ),
        ),
        Verdict::SaysNothing { why } => (
            75,
            format!(
                "NO_ANSWER fiscal_number={fiscal_number} — nothing is concluded and nothing was \
                 changed: {why}"
            ),
        ),
        // `ActionRunner::execute` answers these two with a refusal.
        Verdict::AlreadyDeregistered | Verdict::NoNodeState => {
            (65, format!("REFUSED fiscal_number={fiscal_number}"))
        }
    };
    ActionReport {
        exit_code,
        stdout: vec![format!("ADMIN_CHECK_REGISTRATION {line}")],
        stderr: Vec::new(),
    }
}

/// The register's offline codes after an adoption, for both entrances.
pub(crate) struct CodesWords {
    pub(crate) command_line: String,
    pub(crate) page: String,
}

/// The register's offline codes after an adoption, in words: the unused ones it `dropped`, and what
/// the one request for new ones came to (`after`; `None` — not made: the service was stopped). `None`
/// when there is nothing to say: none dropped, none asked for.
pub(crate) fn codes_after_adoption_words(
    dropped: Option<&crate::services::reconciliation::adopt::DroppedCodes>,
    after: Option<&auto_replenish::Outcome>,
) -> Option<CodesWords> {
    use auto_replenish::{Failure, Outcome, Why};
    const COMMAND: &str = "prro admin request-offline-codes";
    const BUTTON: &str = "«Запросити офлайн-коди»";
    let by_hand = |en: &str, uk: &str| {
        (
            format!("{en}; request them: {COMMAND}"),
            format!("{uk} — запросіть їх ({BUTTON})"),
        )
    };
    let dropped = dropped.filter(|d| d.count > 0);
    let (en, uk) = match after {
        // Nobody asked, by the setting or with the service stopped: the person does.
        None | Some(Outcome::NotAsked(Why::Disabled)) => {
            dropped?;
            (
                format!("request new ones: {COMMAND}"),
                format!("запросіть нові ({BUTTON})"),
            )
        }
        Some(Outcome::Granted { inserted }) => (
            format!("new codes received: {inserted}"),
            format!("отримано нових: {inserted}"),
        ),
        // Settled by the gateway itself: before the next online document, or by the next request.
        Some(Outcome::Failed(Failure::Ambiguous)) => (
            "new ones were asked for, the tax service's answer has not come yet; the gateway finds \
             out by itself and gets the codes once the shift is open"
                .to_string(),
            "нові запитано, але відповіді ДПС ще немає — шлюз з'ясує це сам і отримає коди після \
             відкриття зміни"
                .to_string(),
        ),
        Some(Outcome::Failed(Failure::Refused)) => by_hand(
            "new ones were asked for and the tax service refused",
            "нові запитано, але ДПС відмовила",
        ),
        Some(Outcome::Failed(Failure::ForkSuspected)) => (
            "new ones were asked for and the tax service's chain does not continue ours; the \
             gateway asks for no codes until a later document is accepted"
                .to_string(),
            "нові запитано, але ланцюжок у ДПС не збігається з нашим — шлюз не проситиме кодів, \
             доки ДПС не прийме наступний документ"
                .to_string(),
        ),
        Some(Outcome::NotAsked(Why::EnoughCodes)) => (
            "no new ones were asked for: the register has enough".to_string(),
            "нових не запитано: у каси їх достатньо".to_string(),
        ),
        Some(Outcome::NotAsked(Why::RegisterOfflineDisabled)) => (
            "no new ones were asked for: offline work is off for the register".to_string(),
            "нових не запитано: офлайн-роботу для каси вимкнено".to_string(),
        ),
        Some(Outcome::NotAsked(Why::Stopped | Why::PendingClear)) => (
            "no new ones were asked for: the outcome of an earlier request is not known yet"
                .to_string(),
            "нових не запитано: чим закінчився попередній запит, ще не відомо".to_string(),
        ),
        Some(Outcome::NotAsked(Why::RegistrationNotConfirmed)) => (
            "no new ones were asked for: the tax service says the register is not registered"
                .to_string(),
            "нових не запитано: ДПС відповіла, що касу не зареєстровано".to_string(),
        ),
        Some(Outcome::NotAsked(
            Why::NotOnline
            | Why::ShiftNotOpened
            | Why::UndrainedBacklog
            | Why::DocumentInFlight
            | Why::LedgerHasDocuments
            | Why::NotSaidToBeNew,
        )) => by_hand(
            "no new ones were asked for: the register was busy",
            "нових не запитано: каса була зайнята",
        ),
        Some(Outcome::NotAsked(
            Why::BatchNotAboveThreshold | Why::DeadCodesFillTheRequest,
        )) => (
            "no new ones were asked for: one request cannot bring them above the register's \
             minimum"
                .to_string(),
            "нових не запитано: одним запитом не отримати більше, ніж мінімум каси".to_string(),
        ),
        Some(Outcome::Unreachable) => by_hand(
            "no new ones were asked for: no connection to the tax service",
            "нових не запитано: немає зв'язку з ДПС",
        ),
        Some(
            Outcome::Resting
            | Outcome::NotReady
            | Outcome::Failed(Failure::Skipped | Failure::Local),
        ) => by_hand(
            "no new ones were received: the request could not be made",
            "нових не отримано: запит зробити не вдалося",
        ),
    };
    Some(match dropped {
        Some(d) => CodesWords {
            command_line: format!(
                "{} unused offline codes dropped (first {}, last {}) — the other program may hold \
                 the same ones; {en}",
                d.count,
                d.first.as_deref().unwrap_or("-"),
                d.last.as_deref().unwrap_or("-"),
            ),
            page: format!(
                "Невикористані офлайн-коди ({}) вилучено — інша програма могла отримати ті самі: \
                 {uk}.",
                d.count
            ),
        },
        None => CodesWords {
            command_line: format!("offline codes: {en}"),
            page: format!("Офлайн-коди: {uk}."),
        },
    })
}

/// The lines of the resume that follows a ruling or an acceptance (bd `PRRO_GATE-frt`): its report
/// line, or why delivery was not resumed — the ruling stands either way (exit 0).
fn resume_lines(
    r: &mut ActionReport,
    command: &str,
    resume: Option<&crate::services::reconciliation::delivery_resume::DeliveryResumeOutcome>,
) {
    use crate::services::reconciliation::delivery_resume::DeliveryResumeOutcome;
    match resume {
        None => {}
        Some(DeliveryResumeOutcome::Resumed(resumed)) => r.stdout.push(resumed.report_line()),
        Some(DeliveryResumeOutcome::Refused(refusal)) => r.stderr.push(format!(
            "prro admin {command}: delivery not resumed ({}): {}",
            refusal.code(),
            refusal.message()
        )),
        Some(DeliveryResumeOutcome::Failed(why)) => r.stderr.push(format!(
            "prro admin {command}: delivery not resumed ({why}) — the ruling stands; run prro \
             admin resume-delivery"
        )),
    }
}

/// What `prro admin check-before-deregistration` prints: the address asked, one line per check,
/// the verdict, then — last — what the gateway does not know. Exit 0 — can be deregistered; 65 —
/// not yet; 75 / 77 — the tax service could not be asked.
fn deregistration_report(
    checked: &crate::services::reconciliation::deregistration_check::Checked,
) -> ActionReport {
    use crate::services::reconciliation::deregistration_check::{Outcome, Verdict, NOT_KNOWN};
    const TAG: &str = "ADMIN_CHECK_BEFORE_DEREGISTRATION";
    let mut lines = vec![format!(
        "{TAG} fiscal_number={} endpoint={} — read-only: nothing is written, no document is sent",
        checked.fiscal_number,
        checked.endpoint.as_deref().unwrap_or("unknown")
    )];
    for line in &checked.report.lines {
        let name = line.check.name();
        lines.push(match &line.outcome {
            Outcome::Ok(found) => format!("  {name}: ok — {found}"),
            Outcome::Blocks(blocker) => format!(
                "  {name}: blocks ({}): {}",
                blocker.code(),
                blocker.message()
            ),
            Outcome::NotAnswered(not_asked) => format!(
                "  {name}: not answered ({}): {}",
                not_asked.class.code(),
                not_asked.message()
            ),
            Outcome::NotEvaluated(why) => format!("  {name}: not evaluated — {why}"),
        });
    }
    lines.push(match &checked.report.verdict {
        Verdict::Can => {
            format!(
                "{TAG} VERDICT can be deregistered — everything this gateway issued is delivered"
            )
        }
        Verdict::NotYet(blocking) => format!(
            "{TAG} VERDICT NOT yet — blocking: {}",
            blocking
                .iter()
                .map(|c| c.name())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Verdict::NotKnown(not_asked) => format!(
            "{TAG} VERDICT not known — the tax service could not be asked ({})",
            not_asked.class.code()
        ),
    });
    lines.push(format!("{TAG} NOTE {NOT_KNOWN}"));
    ActionReport {
        exit_code: checked.report.exit_code(),
        stdout: lines,
        stderr: Vec::new(),
    }
}

/// What `prro admin adopt-register --dry-run` prints: one line per check, then the verdict;
/// the exit code is the real run's for that verdict.
fn dry_run_report(
    fiscal_number: &str,
    endpoint: Option<&str>,
    report: &crate::services::reconciliation::adopt::DryRun,
) -> ActionReport {
    use crate::services::reconciliation::adopt::{CheckOutcome, DryRunVerdict};
    let mut lines = vec![format!(
        "ADMIN_ADOPT_REGISTER DRY_RUN fiscal_number={fiscal_number} endpoint={} — nothing is \
         written",
        endpoint.unwrap_or("unknown")
    )];
    for check in &report.checks {
        lines.push(match &check.outcome {
            CheckOutcome::Ok(found) => format!("  {}: ok — {found}", check.check),
            CheckOutcome::Note(note) => format!("  {}: note — {note}", check.check),
            CheckOutcome::WouldRefuse(refusal) => format!(
                "  {}: would refuse ({}): {}",
                check.check,
                refusal.code(),
                refusal.message()
            ),
            CheckOutcome::NotAnswered(not_asked) => format!(
                "  {}: not answered ({}): {}",
                check.check,
                not_asked.class.code(),
                not_asked.message()
            ),
            CheckOutcome::NotEvaluated(why) => format!("  {}: not evaluated — {why}", check.check),
        });
    }
    lines.push(format!(
        "ADMIN_ADOPT_REGISTER DRY_RUN VERDICT {}",
        match (&report.verdict, &report.history) {
            (DryRunVerdict::WouldAdopt, None) => "would adopt".to_string(),
            (DryRunVerdict::WouldAdopt, Some(history)) => {
                format!("would adopt ({})", history.sentence())
            }
            (DryRunVerdict::AlreadyInStep, None) => "already in step".to_string(),
            (DryRunVerdict::AlreadyInStep, Some(history)) => format!(
                "already in step — the tax service's latest document ({}) is ours; nothing to \
                 adopt",
                history.tax_service_last.as_deref().unwrap_or("unknown")
            ),
            (DryRunVerdict::Genesis, _) => "genesis".to_string(),
            (DryRunVerdict::WouldRefuse(codes), _) => {
                format!("would refuse: {}", codes.join(", "))
            }
            (DryRunVerdict::NotAnswered(not_asked), _) => {
                format!("not answered ({})", not_asked.class.code())
            }
        }
    ));
    ActionReport {
        exit_code: report.exit_code(),
        stdout: lines,
        stderr: Vec::new(),
    }
}

// ───────────────────────────── the runner ─────────────────────────────

/// Where an action finds the register's key and tax-service channel.
enum Registers {
    /// The service's registry in force.
    Live(RegistryHandle),
    /// The command line with the service stopped: loaded when an action first needs it,
    /// exactly as the service loads it (`admin::load_register`).
    OnDemand,
}

/// Runs the ledger actions — THE implementation (module docs).
pub struct ActionRunner {
    app: App,
    registers: Registers,
    /// Actions running inside the service right now ([`ActionRunner::running_counter`]): a
    /// self-update is never installed while one runs (`update::decision`).
    running: Arc<std::sync::atomic::AtomicUsize>,
    /// The clock the offline time limits are judged by (go-offline's monthly limit): system
    /// UTC; tests inject a fixed one ([`ActionRunner::with_clock`]).
    clock: Arc<dyn crate::services::time_budget::Clock>,
}

/// Counts one running action for as long as it lives.
struct RunningAction(Arc<std::sync::atomic::AtomicUsize>);

impl RunningAction {
    fn start(counter: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(Arc::clone(counter))
    }
}

impl Drop for RunningAction {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Which entry asked, inside the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// The admin page.
    AdminPage,
    /// `prro admin <command>` through the control channel.
    ControlChannel,
    /// The developer's collector, by its answer to a report
    /// (`offline_sync::collector_wish`): go-offline only.
    Collector,
}

impl Entry {
    /// The actor the action's own audit rows carry.
    pub fn actor(self) -> Option<&'static str> {
        match self {
            Entry::AdminPage => Some(crate::admin_ui::AUDIT_ACTOR),
            Entry::ControlChannel => None,
            Entry::Collector => Some(crate::services::offline_sync::offline_hold::BY_COLLECTOR),
        }
    }

    fn via(self) -> &'static str {
        match self {
            Entry::AdminPage => "admin_ui",
            Entry::ControlChannel => "control_channel",
            Entry::Collector => "collector",
        }
    }
}

impl ActionRunner {
    /// The running service's runner: its app and its registry in force.
    pub fn in_service(app: App, registry: RegistryHandle) -> Self {
        Self {
            app,
            registers: Registers::Live(registry),
            running: Arc::default(),
            clock: Arc::new(crate::services::time_budget::SystemClock),
        }
    }

    /// The command line's runner with the service stopped (`app` booted by the command, which
    /// holds the singleton lock).
    pub fn command_line(app: App) -> Self {
        Self {
            app,
            registers: Registers::OnDemand,
            running: Arc::default(),
            clock: Arc::new(crate::services::time_budget::SystemClock),
        }
    }

    /// The same runner judging the offline time limits by `clock` (tests).
    pub fn with_clock(mut self, clock: Arc<dyn crate::services::time_budget::Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn app(&self) -> &App {
        &self.app
    }

    /// The hold of an ordered offline that stands on the register now, as the return probe finds
    /// it (`offline_hold::shown`). Changes nothing.
    pub(crate) async fn standing_hold(
        &self,
        fiscal_number: &str,
    ) -> anyhow::Result<Option<offline_hold::Hold>> {
        offline_hold::shown(
            self.app.db(),
            self.app.offline_holds(),
            self.clock.as_ref(),
            self.app.config().offline.enforcement_toggles(),
            fiscal_number,
        )
        .await
    }

    /// The collector's "return online" (`offline_hold::end_for_collector`; the caller holds the
    /// register's lease): a person's standing hold is returned and stays.
    pub(crate) async fn end_hold_for_collector(
        &self,
        fiscal_number: &str,
    ) -> anyhow::Result<Option<offline_hold::Hold>> {
        offline_hold::end_for_collector(
            self.app.db(),
            self.app.offline_holds(),
            self.clock.as_ref(),
            self.app.config().offline.enforcement_toggles(),
            fiscal_number,
        )
        .await
    }

    /// The count of actions running inside the service right now (through
    /// [`Self::run_in_service`]) — for a probe that must not hold the runner (and through it
    /// the app): `update::controller::ServiceProbe`.
    pub fn running_counter(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        Arc::clone(&self.running)
    }

    /// Whether an action would find the register's cashier key loaded, without loading one: the
    /// service's registry in force. The command line's own runner loads it when an action needs it.
    pub fn key_loaded(&self, fiscal_number: &str) -> bool {
        match &self.registers {
            Registers::OnDemand => true,
            Registers::Live(handle) => handle.current().get(fiscal_number).is_some(),
        }
    }

    /// The register's bindings and a fresh `fn_sign`, as the service has them.
    async fn register(
        &self,
        fiscal_number: &str,
    ) -> Result<(Arc<BindingsRegistry>, CheckSignBlob), AdminError> {
        match &self.registers {
            Registers::OnDemand => admin::load_register(&self.app, fiscal_number).await,
            Registers::Live(handle) => {
                // The same first refusal the command line gives an unknown register.
                let known = crate::db::repositories::fiscal_number_config::get(
                    self.app.db(),
                    fiscal_number,
                )
                .await
                .map_err(|e| AdminError::Infrastructure(format!("list registers: {e}")))?;
                if known.is_none() {
                    return Err(AdminError::FiscalNumberNotInConfig(
                        fiscal_number.to_string(),
                    ));
                }
                let registry = handle.current();
                let binding = registry
                    .get(fiscal_number)
                    .ok_or_else(|| AdminError::NoOperatorKey(fiscal_number.to_string()))?;
                let fn_sign = crate::runtime::key_loader::build_fn_sign(
                    &binding.sign_ctx.session,
                    fiscal_number,
                )
                .map_err(|e| AdminError::Infrastructure(format!("fn_sign build failed: {e:?}")))?;
                Ok((registry, fn_sign))
            }
        }
    }

    /// The register's write lease — for a register the database knows (module docs).
    async fn lease(
        &self,
        fiscal_number: &str,
    ) -> Result<Option<tokio::sync::OwnedMutexGuard<()>>, AdminError> {
        if register_known(self.app.db(), fiscal_number).await? {
            Ok(Some(self.app.acquire_fn_gate(fiscal_number).await))
        } else {
            Ok(None)
        }
    }

    /// The lease of an action that changes something: under it the register is not deregistered.
    async fn lease_to_change(
        &self,
        fiscal_number: &str,
    ) -> Result<Option<tokio::sync::OwnedMutexGuard<()>>, AdminError> {
        let lease = self.lease(fiscal_number).await?;
        self.refuse_deregistered(fiscal_number).await?;
        Ok(lease)
    }

    /// [`AdminError::RegisterDeregistered`] for a register the tax service no longer holds.
    async fn refuse_deregistered(&self, fiscal_number: &str) -> Result<(), AdminError> {
        let gone =
            crate::services::deregistered::is_deregistered(self.app.db(), fiscal_number).await;
        match gone.map_err(|e| AdminError::Infrastructure(format!("read node_state: {e}")))? {
            true => Err(AdminError::RegisterDeregistered(fiscal_number.to_string())),
            false => Ok(()),
        }
    }

    /// The lease of an action of [`OperatorAction::needs_confirmed_registration`].
    async fn lease_to_rule(
        &self,
        fiscal_number: &str,
    ) -> Result<Option<tokio::sync::OwnedMutexGuard<()>>, AdminError> {
        let lease = self.lease_to_change(fiscal_number).await?;
        self.refuse_unconfirmed_registration(fiscal_number).await?;
        Ok(lease)
    }

    /// [`AdminError::RegistrationNotConfirmed`] while a suspicion stands, in any mode.
    async fn refuse_unconfirmed_registration(&self, fiscal_number: &str) -> Result<(), AdminError> {
        let stands =
            crate::services::registration_check::suspicion_stands(self.app.db(), fiscal_number)
                .await;
        match stands.map_err(|e| AdminError::Infrastructure(format!("read audit_log: {e}")))? {
            true => Err(AdminError::RegistrationNotConfirmed(
                fiscal_number.to_string(),
            )),
            false => Ok(()),
        }
    }

    /// «Передати ще раз» over the refused END of the session being delivered
    /// (`delivery_retry::make_the_end_again`); `None` — no END of the register is refused. It is a
    /// drain, so it runs under the App's reconcile mutex, taken before the register's lease as
    /// everywhere.
    async fn make_the_end_again(
        &self,
        fiscal_number: &str,
        view: &crate::services::reconciliation::RuntimeView<'_>,
        actor: Option<&str>,
    ) -> Result<Option<crate::services::reconciliation::delivery_retry::Retried>, AdminError> {
        let pool = self.app.db();
        let refused =
            crate::services::register_health::offline_session_end_refused(pool, fiscal_number)
                .await
                .map_err(|e| AdminError::Infrastructure(format!("read the session's END: {e}")))?;
        if refused.is_none() {
            return Ok(None);
        }
        let (recon_guard, _lease) = self.app.deregistration_gates(fiscal_number).await;
        self.refuse_deregistered(fiscal_number).await?;
        self.refuse_unconfirmed_registration(fiscal_number).await?;
        let watched = self.app.watch_registration(fiscal_number, view.dps);
        crate::services::reconciliation::delivery_retry::make_the_end_again(
            &recon_guard,
            pool,
            &view.through(&watched),
            fiscal_number,
            actor,
            self.clock.as_ref(),
        )
        .await
        .map_err(|e| admin::delivery_retry_error(fiscal_number, e))
    }

    /// The one request for offline codes after an adoption, inside the running service
    /// (`auto_replenish::ask_once_after_adoption`). The caller has given the register's lease back.
    async fn ask_codes_after_adoption(
        &self,
        registry: &BindingsRegistry,
        fiscal_number: &str,
    ) -> auto_replenish::Outcome {
        let Some(binding) = registry.get(fiscal_number) else {
            return auto_replenish::Outcome::NotReady;
        };
        let own = registry
            .endpoint_of(fiscal_number)
            .and_then(TcpReachability::for_endpoint);
        auto_replenish::ask_once_after_adoption(
            &self.app,
            binding.dps.as_ref(),
            &binding.sign_ctx,
            own.as_ref().map(|probe| probe as &dyn DpsReachability),
            &self.app.config().offline.auto_replenish(),
            fiscal_number,
        )
        .await
    }

    /// Run `action`, its own audit rows carrying `actor`. THE implementation of every ledger
    /// action (module docs).
    pub async fn execute(
        &self,
        action: &OperatorAction,
        actor: Option<&str>,
    ) -> Result<ActionOutcome, AdminError> {
        let pool = self.app.db();
        // Asked first, so that such a register is refused by this name whatever else is missing
        // (its key, its channel), and once more under the lease (`lease_to_change`).
        if !action.writes_nothing() {
            self.refuse_deregistered(action.fiscal_number()).await?;
        }
        // The same, and once more under the lease (`lease_to_rule`).
        if action.needs_confirmed_registration() {
            self.refuse_unconfirmed_registration(action.fiscal_number())
                .await?;
        }
        match action {
            OperatorAction::ResetStopMode {
                fiscal_number,
                reason,
            } => {
                let _lease = self.lease_to_rule(fiscal_number).await?;
                admin::reset_stop_mode_by(pool, fiscal_number, reason, actor)
                    .await
                    .map(ActionOutcome::StopModeReset)
            }
            OperatorAction::GoOffline {
                fiscal_number,
                reason,
                for_s,
            } => {
                let _lease = self.lease_to_change(fiscal_number).await?;
                // No offline entry the register could issue nothing in: an empty pool is refused
                // here, for both entrances, before anything is written.
                admin::refuse_go_offline_without_codes(pool, fiscal_number, reason).await?;
                // Past an enforced monthly limit offline work is refused, for both entrances,
                // by the automatic entry's own predicate, before anything is written. After the
                // codes check — the automatic entry's order: no usable code is refused for the
                // codes whatever the month says.
                admin::refuse_go_offline_past_month_limit(
                    pool,
                    self.clock.as_ref(),
                    self.app.config().offline.enforcement_toggles(),
                    fiscal_number,
                    reason,
                )
                .await?;
                let standing = self.standing_hold(fiscal_number).await.map_err(|e| {
                    AdminError::Infrastructure(format!("read the offline hold: {e:#}"))
                })?;
                let went = admin::go_offline_by(
                    pool,
                    fiscal_number,
                    reason,
                    actor,
                    self.clock.as_ref(),
                    *for_s,
                    standing,
                )
                .await?;
                // The term just given is counted from now, not from the probe's next look. Done
                // already: a look that fails here is only a later start of the count.
                if let Err(e) = self.standing_hold(fiscal_number).await {
                    tracing::warn!(target: "prro::offline", fiscal_number, error = %e, "the hold just given could not be read");
                }
                Ok(ActionOutcome::WentOffline(went))
            }
            OperatorAction::GoOnline {
                fiscal_number,
                reason,
            } => {
                let _lease = self.lease_to_change(fiscal_number).await?;
                admin::go_online_by(pool, fiscal_number, reason, actor)
                    .await
                    .map(ActionOutcome::WentOnline)
            }
            OperatorAction::RecheckTip { fiscal_number } => {
                let (registry, fn_sign) = self.register(fiscal_number).await?;
                let binding = registry
                    .get(fiscal_number)
                    .ok_or_else(|| AdminError::NoOperatorKey(fiscal_number.to_string()))?;
                let _lease = self.lease_to_change(fiscal_number).await?;
                // A code request that left without an outcome on record becomes a lost answer first
                // (bd PRRO_GATE-ch3j): the recheck's answer may settle it, and the mark below follows
                // the ledger, where the intent alone is not an ambiguity. Not written → refused here,
                // nothing asked, the mark as it was.
                crate::services::offline_sync::offline_code_replenish::a_dead_request_is_a_lost_answer(
                    pool,
                    fiscal_number,
                )
                .await
                .map_err(|e| AdminError::Infrastructure(format!("recheck-tip: {e}")))?;
                let rechecked = admin::recheck_tip_by(
                    pool,
                    fiscal_number,
                    binding.dps.as_ref(),
                    &fn_sign,
                    actor,
                )
                .await;
                // The recheck settles a lost code-request answer with its own `lastChk` (it holds
                // the pool, not the App): the register's mark follows the ledger here.
                crate::services::offline_sync::offline_code_replenish::mark_from_the_ledger(
                    pool,
                    self.app.unsettled_codes(),
                    fiscal_number,
                )
                .await;
                rechecked.map(ActionOutcome::TipRechecked)
            }
            OperatorAction::RecheckDocument {
                fiscal_number,
                document_id,
            } => {
                let (registry, fn_sign) = self.register(fiscal_number).await?;
                let binding = registry
                    .get(fiscal_number)
                    .ok_or_else(|| AdminError::NoOperatorKey(fiscal_number.to_string()))?;
                let view = crate::services::reconciliation::RuntimeView {
                    dps: binding.dps.as_ref(),
                    signing_ctx: &binding.sign_ctx,
                    fn_sign: &fn_sign,
                };
                // Its `lastChk` runs under the lease, outside every write transaction.
                let _lease = self.lease_to_change(fiscal_number).await?;
                admin::recheck_document_by(pool, &view, fiscal_number, *document_id, actor)
                    .await
                    .map(ActionOutcome::DocumentRechecked)
            }
            OperatorAction::AdoptRegister {
                fiscal_number,
                next_z_number,
                dry_run,
                resume_after_other_program,
            } => {
                let opts = crate::services::reconciliation::adopt::AdoptOptions {
                    next_z_number: *next_z_number,
                    resume_after_other_program: *resume_after_other_program,
                };
                let (registry, fn_sign) = self.register(fiscal_number).await?;
                let binding = registry
                    .get(fiscal_number)
                    .ok_or_else(|| AdminError::NoOperatorKey(fiscal_number.to_string()))?;
                let tax = crate::services::reconciliation::adopt::TaxService {
                    dps: binding.dps.as_ref(),
                    fn_sign: &fn_sign,
                    endpoint: registry.endpoint_of(fiscal_number),
                };
                // Both tax-service calls run under the lease, outside every write transaction
                // (the dry run too: what it reports is not moved by a sale meanwhile).
                let lease = if *dry_run {
                    self.lease(fiscal_number).await?
                } else {
                    self.lease_to_change(fiscal_number).await?
                };
                let mut done = if *dry_run {
                    admin::dry_run_adopt_register_with(pool, fiscal_number, tax, opts).await
                } else {
                    admin::adopt_register_with(pool, fiscal_number, tax, actor, opts).await
                }?;
                // The one request for codes takes the lease itself.
                drop(lease);
                if let (Registers::Live(_), AdoptRegisterOutcome::Adopted { codes_after, .. }) =
                    (&self.registers, &mut done)
                {
                    *codes_after = Some(
                        Box::pin(self.ask_codes_after_adoption(&registry, fiscal_number)).await,
                    );
                }
                Ok(ActionOutcome::RegisterAdopted(done))
            }
            OperatorAction::CheckHeld { fiscal_number } => {
                let (registry, fn_sign) = self.register(fiscal_number).await?;
                let binding = registry
                    .get(fiscal_number)
                    .ok_or_else(|| AdminError::NoOperatorKey(fiscal_number.to_string()))?;
                let view = crate::services::reconciliation::RuntimeView {
                    dps: binding.dps.as_ref(),
                    signing_ctx: &binding.sign_ctx,
                    fn_sign: &fn_sign,
                };
                // Takes the register's lease itself, as the service's held-probe loop does.
                let held = self
                    .app
                    .resolve_held_for_fn(fiscal_number, &view)
                    .await
                    .map_err(|e| AdminError::Infrastructure(format!("check-held: {e}")))?;
                Ok(ActionOutcome::HeldChecked(match held {
                    None => CheckHeldOutcome::NothingHeld {
                        fiscal_number: fiscal_number.clone(),
                    },
                    Some(resolution) => CheckHeldOutcome::Ran {
                        fiscal_number: fiscal_number.clone(),
                        resolution,
                    },
                }))
            }
            OperatorAction::ResolveOperatorPending {
                fiscal_number,
                reservation_id,
                resolution,
            } => {
                let _lease = self.lease_to_rule(fiscal_number).await?;
                let accepted = matches!(resolution, OperatorResolution::Accepted { .. });
                // bd `PRRO_GATE-frt` part 2, `PRRO_GATE-dv7n` — a ruling is checked with the tax
                // service BEFORE it is stored, under the lease, outside any write transaction;
                // one that may not go through is refused here and nothing is changed: a register
                // selling offline over the hold goes on selling.
                self.check_ruling(fiscal_number, *reservation_id, resolution, actor)
                    .await?;
                restore_stop_for_operator(pool, fiscal_number).await?;
                let mut outcome = admin::resolve_operator_pending_by(
                    pool,
                    fiscal_number,
                    *reservation_id,
                    resolution.clone(),
                    actor,
                )
                .await?;
                // bd `PRRO_GATE-6bj` step 2 — after an `Accepted` ruling, the SAME convergence the
                // automatic resolver runs, still under the lease, with the register's own key and
                // address. The ruling is committed either way: if the register cannot be reached
                // now the document stays `SENT`, `document_state_after` stays `None`, and the
                // service's convergence tick picks it up.
                if accepted {
                    outcome.document_state_after = self
                        .converge_accepted(
                            "resolve-operator-pending",
                            fiscal_number,
                            *reservation_id,
                        )
                        .await;
                }
                Ok(ActionOutcome::PendingResolved(outcome))
            }
            OperatorAction::ResumeDelivery { fiscal_number } => {
                let _lease = self.lease_to_rule(fiscal_number).await?;
                admin::resume_delivery_by(pool, fiscal_number, actor, self.clock.as_ref())
                    .await
                    .map(ActionOutcome::DeliveryResumed)
            }
            OperatorAction::RetryDelivery { fiscal_number } => {
                // bd `PRRO_GATE-frt` part 3 — «Передати ще раз», with the register's own key and
                // address; its `lastChk` and its re-send run under the lease, outside every write
                // transaction (invariant #1).
                let (registry, fn_sign) = self.register(fiscal_number).await?;
                let binding = registry
                    .get(fiscal_number)
                    .ok_or_else(|| AdminError::NoOperatorKey(fiscal_number.to_string()))?;
                let view = crate::services::reconciliation::RuntimeView {
                    dps: binding.dps.as_ref(),
                    signing_ctx: &binding.sign_ctx,
                    fn_sign: &fn_sign,
                };
                let ended = Box::pin(self.make_the_end_again(fiscal_number, &view, actor)).await?;
                if let Some(ended) = ended {
                    return Ok(ActionOutcome::DeliveryRetried(ended));
                }
                let _lease = self.lease_to_rule(fiscal_number).await?;
                restore_stop_for_operator(pool, fiscal_number).await?;
                let mut retried = admin::retry_delivery_by(
                    pool,
                    &self
                        .app
                        .watch_registration(fiscal_number, binding.dps.as_ref()),
                    &fn_sign,
                    fiscal_number,
                    actor,
                    self.clock.as_ref(),
                )
                .await?;
                // An online document: what the automatic resolver does after its own acceptance —
                // on to `ACK` under the lease, before the register trades again. The acceptance is
                // committed either way (as for a ruling, above).
                if retried.online {
                    retried.document_state_after = self
                        .converge_accepted("retry-delivery", fiscal_number, retried.reservation_id)
                        .await;
                }
                Ok(ActionOutcome::DeliveryRetried(retried))
            }
            OperatorAction::RequestOfflineCodes {
                fiscal_number,
                size,
                di,
            } => {
                use crate::services::offline_sync::offline_code_replenish::{
                    OfflineCodeReplenishService, RequestedBy,
                };
                let (tax_number, max_offline_codes) =
                    admin::lookup_fn_config_for_replenish(pool, fiscal_number).await?;
                let general = self.app.config().offline.auto_replenish();
                let size = admin::resolve_replenish_size(&general, max_offline_codes, *size);
                let (registry, _fn_sign) = self.register(fiscal_number).await?;
                let binding = registry
                    .get(fiscal_number)
                    .ok_or_else(|| AdminError::NoOperatorKey(fiscal_number.to_string()))?;
                // Takes the register's lease itself (invariant #2), as the automatic request does.
                let summary = OfflineCodeReplenishService::replenish_signed_by(
                    &self.app,
                    binding.dps.as_ref(),
                    &binding.sign_ctx,
                    fiscal_number,
                    &tax_number,
                    *di,
                    size,
                    RequestedBy::Operator,
                )
                .await
                .map_err(admin::replenish_error)?;
                Ok(ActionOutcome::CodesRequested(admin::replenish_outcome(
                    fiscal_number,
                    tax_number,
                    summary,
                )))
            }
            OperatorAction::CheckBeforeDeregistration { fiscal_number } => {
                use crate::services::reconciliation::adopt::TaxService;
                use crate::services::reconciliation::deregistration_check::{check, Checked};
                // The register and its key, found as every action finds them: an unknown register
                // is refused here; the address is the routing's (a test register is asked at its
                // test address only). No loaded key is not a refusal — it is the check's first
                // line, and the tax service is not asked.
                let register = match self.register(fiscal_number).await {
                    Ok(register) => Some(register),
                    Err(AdminError::NoOperatorKey(_)) => None,
                    Err(e) => return Err(e),
                };
                let tax = register.as_ref().and_then(|(registry, fn_sign)| {
                    registry.get(fiscal_number).map(|binding| TaxService {
                        dps: binding.dps.as_ref(),
                        fn_sign,
                        endpoint: registry.endpoint_of(fiscal_number),
                    })
                });
                // Read and asked under the lease (a sale does not move what it reports), the
                // two questions outside every transaction; nothing is written.
                let _lease = self.lease(fiscal_number).await?;
                let report = check(pool, fiscal_number, tax).await.map_err(|e| {
                    AdminError::Infrastructure(format!("check-before-deregistration: {e:#}"))
                })?;
                Ok(ActionOutcome::DeregistrationChecked(Checked {
                    fiscal_number: fiscal_number.clone(),
                    endpoint: tax.and_then(|t| t.endpoint).map(str::to_string),
                    report,
                }))
            }
            OperatorAction::CheckRegistration { fiscal_number } => {
                use crate::services::registration_check::{check, AskedBy, Verdict};
                let (registry, fn_sign) = self.register(fiscal_number).await?;
                let binding = registry
                    .get(fiscal_number)
                    .ok_or_else(|| AdminError::NoOperatorKey(fiscal_number.to_string()))?;
                let view = crate::services::reconciliation::RuntimeView {
                    dps: binding.dps.as_ref(),
                    signing_ctx: &binding.sign_ctx,
                    fn_sign: &fn_sign,
                };
                // Takes both gates itself, after the question.
                let verdict = check(&self.app, &view, fiscal_number, AskedBy::Operator, actor)
                    .await
                    .map_err(|e| {
                        AdminError::Infrastructure(format!("check-registration: {e:#}"))
                    })?;
                match verdict {
                    Verdict::AlreadyDeregistered => {
                        Err(AdminError::RegisterDeregistered(fiscal_number.to_string()))
                    }
                    Verdict::NoNodeState => {
                        Err(AdminError::FiscalNumberNotFound(fiscal_number.to_string()))
                    }
                    verdict => Ok(ActionOutcome::RegistrationChecked {
                        fiscal_number: fiscal_number.clone(),
                        verdict,
                    }),
                }
            }
            OperatorAction::Deregister { fiscal_number } => {
                use crate::services::registration_check::{deregister, NotDeregistered};
                let (registry, fn_sign) = self.register(fiscal_number).await?;
                let binding = registry
                    .get(fiscal_number)
                    .ok_or_else(|| AdminError::NoOperatorKey(fiscal_number.to_string()))?;
                let view = crate::services::reconciliation::RuntimeView {
                    dps: binding.dps.as_ref(),
                    signing_ctx: &binding.sign_ctx,
                    fn_sign: &fn_sign,
                };
                // Its own question outside any transaction, then both gates (`deregister`).
                let done = deregister(
                    &self.app,
                    &view,
                    fiscal_number,
                    actor.unwrap_or(offline_hold::BY_CLI),
                )
                .await
                .map_err(|e| AdminError::Infrastructure(format!("deregister: {e:#}")))?;
                match done {
                    Ok(undelivered) => Ok(ActionOutcome::Deregistered {
                        fiscal_number: fiscal_number.clone(),
                        undelivered,
                    }),
                    Err(NotDeregistered::AlreadyDeregistered) => {
                        Err(AdminError::RegisterDeregistered(fiscal_number.clone()))
                    }
                    Err(NotDeregistered::NoNodeState) => {
                        Err(AdminError::FiscalNumberNotFound(fiscal_number.clone()))
                    }
                    Err(refusal) => Err(AdminError::DeregistrationRefused {
                        fiscal_number: fiscal_number.clone(),
                        refusal,
                    }),
                }
            }
        }
    }

    /// The check of a person's ruling (`services::reconciliation::accepted_check`): ask the tax
    /// service about the held document with the register's own key and address; `Ok(())` — the
    /// ruling may go through, or there is nothing to ask about (no such hold, an empty typed
    /// number: the ruling's own transaction refuses it). What the ledger alone refuses is refused
    /// before the question. The caller holds the register's lease; no write transaction is open.
    async fn check_ruling(
        &self,
        fiscal_number: &str,
        reservation_id: ReservationId,
        resolution: &OperatorResolution,
        actor: Option<&str>,
    ) -> Result<(), AdminError> {
        use crate::services::reconciliation::accepted_check::{self, Verdict};
        let typed = match resolution {
            OperatorResolution::MacReseed { .. } => return Ok(()),
            OperatorResolution::Accepted {
                fiscal_number: typed,
            } if typed.is_empty() => return Ok(()),
            OperatorResolution::Accepted {
                fiscal_number: typed,
            } => Some(typed),
            _ => None,
        };
        let pool = self.app.db();
        let infra = |what: &str, e: &dyn std::fmt::Display| {
            AdminError::Infrastructure(format!("ruling check: {what}: {e}"))
        };
        let Some(held) = accepted_check::held_document(pool, fiscal_number, reservation_id)
            .await
            .map_err(|e| infra("read the held document", &e))?
        else {
            return Ok(());
        };
        admin::refuse_ruling_by_the_ledger(pool, fiscal_number, reservation_id, resolution).await?;
        let (registry, fn_sign) = self.register(fiscal_number).await?;
        let binding = registry
            .get(fiscal_number)
            .ok_or_else(|| AdminError::NoOperatorKey(fiscal_number.to_string()))?;
        let verdict = accepted_check::ask(
            pool,
            binding.dps.as_ref(),
            &fn_sign,
            fiscal_number,
            &held,
            resolution,
            actor,
        )
        .await
        .map_err(|e| infra("ask the tax service", &e))?;
        let fiscal_number = fiscal_number.to_string();
        Err(match verdict {
            Verdict::MayRule => return Ok(()),
            Verdict::NotConfirmed { shown, reading } => AdminError::AcceptedNotConfirmed {
                fiscal_number,
                typed: typed.cloned().unwrap_or_default(),
                tax_service_last: shown,
                reading,
            },
            Verdict::TaxServiceHoldsIt { number, later } => AdminError::NotAcceptedButHeld {
                fiscal_number,
                number,
                later,
            },
            Verdict::AnswerBehind { shown, reading } => AdminError::RulingAnswerBehind {
                fiscal_number,
                tax_service_last: shown,
                reading,
            },
            Verdict::Unavailable { reason, reading } if typed.is_some() => {
                AdminError::AcceptedCheckUnavailable {
                    fiscal_number,
                    reason,
                    reading,
                }
            }
            Verdict::Unavailable { reason, reading } => AdminError::RulingCheckUnavailable {
                fiscal_number,
                reason,
                reading,
            },
        })
    }

    /// After `command` accepted the held document of `reservation_id`: the convergence the automatic
    /// resolver runs, with the register's own key and address, under the caller's lease. The
    /// document's state afterwards; `None` — it could not be run (logged; the service's convergence
    /// tick picks the document up).
    async fn converge_accepted(
        &self,
        command: &'static str,
        fiscal_number: &str,
        reservation_id: ReservationId,
    ) -> Option<String> {
        let (registry, fn_sign) = match self.register(fiscal_number).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    fiscal_number,
                    error = %e,
                    "{command}: register not reachable for convergence after Accepted"
                );
                return None;
            }
        };
        let binding = registry.get(fiscal_number)?;
        let view = crate::services::reconciliation::RuntimeView {
            dps: binding.dps.as_ref(),
            signing_ctx: &binding.sign_ctx,
            fn_sign: &fn_sign,
        };
        match crate::services::reconciliation::held_resolution::converge_after_accept_for_reservation(
            self.app.db(),
            &view,
            fiscal_number,
            reservation_id,
        )
        .await
        {
            Ok(state) => Some(state),
            Err(e) => {
                tracing::warn!(
                    fiscal_number,
                    error = %e,
                    "{command}: convergence after Accepted failed"
                );
                None
            }
        }
    }

    /// Inside the service: run `action` in its own task (a caller that goes away does not cut
    /// it short), then record the call ([`OPERATOR_ACTION_EVENT`]). The admin page and the
    /// control channel both come here.
    pub async fn run_in_service(
        self: &Arc<Self>,
        action: OperatorAction,
        entry: Entry,
    ) -> Result<ActionOutcome, AdminError> {
        let command = action.command();
        let fiscal_number = action.fiscal_number().to_string();
        let writes_nothing = action.writes_nothing();
        let result = self.run_unrecorded(action, entry).await;
        // An action that writes nothing (a dry run) leaves no row either.
        if !writes_nothing {
            let exit_code = report(command, &result).exit_code;
            record_call(self.app.db(), entry, command, &fiscal_number, exit_code).await;
        }
        result
    }

    /// [`Self::run_in_service`] without the record of the call — the collector's repeated wish is
    /// recorded only when the answer to it changes (`offline_sync::collector_wish`).
    pub(crate) async fn run_unrecorded(
        self: &Arc<Self>,
        action: OperatorAction,
        entry: Entry,
    ) -> Result<ActionOutcome, AdminError> {
        let me = Arc::clone(self);
        // Counted from before the task starts until it ends — also when its caller has gone.
        let running = RunningAction::start(&self.running);
        tokio::spawn(async move {
            let _running = running;
            me.execute(&action, entry.actor()).await
        })
        .await
        .unwrap_or_else(|e| {
            Err(AdminError::Infrastructure(format!(
                "the action stopped unexpectedly: {e}"
            )))
        })
    }

    /// "Перевірити зв'язок з ДПС" ([`crate::services::dps_probe`]) — READ-ONLY, under the
    /// register's write lease (taken as every action here takes it), refused in the states
    /// [`dps_probe::refusal`] names, given up after `timeout` (the wait for the lease
    /// included), and recorded ([`dps_probe::DPS_LIVE_CHECK_EVENT`]). Runs in its own task: a
    /// caller that goes away neither cuts it short nor loses its audit row.
    ///
    /// [`dps_probe::refusal`]: crate::services::dps_probe::refusal
    /// [`dps_probe::DPS_LIVE_CHECK_EVENT`]: crate::services::dps_probe::DPS_LIVE_CHECK_EVENT
    pub async fn probe_dps(
        self: &Arc<Self>,
        fiscal_number: &str,
        now: chrono::DateTime<chrono::Utc>,
        timeout: std::time::Duration,
        entry: Entry,
    ) -> crate::services::dps_probe::ProbeOutcome {
        use crate::services::dps_probe::{self, ProbeOutcome};
        let me = Arc::clone(self);
        let fiscal_number = fiscal_number.to_string();
        let task = tokio::spawn(async move {
            let outcome =
                match tokio::time::timeout(timeout, me.probe_dps_now(&fiscal_number, now)).await {
                    Ok(outcome) => outcome,
                    Err(_) => ProbeOutcome::TimedOut(timeout),
                };
            dps_probe::record(
                me.app.db(),
                entry.actor(),
                entry.via(),
                &fiscal_number,
                &outcome,
            )
            .await;
            outcome
        });
        task.await.unwrap_or_else(|e| {
            ProbeOutcome::Unavailable(AdminError::Infrastructure(format!(
                "the check stopped unexpectedly: {e}"
            )))
        })
    }

    async fn probe_dps_now(
        &self,
        fiscal_number: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> crate::services::dps_probe::ProbeOutcome {
        use crate::services::dps_probe::{self, ProbeOutcome};
        // The register's key and channel as the service has them (an unknown register or one
        // without a loaded key is refused here, before anything is sent).
        let (registry, fn_sign) = match self.register(fiscal_number).await {
            Ok(r) => r,
            Err(e) => return ProbeOutcome::Unavailable(e),
        };
        let Some(binding) = registry.get(fiscal_number) else {
            return ProbeOutcome::Unavailable(AdminError::NoOperatorKey(fiscal_number.to_string()));
        };
        let _lease = match self.lease(fiscal_number).await {
            Ok(lease) => lease,
            Err(e) => return ProbeOutcome::Unavailable(e),
        };
        match dps_probe::refusal(self.app.db(), fiscal_number).await {
            Ok(Some(why)) => return ProbeOutcome::Refused(why),
            Ok(None) => {}
            Err(e) => {
                return ProbeOutcome::Unavailable(AdminError::Infrastructure(format!(
                    "read the register's state: {e}"
                )))
            }
        }
        let codes = self.app.config().offline.auto_replenish();
        ProbeOutcome::Done(Box::new(
            dps_probe::run(self.app.db(), &codes, binding, &fn_sign, fiscal_number, now).await,
        ))
    }
}

/// Record one call of an action inside the service: an `OPERATOR_ACTION` row with the entry's
/// actor. Best-effort — a failure to record is logged, and does not undo or hide the action.
pub async fn record_call(
    pool: &SqlitePool,
    entry: Entry,
    command: &str,
    fiscal_number: &str,
    exit_code: i32,
) {
    let payload = serde_json::json!({
        "command": command,
        "fiscal_number": fiscal_number,
        "via": entry.via(),
        "exit_code": exit_code,
    });
    if let Err(e) = crate::db::repositories::audit_log::append(
        pool,
        "fn",
        fiscal_number,
        OPERATOR_ACTION_EVENT,
        crate::db::models::enums::Severity::Info,
        entry.actor(),
        Some(&payload.to_string()),
    )
    .await
    {
        tracing::error!(
            target: "prro::operator_actions",
            command,
            error = %e,
            "could not record an operator action"
        );
    }
}

/// Does the database know `fiscal_number` (a register row or a node state)?
async fn register_known(pool: &SqlitePool, fiscal_number: &str) -> Result<bool, AdminError> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM fiscal_number_config WHERE fiscal_number = ?) \
             OR EXISTS(SELECT 1 FROM node_state WHERE fiscal_number = ?)",
    )
    .bind(fiscal_number)
    .bind(fiscal_number)
    .fetch_one(pool)
    .await
    .map_err(|e| AdminError::Infrastructure(format!("look up the register: {e}")))
}

/// bd `PRRO_GATE-e69` step 3 — the operator's paths that need `STOP_MODE` («Передати ще раз»'s
/// T2, the rulings' completion) begin with the classic stop when the register sells offline over
/// a resting drain hold (`drain_interrupt::restore_stop`, under the caller's lease), then run
/// unchanged. «Передати ще раз» refused or unanswered leaves the classic stop; the resolver's next
/// pass interrupts again if the tax service cannot be asked. A ruling comes here only once the tax
/// service's answer lets it through.
async fn restore_stop_for_operator(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> Result<(), AdminError> {
    crate::services::offline_sync::drain_interrupt::restore_stop(pool, fiscal_number, "operator")
        .await
        .map(|_| ())
        .map_err(|e| AdminError::Infrastructure(format!("restore the stop: {e:#}")))
}

// ───────────────────────────── the command line ─────────────────────────────

/// `prro admin <ledger command>`: when a service serves the database, the request goes to
/// its control channel and its answer is the report — the command line never writes the
/// database itself then, and an unreachable channel is an error (exit 69), never a reason to
/// write it anyway. Otherwise the command runs by itself, as before (the singleton lock;
/// another holder refuses it).
///
/// `codes_host` — `request-offline-codes --host`: used only with the service stopped.
pub async fn run_command(
    config_path: &Path,
    request: ActionRequest,
    codes_host: Option<&str>,
) -> ActionReport {
    let command = request.command();
    let action = match request.parse() {
        Ok(a) => a,
        Err(msg) => return ActionReport::usage(command, &msg),
    };
    let cfg = match read_config(config_path) {
        Ok(cfg) => cfg,
        Err(e) => return report(command, &Err(e)),
    };
    use crate::runtime::singleton::{self, Holder};
    match singleton::who_holds(&cfg.database.db_path) {
        Ok(Holder::Service) => {
            if codes_host.is_some() {
                return ActionReport::usage(
                    command,
                    "--host is not used while the service runs: the service asks with the \
                     register's own key and address — run the command without --host",
                );
            }
            match crate::runtime::control::call(&cfg.database.db_path, &request).await {
                Ok(answer) => answer,
                Err(e) if e.maybe_done() => answer_lost(command, &e),
                Err(e) => channel_unreachable(command, &e),
            }
        }
        Ok(Holder::Nobody | Holder::OtherCommand) => {
            run_locally(config_path, cfg, action, codes_host).await
        }
        Err(e) => report(
            command,
            &Err(AdminError::Infrastructure(format!("singleton lock: {e:#}"))),
        ),
    }
}

/// The report when the service runs but its control channel cannot be reached: exit 69
/// (EX_UNAVAILABLE), nothing changed.
pub fn channel_unreachable(command: &str, e: &dyn std::fmt::Display) -> ActionReport {
    ActionReport {
        exit_code: 69,
        stdout: Vec::new(),
        stderr: vec![format!(
            "prro admin {command}: the service is running, but its control channel could not \
             be reached: {e}. Nothing was changed. Try again in a moment, or stop the service \
             and run the command then."
        )],
    }
}

/// The report when the request reached the service but its answer was lost: exit 75
/// (EX_TEMPFAIL) — the action may have been done, so it must be looked up, not repeated blindly.
pub fn answer_lost(command: &str, e: &dyn std::fmt::Display) -> ActionReport {
    ActionReport {
        exit_code: 75,
        stdout: Vec::new(),
        stderr: vec![format!(
            "prro admin {command}: {e}. The service may have done it: look at the register's \
             journal (the admin page, or the audit log) before running the command again."
        )],
    }
}

fn read_config(config_path: &Path) -> Result<crate::config::AppConfig, AdminError> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|e| AdminError::Infrastructure(format!("read config: {e}")))?;
    crate::config::AppConfig::from_toml(&text)
        .map_err(|e| AdminError::Infrastructure(format!("parse config: {e}")))
}

/// The command with the service stopped: boot (the singleton lock) and run.
async fn run_locally(
    config_path: &Path,
    cfg: crate::config::AppConfig,
    action: OperatorAction,
    codes_host: Option<&str>,
) -> ActionReport {
    let command = action.command();
    // `request-offline-codes` with the service stopped keeps its own key source (the
    // `PRRO_LIVE_DPS_JKS_*` variables and `--host`), as before.
    if let OperatorAction::RequestOfflineCodes {
        fiscal_number,
        size,
        di,
    } = &action
    {
        let result = admin::run_request_offline_codes(
            config_path,
            fiscal_number,
            *size,
            codes_host.unwrap_or(LEGACY_CODES_HOST),
            *di,
        )
        .await
        .map(ActionOutcome::CodesRequested);
        return report(command, &result);
    }
    let app = match App::boot(cfg).await {
        Ok(app) => app,
        Err(e) => {
            return report(
                command,
                &Err(AdminError::Infrastructure(format!("App::boot failed: {e}"))),
            )
        }
    };
    let result = ActionRunner::command_line(app).execute(&action, None).await;
    report(command, &result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_round_trips_with_the_command_name() {
        let r = ActionRequest::ResetStopMode {
            fiscal_number: "4000000001".into(),
            reason: "fixed".into(),
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains("\"command\":\"reset-stop-mode\""), "{json}");
        assert_eq!(serde_json::from_str::<ActionRequest>(&json).unwrap(), r);
        assert!(serde_json::from_str::<ActionRequest>(
            r#"{"command":"reset-stop-mode","fiscal_number":"1","reason":"x","extra":1}"#
        )
        .is_err());
        assert!(serde_json::from_str::<ActionRequest>(r#"{"command":"restore-backup"}"#).is_err());
    }

    #[test]
    fn hex_with_a_multibyte_character_is_refused_not_a_panic() {
        assert!(parse_hex_fixed::<2>("é0a", "--x").is_err());
        assert!(parse_hex_fixed::<1>("é", "--x").is_err());
        assert_eq!(parse_hex_fixed::<2>("0aFf", "--x").unwrap(), [0x0a, 0xff]);
    }
}
