//! `prro admin` — administrative operations (operator-only intervention).
//!
//! **M3b W12 Post-Closure Hardening Phase 2a.2 — REC-1 Tier 3 (2026-05-24)**:
//! exposes manual `STOP_MODE` reset path для коли operator inspected an FN
//! that auto-escalated до `STOP_MODE` (50+ consecutive Hold ticks per Tier 2
//! contract в `services/offline_sync/backlog_drain.rs::trigger_tier_2_
//! stop_mode`) і визначив root cause + resolved upstream (наприклад,
//! restored DPS connectivity, rotated expired credentials, deployed contract
//! fix для DPS protocol drift, etc.).
//!
//! ## Operator runbook
//!
//! ```bash
//! prro admin reset-stop-mode \
//!     --config /etc/prro/config.toml \
//!     --fiscal-number 1234567890 \
//!     --reason "DPS network outage resolved 2026-05-24T10:30; verified ping OK"
//! ```
//!
//! Atomic side-effects (one `with_immediate` envelope):
//!
//! 1. CAS `node_state.mode` out of `STOP_MODE` (fail-loud if current mode !=
//!    STOP_MODE — operator wrong-command guard).  The target is the same rule
//!    operator completion uses: `GOING_ONLINE` when the register has an
//!    offline session in `OPENING` / `OPEN` / `DRAINING` (its backlog drain
//!    owns `GOING_ONLINE → ONLINE`), `ONLINE` otherwise (with no session the
//!    drain never runs, so `GOING_ONLINE` would refuse every sale for good).
//! 2. UPDATE `fiscal_documents` SET `consecutive_holds = 0` WHERE
//!    `fiscal_number = ? AND consecutive_holds > 0` (reset all held docs
//!    on FN; next-tick drain re-evaluates fresh).
//! 3. Emit `ADMIN_STOP_MODE_RESET` Severity::Critical audit row з
//!    structured payload: `{fiscal_number, reason, mode_before,
//!    mode_after, docs_reset_count}`.
//!
//! Operator memory `feedback_manual_recon_catastrophe` rationale: Tier 3 is
//! the **operator-decided** escape hatch from Tier 2; auto-escalation to
//! `REQUIRES_MANUAL_RECONCILIATION` is intentionally avoided per pinned
//! "Manual recon = ЧП из ЧП" constraint.  Operator chooses when DPS is
//! healthy enough to resume.  Nothing re-validates connectivity before
//! `ONLINE`: the return-online probe acts only on `OFFLINE` and skips
//! `GOING_ONLINE`; the next send is the check.

use crate::db::repositories::delivery_reservation::{
    CompletionError, CompletionResult, ModeTarget, OperatorResolution, ReservationId,
};
use crate::db::tx::with_immediate;
use crate::services::reconciliation::operator_completion::{
    complete_operator_resolution_as, OperatorCompletionError,
};
use crate::services::reconciliation::tax_answer::Reading;
use sqlx::SqlitePool;
use std::path::Path;
use thiserror::Error;
use zeroize::Zeroizing;

/// Typed errors for admin operations.  Each variant maps to a clear
/// operator-visible exit code (per `exit_code()`).
#[derive(Debug, Error)]
pub enum AdminError {
    /// Config / DB infrastructure failure (read path / migrations / lock).
    #[error("admin: infrastructure: {0}")]
    Infrastructure(String),

    /// FN row not found in `node_state` — operator typo or wrong DB.
    #[error("admin: fiscal_number {0:?} has no node_state row — verify config / FN spelling")]
    FiscalNumberNotFound(String),

    /// CAS guard failed: current `node_state.mode` is NOT `STOP_MODE`.
    /// Operator using wrong command (FN is in different state).  Refuses
    /// to mutate to avoid masking legitimate state.
    #[error(
        "admin: fiscal_number {fiscal_number:?} current mode is {observed_mode:?}, expected STOP_MODE — operator command misuse (FN is not in STOP_MODE; check intended FN or wait until Tier-2 escalation triggers)"
    )]
    NotInStopMode {
        fiscal_number: String,
        observed_mode: String,
    },

    /// B1 re-audit (CRITICAL): `reset_stop_mode` refused because an `OUTCOME_OBSERVED +
    /// PENDING_APPLY` delivery reservation is still unresolved for this FN. Blindly flipping
    /// `STOP_MODE → GOING_ONLINE` would PERMANENTLY BRICK completion: `complete_operator_pending`'s
    /// `WHERE mode='STOP_MODE'` CAS would then match 0 rows forever, the fence would block every
    /// future authorize, and the seed would never advance against an accepted DPS receipt (lost
    /// issuance). The operator must resolve the pending reservation first.
    #[error(
        "admin: fiscal_number {fiscal_number:?} has an unresolved OUTCOME_OBSERVED + PENDING_APPLY \
         reservation — resolve it via `resolve-operator-pending` BEFORE reset-stop-mode (a blind \
         STOP_MODE → GOING_ONLINE flip would permanently brick completion and lose the issuance)"
    )]
    PendingResolutionRequired { fiscal_number: String },

    /// Empty / whitespace-only `--reason` arg.  Forensic accountability
    /// requires explicit human-readable reason для audit_log trail.
    #[error(
        "admin: --reason MUST be a non-empty, non-whitespace description for forensic audit trail"
    )]
    EmptyReason,

    /// W2 add-operator: `--fn` arg references a `fiscal_number` that
    /// does not exist in the main DB's `fiscal_number_config` table.
    /// This is the CLI side of the cross-DB FK compensating check —
    /// pre-INSERT rejection prevents orphan rows from ever landing in
    /// `operators`, sparing the boot-time `OPERATOR_ORPHAN_FN` audit
    /// path the work.
    #[error(
        "admin: fiscal_number {0:?} not registered in fiscal_number_config — \
         add the FN to the main DB first, or correct the --fn argument"
    )]
    FiscalNumberNotInConfig(String),

    /// add-operator: THIS cashier (INN) is already an active operator of this FN
    /// (partial unique index `operators_active_op_fn_uidx`, migration 022). A different
    /// cashier on the same register is not a duplicate — it is an additional operator.
    #[error(
        "admin: this cashier is already an active operator of fiscal_number {0:?} — \
         nothing to add (to replace their key, use renew-operator-key)"
    )]
    DuplicateActiveCashier(String),

    /// add-operator `--if-absent`: THIS cashier is already an active operator of this FN, and
    /// his key there is not the key he was given now. He is left as he is.
    #[error(
        "admin: this cashier is already an active operator of fiscal_number {0:?}, with another \
         key — left as is (to give him this key, use renew-operator-key)"
    )]
    OperatorHasAnotherKey(String),

    /// add-operator `--test-register-only`: the register is a production register.
    #[error(
        "admin: fiscal_number {0:?} is a production register, and --test-register-only was \
         given — nothing was written"
    )]
    NotATestRegister(String),

    /// add-operator: the key the operator was given cannot be opened — the file is
    /// missing, the password is wrong, or the container holds no usable signing
    /// certificate. There is no such thing as an operator without a key (operator ruling
    /// 2026-12-06), so nothing is registered. `reason` is the loader's stable tag.
    #[error(
        "admin: the key cannot be opened ({reason}) — check --key-path and the password; \
         the operator was NOT registered"
    )]
    OperatorKeyNotUsable { reason: &'static str },

    /// add-operator: the key opens, but its certificate has already expired.
    #[error(
        "admin: the key's certificate expired on {valid_to} — the operator was NOT registered"
    )]
    OperatorKeyExpired { valid_to: String },

    /// add-operator (and the admin page, and a migration tool through add-operator): the key's certificate names
    /// its holder's tax number and it is not the cashier's — the key is another person's
    /// (`crate::cashier_keys::key_holder_is_cashier`). Only the last four digits of each
    /// number are shown. The message starts with the stable code
    /// [`OPERATOR_KEY_OF_ANOTHER_PERSON`].
    #[error(
        "admin: OPERATOR_KEY_OF_ANOTHER_PERSON: the key's certificate is issued to another \
         person (tax number …{holder_last4}), not to this cashier (tax number …{cashier_last4}) \
         — register the cashier under the certificate holder's tax number, or use this \
         cashier's own key; the operator was NOT registered"
    )]
    OperatorKeyOfAnotherPerson {
        holder_last4: String,
        cashier_last4: String,
    },

    /// set-operator-key-path: this cashier is not an active operator of this register.
    #[error(
        "admin: no active operator with this INN on fiscal_number {0:?} — nothing to change \
         (register the operator with add-operator first)"
    )]
    OperatorNotRegistered(String),

    /// set-operator-key-path: the file at the new path cannot be opened with the password
    /// stored for the operator — missing, another password, not a key container, or no
    /// usable signing certificate. `reason` is the loader's stable tag.
    #[error(
        "admin: the key at the new path cannot be opened ({reason}) with the operator's \
         stored password — the path was NOT changed"
    )]
    MovedKeyNotUsable { reason: &'static str },

    /// set-operator-key-path: the key at the new path opens, but its certificate has expired.
    #[error(
        "admin: the certificate of the key at the new path expired on {valid_to} — the path \
         was NOT changed"
    )]
    MovedKeyExpired { valid_to: String },

    /// set-operator-key-path: the file at the new path is a DIFFERENT key than the one the
    /// operator has now. Moving a key file is what this command is for; replacing the key is
    /// not.
    #[error(
        "admin: the key at the new path is not the key this operator has now (different \
         certificate) — the path was NOT changed"
    )]
    OperatorKeyDiffers,

    /// W2 add-operator: password input was empty (or all-whitespace).
    /// Storing an empty `key_pass_enc` BLOB is meaningless and would
    /// fail key load at boot.
    #[error("admin: password MUST be a non-empty string")]
    EmptyPassword,

    /// W2 add-operator: empty/whitespace `--inn` or `--name` or
    /// `--key-path` argument.  Forensic continuity requires a
    /// non-empty cashier identifier and key location.
    #[error("admin: --{0} MUST be a non-empty value")]
    EmptyArgument(&'static str),

    /// W2 add-operator (LOW-PR90-01): TTY mode requires the operator
    /// to type the same password twice; the two inputs differed.
    /// Refuse rather than silently accept the first guess.
    #[error("admin: password confirmation did not match the first entry — try again")]
    PasswordMismatch,

    /// W2 add-operator (LOW-PR90-01): the password prompt's underlying
    /// reader (TTY or stdin) returned an IO error before EOF.
    #[error("admin: password input IO error: {0}")]
    PasswordReadIo(String),

    /// A′.3 PR-O1 — the offline operator surface (GO_OFFLINE / GO_ONLINE)
    /// is gated behind `FULL_OFFLINE_SURFACE_READY` until the drain path
    /// lands (O2).  The door is deliberately shut in O1.
    #[error(
        "admin: offline operator surface is not enabled yet — GO_OFFLINE/GO_ONLINE is gated until the drain path lands (A′.3 O2)"
    )]
    OfflineSurfaceNotReady,

    /// A′.3 PR-O1 — GO_OFFLINE / GO_ONLINE mode-guard failed: the FN is not
    /// in the mode the command requires.  Refuses to mutate to avoid masking
    /// legitimate state (mirrors `NotInStopMode`).
    #[error(
        "admin: fiscal_number {fiscal_number:?} current mode is {observed_mode:?}, expected {expected} — operator command misuse"
    )]
    NotInExpectedMode {
        fiscal_number: String,
        observed_mode: String,
        expected: &'static str,
    },

    /// The operator's GO_OFFLINE refused: the register's offline time this calendar month has
    /// reached 168 hours and that limit is enforced — by the predicate the automatic entry asks
    /// (`time_budget::offline_month_used_up`; there `AUTO_GO_OFFLINE_NOT_ENTERED
    /// why=MONTH_LIMIT_REACHED`). Nothing was written. With the limit lifted (the emergency
    /// regime) it is not refused.
    #[error(
        "admin: fiscal_number {fiscal_number:?}: go-offline refused (MONTH_LIMIT_REACHED): the \
         register's offline time this month has reached 168 hours and that limit is enforced — \
         it may work online, not offline, until the next month (for the period of martial law, \
         a state of emergency or force majeure `[offline] emergency_regime = true` lifts the \
         limit; offline codes stay mandatory); nothing was changed"
    )]
    MonthLimitReached { fiscal_number: String },

    /// GO_OFFLINE refused: a document of the register is still on its way to the tax
    /// service (an in-flight delivery reservation — the S7-2 fence). Going offline then
    /// would open an offline session whose BEGIN the fence refuses to sign. Nothing was
    /// written; the delivery resolves first (a start, or the operator's ruling on the hold).
    /// `reason` is the in-envelope refusal's own text (`DeliveryInFlightRefusal`).
    #[error(
        "admin: fiscal_number {fiscal_number:?}: {reason} — not going offline until that \
         delivery is resolved (restart the service, or resolve the held document with \
         resolve-operator-pending)"
    )]
    DeliveryInFlight {
        fiscal_number: String,
        reason: String,
    },

    /// GO_ONLINE refused (bd `PRRO_GATE-e69` step 3): a document of the register is held for its
    /// delivery (an unresolved delivery reservation — a drain hold resting while the register
    /// sells offline after an interrupted drain). Nothing but that hold's completion takes the
    /// register to GOING_ONLINE (the held resolver heals it once the tax service answers, or
    /// «Передати ще раз» / a ruling). Nothing was written.
    #[error(
        "admin: fiscal_number {fiscal_number:?}: go-online refused (DELIVERY_HELD): a document \
         of the register is held for its delivery — the register returns online when that \
         document is resolved (by itself once the tax service answers, or with retry-delivery / \
         resolve-operator-pending); nothing was changed"
    )]
    DeliveryHeld { fiscal_number: String },

    /// The operator's GO_OFFLINE refused: the register has no offline code its offline
    /// session's first document (the BEGIN) could take, so offline it could issue nothing.
    /// Nothing was written. The automatic entry refuses the same way, by the same count
    /// (`AUTO_GO_OFFLINE_NOT_ENTERED why=NO_OFFLINE_CODES`).
    #[error(
        "admin: fiscal_number {fiscal_number:?}: go-offline refused (NO_OFFLINE_CODES): the \
         register has no offline codes, and an offline session cannot begin without one — \
         request codes first (prro admin request-offline-codes, or the maintenance page's \
         \"Запросити коди…\"), then go offline (nothing was changed)"
    )]
    NoOfflineCodes { fiscal_number: String },

    /// The collector's GO_OFFLINE refused: the register's own config has offline work disabled
    /// (`offline_enabled`). The two local entrances do not ask it.
    #[error(
        "admin: fiscal_number {fiscal_number:?}: go-offline refused (OFFLINE_DISABLED): offline \
         work is disabled in this register's settings; nothing was changed"
    )]
    OfflineDisabled { fiscal_number: String },

    /// The collector's GO_OFFLINE refused: a person at this PC holds the register offline for a
    /// term of their own.
    #[error(
        "admin: fiscal_number {fiscal_number:?}: refused (HELD_BY_A_PERSON): the register is \
         held offline by {by} until {until}; nothing was changed"
    )]
    HeldByAPerson {
        fiscal_number: String,
        by: String,
        until: chrono::DateTime<chrono::Utc>,
    },

    /// A′.3 PR-O1 — `seed-codes` range is empty or non-positive.
    #[error("admin: invalid offline-code range [{first}..={last}] — require 1 <= first <= last")]
    InvalidCodeRange { first: i64, last: i64 },

    /// A′.3 PR-O1 — `seed-codes` range overlaps codes already in the pool.
    /// Loud reject (the underlying primitive is INSERT OR IGNORE and would
    /// silently dedupe) so an operator re-seed with a stale range is caught.
    #[error(
        "admin: offline-code range [{first}..={last}] overlaps {overlap_count} code(s) already in the pool for fiscal_number {fiscal_number:?} — codes must be seeded exactly once (only real DPS-issued ranges)"
    )]
    CodeRangeOverlapsExistingPool {
        fiscal_number: String,
        first: i64,
        last: i64,
        overlap_count: i64,
    },

    /// T=112 C5 — `request-offline-codes` replenish failed.  Wraps the
    /// typed `ReplenishError` display so the operator sees a clear message.
    /// Exit code 75 (EX_TEMPFAIL) — transient network/DPS failure; operator
    /// can retry.  Server rejects also land here (DPS returned a non-0 code).
    #[error("admin: request-offline-codes replenish failed: {0}")]
    ReplenishFailed(String),

    /// bd `PRRO_GATE-knk` — `request-offline-codes` was REFUSED before the wire because an
    /// undrained offline backlog rests, so the local chain tip is one DPS has never accepted.
    ///
    /// Deliberately NOT [`AdminError::ReplenishFailed`]: that is `EX_TEMPFAIL` (75), i.e. "transient,
    /// retry" — and a retry here fails identically forever, so a wrapper script that retries on 75
    /// would spin. This is a precondition the operator must clear, exactly like
    /// [`AdminError::PendingResolutionRequired`], so it shares that variant's `EX_USAGE` (64).
    /// Carries the service's own message verbatim, which names the remedy.
    #[error("admin: request-offline-codes refused: {0}")]
    ReplenishRefusedDrainFirst(String),

    /// B1 (part 2, §4.1) — `resolve-operator-pending`: the operator's `--fiscal-number` does not
    /// own the named reservation (a real reservation id belonging to ANOTHER FN). Fail-closed
    /// BEFORE any mutation — else the admin surface would silently resolve a reservation the
    /// operator did not intend (a typo hitting a different FN's held row).
    #[error(
        "admin: reservation {reservation_id} belongs to fiscal_number {reservation_fn:?}, not \
         {fiscal_number:?} — check the --fiscal-number / --reservation-id arguments"
    )]
    ReservationFnMismatch {
        fiscal_number: String,
        reservation_id: String,
        reservation_fn: String,
    },

    /// B1 (part 2, §4.1) — `resolve-operator-pending`: the underlying `complete_operator_pending`
    /// refused the resolution (not PENDING_APPLY, stale authority, origin mismatch, offline fork
    /// guard, …). The whole tx rolled back — NOTHING was mutated. `reason` is the typed
    /// `CompletionError` display so the operator sees the precise cause.
    #[error(
        "admin: resolve-operator-pending for fiscal_number {fiscal_number:?} refused: {reason} \
         (nothing was mutated)"
    )]
    ResolutionRefused {
        fiscal_number: String,
        reason: String,
    },

    /// `resolve-operator-pending --resolution not-accepted-offline` on a register with a
    /// DETACHED shift (design "a new shift during a long outage", slice 3: a shift closed
    /// offline and not yet delivered, after which the next shift was opened) — the ruling's
    /// rollback is not built across a shift boundary (operator's decision 3). Carried as
    /// [`AdminError::ResolutionRefused`] is (exit 65, nothing mutated, `reason` the completion
    /// error's sentence); its own variant only so the admin page can say it in plain words.
    #[error(
        "admin: resolve-operator-pending for fiscal_number {fiscal_number:?} refused: {reason} \
         (nothing was mutated)"
    )]
    ResolutionRefusedAcrossShifts {
        fiscal_number: String,
        reason: String,
    },

    /// `resolve-operator-pending --resolution not-accepted-offline` on the shift's OWN offline
    /// `SHIFT_OPEN` / Z, whose shift the ruling cannot take back
    /// (`delivery_resume::HeldShiftRefused`). Carried as [`AdminError::ResolutionRefused`] is
    /// (exit 65, nothing mutated); its own variant so the admin page can say what stops it.
    #[error(
        "admin: resolve-operator-pending for fiscal_number {fiscal_number:?} refused: {reason} \
         (nothing was mutated)"
    )]
    ResolutionRefusedByItsShift {
        fiscal_number: String,
        reason: String,
    },

    /// `resolve-operator-pending --resolution not-accepted` on the held END of the offline session
    /// being delivered: an END is settled only by its delivery
    /// (`OperatorCompletionError::NotAcceptedOverSessionEnd`). Carried as
    /// [`AdminError::ResolutionRefused`] is; its own variant only so the admin page can say it in
    /// plain words.
    #[error(
        "admin: resolve-operator-pending for fiscal_number {fiscal_number:?} refused: {reason} \
         (nothing was mutated)"
    )]
    ResolutionRefusedOverSessionEnd {
        fiscal_number: String,
        reason: String,
    },

    /// `resolve-operator-pending --resolution not-accepted-offline-deliver-rest` on a document
    /// without which the rest cannot be delivered, or one with no rest
    /// (`operator_completion::DeliverRestRefused`). Carried as [`AdminError::ResolutionRefused`] is
    /// (exit 65, nothing mutated); its own variant so the admin page can say which.
    #[error(
        "admin: resolve-operator-pending for fiscal_number {fiscal_number:?} refused: {refusal} \
         (nothing was mutated)"
    )]
    DeliverRestRefused {
        fiscal_number: String,
        refusal: crate::services::reconciliation::operator_completion::DeliverRestRefused,
    },

    /// `resolve-operator-pending --resolution accepted`: the tax service, asked before the ruling
    /// is stored (`services::reconciliation::accepted_check`), does NOT confirm the typed number.
    /// Refused, nothing mutated but one Warning `ACCEPTED_RULING_NOT_CONFIRMED` row; carried in
    /// the family of the other refused rulings (exit 65).
    #[error(
        "admin: resolve-operator-pending for fiscal_number {fiscal_number:?} refused \
         (ACCEPTED_NOT_CONFIRMED): the tax service does not confirm {typed:?} for the held \
         document — {} — check the number in the taxpayer's cabinet (nothing was mutated)",
        .reading.said(.tax_service_last.as_deref())
    )]
    AcceptedNotConfirmed {
        fiscal_number: String,
        typed: String,
        tax_service_last: Option<String>,
        reading: Reading,
    },

    /// `resolve-operator-pending --resolution accepted`: the tax service could not be asked the
    /// check's question, or its answer says nothing. Not done, nothing written — ask later (exit
    /// 75, as `TipRecheckUnavailable`).
    #[error(
        "admin: resolve-operator-pending for fiscal_number {fiscal_number:?} not done \
         (ACCEPTED_CHECK_UNAVAILABLE): an accepted ruling is checked with the tax service first, \
         and {} ({reason}); rule again when the tax service answers (nothing was mutated)",
        .reading.said(None)
    )]
    AcceptedCheckUnavailable {
        fiscal_number: String,
        reason: String,
        reading: Reading,
    },

    /// The same for a "not accepted" ruling, any of the three (bd `PRRO_GATE-dv7n`).
    #[error(
        "admin: resolve-operator-pending for fiscal_number {fiscal_number:?} not done \
         (RULING_CHECK_UNAVAILABLE): a \"not accepted\" ruling is checked with the tax service \
         first, and {} ({reason}); rule again when the tax service answers (nothing was mutated)",
        .reading.said(None)
    )]
    RulingCheckUnavailable {
        fiscal_number: String,
        reason: String,
        reading: Reading,
    },

    /// A "not accepted" ruling: the tax service's answer is behind what the ledger proves it has
    /// taken before the held document — it says nothing of this one. Ask later (exit 75).
    #[error(
        "admin: resolve-operator-pending for fiscal_number {fiscal_number:?} not done \
         (RULING_ANSWER_BEHIND): the answer is behind — {}, although the tax service has taken newer \
         documents of the register; rule again later (nothing was mutated)",
        .reading.said(.tax_service_last.as_deref())
    )]
    RulingAnswerBehind {
        fiscal_number: String,
        tax_service_last: Option<String>,
        reading: Reading,
    },

    /// A "not accepted" ruling on a document the tax service holds. Refused, nothing mutated but
    /// one Warning `NOT_ACCEPTED_BUT_TAX_SERVICE_HOLDS_IT` row (exit 65, as `AcceptedNotConfirmed`).
    #[error(
        "admin: resolve-operator-pending for fiscal_number {fiscal_number:?} refused \
         (NOT_ACCEPTED_BUT_TAX_SERVICE_HOLDS_IT): the tax service holds this document{} \
         (nothing was mutated)",
        match .later {
            Some(later) => format!(
                ": its latest check is the register's later document {later}, signed on top of this \
                 one; the answer does not show this document's own number — call support"
            ),
            None => format!(
                ", its number is {} — rule it accepted with that number",
                .number.as_deref().unwrap_or("not named")
            ),
        }
    )]
    NotAcceptedButHeld {
        fiscal_number: String,
        number: Option<String>,
        /// The `lnd` of the register's later document the tax service named instead of this one.
        later: Option<i64>,
    },

    /// Any action that would send, ask or change something of a register the tax service no longer
    /// holds (`services::deregistered`): refused before anything is read or asked.
    #[error(
        "admin: fiscal_number {0:?}: {}: {} (nothing was changed)",
        crate::services::deregistered::REGISTER_DEREGISTERED,
        crate::services::deregistered::REFUSAL
    )]
    RegisterDeregistered(String),

    /// A ruling, `retry-delivery`, `resume-delivery` or `reset-stop-mode` while the tax service's
    /// "not registered" waits for its confirmation (`services::registration_check`), whatever the
    /// mode. Refused before anything is read or asked; again later (exit 75).
    #[error(
        "admin: fiscal_number {0:?}: {}: the tax service answered that this register is not \
         registered; until that is confirmed or taken back nothing is ruled or sent on it — the \
         service asks again by itself (`prro admin check-registration` asks now); repeat this \
         command afterwards (nothing was changed)",
        crate::services::deregistered::REGISTRATION_NOT_CONFIRMED
    )]
    RegistrationNotConfirmed(String),

    /// `go-online` while that suspicion stands (`going_online::go_online_tx`): the register goes on
    /// offline until the tax service answers "registered", and then returns by itself.
    #[error(
        "admin: fiscal_number {0:?}: {}: the tax service answered that this register is not \
         registered; it cannot return online until the tax service says it is — it goes on working \
         offline and returns by itself then (`prro admin check-registration` asks now) (nothing \
         was changed)",
        crate::services::deregistered::REGISTRATION_NOT_CONFIRMED
    )]
    GoOnlineNotConfirmed(String),

    /// `deregister`: refused (`registration_check::NotDeregistered`, its stable code, sentence and
    /// exit code). The register is not deregistered.
    #[error(
        "admin: fiscal_number {:?}: deregister refused ({}): {} (the register is not deregistered)",
        .fiscal_number,
        .refusal.code(),
        .refusal.message()
    )]
    DeregistrationRefused {
        fiscal_number: String,
        refusal: crate::services::registration_check::NotDeregistered,
    },

    /// `resume-delivery`: a precondition failed
    /// (`services::reconciliation::delivery_resume::ResumeRefused`, its stable code and
    /// sentence). Nothing was changed but the `DELIVERY_RESUME_REFUSED` journal row.
    #[error(
        "admin: fiscal_number {:?}: resume-delivery refused ({}): {} (nothing was changed)",
        .fiscal_number,
        .refusal.code(),
        .refusal.message()
    )]
    DeliveryResumeRefused {
        fiscal_number: String,
        refusal: Box<crate::services::reconciliation::delivery_resume::ResumeRefused>,
    },

    /// `retry-delivery` («Передати ще раз»): not done
    /// (`services::reconciliation::delivery_retry::RetryRefused`, its stable code, sentence and
    /// exit code — 64 a precondition, 65 the tax service's answer, 75 later). Nothing was changed
    /// but the refusal's journal row, or the rows of the attempt it sent.
    #[error(
        "admin: fiscal_number {:?}: retry-delivery not done ({}): {}",
        .fiscal_number,
        .refusal.code(),
        .refusal.message()
    )]
    DeliveryRetryRefused {
        fiscal_number: String,
        refusal: Box<crate::services::reconciliation::delivery_retry::RetryRefused>,
    },

    /// `recheck-document` («Перевірити в ДПС ще раз»): a precondition failed
    /// (`services::reconciliation::document_recheck::RecheckRefused`, its stable code and
    /// sentence). Nothing was changed, the tax service was not asked.
    #[error(
        "admin: fiscal_number {:?}: recheck-document refused ({}): {} (nothing was changed)",
        .fiscal_number,
        .refusal.code(),
        .refusal.message()
    )]
    DocumentRecheckRefused {
        fiscal_number: String,
        refusal: crate::services::reconciliation::document_recheck::RecheckRefused,
    },

    /// `recheck-tip`: the register is not `BLOCKED` — nothing to lift.
    #[error(
        "admin: fiscal_number {fiscal_number:?} current mode is {observed_mode:?}, expected BLOCKED \
         — recheck-tip only lifts a block (nothing was changed)"
    )]
    NotBlocked {
        fiscal_number: String,
        observed_mode: String,
    },

    /// `recheck-tip`: the register's block was not put by the boot tip guard on a tip
    /// mismatch (`cause` names the newest block event, or says none was found). A block
    /// with another cause is not something a matching tip can explain — nothing was changed,
    /// no tax-service call was made.
    #[error(
        "admin: fiscal_number {fiscal_number:?} was blocked by {cause}, not by the tip guard on a \
         tip mismatch — recheck-tip cannot lift it (nothing was changed)"
    )]
    BlockNotFromTipMismatch {
        fiscal_number: String,
        cause: String,
    },

    /// `recheck-tip`: the register has no submitted document — there is no tip to recheck.
    #[error(
        "admin: fiscal_number {0:?} has no submitted document — there is no tip to recheck \
         (nothing was changed)"
    )]
    NoSubmittedTip(String),

    /// `recheck-tip`: the service would have no key for this register (no active operator,
    /// or the primary operator's key does not load) — the tax service cannot be asked.
    #[error(
        "admin: fiscal_number {0:?} has no loaded operator key — the service could not sign the \
         query either; check the operators (nothing was changed)"
    )]
    NoOperatorKey(String),

    /// `recheck-tip`: the tax service could not be asked (transport / decode / unexpected
    /// error), or its answer is behind (`tip_block::REASON_ANSWER_BEHIND`) — the register stays
    /// BLOCKED; retry later.
    #[error(
        "admin: fiscal_number {fiscal_number:?}: our tip could not be checked with the tax service \
         ({reason}) — the register stays BLOCKED; retry later"
    )]
    TipRecheckUnavailable {
        fiscal_number: String,
        reason: String,
    },

    /// `renew-operator-key` / `remove-operator` refused (`crate::cashier_keys::Refusal`):
    /// nothing was changed. The text says why.
    #[error("admin: {0} (nothing was changed)")]
    CashierChangeRefused(String),

    /// `adopt-register`: a precondition failed (`services::reconciliation::adopt::Refused`,
    /// its stable code and sentence). Nothing was changed but the `REGISTER_ADOPT_REFUSED`
    /// journal row.
    #[error(
        "admin: fiscal_number {:?}: adopt-register refused ({}): {} (nothing was changed)",
        .fiscal_number,
        .refusal.code(),
        .refusal.message()
    )]
    AdoptRefused {
        fiscal_number: String,
        refusal: Box<crate::services::reconciliation::adopt::Refused>,
    },

    /// `adopt-register`: a question to the tax service got no usable answer — unreachable (try
    /// later), or refused by the tax service (the key, the register's registration: trying
    /// again does not help). Nothing was changed but the `REGISTER_ADOPT_NOT_ASKED` row.
    #[error(
        "admin: fiscal_number {:?}: {} (nothing was changed)",
        .fiscal_number,
        .not_asked.message()
    )]
    AdoptNotAsked {
        fiscal_number: String,
        not_asked: crate::services::reconciliation::adopt::NotAsked,
    },
}

impl AdminError {
    /// BSD sysexits.h-aligned process exit code.
    pub fn exit_code(&self) -> i32 {
        match self {
            // EX_NOINPUT (66): config / DB issue.
            AdminError::Infrastructure(_) => 66,
            // EX_USAGE (64): operator command misuse.
            AdminError::FiscalNumberNotFound(_)
            | AdminError::NotInStopMode { .. }
            | AdminError::PendingResolutionRequired { .. }
            | AdminError::EmptyReason
            | AdminError::MonthLimitReached { .. }
            | AdminError::FiscalNumberNotInConfig(_)
            | AdminError::DuplicateActiveCashier(_)
            | AdminError::OperatorHasAnotherKey(_)
            | AdminError::NotATestRegister(_)
            | AdminError::OperatorKeyNotUsable { .. }
            | AdminError::OperatorKeyExpired { .. }
            | AdminError::OperatorKeyOfAnotherPerson { .. }
            | AdminError::OperatorNotRegistered(_)
            | AdminError::MovedKeyNotUsable { .. }
            | AdminError::MovedKeyExpired { .. }
            | AdminError::OperatorKeyDiffers
            | AdminError::EmptyPassword
            | AdminError::EmptyArgument(_)
            | AdminError::PasswordMismatch
            | AdminError::NotInExpectedMode { .. }
            | AdminError::DeliveryInFlight { .. }
            | AdminError::DeliveryHeld { .. }
            | AdminError::NoOfflineCodes { .. }
            | AdminError::OfflineDisabled { .. }
            | AdminError::HeldByAPerson { .. }
            | AdminError::InvalidCodeRange { .. }
            | AdminError::CodeRangeOverlapsExistingPool { .. }
            | AdminError::ReservationFnMismatch { .. }
            | AdminError::ReplenishRefusedDrainFirst(_)
            | AdminError::NotBlocked { .. }
            | AdminError::BlockNotFromTipMismatch { .. }
            | AdminError::NoSubmittedTip(_)
            | AdminError::NoOperatorKey(_)
            | AdminError::CashierChangeRefused(_)
            | AdminError::AdoptRefused { .. }
            | AdminError::DocumentRecheckRefused { .. }
            | AdminError::DeliveryResumeRefused { .. } => 64,
            // EX_TEMPFAIL (75): the tax service could not be asked, or its last word waits to be
            // confirmed; retry later.
            AdminError::TipRecheckUnavailable { .. }
            | AdminError::RegistrationNotConfirmed(_)
            | AdminError::AcceptedCheckUnavailable { .. }
            | AdminError::RulingCheckUnavailable { .. }
            | AdminError::RulingAnswerBehind { .. } => 75,
            // 75 (unreachable / unusable answer) or 77 EX_NOPERM (refused by the tax service).
            AdminError::AdoptNotAsked { not_asked, .. } => not_asked.exit_code(),
            // 64 a precondition, 65 the tax service's answer, 75 later (`RetryRefused`).
            AdminError::DeliveryRetryRefused { refusal, .. } => refusal.exit_code(),
            // 65 the answer is no, 75 nobody could say (`NotDeregistered`).
            AdminError::DeregistrationRefused { refusal, .. } => refusal.exit_code(),
            // EX_DATAERR (65): the operator's resolution is stale / invalid — nothing mutated.
            AdminError::ResolutionRefused { .. }
            | AdminError::ResolutionRefusedAcrossShifts { .. }
            | AdminError::ResolutionRefusedByItsShift { .. }
            | AdminError::ResolutionRefusedOverSessionEnd { .. }
            | AdminError::DeliverRestRefused { .. }
            | AdminError::NotAcceptedButHeld { .. }
            | AdminError::AcceptedNotConfirmed { .. }
            | AdminError::GoOnlineNotConfirmed(_)
            | AdminError::RegisterDeregistered(_) => 65,
            // EX_UNAVAILABLE (69): the gated offline surface is not enabled yet.
            AdminError::OfflineSurfaceNotReady => 69,
            // EX_IOERR (74): input device failure.
            AdminError::PasswordReadIo(_) => 74,
            // EX_TEMPFAIL (75): transient failure (network/DPS); operator can retry.
            AdminError::ReplenishFailed(_) => 75,
        }
    }
}

/// Outcome of a successful `reset_stop_mode` invocation — для CLI
/// stdout reporting + structured logging.
#[derive(Debug)]
pub struct ResetOutcome {
    pub fiscal_number: String,
    /// Number of `fiscal_documents` rows that had `consecutive_holds > 0`
    /// reset to 0.  Reflects scope of admin intervention.
    pub docs_reset_count: i64,
    /// Where the register was sent out of `STOP_MODE`: `"GOING_ONLINE"` (an
    /// offline session is still to be drained) or `"ONLINE"`.
    pub mode_after: &'static str,
}

/// B1 (part 2, §4.1) — outcome of a successful `resolve_operator_pending` (для CLI stdout / logs).
#[derive(Debug)]
pub struct ResolveOutcome {
    pub fiscal_number: String,
    /// Lower-hex of the resolved reservation id.
    pub reservation_id_hex: String,
    /// The reservation moved `PENDING_APPLY → APPLIED` (always true on the Ok path).
    pub applied: bool,
    /// Node mode the completion CAS selected out of STOP_MODE: `"ONLINE"` or `"GOING_ONLINE"`.
    pub mode_target: &'static str,
    /// Whether the chain seed advanced (online Accepted / MacReseed).
    pub seed_advanced: bool,
    /// The stamped/observed server fiscal number, if any (Accepted).
    pub server_fiscal_no: Option<String>,
    /// gap-4b offline-cohort successors cancelled (non-zero only for an offline not-accepted).
    pub cancelled_cohort_count: usize,
    /// The offline documents a "not accepted — deliver the rest" ruling left to be delivered.
    pub kept_tail_count: usize,
    /// bd PRRO_GATE-wcq — the ruling left the pending-drain shift without its anchor document
    /// (it was in the cancelled cohort), and the shift was escalated to manual reconciliation.
    pub orphaned_shift_escalated: bool,
    /// bd `PRRO_GATE-6bj` step 2 — after an `Accepted` ruling, the document's state once the
    /// convergence ran (`ACK` when it reached the end; `None` when no convergence was attempted).
    pub document_state_after: Option<String>,
    /// bd `PRRO_GATE-frt` — after an `Accepted` or `NotAcceptedOffline` ruling, "resume delivery"
    /// (the register's shifts back to their states before an offline drain's stop): resumed,
    /// refused, or failed. `None` — another ruling, or nothing to resume (no shift in manual
    /// reconciliation).
    pub delivery_resume:
        Option<crate::services::reconciliation::delivery_resume::DeliveryResumeOutcome>,
}

impl ResolveOutcome {
    /// An `Accepted` ruling whose document could not be confirmed with the tax service right
    /// away (no convergence result): the running service confirms it later.
    pub fn accepted_but_unconfirmed(&self) -> bool {
        self.server_fiscal_no.is_some() && self.document_state_after.is_none()
    }
}

/// A′.3 PR-O1 — outcome of a successful `go_offline` (the mode flip +
/// atomic offline-session open).
#[derive(Debug)]
pub struct GoOfflineOutcome {
    pub fiscal_number: String,
    /// Hex-lower id of the OPEN offline session created in the same envelope — or, with
    /// `hold_replaced`, of the one the register already works in.
    pub offline_session_id: String,
    /// Held offline until then (`offline_sync::offline_hold`); `None` — no term was given: the
    /// return probe brings the register back as soon as the tax service answers.
    pub hold_until: Option<chrono::DateTime<chrono::Utc>>,
    /// The term, seconds (0 — none).
    pub hold_for_s: u32,
    /// The register was offline and held already: only the hold's term was replaced.
    pub hold_replaced: bool,
}

/// A′.3 PR-O1 — outcome of a successful `go_online` (mode → GOING_ONLINE).
#[derive(Debug)]
pub struct GoOnlineOutcome {
    pub fiscal_number: String,
}

/// A′.3 PR-O1 — outcome of a successful `seed-codes` provisioning.
#[derive(Debug)]
pub struct SeedCodesOutcome {
    pub fiscal_number: String,
    pub first_lnd: i64,
    pub last_lnd: i64,
    /// Codes actually inserted (== range size, since the overlap pre-check
    /// guarantees no pre-existing rows in range).
    pub inserted_count: u64,
}

/// T=112 C5 — outcome of a successful `request-offline-codes` replenish.
#[derive(Debug)]
pub struct ReplenishOutcome {
    pub fiscal_number: String,
    /// The request header's `TN` ([`lookup_fn_config_for_replenish`]).
    pub tax_number: String,
    pub codes_received: usize,
    pub inserted: u64,
    pub deduped: u64,
    pub new_seed_hex: String,
    pub request_xml: String,
}

/// T=112 C5 — resolve the effective replenish size.
///
/// Priority: `explicit_size` if `Some`; else the number in force for the register — what the
/// automatic request asks for and the settings page shows (`auto_replenish::codes_in_force`;
/// `general` — the gateway's numbers).  The C3 builder clamps an explicit 0 to error and
/// >2000 to 2000 — we do NOT duplicate that logic here.
pub fn resolve_replenish_size(
    general: &crate::services::offline_sync::auto_replenish::Settings,
    max_offline_codes: i64,
    explicit_size: Option<u32>,
) -> u32 {
    use crate::services::offline_sync::auto_replenish::codes_in_force;
    // `min` does not take part in "how many"; the batch is within 1..=BATCH_CAP.
    explicit_size.unwrap_or_else(|| codes_in_force(general, 0, max_offline_codes).batch as u32)
}

/// T=112 C5 — look up the request header's `TN` (the VAT payer number when set, else the
/// tax number — `fiscal_number_config::header_tn`) and `max_offline_codes` for a given
/// `fiscal_number` from `fiscal_number_config`.
///
/// Returns `AdminError::FiscalNumberNotInConfig` when no row exists — gives
/// the CLI a clear typed error before attempting any network call.
pub async fn lookup_fn_config_for_replenish(
    pool: &SqlitePool,
    fiscal_number: &str,
) -> Result<(String, i64), AdminError> {
    use crate::db::repositories::fiscal_number_config as fn_repo;
    let cfg = fn_repo::get(pool, fiscal_number)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("fiscal_number_config lookup: {e}")))?;
    match cfg {
        Some(c) => Ok((c.header_tn().to_string(), c.max_offline_codes)),
        None => Err(AdminError::FiscalNumberNotInConfig(
            fiscal_number.to_string(),
        )),
    }
}

/// **Phase 2a.2 / REC-1 Tier 3 (2026-05-24)** — manual STOP_MODE reset
/// для конкретного fiscal_number.  Atomic per I4 invariant: node_state
/// CAS + counter resets + audit emission bundled in one `with_immediate`.
///
/// **Caller contract**:
/// - `pool`: opened via `crate::db::open_pool` (migrations already
///   applied per `App::boot` или CLI boot path).
/// - `fiscal_number`: must exist в `node_state`.
/// - `reason`: non-empty/non-whitespace operator-supplied description.
///
/// Returns `Ok(ResetOutcome)` on success.  All failures structurally
/// typed via [`AdminError`] для clean CLI exit code mapping.
///
/// Atomic side-effects per envelope:
/// 1. Read the register's offline session in `OPENING` / `OPEN` / `DRAINING`
///    and CAS `node_state.mode` `STOP_MODE → GOING_ONLINE` when there is one
///    (the backlog drain finishes it and promotes the node), else
///    `STOP_MODE → ONLINE` — with no session nothing ever drains, and
///    `GOING_ONLINE` refuses sales.  Same rule as operator completion
///    (`delivery_reservation::complete_operator_pending`).
/// 2. UPDATE `fiscal_documents.consecutive_holds = 0` for всі rows на
///    FN з counter > 0 (next-tick drain re-evaluates fresh).
/// 3. INSERT `audit_log` `ADMIN_STOP_MODE_RESET` Critical з payload.
pub async fn reset_stop_mode(
    pool: &SqlitePool,
    fiscal_number: &str,
    reason: &str,
) -> Result<ResetOutcome, AdminError> {
    reset_stop_mode_by(pool, fiscal_number, reason, None).await
}

/// [`reset_stop_mode`] with `actor` in the actor column of its `ADMIN_STOP_MODE_RESET` row:
/// `None` for the command line (as it always was), [`crate::admin_ui::AUDIT_ACTOR`] for the
/// admin page. Everything else is the same.
pub async fn reset_stop_mode_by(
    pool: &SqlitePool,
    fiscal_number: &str,
    reason: &str,
    actor: Option<&str>,
) -> Result<ResetOutcome, AdminError> {
    // (1) Validate reason — empty/whitespace gets rejected up-front
    // (avoids polluting audit_log з placeholder reasons).
    if reason.trim().is_empty() {
        return Err(AdminError::EmptyReason);
    }
    // (2) Pre-read current mode to provide actionable error message
    // when CAS fails.  Atomicity not impacted: even if mode changes
    // between read and tx (concurrent W8 probe), the tx-side CAS
    // `WHERE mode = 'STOP_MODE'` still guards correctness — pre-read
    // is purely for error-message diagnostic.
    let observed: Option<String> =
        sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_optional(pool)
            .await
            .map_err(|e| AdminError::Infrastructure(format!("read node_state.mode: {e}")))?;
    let observed_mode = match observed {
        None => return Err(AdminError::FiscalNumberNotFound(fiscal_number.to_string())),
        Some(m) => m,
    };
    if observed_mode != "STOP_MODE" {
        return Err(AdminError::NotInStopMode {
            fiscal_number: fiscal_number.to_string(),
            observed_mode,
        });
    }

    // (2b) B1 re-audit (CRITICAL): refuse to flip STOP_MODE → GOING_ONLINE while an
    // OUTCOME_OBSERVED + PENDING_APPLY reservation is unresolved.  `complete_operator_pending`'s
    // completion CAS requires `mode='STOP_MODE'`; flipping first would make it match 0 rows forever
    // → the FN is permanently bricked (fence blocks all sells, seed never advances vs an accepted
    // DPS receipt = lost issuance).  Fail loud, pointing the operator at `resolve-operator-pending`.
    let pending_apply: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM delivery_reservation \
         WHERE fiscal_number = ? AND state = 'OUTCOME_OBSERVED' AND apply_state = 'PENDING_APPLY' \
         LIMIT 1",
    )
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await
    .map_err(|e| AdminError::Infrastructure(format!("read pending-apply reservation: {e}")))?;
    if pending_apply.is_some() {
        return Err(AdminError::PendingResolutionRequired {
            fiscal_number: fiscal_number.to_string(),
        });
    }

    // (3) Atomic envelope: mode CAS + counter reset + audit row.
    let fn_owned = fiscal_number.to_string();
    let reason_owned = reason.to_string();
    let actor_owned = actor.map(str::to_string);
    let (docs_reset_count, mode_after) = with_immediate(pool, move |tx| {
        Box::pin(async move {
            // (a) Where the register goes — the operator-completion rule. An offline session
            // still to be drained → GOING_ONLINE (the drain owns GOING_ONLINE → ONLINE). None →
            // ONLINE: the drain returns early without a session, so GOING_ONLINE would refuse
            // every sale with nothing to take the register further.
            let active_session: Option<String> = sqlx::query_scalar(
                "SELECT state FROM offline_sessions \
                 WHERE fiscal_number = ? AND state IN ('OPENING','OPEN','DRAINING') LIMIT 1",
            )
            .bind(&fn_owned)
            .fetch_optional(&mut **tx)
            .await?;
            let mode_after: &'static str = if active_session.is_some() {
                "GOING_ONLINE"
            } else {
                "ONLINE"
            };
            // (b) CAS node_state.mode: STOP_MODE → mode_after.
            // Guard z WHERE mode = 'STOP_MODE' — defensive race-safety
            // even though pre-read confirmed (the mode may have moved
            // between the pre-read and this tx).
            let mode_rows = sqlx::query(
                "UPDATE node_state SET mode = ? \
                 WHERE fiscal_number = ? AND mode = 'STOP_MODE'",
            )
            .bind(mode_after)
            .bind(&fn_owned)
            .execute(&mut **tx)
            .await?
            .rows_affected();
            if mode_rows != 1 {
                // Race detected: mode changed между pre-read and tx.
                // Fail-loud — operator should re-run command + verify.
                return Err(anyhow::anyhow!(
                    "admin: race detected during reset_stop_mode for fn={fn_owned} — \
                     mode CAS produced rows_affected={mode_rows} (concurrent state \
                     change between pre-read and tx; re-run command)"
                ));
            }
            // (c) Reset consecutive_holds для всіх held docs на FN.
            let reset_count: i64 = sqlx::query(
                "UPDATE fiscal_documents SET consecutive_holds = 0 \
                 WHERE fiscal_number = ? AND consecutive_holds > 0",
            )
            .bind(&fn_owned)
            .execute(&mut **tx)
            .await?
            .rows_affected() as i64;
            // (d) Critical audit row z forensic payload.
            let payload = serde_json::json!({
                "fiscal_number": fn_owned,
                "reason": reason_owned,
                "mode_before": "STOP_MODE",
                "mode_after": mode_after,
                "docs_reset_count": reset_count,
                "tier": 3,
            });
            crate::db::repositories::audit_log::append_tx(
                tx,
                "fn",
                &fn_owned,
                "ADMIN_STOP_MODE_RESET",
                crate::db::models::enums::Severity::Critical,
                actor_owned.as_deref(),
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<(i64, &'static str), anyhow::Error>((reset_count, mode_after))
        })
    })
    .await
    .map_err(|e| AdminError::Infrastructure(format!("reset_stop_mode envelope: {e}")))?;

    Ok(ResetOutcome {
        fiscal_number: fiscal_number.to_string(),
        docs_reset_count,
        mode_after,
    })
}

/// The audit events written with EVERY move of a register to `BLOCKED` — defined next to
/// the recheck core that reads them (`services::reconciliation::tip_block`).
pub use crate::services::reconciliation::tip_block::BLOCK_CAUSE_EVENTS;

/// The result of `recheck-tip` that is not an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecheckTipOutcome {
    /// The tax service confirmed our tip — or its latest check is our own code request whose
    /// answer was lost (`matched_by` = `tip_block::MATCHED_BY_OWN_REQUEST`); the block was lifted
    /// to `mode_after` (`GOING_ONLINE` with an offline session to drain, else `ONLINE`).
    Lifted {
        fiscal_number: String,
        expected_server_fiscal_no: String,
        dps_last_chk_id: String,
        matched_by: &'static str,
        mode_after: &'static str,
    },
    /// The tax service's latest check is not our tip: the register stays `BLOCKED`
    /// (`ADMIN_TIP_BLOCK_KEPT` written). The CLI exits non-zero.
    Kept {
        fiscal_number: String,
        expected_server_fiscal_no: String,
        dps_last_chk_id: String,
    },
}

/// `prro admin recheck-tip` — lift a register's tip-guard block when the tax service
/// confirms that its latest check is our tip.
///
/// The boot tip guard blocks a register whose newest submitted document is not the tax
/// service's latest check. When the tax service is asked again and its latest check IS our
/// tip — by number, or by content ([`boot_phase::tip_consistency`], the SAME decision the
/// guard makes) — the block was a false one and is lifted. A real divergence (a stale
/// restore, someone else fiscalising on our register) stays blocked.
///
/// The check itself is [`tip_block::recheck`] — the same core the service's start runs —
/// asked as the operator (`ADMIN_TIP_BLOCK_LIFTED` / `ADMIN_TIP_BLOCK_KEPT`). Here its
/// refusals become typed errors; nothing is written and the tax service is not asked for
/// any of them, except `TipRecheckUnavailable` (asked, unreachable).
///
/// [`boot_phase::tip_consistency`]: crate::services::reconciliation::boot_phase::tip_consistency
/// [`tip_block::recheck`]: crate::services::reconciliation::tip_block::recheck
pub async fn recheck_tip(
    pool: &SqlitePool,
    fiscal_number: &str,
    dps: &dyn crate::transports::dps::channel::DpsChannel,
    fn_sign: &crate::transports::dps::dto::CheckSignBlob,
) -> Result<RecheckTipOutcome, AdminError> {
    recheck_tip_by(pool, fiscal_number, dps, fn_sign, None).await
}

/// [`recheck_tip`] with `actor` in the actor column of its `ADMIN_TIP_BLOCK_LIFTED` /
/// `ADMIN_TIP_BLOCK_KEPT` row (`None` — the command line).
pub async fn recheck_tip_by(
    pool: &SqlitePool,
    fiscal_number: &str,
    dps: &dyn crate::transports::dps::channel::DpsChannel,
    fn_sign: &crate::transports::dps::dto::CheckSignBlob,
    actor: Option<&str>,
) -> Result<RecheckTipOutcome, AdminError> {
    use crate::services::reconciliation::tip_block::{self, Asker, Recheck};

    let fn_owned = || fiscal_number.to_string();
    let outcome = tip_block::recheck_as(pool, fiscal_number, dps, fn_sign, Asker::Operator, actor)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("recheck-tip: {e}")))?;
    match outcome {
        Recheck::Lifted {
            expected_server_fiscal_no,
            dps_last_chk_id,
            matched_by,
            mode_after,
        } => Ok(RecheckTipOutcome::Lifted {
            fiscal_number: fn_owned(),
            expected_server_fiscal_no,
            dps_last_chk_id,
            matched_by,
            mode_after,
        }),
        Recheck::Kept {
            expected_server_fiscal_no,
            dps_last_chk_id,
        } => Ok(RecheckTipOutcome::Kept {
            fiscal_number: fn_owned(),
            expected_server_fiscal_no,
            dps_last_chk_id,
        }),
        Recheck::NoNodeState => Err(AdminError::FiscalNumberNotFound(fn_owned())),
        Recheck::NotBlocked { observed_mode } => Err(AdminError::NotBlocked {
            fiscal_number: fn_owned(),
            observed_mode,
        }),
        Recheck::NotTipMismatch { cause } => Err(AdminError::BlockNotFromTipMismatch {
            fiscal_number: fn_owned(),
            cause,
        }),
        Recheck::PendingApply => Err(AdminError::PendingResolutionRequired {
            fiscal_number: fn_owned(),
        }),
        Recheck::NoSubmittedTip => Err(AdminError::NoSubmittedTip(fn_owned())),
        Recheck::Unavailable { reason } => Err(AdminError::TipRecheckUnavailable {
            fiscal_number: fn_owned(),
            reason,
        }),
    }
}

/// The result of `adopt-register` that is not an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptRegisterOutcome {
    /// The chain now continues from the tax service's latest document
    /// (`REGISTER_ADOPTED_FROM_TAX_SERVICE` written).
    Adopted {
        fiscal_number: String,
        adopted: crate::services::reconciliation::adopt::Adopted,
        /// What the one request for offline codes that follows an adoption came to; `None` — not
        /// made: only the running service asks (`operator_actions::ActionRunner::execute`).
        codes_after: Option<crate::services::offline_sync::auto_replenish::Outcome>,
    },
    /// The tax service's latest document already is our chain seed; `z_raised` — only the Z
    /// counter was raised (the operator's number, or the tax service's last Z + 1).
    AlreadyInStep {
        fiscal_number: String,
        dps_last_chk_id: String,
        z_raised: Option<crate::services::reconciliation::adopt::ZMove>,
    },
    /// The tax service holds no document of the register — nothing to adopt; `z_raised` — the
    /// operator's number raised the Z counter.
    Genesis {
        fiscal_number: String,
        z_raised: Option<crate::services::reconciliation::adopt::ZMove>,
    },
    /// `--dry-run`: every check and the verdict; nothing was written. `endpoint` — the
    /// tax-service address that was asked, when known.
    DryRun {
        fiscal_number: String,
        endpoint: Option<String>,
        report: crate::services::reconciliation::adopt::DryRun,
    },
}

/// The register's taxpayer numbers from its configuration — `(tax number, VAT payer number)`,
/// either may be in a document's `TN` (`adopt::TaxNumbers`) — or the usual refusals.
fn adopt_tax_numbers(
    config: sqlx::Result<Option<crate::db::repositories::fiscal_number_config::FnConfig>>,
    fiscal_number: &str,
) -> Result<(String, Option<String>), AdminError> {
    config
        .map_err(|e| AdminError::Infrastructure(format!("adopt-register: {e}")))?
        .map(|c| (c.tax_number, c.vat_payer_inn))
        .ok_or_else(|| AdminError::FiscalNumberNotInConfig(fiscal_number.to_string()))
}

/// `prro admin adopt-register` — continue the chain of a register that never issued a document
/// here from the tax service's latest document (`services::reconciliation::adopt::adopt`),
/// `actor` in the actor column of its rows (`None` — the command line). The caller holds the
/// register's write lease. Refusals become typed errors.
pub async fn adopt_register_by(
    pool: &SqlitePool,
    fiscal_number: &str,
    tax: crate::services::reconciliation::adopt::TaxService<'_>,
    actor: Option<&str>,
    next_z_number: Option<u32>,
) -> Result<AdoptRegisterOutcome, AdminError> {
    let opts = crate::services::reconciliation::adopt::AdoptOptions {
        next_z_number,
        resume_after_other_program: false,
    };
    adopt_register_with(pool, fiscal_number, tax, actor, opts).await
}

/// [`adopt_register_by`] with every option — `opts.resume_after_other_program`: the operator's
/// consent to adopt a register WITH history here (`--resume-after-other-program`, the admin
/// page's confirmation of «Прийняти касу заново»).
pub async fn adopt_register_with(
    pool: &SqlitePool,
    fiscal_number: &str,
    tax: crate::services::reconciliation::adopt::TaxService<'_>,
    actor: Option<&str>,
    opts: crate::services::reconciliation::adopt::AdoptOptions,
) -> Result<AdoptRegisterOutcome, AdminError> {
    use crate::services::reconciliation::adopt::{self, Adoption, TaxNumbers};

    let fn_owned = || fiscal_number.to_string();
    let (tax_number, vat_payer_inn) = adopt_tax_numbers(
        crate::db::repositories::fiscal_number_config::get(pool, fiscal_number).await,
        fiscal_number,
    )?;
    let numbers = TaxNumbers {
        tax_number: &tax_number,
        vat_payer_inn: vat_payer_inn.as_deref(),
    };
    let outcome = adopt::adopt(pool, fiscal_number, numbers, tax, actor, opts)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("adopt-register: {e:#}")))?;
    match outcome {
        Adoption::Adopted(adopted) => Ok(AdoptRegisterOutcome::Adopted {
            fiscal_number: fn_owned(),
            adopted,
            codes_after: None,
        }),
        Adoption::AlreadyInStep {
            dps_last_chk_id,
            z_raised,
        } => Ok(AdoptRegisterOutcome::AlreadyInStep {
            fiscal_number: fn_owned(),
            dps_last_chk_id,
            z_raised,
        }),
        Adoption::Genesis { z_raised } => Ok(AdoptRegisterOutcome::Genesis {
            fiscal_number: fn_owned(),
            z_raised,
        }),
        Adoption::Refused(refusal) => Err(AdminError::AdoptRefused {
            fiscal_number: fn_owned(),
            refusal: Box::new(refusal),
        }),
        Adoption::NotAsked(not_asked) => Err(AdminError::AdoptNotAsked {
            fiscal_number: fn_owned(),
            not_asked,
        }),
    }
}

/// `prro admin adopt-register --dry-run` — every check [`adopt_register_by`] makes and its
/// verdict, writing nothing (`services::reconciliation::adopt::dry_run`). Every finding,
/// refusals included, is an `Ok` [`AdoptRegisterOutcome::DryRun`]; the command line's exit
/// code follows its verdict.
pub async fn dry_run_adopt_register(
    pool: &SqlitePool,
    fiscal_number: &str,
    tax: crate::services::reconciliation::adopt::TaxService<'_>,
    next_z_number: Option<u32>,
) -> Result<AdoptRegisterOutcome, AdminError> {
    let opts = crate::services::reconciliation::adopt::AdoptOptions {
        next_z_number,
        resume_after_other_program: false,
    };
    dry_run_adopt_register_with(pool, fiscal_number, tax, opts).await
}

/// [`dry_run_adopt_register`] with every option: the report of the real run with the same
/// options (a register with history refuses without `opts.resume_after_other_program`).
pub async fn dry_run_adopt_register_with(
    pool: &SqlitePool,
    fiscal_number: &str,
    tax: crate::services::reconciliation::adopt::TaxService<'_>,
    opts: crate::services::reconciliation::adopt::AdoptOptions,
) -> Result<AdoptRegisterOutcome, AdminError> {
    use crate::services::reconciliation::adopt::{self, TaxNumbers};

    let (tax_number, vat_payer_inn) = adopt_tax_numbers(
        crate::db::repositories::fiscal_number_config::get(pool, fiscal_number).await,
        fiscal_number,
    )?;
    let numbers = TaxNumbers {
        tax_number: &tax_number,
        vat_payer_inn: vat_payer_inn.as_deref(),
    };
    let report = adopt::dry_run(pool, fiscal_number, numbers, tax, opts)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("adopt-register --dry-run: {e:#}")))?;
    Ok(AdoptRegisterOutcome::DryRun {
        fiscal_number: fiscal_number.to_string(),
        endpoint: tax.endpoint.map(str::to_string),
        report,
    })
}

/// B1 (part 2, §4.1) — the operator RESOLUTION surface for a `PENDING_APPLY` reservation.
///
/// The B1 guard (`98a356f`) makes `reset_stop_mode` REFUSE while an `OUTCOME_OBSERVED +
/// PENDING_APPLY` reservation is unresolved (a blind `STOP_MODE → GOING_ONLINE` flip would brick
/// completion forever). This is the missing counterpart: the operator supplies a typed
/// [`OperatorResolution`] and the reservation is completed via the repository's
/// [`complete_operator_pending`] — the single release surface (full authority CAS + origin-split
/// effect + `APPLIED` + active-pointer clear + mode CAS out of STOP_MODE), all in ONE
/// `BEGIN IMMEDIATE`. A refusal rolls the whole tx back (nothing mutated).
///
/// The `fiscal_number` argument is a SAFETY cross-check: the named FN must own the reservation
/// (a typo that names the wrong FN — but a real reservation id belonging to ANOTHER FN — is
/// refused BEFORE the tx). No pre-tx DPS probe is performed HERE: both entrances of a person's
/// ruling (`operator_actions::ActionRunner`) ask the tax service first
/// (`services::reconciliation::accepted_check`).
pub async fn resolve_operator_pending(
    pool: &SqlitePool,
    fiscal_number: &str,
    reservation_id: ReservationId,
    resolution: OperatorResolution,
) -> Result<ResolveOutcome, AdminError> {
    resolve_operator_pending_by(pool, fiscal_number, reservation_id, resolution, None).await
}

/// Why a ruling's transaction did not go through.
fn ruling_error(fiscal_number: &str, e: anyhow::Error) -> AdminError {
    let fiscal_number = fiscal_number.to_string();
    match e.downcast::<OperatorCompletionError>() {
        // Infra DB error inside the envelope → EX_NOINPUT, not a stale-resolution refusal.
        Ok(OperatorCompletionError::Db(dbe)) => {
            AdminError::Infrastructure(format!("resolve envelope db: {dbe}"))
        }
        Ok(OperatorCompletionError::Completion(CompletionError::Db(dbe))) => {
            AdminError::Infrastructure(format!("resolve envelope db: {dbe}"))
        }
        Ok(oce @ OperatorCompletionError::NotAcceptedOfflineAcrossShifts { .. }) => {
            AdminError::ResolutionRefusedAcrossShifts {
                fiscal_number,
                reason: oce.to_string(),
            }
        }
        Ok(oce @ OperatorCompletionError::HeldShift(_)) => {
            AdminError::ResolutionRefusedByItsShift {
                fiscal_number,
                reason: oce.to_string(),
            }
        }
        Ok(oce @ OperatorCompletionError::NotAcceptedOverSessionEnd) => {
            AdminError::ResolutionRefusedOverSessionEnd {
                fiscal_number,
                reason: oce.to_string(),
            }
        }
        Ok(OperatorCompletionError::DeliverRest(refusal)) => AdminError::DeliverRestRefused {
            fiscal_number,
            refusal,
        },
        Ok(oce) => AdminError::ResolutionRefused {
            fiscal_number,
            reason: oce.to_string(),
        },
        Err(other) => AdminError::Infrastructure(format!("resolve envelope: {other}")),
    }
}

/// The refusals of a ruling the ledger alone decides
/// (`operator_completion::refuse_by_the_ledger`), told BEFORE the tax service is asked about it.
/// Nothing is written; the ruling's own transaction checks them again.
pub(crate) async fn refuse_ruling_by_the_ledger(
    pool: &SqlitePool,
    fiscal_number: &str,
    reservation_id: ReservationId,
    resolution: &OperatorResolution,
) -> Result<(), AdminError> {
    let resolution = resolution.clone();
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            crate::services::reconciliation::operator_completion::refuse_by_the_ledger(
                tx,
                reservation_id,
                &resolution,
            )
            .await
            .map(|_| ())
            .map_err(anyhow::Error::from)
        })
    })
    .await
    .map_err(|e| ruling_error(fiscal_number, e))
}

/// Is the reservation's document the standing END of the register's offline session being delivered:
/// the drain stopped over it, so a ruling on it is followed by "resume delivery".
async fn rules_on_the_sessions_end(
    pool: &SqlitePool,
    fiscal_number: &str,
    reservation_id: ReservationId,
) -> sqlx::Result<bool> {
    let mut conn = pool.acquire().await?;
    let end = crate::services::offline_sync::session_end::of_the_session_delivered(
        &mut conn,
        fiscal_number,
    )
    .await?;
    let Some((_, end)) = end.filter(|(_, end)| !end.dead) else {
        return Ok(false);
    };
    let document: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT document_id FROM delivery_reservation WHERE reservation_id = ?")
            .bind(&reservation_id[..])
            .fetch_optional(&mut *conn)
            .await?;
    Ok(document.is_some_and(|id| id == end.document_id.as_bytes()))
}

/// [`resolve_operator_pending`] with `actor` in the actor column of its `OPERATOR_COMPLETION`
/// row (`None` — the command line, as it always was).
pub async fn resolve_operator_pending_by(
    pool: &SqlitePool,
    fiscal_number: &str,
    reservation_id: ReservationId,
    resolution: OperatorResolution,
    actor: Option<&str>,
) -> Result<ResolveOutcome, AdminError> {
    let reservation_id_hex: String = reservation_id.iter().map(|b| format!("{b:02x}")).collect();

    // (1) Pre-read (read-only, OUTSIDE the tx — invariant #1): the reservation must exist AND the
    // operator's --fiscal-number must own it. A mismatch is refused before any mutation.
    let reservation_fn: Option<String> = sqlx::query_scalar(
        "SELECT fiscal_number FROM delivery_reservation WHERE reservation_id = ?",
    )
    .bind(&reservation_id[..])
    .fetch_optional(pool)
    .await
    .map_err(|e| AdminError::Infrastructure(format!("read reservation fiscal_number: {e}")))?;
    match reservation_fn {
        None => {
            return Err(AdminError::ResolutionRefused {
                fiscal_number: fiscal_number.to_string(),
                reason: format!("reservation {reservation_id_hex} not found"),
            })
        }
        Some(f) if f != fiscal_number => {
            return Err(AdminError::ReservationFnMismatch {
                fiscal_number: fiscal_number.to_string(),
                reservation_id: reservation_id_hex,
                reservation_fn: f,
            })
        }
        Some(_) => {}
    }

    // (2) Atomic completion, through the ORCHESTRATOR (`complete_operator_resolution`) — not the
    // repository core directly. bd PRRO_GATE-k3y: calling the core here skipped the two things the
    // orchestrator owns — the shift-state projection (`apply_shift_transition`, the sole
    // `node_state.shift_state` writer) and the Critical `OPERATOR_COMPLETION` audit. An
    // operator-Accepted ONLINE SHIFT_OPEN therefore reached `SENT` (SFN stamped, seed advanced)
    // while `shifts.state` stayed `OPENING`; the next boot after the document terminalised then saw
    // a mid-transition shift with no pending work and applied branch (e2) orphan recovery — shift
    // → `ERROR`, projection → `Closed` — while DPS held the shift OPEN. The orchestrator applies
    // the §3.4 edge in the SAME `BEGIN IMMEDIATE` as the core, so a projection failure rolls the
    // whole completion back rather than issuing with a divergent local view.
    //
    // Fails CLOSED (whole tx rolls back) on any stale-authority / origin / fork-guard / projection
    // breach — mapped to a typed AdminError below.
    let actor_owned = actor.map(str::to_string);
    // …and whether step (4) follows. Read before the ruling: after it the document is not the
    // session's standing END any more.
    let resumes = match resolution {
        OperatorResolution::Accepted { .. }
        | OperatorResolution::NotAcceptedOffline
        | OperatorResolution::NotAcceptedOfflineDeliverRest => true,
        OperatorResolution::NotAccepted => {
            rules_on_the_sessions_end(pool, fiscal_number, reservation_id)
                .await
                .map_err(|e| AdminError::Infrastructure(format!("read the session's END: {e}")))?
        }
        OperatorResolution::MacReseed { .. } => false,
    };
    let result: CompletionResult = with_immediate(pool, move |tx| {
        Box::pin(async move {
            complete_operator_resolution_as(tx, reservation_id, resolution, actor_owned.as_deref())
                .await
                .map_err(anyhow::Error::from)
        })
    })
    .await
    .map_err(|e| ruling_error(fiscal_number, e))?;

    // (3) bd PRRO_GATE-wcq — a `NotAcceptedOffline` ruling cancels every later offline document
    // of the session, and that cohort can contain the shift's own Z (or SHIFT_OPEN). The shift
    // then rests in `ClosingLocalPendingDrain` / `OpenedLocalPendingDrain` with nothing left to
    // drain it out. Boot sweep SW-2 escalates such a shift to manual reconciliation; do the same
    // here, at once, so the ledger is not left for the next start in a state its own oracle
    // reports (`OrphanedPendingDrainShift`). Own transaction, AFTER the completion committed —
    // the same best-effort shape as the abort path (fix (b)): a failure here must not turn a
    // committed ruling into an error, and the boot sweep re-runs the escalation idempotently.
    let orphaned_shift_escalated = match crate::db::repositories::node_state::get(pool, fiscal_number).await {
        Ok(Some(ns)) => {
            match crate::services::offline_sync::backlog_drain::escalate_orphaned_pending_drain_shift(
                pool,
                fiscal_number,
                &ns,
                "orphaned_pending_drain_shift",
                "OPERATOR_COMPLETION_ORPHANED_PENDING_DRAIN_SHIFT_ESCALATE_MANUAL",
                "OPERATOR_COMPLETION_ORPHANED_PENDING_DRAIN_SHIFT_NO_SHIFT",
            )
            .await
            {
                Ok(outcome) => outcome.is_some(),
                Err(e) => {
                    tracing::error!(
                        fiscal_number,
                        error = %format!("{e:?}"),
                        "operator completion: orphaned pending-drain shift escalation failed — boot SW-2 re-runs it"
                    );
                    false
                }
            }
        }
        Ok(None) => false,
        Err(e) => {
            tracing::error!(
                fiscal_number,
                error = %format!("{e:#}"),
                "operator completion: node_state read failed — boot SW-2 re-runs the orphan check"
            );
            false
        }
    };

    // (4) bd `PRRO_GATE-frt` — after an `Accepted` or `NotAcceptedOffline` ruling, or a
    // `NotAccepted` one on the END of the session being delivered (bd `PRRO_GATE-pp16`), "resume
    // delivery": the held document of an offline drain's stop is ruled, so the register's shifts
    // return to their states before the stop and the next drain tick carries on — or, nothing left
    // to deliver, completes the session (`delivery_resume`, the ONE implementation the command
    // `resume-delivery` and the maintenance page call too). Were it lost between the two commits,
    // the drain's next pass repeats it for a ruled-out document. Own transaction, AFTER the
    // ruling committed: a refusal or a fault never turns the committed ruling into an error — it
    // is logged, recorded (a refusal: one `DELIVERY_RESUME_REFUSED` row; nothing to resume —
    // no shift in manual reconciliation, as after a lost answer — writes nothing) and returned.
    let delivery_resume = if resumes {
        use crate::services::reconciliation::delivery_resume::{
            resume_after_ruling, DeliveryResumeOutcome, ResumeError,
        };
        match resume_after_ruling(
            pool,
            fiscal_number,
            actor,
            &crate::services::time_budget::SystemClock,
        )
        .await
        {
            Ok(None) => None,
            Ok(Some(resumed)) => Some(DeliveryResumeOutcome::Resumed(resumed)),
            Err(ResumeError::Refused(refusal)) => {
                tracing::info!(
                    fiscal_number,
                    code = refusal.code(),
                    "operator completion: delivery not resumed after the ruling — {}",
                    refusal.message()
                );
                Some(DeliveryResumeOutcome::Refused(refusal))
            }
            Err(ResumeError::Internal(e)) => {
                tracing::error!(
                    fiscal_number,
                    error = %format!("{e:#}"),
                    "operator completion: delivery resume failed — the ruling stands; run prro \
                     admin resume-delivery"
                );
                Some(DeliveryResumeOutcome::Failed(format!("{e:#}")))
            }
        }
    } else {
        None
    };

    let mode_target = match result.mode_target {
        ModeTarget::Online => "ONLINE",
        ModeTarget::GoingOnline => "GOING_ONLINE",
        ModeTarget::Blocked => "BLOCKED",
    };
    Ok(ResolveOutcome {
        fiscal_number: fiscal_number.to_string(),
        reservation_id_hex,
        applied: result.applied,
        mode_target,
        seed_advanced: result.seed_advanced,
        server_fiscal_no: result.server_fiscal_no,
        cancelled_cohort_count: result.cancelled_cohort.len(),
        kept_tail_count: result.kept_tail.len(),
        orphaned_shift_escalated,
        document_state_after: None,
        delivery_resume,
    })
}

/// `prro admin resume-delivery --fn <FN>` (and the maintenance page's «Продовжити передачу»):
/// after the operator's ruling on the held document of an offline drain's stop, the
/// register's shifts return to their states before the stop
/// ([`crate::services::reconciliation::delivery_resume::resume_delivery`]). A register the
/// database does not know is refused before anything is written; a refusal leaves one
/// `DELIVERY_RESUME_REFUSED` row. The caller holds the register's write lease.
pub async fn resume_delivery_by(
    pool: &SqlitePool,
    fiscal_number: &str,
    actor: Option<&str>,
    clock: &dyn crate::services::time_budget::Clock,
) -> Result<crate::services::reconciliation::delivery_resume::Resumed, AdminError> {
    use crate::services::reconciliation::delivery_resume::{resume_delivery, ResumeError};
    read_mode(pool, fiscal_number).await?;
    resume_delivery(pool, fiscal_number, actor, clock)
        .await
        .map_err(|e| match e {
            ResumeError::Refused(refusal) => AdminError::DeliveryResumeRefused {
                fiscal_number: fiscal_number.to_string(),
                refusal: Box::new(refusal),
            },
            ResumeError::Internal(e) => {
                AdminError::Infrastructure(format!("resume-delivery: {e:#}"))
            }
        })
}

/// `prro admin retry-delivery --fn <FN>` (and the maintenance page's «Передати ще раз»): send an
/// offline document the drain holds, or an online one held after a lost answer, once more — the same
/// stored bytes, after the tax service's `lastChk` showed its predecessor
/// ([`crate::services::reconciliation::delivery_retry::retry_delivery`]); accepted with the tax
/// service's id, then delivery resumes (an online document: the caller drives it on to `ACK`,
/// `held_resolution::converge_after_accept_for_reservation`). A register the database does not know
/// is refused before
/// anything is written. The caller holds the register's write lease; `dps` and `fn_sign` are the
/// register's own.
pub async fn retry_delivery_by(
    pool: &SqlitePool,
    dps: &dyn crate::transports::dps::channel::DpsChannel,
    fn_sign: &crate::transports::dps::dto::CheckSignBlob,
    fiscal_number: &str,
    actor: Option<&str>,
    clock: &dyn crate::services::time_budget::Clock,
) -> Result<crate::services::reconciliation::delivery_retry::Retried, AdminError> {
    read_mode(pool, fiscal_number).await?;
    crate::services::reconciliation::delivery_retry::retry_delivery(
        pool,
        dps,
        fn_sign,
        fiscal_number,
        actor,
        clock,
    )
    .await
    .map_err(|e| delivery_retry_error(fiscal_number, e))
}

/// Why a delivery was not made again, as the action's error.
pub(crate) fn delivery_retry_error(
    fiscal_number: &str,
    e: crate::services::reconciliation::delivery_retry::RetryError,
) -> AdminError {
    use crate::services::reconciliation::delivery_retry::RetryError;
    match e {
        RetryError::Refused(refusal) => AdminError::DeliveryRetryRefused {
            fiscal_number: fiscal_number.to_string(),
            refusal: Box::new(refusal),
        },
        RetryError::Internal(e) => AdminError::Infrastructure(format!("retry-delivery: {e:#}")),
    }
}

/// `prro admin recheck-document --fn <FN> --document <ID>` (and the maintenance page's «Перевірити в
/// ДПС ще раз»): a document the `SENT` probe sent to manual reconciliation goes back to `SENT` and
/// the same probe asks about it again
/// ([`crate::services::reconciliation::document_recheck::recheck`]). The caller holds the register's
/// write lease; `view` is the register's own key and tax-service address.
pub async fn recheck_document_by(
    pool: &SqlitePool,
    view: &crate::services::reconciliation::RuntimeView<'_>,
    fiscal_number: &str,
    document_id: crate::db::models::ids::DocumentId,
    actor: Option<&str>,
) -> Result<crate::services::reconciliation::document_recheck::Rechecked, AdminError> {
    use crate::services::reconciliation::document_recheck::{recheck, RecheckError};
    recheck(pool, view, fiscal_number, document_id, actor)
        .await
        .map_err(|e| match e {
            RecheckError::Refused(refusal) => AdminError::DocumentRecheckRefused {
                fiscal_number: fiscal_number.to_string(),
                refusal,
            },
            RecheckError::Internal(e) => {
                AdminError::Infrastructure(format!("recheck-document: {e:#}"))
            }
        })
}

/// bd `PRRO_GATE-6bj` step 2 — [`resolve_operator_pending`] followed, for an `Accepted` ruling, by
/// the SAME convergence the automatic resolver runs
/// ([`crate::services::reconciliation::held_resolution::converge_after_accept`]): the accepted
/// document is driven on to `ACK` before the register trades again, so a later sale cannot
/// supersede its `lastChk` and strand it `SENT`. `view` is the register's tax-service channel and
/// key. The ruling itself is unchanged; a convergence failure leaves the committed ruling standing
/// (the runtime convergence tick retries) and is reported through `document_state_after`.
pub async fn resolve_operator_pending_and_converge(
    pool: &SqlitePool,
    fiscal_number: &str,
    reservation_id: ReservationId,
    resolution: OperatorResolution,
    view: &crate::services::reconciliation::RuntimeView<'_>,
) -> Result<ResolveOutcome, AdminError> {
    let accepted = matches!(resolution, OperatorResolution::Accepted { .. });
    let mut outcome =
        resolve_operator_pending(pool, fiscal_number, reservation_id, resolution).await?;
    if accepted {
        outcome.document_state_after = Some(
            crate::services::reconciliation::held_resolution::converge_after_accept_for_reservation(
                pool,
                view,
                fiscal_number,
                reservation_id,
            )
            .await
            .map_err(|e| AdminError::Infrastructure(format!("converge after accept: {e}")))?,
        );
    }
    Ok(outcome)
}

/// Outcome of `prro admin check-held`: one automatic resolution attempt, as the service runs it.
#[derive(Debug)]
pub enum CheckHeldOutcome {
    /// No transient hold rests on the register (no wire call was made).
    NothingHeld { fiscal_number: String },
    /// The attempt ran; the resolution says what was learnt and done.
    Ran {
        fiscal_number: String,
        resolution: crate::services::reconciliation::held_resolution::HeldResolution,
    },
}

/// `prro admin check-held --fn <FN>` — one automatic held-send resolution attempt, through the SAME
/// core the service's held-probe loop runs ([`crate::App::resolve_held_for_fn`]). The service must
/// be stopped (`App::boot` takes the singleton lock). Uses the register's own key and tax-service
/// address, as the service does.
pub async fn run_check_held(
    config_path: &Path,
    fiscal_number: &str,
) -> Result<CheckHeldOutcome, AdminError> {
    let (app, registry, fn_sign) = boot_register(config_path, fiscal_number).await?;
    let binding = registry
        .get(fiscal_number)
        .ok_or_else(|| AdminError::NoOperatorKey(fiscal_number.to_string()))?;
    let view = crate::services::reconciliation::RuntimeView {
        dps: binding.dps.as_ref(),
        signing_ctx: &binding.sign_ctx,
        fn_sign: &fn_sign,
    };
    match app
        .resolve_held_for_fn(fiscal_number, &view)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("check-held: {e}")))?
    {
        None => Ok(CheckHeldOutcome::NothingHeld {
            fiscal_number: fiscal_number.to_string(),
        }),
        Some(resolution) => Ok(CheckHeldOutcome::Ran {
            fiscal_number: fiscal_number.to_string(),
            resolution,
        }),
    }
}

// ─── A′.3 PR-O1 — offline operator surface (mode-seam + open_session + seed-codes) ───

/// Pre-read `node_state.mode` for an actionable wrong-mode diagnostic
/// (mirrors `reset_stop_mode`'s pre-read; the in-tx CAS guard still enforces
/// correctness under a concurrent probe).  Missing row → `FiscalNumberNotFound`.
async fn read_mode(pool: &SqlitePool, fiscal_number: &str) -> Result<String, AdminError> {
    let observed: Option<String> =
        sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_optional(pool)
            .await
            .map_err(|e| AdminError::Infrastructure(format!("read node_state.mode: {e}")))?;
    observed.ok_or_else(|| AdminError::FiscalNumberNotFound(fiscal_number.to_string()))
}

/// A′.3 PR-O1 — operator **GO_OFFLINE** (the public DOOR).  Gated behind
/// [`crate::services::offline_sync::offline_surface::FULL_OFFLINE_SURFACE_READY`]:
/// fail-closed with [`AdminError::OfflineSurfaceNotReady`] while the drain
/// path is not yet enabled (O1).  The live door lands in O2 with the flag
/// flip + coupling-pin.  The machinery ([`go_offline_inner`]) is proven in O1
/// by direct unit tests + the offline reachability e2e (direct seams).
pub async fn go_offline(
    pool: &SqlitePool,
    fiscal_number: &str,
    reason: &str,
) -> Result<GoOfflineOutcome, AdminError> {
    go_offline_as(pool, fiscal_number, reason, "ADMIN_GO_OFFLINE").await
}

/// [`go_offline`] for a caller that is not the operator: the same gate and the same
/// machinery, recorded under `audit_event` instead of `ADMIN_GO_OFFLINE` (the automatic
/// entry on an outage, `services::offline_sync::auto_entry` — its row is a WARNING: routine
/// recovery, not a person's decision). The session's `opened_at` is the
/// wall clock, like the App's drain that later closes it (`App::drain_offline_backlog_*`).
pub(crate) async fn go_offline_as(
    pool: &SqlitePool,
    fiscal_number: &str,
    reason: &str,
    audit_event: &'static str,
) -> Result<GoOfflineOutcome, AdminError> {
    crate::services::offline_sync::offline_surface::ensure_full_offline_surface_ready()
        .map_err(|_| AdminError::OfflineSurfaceNotReady)?;
    go_offline_inner(pool, fiscal_number, reason, audit_event, None).await
}

/// [`go_offline`] with `actor` in the actor column of its `ADMIN_GO_OFFLINE` row (`None` — the
/// command line), the session's `opened_at` stamped from `clock` (the operator actions' clock,
/// the one their monthly-limit refusal reads), and the register HELD offline for `hold_s`
/// seconds (`offline_sync::offline_hold`; `0` — not held).
///
/// `standing` — the hold that stands on the register, as the caller has it from the one answer
/// (`ActionRunner::standing_hold`; under the same lease). A register that is offline and held gets
/// the new term in place of the old one — a person's in place of anybody's, the collector's in
/// place of its own only ([`AdminError::HeldByAPerson`]).
pub async fn go_offline_by(
    pool: &SqlitePool,
    fiscal_number: &str,
    reason: &str,
    actor: Option<&str>,
    clock: &dyn crate::services::time_budget::Clock,
    hold_s: u32,
    standing: Option<crate::services::offline_sync::offline_hold::Hold>,
) -> Result<GoOfflineOutcome, AdminError> {
    use crate::services::offline_sync::offline_hold;
    crate::services::offline_sync::offline_surface::ensure_full_offline_surface_ready()
        .map_err(|_| AdminError::OfflineSurfaceNotReady)?;
    let by = actor.unwrap_or(offline_hold::BY_CLI);
    if hold_s > 0 && !reason.trim().is_empty() && read_mode(pool, fiscal_number).await? == "OFFLINE"
    {
        if let Some(was) = standing {
            if by == offline_hold::BY_COLLECTOR && was.by_a_person() {
                return Err(AdminError::HeldByAPerson {
                    fiscal_number: fiscal_number.to_string(),
                    by: was.by,
                    until: was.until,
                });
            }
            let hold = offline_hold::Hold::new(&was.session, by, hold_s, clock.now_utc());
            offline_hold::replace(pool, fiscal_number, &was, hold.clone(), reason)
                .await
                .map_err(|e| {
                    AdminError::Infrastructure(format!("replace the offline hold: {e}"))
                })?;
            return Ok(GoOfflineOutcome {
                fiscal_number: fiscal_number.to_string(),
                offline_session_id: hold.session,
                hold_until: Some(hold.until),
                hold_for_s: hold_s,
                hold_replaced: true,
            });
        }
    }
    go_offline_inner_at(
        pool,
        clock,
        fiscal_number,
        reason,
        "ADMIN_GO_OFFLINE",
        actor,
        hold_s,
    )
    .await
}

/// The operator's go-offline (`operator_actions`, both entrances — the command line and the
/// admin page) needs an offline code: the new session's first document, its BEGIN, takes one,
/// and with none the register would be OFFLINE and unable to issue anything. Refused with
/// [`AdminError::NoOfflineCodes`] by the one count of codes a document can take
/// (`offline_sessions::usable_codes`) — one is enough for a person's order; the automatic entry asks
/// for what its document needs. Reads only, before anything is written, under the
/// caller's register lease. [`go_offline_by`]'s own refusals keep their place: a missing reason
/// and a register that is unknown or not `ONLINE` pass here and are refused there. The library
/// door [`go_offline`] does not ask.
pub(crate) async fn refuse_go_offline_without_codes(
    pool: &SqlitePool,
    fiscal_number: &str,
    reason: &str,
) -> Result<(), AdminError> {
    if reason.trim().is_empty()
        || read_mode(pool, fiscal_number).await.ok().as_deref() != Some("ONLINE")
    {
        return Ok(());
    }
    let free = crate::db::repositories::offline_sessions::usable_codes(pool, fiscal_number)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("read offline codes: {e}")))?;
    if free == 0 {
        return Err(AdminError::NoOfflineCodes {
            fiscal_number: fiscal_number.to_string(),
        });
    }
    Ok(())
}

/// The in-envelope refusal of [`go_offline_inner`] when a delivery is in flight — a typed
/// marker carried through the envelope's `anyhow::Error` and mapped to
/// [`AdminError::DeliveryInFlight`].
#[derive(Debug)]
struct DeliveryInFlightRefusal;

impl std::fmt::Display for DeliveryInFlightRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "a document is still on its way to the tax service (an in-flight delivery \
             reservation)",
        )
    }
}

impl std::error::Error for DeliveryInFlightRefusal {}

/// The operator's go-offline (`operator_actions`, both entrances) past an ENFORCED monthly limit:
/// refused with [`AdminError::MonthLimitReached`] by the automatic entry's own predicate
/// ([`crate::services::time_budget::offline_month_used_up`]). Reads only, before anything is
/// written, under the caller's register lease. [`go_offline_by`]'s own refusals keep their place:
/// a missing reason and a register that is unknown or not `ONLINE` pass here and are refused
/// there. The library door [`go_offline`] does not ask.
pub(crate) async fn refuse_go_offline_past_month_limit(
    pool: &SqlitePool,
    clock: &dyn crate::services::time_budget::Clock,
    toggles: crate::services::time_budget::EnforcementToggles,
    fiscal_number: &str,
    reason: &str,
) -> Result<(), AdminError> {
    if reason.trim().is_empty()
        || read_mode(pool, fiscal_number).await.ok().as_deref() != Some("ONLINE")
    {
        return Ok(());
    }
    let used_up =
        crate::services::time_budget::offline_month_used_up(pool, clock, toggles, fiscal_number)
            .await
            .map_err(|e| {
                AdminError::Infrastructure(format!("read the monthly offline time: {e}"))
            })?;
    if used_up {
        return Err(AdminError::MonthLimitReached {
            fiscal_number: fiscal_number.to_string(),
        });
    }
    Ok(())
}

/// The GO_OFFLINE machinery, gate-free (so O1 can prove the happy path while
/// the door stays shut).  Atomic per one `with_immediate` envelope:
///   0. Refuse (nothing written) while a delivery reservation is in flight —
///      the S7-2 fence ([`AdminError::DeliveryInFlight`]).
///   1. CAS `node_state.mode` ONLINE → OFFLINE (MODE-ONLY; `shift_state`
///      untouched — Frozen #3).
///   2. Open an OFFLINE session (insert OPENING + Opening→Open CAS) so an
///      OPEN session exists BEFORE any offline doc (closes the
///      Offline-but-no-session window that `stage_offline_ack` Step-4 would
///      otherwise reject with `NoActiveSession`).
///   3. Emit `OFFLINE_SESSION_OPENED` (W5 parity) + the `audit_event` row:
///      `ADMIN_GO_OFFLINE` Critical, `AUTO_GO_OFFLINE` (the automatic entry)
///      Warning.
///
/// The session's `opened_at` is the wall clock here; [`go_offline_inner_at`] takes it from the
/// caller's clock.
async fn go_offline_inner(
    pool: &SqlitePool,
    fiscal_number: &str,
    reason: &str,
    audit_event: &'static str,
    actor: Option<&str>,
) -> Result<GoOfflineOutcome, AdminError> {
    go_offline_inner_at(
        pool,
        &crate::services::time_budget::SystemClock,
        fiscal_number,
        reason,
        audit_event,
        actor,
        0,
    )
    .await
}

/// [`go_offline_inner`] stamping the new session's `opened_at` from `clock` — the anchor of the
/// 36 h session limit and of the 168 h month, judged against that same clock's now — and, with
/// `hold_s` above 0, writing the session's hold in the same envelope.
async fn go_offline_inner_at(
    pool: &SqlitePool,
    clock: &dyn crate::services::time_budget::Clock,
    fiscal_number: &str,
    reason: &str,
    audit_event: &'static str,
    actor: Option<&str>,
    hold_s: u32,
) -> Result<GoOfflineOutcome, AdminError> {
    if reason.trim().is_empty() {
        return Err(AdminError::EmptyReason);
    }
    let observed = read_mode(pool, fiscal_number).await?;
    if observed != "ONLINE" {
        return Err(AdminError::NotInExpectedMode {
            fiscal_number: fiscal_number.to_string(),
            observed_mode: observed,
            expected: "ONLINE",
        });
    }

    let fn_owned = fiscal_number.to_string();
    let reason_owned = reason.to_string();
    let session_id = crate::db::models::ids::OfflineSessionId::new();
    let now = clock.now_utc();
    let opened_at = now.to_rfc3339();
    let id_hex = crate::services::write_path::types::hex_encode_lower(session_id.as_bytes());
    let id_hex_ret = id_hex.clone();
    let actor_owned = actor.map(str::to_string);
    let hold = (hold_s > 0).then(|| {
        use crate::services::offline_sync::offline_hold::{Hold, BY_CLI};
        Hold::new(&id_hex, actor.unwrap_or(BY_CLI), hold_s, now)
    });
    let hold_until = hold.as_ref().map(|h| h.until);
    // The automatic entry on an outage is routine recovery — nobody has to act; the operator's
    // command stays CRITICAL.
    let severity =
        if audit_event == crate::services::offline_sync::auto_entry::AUTO_GO_OFFLINE_EVENT {
            crate::db::models::enums::Severity::Warning
        } else {
            crate::db::models::enums::Severity::Critical
        };

    with_immediate(pool, move |tx| {
        Box::pin(async move {
            // (0) No offline entry while a delivery is in flight (S3-F2): the S7-2 fence —
            // the ONE predicate every offline writer asks — refuses BEFORE anything is
            // written. Otherwise the new session's BEGIN would be refused its code at sign
            // (`stage_sign`'s fence) and rest ABORTED, a slot the session can never refill.
            if crate::db::repositories::delivery_reservation::fn_fence_active_tx(tx, &fn_owned)
                .await?
            {
                return Err(anyhow::Error::new(DeliveryInFlightRefusal));
            }
            // (1) MODE-ONLY CAS ONLINE → OFFLINE.
            let flipped =
                crate::db::repositories::node_state::set_mode_offline_tx(tx, &fn_owned).await?;
            if !flipped {
                return Err(anyhow::anyhow!(
                    "admin: race detected during go_offline for fn={fn_owned} — mode CAS \
                     rows_affected=0 (concurrent state change; re-run command)"
                ));
            }
            // (2) Open the offline session atomically (same envelope).
            crate::db::repositories::offline_sessions::insert_opening(
                tx,
                &crate::db::repositories::offline_sessions::NewOpeningSession {
                    offline_session_id: session_id,
                    fiscal_number: &fn_owned,
                    opened_at: &opened_at,
                },
            )
            .await?;
            let outcome = crate::db::repositories::offline_sessions::transition_state(
                tx,
                session_id,
                crate::db::models::enums::OfflineSessionState::Opening,
                crate::db::models::enums::OfflineSessionState::Open,
                None,
            )
            .await?;
            if outcome != crate::db::repositories::fiscal_documents::TransitionOutcome::Applied {
                return Err(anyhow::anyhow!(
                    "admin: go_offline Opening→Open produced unexpected outcome: {outcome:?}"
                ));
            }
            // (3a) OFFLINE_SESSION_OPENED audit (W5 service parity).
            crate::db::repositories::audit_log::append_tx(
                tx,
                "offline_session",
                &id_hex,
                "OFFLINE_SESSION_OPENED",
                crate::db::models::enums::Severity::Info,
                None,
                None,
            )
            .await?;
            // (3b) `audit_event` (ADMIN_GO_OFFLINE Critical / AUTO_GO_OFFLINE Warning) with the
            // mode transition.
            let mut payload = serde_json::json!({
                "fiscal_number": fn_owned,
                "reason": reason_owned,
                "mode_before": "ONLINE",
                "mode_after": "OFFLINE",
                "offline_session_id": id_hex,
            });
            // (3c) The session's hold: with it, or not at all.
            if let Some(hold) = &hold {
                crate::services::offline_sync::offline_hold::put_tx(tx, &fn_owned, hold).await?;
                payload["hold_for_s"] = hold.for_s.into();
            }
            crate::db::repositories::audit_log::append_tx(
                tx,
                "fn",
                &fn_owned,
                audit_event,
                severity,
                actor_owned.as_deref(),
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
    })
    .await
    .map_err(|e| {
        if let Some(refusal) = e.downcast_ref::<DeliveryInFlightRefusal>() {
            AdminError::DeliveryInFlight {
                fiscal_number: fiscal_number.to_string(),
                reason: refusal.to_string(),
            }
        } else {
            AdminError::Infrastructure(format!("go_offline envelope: {e}"))
        }
    })?;

    Ok(GoOfflineOutcome {
        fiscal_number: fiscal_number.to_string(),
        offline_session_id: id_hex_ret,
        hold_until,
        hold_for_s: hold_s,
        hold_replaced: false,
    })
}

/// A′.3 PR-O1 — operator **GO_ONLINE** (the public recovery DOOR).  Gated
/// like [`go_offline`].
pub async fn go_online(
    pool: &SqlitePool,
    fiscal_number: &str,
    reason: &str,
) -> Result<GoOnlineOutcome, AdminError> {
    go_online_by(pool, fiscal_number, reason, None).await
}

/// [`go_online`] with `actor` in the actor column of its `ADMIN_GO_ONLINE` row (`None` — the
/// command line).
pub async fn go_online_by(
    pool: &SqlitePool,
    fiscal_number: &str,
    reason: &str,
    actor: Option<&str>,
) -> Result<GoOnlineOutcome, AdminError> {
    crate::services::offline_sync::offline_surface::ensure_full_offline_surface_ready()
        .map_err(|_| AdminError::OfflineSurfaceNotReady)?;
    go_online_inner(pool, fiscal_number, reason, actor).await
}

/// The GO_ONLINE machinery, gate-free: `offline_sync::going_online::go_online_tx`, shared with the
/// return-online probe.  CAS `node_state.mode`
/// `OFFLINE | GOING_OFFLINE → GOING_ONLINE` (MODE-ONLY) + `ADMIN_GO_ONLINE`
/// Critical audit.  The subsequent `GOING_ONLINE → ONLINE` convergence is
/// driven by the drain path — NOT here (inert until O2).  A hold of the offline
/// (`offline_sync::offline_hold`) is removed in the same envelope.
async fn go_online_inner(
    pool: &SqlitePool,
    fiscal_number: &str,
    reason: &str,
    actor: Option<&str>,
) -> Result<GoOnlineOutcome, AdminError> {
    use crate::services::offline_sync::going_online::{go_online_tx, Entrance, GoingOnline};
    if reason.trim().is_empty() {
        return Err(AdminError::EmptyReason);
    }
    let observed = read_mode(pool, fiscal_number).await?;
    if observed != "OFFLINE" && observed != "GOING_OFFLINE" {
        return Err(AdminError::NotInExpectedMode {
            fiscal_number: fiscal_number.to_string(),
            observed_mode: observed,
            expected: "OFFLINE or GOING_OFFLINE",
        });
    }

    let fn_owned = fiscal_number.to_string();
    let reason_owned = reason.to_string();
    let actor_owned = actor.map(str::to_string);

    let moved = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let entrance = Entrance::Person {
                reason: &reason_owned,
                actor: actor_owned.as_deref(),
            };
            go_online_tx(tx, &fn_owned, entrance).await
        })
    })
    .await
    .map_err(|e| AdminError::Infrastructure(format!("go_online envelope: {e}")))?;

    match moved {
        GoingOnline::Moved => Ok(GoOnlineOutcome {
            fiscal_number: fiscal_number.to_string(),
        }),
        GoingOnline::DeliveryHeld => Err(AdminError::DeliveryHeld {
            fiscal_number: fiscal_number.to_string(),
        }),
        GoingOnline::RegistrationNotConfirmed => {
            Err(AdminError::GoOnlineNotConfirmed(fiscal_number.to_string()))
        }
        GoingOnline::NotOffline => Err(AdminError::Infrastructure(format!(
            "go_online envelope: admin: race detected during go_online for \
             fn={fiscal_number} — mode CAS rows_affected=0 (concurrent state change; re-run \
             command)"
        ))),
    }
}

/// A′.3 PR-O1 (STOP-O1 ruling (b)) — manual offline-code provisioning for the
/// pilot drill.  Seeds `[first_lnd ..= last_lnd]` into the FN's `offline_codes`
/// pool via the tx-bound [`crate::db::repositories::offline_sessions::seed_code_range_tx`].
///
/// ⚠️ PILOT-DRILL AFFORDANCE, NOT a permanent mechanism.  The operator MUST
/// seed ONLY real DPS-issued ranges for this FN (from the DPS cabinet / prior
/// provisioning).  Invented codes would be sent to DPS on drain, rejected, and
/// cascade into RMR escalations.  The production code-fetch (a DPS ask-codes
/// request) is the named follow-up, co-scoped with the live campaign.
///
/// Validates the range (positive/ordered) and LOUD-rejects any overlap with the
/// existing pool (the primitive is INSERT OR IGNORE and would otherwise silently
/// dedupe a stale re-seed).  Emits `ADMIN_SEED_OFFLINE_CODES` Critical audit.
pub async fn seed_offline_codes(
    pool: &SqlitePool,
    fiscal_number: &str,
    first_lnd: i64,
    last_lnd: i64,
    reason: &str,
) -> Result<SeedCodesOutcome, AdminError> {
    if reason.trim().is_empty() {
        return Err(AdminError::EmptyReason);
    }
    if first_lnd < 1 || first_lnd > last_lnd {
        return Err(AdminError::InvalidCodeRange {
            first: first_lnd,
            last: last_lnd,
        });
    }
    let expected: u64 = (last_lnd - first_lnd + 1) as u64;
    let fn_owned = fiscal_number.to_string();
    let reason_owned = reason.to_string();
    // The overlap check + seed run in ONE `with_immediate` envelope so the
    // RESERVED lock serialises concurrent seeders: the LOUD overlap reject
    // cannot be raced past.  A pool-bound pre-check would TOCTOU — a concurrent
    // seed could slip codes into the range between the check and the tx, and
    // `seed_code_range_tx` (INSERT OR IGNORE) would then silently dedupe,
    // breaking the "seed exactly once" contract.  The typed AdminError is
    // carried out through `anyhow` and recovered by downcast (the
    // offline_session typed-error-preservation idiom).
    let result: Result<u64, anyhow::Error> = with_immediate(pool, move |tx| {
        Box::pin(async move {
            let overlap: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM offline_codes \
                 WHERE fiscal_number = ? AND code_lnd BETWEEN ? AND ?",
            )
            .bind(&fn_owned)
            .bind(first_lnd)
            .bind(last_lnd)
            .fetch_one(&mut **tx)
            .await?;
            if overlap > 0 {
                return Err(anyhow::Error::new(
                    AdminError::CodeRangeOverlapsExistingPool {
                        fiscal_number: fn_owned.clone(),
                        first: first_lnd,
                        last: last_lnd,
                        overlap_count: overlap,
                    },
                ));
            }
            let n = crate::db::repositories::offline_sessions::seed_code_range_tx(
                tx, &fn_owned, first_lnd, last_lnd,
            )
            .await?;
            // Defensive: after a clean (0-overlap) atomic check, INSERT OR IGNORE
            // must have inserted the WHOLE range.  A mismatch means the pool
            // moved under us — fail loud rather than silently under-seed.
            if n != expected {
                return Err(anyhow::anyhow!(
                    "seed_offline_codes: inserted {n} codes, expected {expected} for range \
                     [{first_lnd}..={last_lnd}] on fn={fn_owned} — unexpected pool state"
                ));
            }
            let payload = serde_json::json!({
                "fiscal_number": fn_owned,
                "reason": reason_owned,
                "first_lnd": first_lnd,
                "last_lnd": last_lnd,
                "inserted_count": n,
            });
            crate::db::repositories::audit_log::append_tx(
                tx,
                "fn",
                &fn_owned,
                "ADMIN_SEED_OFFLINE_CODES",
                crate::db::models::enums::Severity::Critical,
                None,
                Some(&payload.to_string()),
            )
            .await?;
            Ok::<u64, anyhow::Error>(n)
        })
    })
    .await;

    let inserted = match result {
        Ok(n) => n,
        Err(e) => {
            return Err(match e.downcast::<AdminError>() {
                Ok(admin_err) => admin_err,
                Err(other) => {
                    AdminError::Infrastructure(format!("seed_offline_codes envelope: {other}"))
                }
            });
        }
    };

    Ok(SeedCodesOutcome {
        fiscal_number: fiscal_number.to_string(),
        first_lnd,
        last_lnd,
        inserted_count: inserted,
    })
}

/// B8 test-support: seed a batch of DPS-issued opaque codes for `fiscal_number`
/// via [`crate::db::repositories::offline_sessions::insert_dps_codes_tx`].
///
/// Unlike [`seed_offline_codes`] (which seeds integer-range drill codes with
/// `dps_code NULL`), this function accepts explicit string codes and stores them
/// with `dps_code` set — the shape that `acquire_code_tx` requires after B8-1.
///
/// Intended for test helpers and pilot drills that need the realistic code shape.
/// No CLI exposure — pilot code injection uses the T=112 ask-codes flow in prod.
#[cfg(any(test, feature = "test-support"))]
pub async fn seed_dps_offline_codes(
    pool: &SqlitePool,
    fiscal_number: &str,
    codes: &[String],
) -> Result<crate::db::repositories::offline_sessions::InsertedSummary, AdminError> {
    if codes.is_empty() {
        return Ok(crate::db::repositories::offline_sessions::InsertedSummary {
            inserted: 0,
            deduped: 0,
        });
    }
    let fn_owned = fiscal_number.to_string();
    let codes_owned: Vec<String> = codes.to_vec();
    crate::db::tx::with_immediate(pool, move |tx| {
        Box::pin(async move {
            crate::db::repositories::offline_sessions::insert_dps_codes_tx(
                tx,
                &fn_owned,
                &codes_owned,
            )
            .await
            .map_err(anyhow::Error::from)
        })
    })
    .await
    .map_err(|e| AdminError::Infrastructure(format!("seed_dps_offline_codes: {e}")))
}

/// W2 / LOW-PR90-01 — abstract password-acquisition seam.  Production
/// CLI plugs in a [`RpasswordTtyPrompter`] (TTY) или [`StdinLinePrompter`]
/// (non-TTY pipe, for CI test harnesses); tests inject any
/// [`PasswordPrompter`] impl to drive [`acquire_password`] through
/// match / mismatch / empty / IO-error branches without touching the
/// real TTY.
///
/// # Executor safety
///
/// `prompt` is **synchronous and may block the calling thread for
/// unbounded duration** (until the operator finishes typing, or until
/// stdin returns EOF / IO error).  Callers MUST NOT invoke this trait
/// from an async context that runs on a tokio worker thread without
/// wrapping the call in `tokio::task::spawn_blocking`.  Acceptable
/// call sites: synchronous CLI entry points before `Runtime::block_on`,
/// or admin-only paths where the process is otherwise idle.
pub trait PasswordPrompter {
    /// Read one line of password input.  `prompt` is the human-readable
    /// "Password:" / "Repeat:" hint (CLI prints to stderr; tests can
    /// ignore).  Returns the typed string WITHOUT the trailing newline.
    fn prompt(&mut self, prompt: &str) -> std::io::Result<String>;
}

/// LOW-PR90-01 — acquire a cashier password via the supplied
/// [`PasswordPrompter`].  Behavior matrix:
///
///   - `is_tty = true`  → prompt twice, require exact match,
///     reject empty + reject all-whitespace.  Returns the verified
///     password.
///   - `is_tty = false` → single-line read from stdin pipe (no
///     confirmation; CI / scripted use case), reject empty +
///     all-whitespace.
///
/// Returns the plaintext as [`Zeroizing<Vec<u8>>`] so the byte buffer
/// is wiped from memory on drop (defence-in-depth — the obfuscated
/// BLOB lives in `operators.key_pass_enc` on disk, but the in-process
/// plaintext should not survive past the encode call site).
///
/// # Executor safety
///
/// Synchronous; see [`PasswordPrompter`] doc-block for the
/// blocking-thread caveat.
pub fn acquire_password<P: PasswordPrompter>(
    prompter: &mut P,
    is_tty: bool,
) -> Result<Zeroizing<Vec<u8>>, AdminError> {
    fn is_blank(s: &str) -> bool {
        s.is_empty() || s.chars().all(|c| c.is_whitespace())
    }
    // Intermediate `String` values from the prompter are wrapped in
    // `Zeroizing` immediately so the heap allocation of the typed
    // password is wiped on drop — without this, `String::drop` leaves
    // the bytes recoverable in freed heap pages until reuse.
    // `Zeroizing<String>` is available because `zeroize` 1.8 with the
    // default `alloc` feature implements `Zeroize for String` by
    // overwriting the string's bytes before deallocation.
    if is_tty {
        let first: Zeroizing<String> = Zeroizing::new(
            prompter
                .prompt("Cashier key password: ")
                .map_err(|e| AdminError::PasswordReadIo(e.to_string()))?,
        );
        if is_blank(&first) {
            return Err(AdminError::EmptyPassword);
        }
        let second: Zeroizing<String> = Zeroizing::new(
            prompter
                .prompt("Repeat password: ")
                .map_err(|e| AdminError::PasswordReadIo(e.to_string()))?,
        );
        if *first != *second {
            return Err(AdminError::PasswordMismatch);
        }
        // Hand the bytes to the caller wrapped in Zeroizing so the
        // owned Vec is also wiped on drop.  The intermediate
        // `Zeroizing<String>` values (`first`, `second`) are wiped
        // by their own Drop at end of scope.
        Ok(Zeroizing::new(first.as_bytes().to_vec()))
    } else {
        let one: Zeroizing<String> = Zeroizing::new(
            prompter
                .prompt("")
                .map_err(|e| AdminError::PasswordReadIo(e.to_string()))?,
        );
        if is_blank(&one) {
            return Err(AdminError::EmptyPassword);
        }
        Ok(Zeroizing::new(one.as_bytes().to_vec()))
    }
}

/// W2 — input for [`add_operator`].  Password arrives already
/// acquired (by [`acquire_password`] or test injection); admin layer
/// does not orchestrate stdin / TTY directly so the command logic
/// stays testable without TTY simulation infrastructure.
///
/// **Not `Clone`**: the `password` field is intentionally not
/// duplicatable to prevent accidental fan-out of the plaintext bytes.
/// Callers needing a second copy must construct a new
/// `AddOperatorInput` explicitly so the duplication is visible at
/// the call site.
///
/// **Custom `Debug`**: the derived `Debug` would delegate password
/// formatting to `Zeroizing<Vec<u8>>` which in turn delegates to
/// `Vec<u8>` — leaking the plaintext bytes via `{:?}` / `dbg!` /
/// any `tracing::` macro that uses Debug formatter on the struct.
/// We hand-implement Debug below to redact the password field.
pub struct AddOperatorInput {
    /// Cashier identifier — typically the cashier's INN per CLI
    /// `--inn` flag.  Required.
    pub operator_id: String,
    /// Human-readable cashier name — `--name` flag.  Required.
    pub name: String,
    /// Filesystem path to the cashier's `.dat` / `.jks` EDS carrier —
    /// `--key-path` flag.  Existence is NOT verified here; boot-time
    /// `BindingsRegistry::build_from_db` performs the load and emits
    /// `OPERATOR_KEY_LOAD_FAILED` if the path is unreadable.
    pub key_path: String,
    /// Fiscal number to bind the cashier to — `--fn` flag.  Cross-DB
    /// FK pre-check verifies this exists in `fiscal_number_config`
    /// BEFORE INSERT (prevents orphan rows).
    pub fiscal_number: String,
    /// Plaintext password bytes wrapped in [`Zeroizing`] — wiped on
    /// drop.  Admin layer encodes via [`crate::runtime::coding::Coding`]
    /// before storage and the wrapper ensures no stray copy survives
    /// past the encode call site.
    pub password: Zeroizing<Vec<u8>>,
}

impl std::fmt::Debug for AddOperatorInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // operator_id is the cashier INN (PII) and name may identify the
        // cashier — both redacted (RS-1 F2, 2026-05-30): only audit_log may
        // carry the unredacted values, never a Debug/trace sink.
        f.debug_struct("AddOperatorInput")
            .field("operator_id", &"<redacted>")
            .field("name", &"<redacted>")
            .field("key_path", &self.key_path)
            .field("fiscal_number", &self.fiscal_number)
            .field("password", &"<redacted; len omitted>")
            .finish()
    }
}

/// Open the key an operator is being registered with, BEFORE anything is written.
///
/// "There is no operator without a key" (operator ruling 2026-12-06): `add-operator` used to
/// store whatever path and password it was given and leave the discovery to the next start
/// (`OPERATOR_KEY_LOAD_FAILED`), i.e. it could register an operator who cannot sign. The
/// loader is the same one the service uses at start, so "it registered" now means "it
/// will load". Crypto only — no database, no network.
///
/// Returns the certificate's end date (`None` only for a loader that yields a stand-in
/// session, i.e. in tests).
pub async fn verify_operator_key(
    loader: &dyn crate::runtime::bindings::OperatorKeyLoader,
    operator_id: &str,
    key_path: &str,
    password: &[u8],
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, AdminError> {
    open_operator_key(loader, operator_id, key_path, password, now)
        .await
        .map(|ctx| ctx.session.cert_valid_to())
        .map_err(AdminError::from)
}

/// Why the key an operator is being registered with is refused — with the loader's own
/// failure, so a caller can say WHY in its own words (the admin page does);
/// [`AdminError::from`] turns it into the command line's error.
#[derive(Debug)]
pub enum KeyRefusal {
    /// The loader could not open it (missing file, wrong password, not a key container, no
    /// signing certificate).
    NotUsable(crate::runtime::bindings::KeyLoadFailure),
    /// It opens, but its certificate has expired.
    Expired {
        valid_to: chrono::DateTime<chrono::Utc>,
    },
}

impl From<KeyRefusal> for AdminError {
    fn from(r: KeyRefusal) -> Self {
        match r {
            KeyRefusal::NotUsable(e) => AdminError::OperatorKeyNotUsable { reason: e.reason() },
            KeyRefusal::Expired { valid_to } => AdminError::OperatorKeyExpired {
                valid_to: valid_to.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            },
        }
    }
}

/// [`verify_operator_key`]'s check, returning what the loader built (its certificate is
/// what the admin page shows) and the refusal with the loader's own failure.
pub async fn open_operator_key(
    loader: &dyn crate::runtime::bindings::OperatorKeyLoader,
    operator_id: &str,
    key_path: &str,
    password: &[u8],
    now: chrono::DateTime<chrono::Utc>,
) -> Result<crate::services::write_path::stage_sign::SigningContext, KeyRefusal> {
    let ctx = loader
        .load(operator_id, Path::new(key_path), password)
        .await
        .map_err(KeyRefusal::NotUsable)?;
    if let Some(valid_to) = ctx.session.cert_valid_to() {
        if valid_to <= now {
            return Err(KeyRefusal::Expired { valid_to });
        }
    }
    Ok(ctx)
}

/// The stable code of [`AdminError::OperatorKeyOfAnotherPerson`] — its message starts with it.
pub const OPERATOR_KEY_OF_ANOTHER_PERSON: &str = "OPERATOR_KEY_OF_ANOTHER_PERSON";

impl From<crate::cashier_keys::AnotherPersonsKey> for AdminError {
    fn from(k: crate::cashier_keys::AnotherPersonsKey) -> Self {
        AdminError::OperatorKeyOfAnotherPerson {
            holder_last4: k.holder_last4(),
            cashier_last4: k.cashier_last4(),
        }
    }
}

/// Why [`register_operator`] did not register.
#[derive(Debug)]
pub enum RegisterOperatorError {
    /// The key was refused (nothing was written).
    Key(KeyRefusal),
    /// Anything else, as the command line reports it.
    Admin(AdminError),
}

impl From<RegisterOperatorError> for AdminError {
    fn from(e: RegisterOperatorError) -> Self {
        match e {
            RegisterOperatorError::Key(k) => k.into(),
            RegisterOperatorError::Admin(a) => a,
        }
    }
}

/// What [`register_operator`] found out about the key it registered. Public data only.
#[derive(Debug, Clone)]
pub struct RegisteredKey {
    /// The signing certificate the service will sign with (DER).
    pub cert_der: Vec<u8>,
    /// Its end of validity (`None` only for a test loader's stand-in session).
    pub valid_to: Option<chrono::DateTime<chrono::Utc>>,
    /// Where the certificate was saved when the key file carried none and it was fetched
    /// from the CA.
    pub fetched_certificate: Option<std::path::PathBuf>,
}

/// Register a cashier with their key — THE one implementation of `prro admin add-operator`
/// and of the admin page's "Додати касира" (operator rule "uniformity", 2026-12-09).
///
/// 1. a key-only container gets its certificate from the CA, once, saved beside the key
///    ([`fetch_missing_operator_certificate`] — network I/O, before anything is written,
///    in no transaction);
/// 2. the key is opened with the loader the service itself uses and must not have expired
///    ([`open_operator_key`]) — "no operator without a key";
/// 3. the certificate's holder, where it names one, is this cashier
///    ([`crate::cashier_keys::key_holder_is_cashier`]) — refused otherwise,
///    [`AdminError::OperatorKeyOfAnotherPerson`], before anything is written;
/// 4. [`add_operator`]'s checks, insert and audit rows (`actor` in the rows' actor column).
///
/// The password is used to open the key and is stored the way `add_operator` stores it;
/// it is never logged, never in an audit payload and never returned.
pub async fn register_operator(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    provider: &dyn crate::crypto::CryptoProvider,
    loader: &dyn crate::runtime::bindings::OperatorKeyLoader,
    input: AddOperatorInput,
    now: chrono::DateTime<chrono::Utc>,
    actor: Option<&str>,
) -> Result<RegisteredKey, RegisterOperatorError> {
    // A key-only container: fetch its certificate from the CA once and keep it beside the
    // key, so the check below — and every later start of the service — finds it there.
    let opened = std::fs::read(&input.key_path).ok().and_then(|data| {
        let password = std::str::from_utf8(&input.password).ok()?;
        crate::crypto::key_file::open(Path::new(&input.key_path), &data, password).ok()
    });
    let fetched_certificate = fetch_missing_operator_certificate(pool_main, provider, opened)
        .await
        .map_err(RegisterOperatorError::Admin)?;
    // No operator without a key: open it with the loader the service itself uses.
    let ctx = open_operator_key(
        loader,
        &input.operator_id,
        &input.key_path,
        &input.password,
        now,
    )
    .await
    .map_err(RegisterOperatorError::Key)?;
    let key = RegisteredKey {
        cert_der: ctx.session.cert_der().to_vec(),
        valid_to: ctx.session.cert_valid_to(),
        fetched_certificate,
    };
    drop(ctx);
    // Whose key: where the certificate names its holder, he is this cashier.
    crate::cashier_keys::key_holder_is_cashier(&key.cert_der, &input.operator_id)
        .map_err(|k| RegisterOperatorError::Admin(k.into()))?;
    add_operator_by(pool_main, pool_secure, input, actor)
        .await
        .map_err(RegisterOperatorError::Admin)?;
    Ok(key)
}

// ─────────────── add-operator's outcome, for a program that calls it ───────────────
//
// A migration from another cash-register program is a separate tool that reads that program's
// data and calls `prro admin add-operator` once per cashier, the password on stdin; the gateway
// core reads no other program's data. What such a tool needs from the gateway is generic:
// `--dry-run`, `--if-absent` (the idempotent re-run), `--test-register-only` and
// `--outcome-codes` (a stable token line and one exit code per outcome).

/// The prefix of the token line `add-operator --outcome-codes` prints on stdout.
pub const OUTCOME_LINE_PREFIX: &str = "ADD_OPERATOR_OUTCOME";

/// What `prro admin add-operator` is asked for beyond the plain registration. The default
/// (all `false`) is the plain registration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AddOperatorOptions {
    /// `--dry-run`: every check the registration makes, and nothing written — no operator row,
    /// no audit row, no certificate saved beside the key; the CA is not asked (a key that
    /// carries no certificate is reported as such, its other checks left to the real run).
    pub dry_run: bool,
    /// `--if-absent`: a cashier already on the register WITH THIS KEY is left as he is, and
    /// that is a success (a re-run changes nothing); with another key he is left as he is,
    /// refused. Without it, a cashier already on the register is refused whatever his key.
    pub if_absent: bool,
    /// `--test-register-only`: refused unless the register is a TEST register.
    pub test_register_only: bool,
}

/// What became of one `add-operator` — each with its token and its exit code
/// ([`OperatorOutcome::token`], [`OperatorOutcome::exit_code`]).
#[derive(Debug)]
pub enum OperatorOutcome {
    /// Registered. `certificate_saved_to`: the key carried no certificate; it was fetched from
    /// the CA and saved there.
    Registered {
        valid_to: Option<chrono::DateTime<chrono::Utc>>,
        certificate_saved_to: Option<std::path::PathBuf>,
    },
    /// Dry run: every check passed, he would be registered. `certificate_from_ca`: the key
    /// carries no certificate — the real run fetches it and only then checks the key's
    /// validity and holder.
    WouldRegister {
        valid_to: Option<chrono::DateTime<chrono::Utc>>,
        certificate_from_ca: bool,
    },
    /// `--if-absent`: on the register already, with this key — left as is.
    AlreadySameKey {
        valid_to: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// On the register already — refused, nothing changed. Without `--if-absent` whatever his
    /// key; with it, only in a dry run whose key carries no certificate (which key he has is
    /// known only once it is fetched).
    AlreadyRegistered,
    /// `--if-absent`: on the register already, with another key — left as is, refused.
    AlreadyOtherKey,
    /// The key file is not there.
    KeyFileMissing,
    /// The key file is there but does not open with this password (or is not a key container,
    /// or holds no signing certificate). `reason`: the loader's stable tag.
    KeyDoesNotOpen { reason: &'static str },
    /// The key opens, but its certificate has expired.
    CertificateExpired {
        valid_to: chrono::DateTime<chrono::Utc>,
    },
    /// The key's certificate names its holder's tax number and it is not the cashier's
    /// ([`crate::cashier_keys::key_holder_is_cashier`]). Last four digits only.
    KeyOfAnotherPerson {
        holder_last4: String,
        cashier_last4: String,
    },
    /// The key carries no certificate and it could not be fetched from the CA. The reason is
    /// for the person at the console only (it may name the file the certificate was to be
    /// saved to).
    NoCertificate(String),
    /// The register is not on this gateway.
    RegisterUnknown,
    /// `--test-register-only`, and the register is a production register.
    RegisterNotTest,
    /// An empty argument or password.
    InvalidInput(AdminError),
    /// Anything else (the gateway's databases, the password input): nothing was registered.
    Failed(AdminError),
}

impl OperatorOutcome {
    /// The stable token.
    pub fn token(&self) -> &'static str {
        match self {
            OperatorOutcome::Registered { .. } => "REGISTERED",
            OperatorOutcome::WouldRegister { .. } => "WOULD_REGISTER",
            OperatorOutcome::AlreadySameKey { .. } => "ALREADY_SAME_KEY",
            OperatorOutcome::AlreadyRegistered => "ALREADY_REGISTERED",
            OperatorOutcome::AlreadyOtherKey => "ALREADY_OTHER_KEY",
            OperatorOutcome::KeyFileMissing => "KEY_FILE_MISSING",
            OperatorOutcome::KeyDoesNotOpen { .. } => "KEY_DOES_NOT_OPEN",
            OperatorOutcome::CertificateExpired { .. } => "CERTIFICATE_EXPIRED",
            OperatorOutcome::KeyOfAnotherPerson { .. } => "KEY_OF_ANOTHER_PERSON",
            OperatorOutcome::NoCertificate(_) => "NO_CERTIFICATE",
            OperatorOutcome::RegisterUnknown => "REGISTER_UNKNOWN",
            OperatorOutcome::RegisterNotTest => "REGISTER_NOT_TEST",
            OperatorOutcome::InvalidInput(_) => "INVALID_INPUT",
            OperatorOutcome::Failed(_) => "FAILED",
        }
    }

    /// The exit code with `--outcome-codes`: 0 for the three successes (the token tells them
    /// apart), one code of its own for every other outcome.
    pub fn exit_code(&self) -> i32 {
        match self {
            OperatorOutcome::Registered { .. }
            | OperatorOutcome::WouldRegister { .. }
            | OperatorOutcome::AlreadySameKey { .. } => 0,
            OperatorOutcome::InvalidInput(_) => 64,
            OperatorOutcome::Failed(_) => 70,
            OperatorOutcome::AlreadyRegistered => 80,
            OperatorOutcome::AlreadyOtherKey => 81,
            OperatorOutcome::KeyFileMissing => 82,
            OperatorOutcome::KeyDoesNotOpen { .. } => 83,
            OperatorOutcome::CertificateExpired { .. } => 84,
            OperatorOutcome::KeyOfAnotherPerson { .. } => 85,
            OperatorOutcome::NoCertificate(_) => 86,
            OperatorOutcome::RegisterUnknown => 87,
            OperatorOutcome::RegisterNotTest => 88,
        }
    }

    /// `ADD_OPERATOR_OUTCOME <TOKEN>` and what a calling program may relay: the end of the
    /// certificate's validity (a day), the loader's reason tag, whether a certificate came from
    /// the CA, and `service=running` when the command ran beside the serving gateway. Never a
    /// password, a path, a name or a tax number.
    pub fn token_line(&self, beside_service: bool) -> String {
        let day = |t: &chrono::DateTime<chrono::Utc>| format!(" valid_to={}", t.format("%Y-%m-%d"));
        let mut line = format!("{OUTCOME_LINE_PREFIX} {}", self.token());
        match self {
            OperatorOutcome::Registered {
                valid_to,
                certificate_saved_to,
            } => {
                line.extend(valid_to.as_ref().map(day));
                if certificate_saved_to.is_some() {
                    line.push_str(" certificate=fetched");
                }
            }
            OperatorOutcome::WouldRegister {
                valid_to,
                certificate_from_ca,
            } => {
                line.extend(valid_to.as_ref().map(day));
                if *certificate_from_ca {
                    line.push_str(" certificate=from-ca");
                }
            }
            OperatorOutcome::AlreadySameKey { valid_to } => line.extend(valid_to.as_ref().map(day)),
            OperatorOutcome::CertificateExpired { valid_to } => line.push_str(&day(valid_to)),
            OperatorOutcome::KeyDoesNotOpen { reason } => {
                line.push_str(&format!(" reason={reason}"));
            }
            OperatorOutcome::KeyOfAnotherPerson { holder_last4, .. } => {
                line.push_str(&format!(" holder_last4={holder_last4}"));
            }
            _ => {}
        }
        if beside_service {
            line.push_str(" service=running");
        }
        line
    }

    /// The refusal as the command line words it for a person, or `None` for a success.
    pub fn refusal(self, fiscal_number: &str) -> Option<AdminError> {
        let fiscal_number = fiscal_number.to_string();
        match self {
            OperatorOutcome::Registered { .. }
            | OperatorOutcome::WouldRegister { .. }
            | OperatorOutcome::AlreadySameKey { .. } => None,
            OperatorOutcome::AlreadyRegistered => {
                Some(AdminError::DuplicateActiveCashier(fiscal_number))
            }
            OperatorOutcome::AlreadyOtherKey => {
                Some(AdminError::OperatorHasAnotherKey(fiscal_number))
            }
            OperatorOutcome::KeyFileMissing => Some(AdminError::OperatorKeyNotUsable {
                reason: "FileNotFound",
            }),
            OperatorOutcome::KeyDoesNotOpen { reason } => {
                Some(AdminError::OperatorKeyNotUsable { reason })
            }
            OperatorOutcome::CertificateExpired { valid_to } => {
                Some(KeyRefusal::Expired { valid_to }.into())
            }
            OperatorOutcome::KeyOfAnotherPerson {
                holder_last4,
                cashier_last4,
            } => Some(AdminError::OperatorKeyOfAnotherPerson {
                holder_last4,
                cashier_last4,
            }),
            OperatorOutcome::NoCertificate(why) => Some(AdminError::Infrastructure(why)),
            OperatorOutcome::RegisterUnknown => {
                Some(AdminError::FiscalNumberNotInConfig(fiscal_number))
            }
            OperatorOutcome::RegisterNotTest => Some(AdminError::NotATestRegister(fiscal_number)),
            OperatorOutcome::InvalidInput(e) | OperatorOutcome::Failed(e) => Some(e),
        }
    }
}

/// Does the active row `existing` hold the key whose signing certificate is `cert`? His stored
/// key opens with his stored password through the service's loader, and its certificate is
/// `cert`.
async fn holds_key(
    loader: &dyn crate::runtime::bindings::OperatorKeyLoader,
    operator_id: &str,
    existing: &crate::db::repositories::operators::OperatorRow,
    cert: &[u8],
) -> bool {
    let Ok(password) = crate::runtime::coding::Coding::decode(&existing.key_pass_enc) else {
        return false;
    };
    match loader
        .load(operator_id, Path::new(&existing.key_path), &password)
        .await
    {
        Ok(ctx) => ctx.session.cert_der() == cert,
        Err(_) => false,
    }
}

/// `prro admin add-operator` with [`AddOperatorOptions`]: the checks in this order — the
/// arguments, the register (on this gateway; a TEST register with `--test-register-only`),
/// the cashier on it already (refused at once without `--if-absent`), the key file there, a
/// key without its certificate (fetched from the CA — not in a dry run), the key opening with
/// the service's loader and valid now, its certificate issued to this cashier, with
/// `--if-absent` the cashier's present key compared —
/// then, unless dry, THE registration, [`register_operator`] (the admin page's too). Before the
/// registration nothing is written but a certificate fetched from the CA (saved beside the key,
/// as `register_operator` saves it); a dry run writes nothing at all and asks no CA.
#[allow(clippy::too_many_arguments)]
pub async fn add_operator_outcome(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    provider: &dyn crate::crypto::CryptoProvider,
    loader: &dyn crate::runtime::bindings::OperatorKeyLoader,
    input: AddOperatorInput,
    now: chrono::DateTime<chrono::Utc>,
    actor: Option<&str>,
    options: AddOperatorOptions,
) -> OperatorOutcome {
    use crate::crypto::key_file::{self, CertificateSource};
    use crate::db::repositories::{fiscal_number_config, operators};
    use crate::runtime::bindings::KeyLoadFailure;

    if let Err(e) = check_operator_input(&input) {
        return OperatorOutcome::InvalidInput(e);
    }
    let register = match fiscal_number_config::get(pool_main, &input.fiscal_number).await {
        Err(e) => {
            return OperatorOutcome::Failed(AdminError::Infrastructure(format!(
                "read fiscal_number_config: {e}"
            )))
        }
        Ok(None) => return OperatorOutcome::RegisterUnknown,
        Ok(Some(register)) => register,
    };
    if options.test_register_only
        && register.fiscal_mode != crate::db::models::enums::FiscalMode::Test
    {
        return OperatorOutcome::RegisterNotTest;
    }
    let existing = match operators::find_active_operator(
        pool_secure,
        &input.fiscal_number,
        &input.operator_id,
    )
    .await
    {
        Err(e) => {
            return OperatorOutcome::Failed(AdminError::Infrastructure(format!(
                "active-cashier pre-flight: {e}"
            )))
        }
        Ok(existing) => existing,
    };
    if existing.is_some() && !options.if_absent {
        return OperatorOutcome::AlreadyRegistered;
    }
    if !Path::new(&input.key_path).is_file() {
        return OperatorOutcome::KeyFileMissing;
    }

    // A key-only container: its certificate comes from the CA — not in a dry run.
    let opened = std::fs::read(&input.key_path).ok().and_then(|data| {
        let password = std::str::from_utf8(&input.password).ok()?;
        key_file::open(Path::new(&input.key_path), &data, password).ok()
    });
    let without_certificate = opened
        .as_ref()
        .is_some_and(|o| matches!(o.certificate, CertificateSource::Missing { .. }));
    let mut certificate_saved_to = None;
    if without_certificate && options.dry_run {
        return if existing.is_some() {
            OperatorOutcome::AlreadyRegistered
        } else {
            OperatorOutcome::WouldRegister {
                valid_to: None,
                certificate_from_ca: true,
            }
        };
    }
    if without_certificate {
        match fetch_missing_operator_certificate(pool_main, provider, opened).await {
            Ok(saved) => certificate_saved_to = saved,
            Err(e) => {
                let why = match e {
                    AdminError::Infrastructure(why) => why,
                    other => other.to_string(),
                };
                return OperatorOutcome::NoCertificate(why);
            }
        }
    } else {
        drop(opened);
    }

    // No operator without a key: it opens with the loader the service uses, valid now.
    let (cert, valid_to) = match open_operator_key(
        loader,
        &input.operator_id,
        &input.key_path,
        &input.password,
        now,
    )
    .await
    {
        Ok(ctx) => (ctx.session.cert_der().to_vec(), ctx.session.cert_valid_to()),
        Err(KeyRefusal::NotUsable(KeyLoadFailure::FileNotFound(_))) => {
            return OperatorOutcome::KeyFileMissing
        }
        Err(KeyRefusal::NotUsable(e)) => {
            return OperatorOutcome::KeyDoesNotOpen { reason: e.reason() }
        }
        Err(KeyRefusal::Expired { valid_to }) => {
            return OperatorOutcome::CertificateExpired { valid_to }
        }
    };
    // Whose key: where the certificate names its holder, he is this cashier (the shared check
    // `register_operator` makes too — made here as well so a dry run and `--if-absent` say it).
    if let Err(another) = crate::cashier_keys::key_holder_is_cashier(&cert, &input.operator_id) {
        return OperatorOutcome::KeyOfAnotherPerson {
            holder_last4: another.holder_last4(),
            cashier_last4: another.cashier_last4(),
        };
    }
    if let Some(existing) = existing {
        return if holds_key(loader, &input.operator_id, &existing, &cert).await {
            OperatorOutcome::AlreadySameKey { valid_to }
        } else {
            OperatorOutcome::AlreadyOtherKey
        };
    }
    if options.dry_run {
        return OperatorOutcome::WouldRegister {
            valid_to,
            certificate_from_ca: false,
        };
    }
    match register_operator(pool_main, pool_secure, provider, loader, input, now, actor).await {
        Ok(key) => OperatorOutcome::Registered {
            valid_to: key.valid_to,
            certificate_saved_to: certificate_saved_to.or(key.fetched_certificate),
        },
        Err(e) => OperatorOutcome::Failed(e.into()),
    }
}

/// W2 — register a new cashier (operator) bound to a fiscal_number.
///
/// Steps:
///
///   1. Validate all string args are non-empty.
///   2. Reject empty password.
///   3. Cross-DB FK pre-check: confirm `fiscal_number` exists in
///      `pool_main.fiscal_number_config`.  Returns
///      [`AdminError::FiscalNumberNotInConfig`] if not — prevents the
///      operator from registering an orphan that would only surface
///      at boot via `OPERATOR_ORPHAN_FN`.
///   4. Obfuscate password via [`crate::runtime::coding::Coding::encode`].
///   5. INSERT into `pool_secure.operators` via repository.
///       - On [`crate::db::repositories::operators::OperatorsRepoError::DuplicateActive`]
///         → returns [`AdminError::DuplicateActiveCashier`].
///   6. Append `ADMIN_OPERATOR_REGISTERED` Info audit to `pool_main`
///      (forensic trail — password / key_pass_enc NEVER appears in
///      payload, only operator_id + fiscal_number + key_path).
///
/// Password plaintext lifetime: the function consumes `input.password`
/// only to feed `Coding::encode`; the resulting encoded BLOB lives in
/// the INSERT bind.  No copy of the plaintext is retained or logged.
///
/// Since migration 022 a register holds several operators: the FIRST one registered is
/// its primary, every later one is additional. Registering the SAME cashier (INN) twice on
/// one register is refused — a different cashier is not a duplicate.
///
/// This function does not open the key; the CLI entry [`run_add_operator`] does, with
/// [`verify_operator_key`], before calling it.
pub async fn add_operator(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    input: AddOperatorInput,
) -> Result<(), AdminError> {
    add_operator_by(pool_main, pool_secure, input, None).await
}

/// The arguments and the password of a registration: none of them empty.
fn check_operator_input(input: &AddOperatorInput) -> Result<(), AdminError> {
    if input.operator_id.trim().is_empty() {
        return Err(AdminError::EmptyArgument("inn"));
    }
    if input.name.trim().is_empty() {
        return Err(AdminError::EmptyArgument("name"));
    }
    if input.key_path.trim().is_empty() {
        return Err(AdminError::EmptyArgument("key-path"));
    }
    if input.fiscal_number.trim().is_empty() {
        return Err(AdminError::EmptyArgument("fn"));
    }
    if input.password.is_empty() || input.password.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(AdminError::EmptyPassword);
    }
    Ok(())
}

/// [`add_operator`], its audit rows marked as made by `actor`.
pub async fn add_operator_by(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    input: AddOperatorInput,
    actor: Option<&str>,
) -> Result<(), AdminError> {
    check_operator_input(&input)?;

    // Cross-DB FK pre-check: refuse to register an operator whose FN
    // is not in fiscal_number_config.  This is the CLI-side mirror of
    // the boot-time check in `BindingsRegistry::build_from_db` —
    // catching the typo here gives a clean operator-facing error
    // instead of a surprise audit hours later at the next boot.
    let fn_present: Option<(String,)> =
        sqlx::query_as("SELECT fiscal_number FROM fiscal_number_config WHERE fiscal_number = ?")
            .bind(&input.fiscal_number)
            .fetch_optional(pool_main)
            .await
            .map_err(|e| AdminError::Infrastructure(format!("FN existence check: {e}")))?;
    if fn_present.is_none() {
        return Err(AdminError::FiscalNumberNotInConfig(input.fiscal_number));
    }

    // Pre-flight: catch the common DuplicateActiveCashier case BEFORE
    // any audit row lands.  This makes the most frequent operator-error
    // path observable as a CLI rejection without polluting the audit
    // trail with an ATTEMPTED→FAILED pair for an input the operator
    // can fix and retry immediately.  Race window between this read
    // and the eventual INSERT is acceptable: a concurrent add-operator
    // on the same FN is operationally bizarre (admin CLI is operator-
    // serialised), and the partial-unique-index in DDL is the
    // structural guard anyway — see R3-1 doc-block below.
    if let Some(existing) = crate::db::repositories::operators::find_active_operator(
        pool_secure,
        &input.fiscal_number,
        &input.operator_id,
    )
    .await
    .map_err(|e| AdminError::Infrastructure(format!("active-cashier pre-flight: {e}")))?
    {
        let _ = existing; // discard row contents; FN is sufficient
        return Err(AdminError::DuplicateActiveCashier(input.fiscal_number));
    }

    let key_pass_enc = crate::runtime::coding::Coding::encode(&input.password)
        .map_err(|_| AdminError::EmptyPassword)?;

    let new_op = crate::db::repositories::operators::NewOperator {
        operator_id: input.operator_id.clone(),
        fiscal_number: input.fiscal_number.clone(),
        name: input.name.clone(),
        key_path: input.key_path.clone(),
        key_pass_enc,
    };

    // ---- R3-1: Truthful audit-event semantics under cross-DB constraint ----
    //
    // SQLite cannot wrap an INSERT into `pool_secure.operators` and an
    // INSERT into `pool_main.audit_log` in one transaction; the two
    // pools are physically separate files (HIGH-AUDIT-01).
    //
    // Round 2 reversed the order (audit-FIRST, INSERT-SECOND) to close
    // the silent-active-no-audit gap.  Round 3 audit caught that the
    // single `ADMIN_OPERATOR_REGISTERED` event_type lied on the
    // INSERT-failure branch (audit said "registered" but no row landed,
    // over-counting registrations in dashboards).
    //
    // Truthful three-event protocol:
    //
    //   1. `ADMIN_OPERATOR_REGISTRATION_ATTEMPTED` (Info) — emitted
    //      BEFORE the INSERT.  Carries identifiers; proves an attempt
    //      was made.  Crash here -> no operator row; operator retries
    //      and an attempted-no-completion pair can be reconciled
    //      forensically.
    //   2. On INSERT success -> `ADMIN_OPERATOR_REGISTERED` (Info).
    //      This is the ONLY event dashboards count as a successful
    //      registration (panel §4.12 query filters on this event_type
    //      exclusively).
    //   3. On INSERT failure -> `ADMIN_OPERATOR_REGISTRATION_FAILED`
    //      (Critical) with `reason` (DuplicateActive | DbError text).
    //      Paired with the prior ATTEMPTED row so a reviewer can grep
    //      the FN and see the full lifecycle.
    //
    // The pre-flight DuplicateActive check above means most operator-
    // typo cases never reach the audit pair at all — they fail at the
    // CLI with no audit pollution.  The ATTEMPTED/FAILED pair only
    // fires for races, crashes, and unexpected DB-class failures.
    //
    // Password / encoded BLOB NEVER appears in payload (security pin).
    // serde_json::json! escapes embedded chars (PR-B F1 fix preserved).
    let attempted_payload = serde_json::json!({
        "operator_id": input.operator_id,
        "name": input.name,
        "key_path": input.key_path,
    })
    .to_string();
    crate::db::repositories::audit_log::append(
        pool_main,
        "operator",
        &input.fiscal_number,
        "ADMIN_OPERATOR_REGISTRATION_ATTEMPTED",
        crate::db::models::enums::Severity::Info,
        actor,
        Some(&attempted_payload),
    )
    .await
    .map_err(|e| AdminError::Infrastructure(format!("audit append ATTEMPTED: {e}")))?;

    match crate::db::repositories::operators::insert(pool_secure, &new_op).await {
        Ok(()) => {
            // Successful INSERT -> emit the truthful REGISTERED event.
            // Failure to append THIS event leaves the FN registered
            // operationally but with only the ATTEMPTED audit row;
            // the runbook §6a recovery scenarios cover the reconciliation.
            let registered_payload = serde_json::json!({
                "operator_id": input.operator_id,
                "name": input.name,
                "key_path": input.key_path,
            })
            .to_string();
            crate::db::repositories::audit_log::append(
                pool_main,
                "operator",
                &input.fiscal_number,
                "ADMIN_OPERATOR_REGISTERED",
                crate::db::models::enums::Severity::Info,
                actor,
                Some(&registered_payload),
            )
            .await
            .map_err(|e| AdminError::Infrastructure(format!("audit append REGISTERED: {e}")))?;

            // W4-Z0 piece 7 + audit Round-1 fix (2026-05-27): per-FN
            // config bootstrap as **best-effort**.  It only creates the
            // rows the FN does not have at all, so a rotation / an
            // additional cashier changes no existing row: what the
            // operator customised (update-tax-rate,
            // set-outgress-profile=EVPZ_DPS) or removed stays so.
            //
            // Pre-fix behaviour: bootstrap failure returned
            // Infrastructure error.  Operator saw "add-operator
            // failed" but operator row + REGISTERED audit had ALREADY
            // landed → re-running `add-operator` failed with
            // DuplicateActiveCashier → stranded operator with no
            // shipped recovery CLI.
            //
            // Post-fix behaviour: bootstrap failure logs via
            // tracing::info! + emits Critical audit
            // `ADMIN_FN_DEFAULTS_BOOTSTRAP_FAILED` carrying the
            // sqlite error text.  Operator row stays; add-operator
            // returns Ok.  Operator can then invoke individual
            // admin commands (`add-tax-group`, `add-payment`, ...)
            // to seed the missing config rows manually.  When the
            // standalone `bootstrap-defaults` admin command lands
            // (follow-up), that path becomes the canonical recovery.
            if let Err(e) =
                crate::runtime::bootstrap::bootstrap_fn_defaults(pool_secure, &input.fiscal_number)
                    .await
            {
                tracing::info!(
                    target: "prro::admin::add_operator",
                    fiscal_number = %input.fiscal_number,
                    cause = %e,
                    "bootstrap_fn_defaults failed AFTER operator INSERT — \
                     forensic trail recorded; operator must seed config \
                     defaults manually via per-table admin commands"
                );
                // Audit Round-3 (2026-05-27): if the bootstrap surface
                // produced a typed `PartialFailure`, unroll the per-row
                // failure details into the audit payload so operators
                // can grep the exact (table, identifier, cause) triples
                // for forensic recovery — not just "BootstrapError: ...".
                let bootstrap_failed_payload = match &e {
                    crate::runtime::bootstrap::BootstrapError::PartialFailure {
                        count,
                        failures,
                        ..
                    } => serde_json::json!({
                        "fiscal_number": input.fiscal_number,
                        "operator_id": input.operator_id,
                        "reason": "BootstrapError::PartialFailure",
                        "failed_row_count": count,
                        "failed_rows": failures
                            .iter()
                            .map(|f| serde_json::json!({
                                "table": f.table,
                                "identifier": f.identifier,
                                "cause": f.cause,
                            }))
                            .collect::<Vec<_>>(),
                    })
                    .to_string(),
                    other => serde_json::json!({
                        "fiscal_number": input.fiscal_number,
                        "operator_id": input.operator_id,
                        "reason": format!("BootstrapError: {other}"),
                    })
                    .to_string(),
                };
                // Audit-append failure here is best-effort too —
                // if even THIS audit can't land, log to tracing and
                // continue (the operator row is the primary
                // artifact; operator can run `list-tax-groups` to
                // confirm missing config and remediate).
                if let Err(audit_err) = crate::db::repositories::audit_log::append(
                    pool_main,
                    "operator",
                    &input.fiscal_number,
                    "ADMIN_FN_DEFAULTS_BOOTSTRAP_FAILED",
                    crate::db::models::enums::Severity::Critical,
                    actor,
                    Some(&bootstrap_failed_payload),
                )
                .await
                {
                    tracing::error!(
                        target: "prro::admin::add_operator",
                        fiscal_number = %input.fiscal_number,
                        cause = %audit_err,
                        "audit append for ADMIN_FN_DEFAULTS_BOOTSTRAP_FAILED \
                         FAILED — forensic trail missing"
                    );
                }
            }

            Ok(())
        }
        Err(crate::db::repositories::operators::OperatorsRepoError::DuplicateActive(fn_id)) => {
            let failed_payload = serde_json::json!({
                "operator_id": input.operator_id,
                "reason": "DuplicateActiveCashier",
            })
            .to_string();
            // Audit-of-audit-failure observability (R4-3): the original
            // intent of this branch is to surface the DuplicateActive
            // error to the operator; we MUST NOT mask that error if the
            // FAILED audit append itself fails.  But silent discard
            // (the prior `let _ = ...`) leaves no forensic trail when
            // the audit DB is the broken thing.  Compromise: log via
            // `tracing::error!` so process logs at least record the
            // audit failure cause; the primary error still propagates
            // back to the operator as `DuplicateActiveCashier`.
            if let Err(e) = crate::db::repositories::audit_log::append(
                pool_main,
                "operator",
                &input.fiscal_number,
                "ADMIN_OPERATOR_REGISTRATION_FAILED",
                crate::db::models::enums::Severity::Critical,
                actor,
                Some(&failed_payload),
            )
            .await
            {
                tracing::error!(
                    target: "prro::admin::add_operator",
                    fiscal_number = %fn_id,
                    cause = %e,
                    "audit append for ADMIN_OPERATOR_REGISTRATION_FAILED \
                     (DuplicateActive branch) FAILED — forensic trail missing"
                );
            }
            Err(AdminError::DuplicateActiveCashier(fn_id))
        }
        Err(crate::db::repositories::operators::OperatorsRepoError::Db(e)) => {
            let failed_payload = serde_json::json!({
                "operator_id": input.operator_id,
                "reason": format!("DbError: {e}"),
            })
            .to_string();
            // R4-3 observability — see DuplicateActive branch above.
            if let Err(audit_err) = crate::db::repositories::audit_log::append(
                pool_main,
                "operator",
                &input.fiscal_number,
                "ADMIN_OPERATOR_REGISTRATION_FAILED",
                crate::db::models::enums::Severity::Critical,
                actor,
                Some(&failed_payload),
            )
            .await
            {
                tracing::error!(
                    target: "prro::admin::add_operator",
                    fiscal_number = %input.fiscal_number,
                    cause = %audit_err,
                    insert_cause = %e,
                    "audit append for ADMIN_OPERATOR_REGISTRATION_FAILED \
                     (Db branch) FAILED — forensic trail missing"
                );
            }
            Err(AdminError::Infrastructure(format!("INSERT operators: {e}")))
        }
    }
}

/// What [`set_operator_key_path`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPathOutcome {
    pub fiscal_number: String,
    pub old_key_path: String,
    pub new_key_path: String,
    /// `false` when the operator already pointed at `new_key_path`: nothing was written.
    pub changed: bool,
    /// Whether the key at the OLD path could still be opened and was seen to be the same key
    /// (same certificate). `false` when the old file is out of reach — the usual case when a
    /// database moved to another computer — so sameness rests on the stored password opening
    /// the new file.
    pub same_key_verified: bool,
    /// The certificate's end of validity, when the key carries one.
    pub valid_to: Option<chrono::DateTime<chrono::Utc>>,
}

/// Point an operator at the place its key file now lives (`prro admin
/// set-operator-key-path`).
///
/// For a key that MOVED — another folder, another drive letter, a database carried from one
/// computer to another (a `/mnt/d/…` path means nothing to Windows). It does not replace the
/// key, the cashier or the password:
///
///   1. the cashier must be an active operator of the register;
///   2. the file at `new_key_path` must open with the password ALREADY stored for the
///      operator, through the loader the service itself uses, and its certificate must not
///      have expired — the same bar `add-operator` sets;
///   3. if the file at the OLD path is still readable, the two must be the same key (same
///      certificate), else [`AdminError::OperatorKeyDiffers`]; if it is out of reach this
///      cannot be checked and the outcome says so;
///   4. `ADMIN_OPERATOR_KEY_PATH_CHANGE_ATTEMPTED` → UPDATE → `ADMIN_OPERATOR_KEY_PATH_CHANGED`
///      (or `…_CHANGE_FAILED`), the truthful three-event protocol of `add_operator`.
///
/// The stored password is decoded only to open the two files; it is never logged, printed
/// or put into an audit payload.
pub async fn set_operator_key_path(
    pool_main: &SqlitePool,
    pool_secure: &SqlitePool,
    loader: &dyn crate::runtime::bindings::OperatorKeyLoader,
    fiscal_number: &str,
    operator_id: &str,
    new_key_path: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<KeyPathOutcome, AdminError> {
    use crate::db::models::enums::Severity;
    use crate::db::repositories::{audit_log, operators};

    if operator_id.trim().is_empty() {
        return Err(AdminError::EmptyArgument("inn"));
    }
    if new_key_path.trim().is_empty() {
        return Err(AdminError::EmptyArgument("key-path"));
    }
    if fiscal_number.trim().is_empty() {
        return Err(AdminError::EmptyArgument("fn"));
    }

    let row = operators::find_active_operator(pool_secure, fiscal_number, operator_id)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("read operators: {e}")))?
        .ok_or_else(|| AdminError::OperatorNotRegistered(fiscal_number.to_string()))?;
    let password = crate::runtime::coding::Coding::decode(&row.key_pass_enc)
        .map_err(|e| AdminError::Infrastructure(format!("decode the stored key password: {e}")))?;

    // (2) The new file, with the stored password, through the service's own loader.
    let new_key = loader
        .load(operator_id, Path::new(new_key_path), &password)
        .await
        .map_err(|e| AdminError::MovedKeyNotUsable { reason: e.reason() })?;
    let valid_to = new_key.session.cert_valid_to();
    if let Some(valid_to) = valid_to {
        if valid_to <= now {
            return Err(AdminError::MovedKeyExpired {
                valid_to: valid_to.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            });
        }
    }

    // (3) The old file, if it is still there: it must be the same key.
    let same_key_verified = match loader
        .load(operator_id, Path::new(&row.key_path), &password)
        .await
    {
        Ok(old_key) => {
            if old_key.session.cert_der() != new_key.session.cert_der() {
                return Err(AdminError::OperatorKeyDiffers);
            }
            true
        }
        Err(_) => false,
    };

    let mut outcome = KeyPathOutcome {
        fiscal_number: fiscal_number.to_string(),
        old_key_path: row.key_path.clone(),
        new_key_path: new_key_path.to_string(),
        changed: false,
        same_key_verified,
        valid_to,
    };
    if row.key_path == new_key_path {
        return Ok(outcome);
    }

    // (4) Truthful audit: attempted → changed | failed. No password material in any payload.
    let payload = serde_json::json!({
        "operator_id": operator_id,
        "old_key_path": row.key_path,
        "new_key_path": new_key_path,
        "same_key_verified": same_key_verified,
    })
    .to_string();
    let audit = |event: &'static str| {
        let payload = payload.clone();
        async move {
            audit_log::append(
                pool_main,
                "operator",
                fiscal_number,
                event,
                Severity::Info,
                None,
                Some(&payload),
            )
            .await
        }
    };
    audit("ADMIN_OPERATOR_KEY_PATH_CHANGE_ATTEMPTED")
        .await
        .map_err(|e| AdminError::Infrastructure(format!("audit append ATTEMPTED: {e}")))?;
    // Three outcomes, each named: no wildcard, so no branch can be dropped unnoticed.
    let failure = match operators::set_key_path(pool_secure, row.id, new_key_path).await {
        Ok(true) => None,
        Ok(false) => Some("UPDATE operators: the operator row is no longer active".to_string()),
        Err(e) => Some(format!("UPDATE operators: {e}")),
    };
    let Some(reason) = failure else {
        audit("ADMIN_OPERATOR_KEY_PATH_CHANGED")
            .await
            .map_err(|e| AdminError::Infrastructure(format!("audit append CHANGED: {e}")))?;
        outcome.changed = true;
        return Ok(outcome);
    };
    if let Err(audit_err) = audit("ADMIN_OPERATOR_KEY_PATH_CHANGE_FAILED").await {
        tracing::error!(
            target: "prro::admin::set_operator_key_path",
            fiscal_number = %fiscal_number,
            cause = %audit_err,
            "audit append for ADMIN_OPERATOR_KEY_PATH_CHANGE_FAILED FAILED — forensic trail missing"
        );
    }
    Err(AdminError::Infrastructure(reason))
}

/// CLI entry-point for `prro admin set-operator-key-path`. Same shape as
/// [`run_add_operator`]: config, singleton lock (the service must be stopped), both pools.
/// A key-only container at the new place gets its certificate from the CA exactly as at
/// registration, so a key moved without its `.cer` still opens.
/// `prro admin restore-backup` — put the gateway's databases back from snapshots
/// (`db::restore`). The service must be stopped: the process lock is taken first. BOTH
/// snapshots are checked before either live file is touched; the live files are set aside,
/// never deleted. The restored main database gets one `Critical` audit row.
pub async fn run_restore_backup(
    config_path: &Path,
    main_snapshot: &Path,
    secure_snapshot: Option<&Path>,
) -> Result<Vec<crate::db::restore::Restored>, AdminError> {
    use crate::db::restore::{check_snapshot, restore_one, DatabaseKind};
    let infra =
        |what: &str, e: &dyn std::fmt::Display| AdminError::Infrastructure(format!("{what}: {e}"));
    let cfg_text = std::fs::read_to_string(config_path).map_err(|e| infra("read config", &e))?;
    let cfg =
        crate::config::AppConfig::from_toml(&cfg_text).map_err(|e| infra("parse config", &e))?;
    let _lock = crate::runtime::singleton::acquire(&cfg.database.db_path)
        .map_err(|e| infra("singleton lock", &e))?;

    // Check everything before changing anything.
    check_snapshot(main_snapshot, DatabaseKind::Main)
        .await
        .map_err(|e| infra("restore", &e))?;
    if let Some(secure) = secure_snapshot {
        check_snapshot(secure, DatabaseKind::Secure)
            .await
            .map_err(|e| infra("restore", &e))?;
    }

    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let mut restored = vec![restore_one(
        main_snapshot,
        &cfg.database.db_path,
        DatabaseKind::Main,
        &stamp,
    )
    .await
    .map_err(|e| infra("restore", &e))?];
    if let Some(secure) = secure_snapshot {
        restored.push(
            restore_one(
                secure,
                &cfg.database.secure_db_path,
                DatabaseKind::Secure,
                &stamp,
            )
            .await
            .map_err(|e| infra("restore", &e))?,
        );
    }

    // Opening migrates an older snapshot forward; then the restore is put on record in
    // the database that was restored.
    let pool = crate::db::open_pool(&cfg.database.db_path)
        .await
        .map_err(|e| infra("open the restored main database", &e))?;
    let payload = serde_json::json!({
        "main_snapshot": main_snapshot.display().to_string(),
        "secure_snapshot": secure_snapshot.map(|p| p.display().to_string()),
        "set_aside": restored
            .iter()
            .flat_map(|r| r.set_aside.iter().map(|p| p.display().to_string()))
            .collect::<Vec<_>>(),
    })
    .to_string();
    crate::db::repositories::audit_log::append(
        &pool,
        "database",
        "main",
        "ADMIN_BACKUP_RESTORED",
        crate::db::models::enums::Severity::Critical,
        None,
        Some(&payload),
    )
    .await
    .map_err(|e| infra("record the restore", &e))?;
    pool.close().await;
    Ok(restored)
}

pub async fn run_set_operator_key_path(
    config_path: &Path,
    operator_id: String,
    key_path: String,
    fiscal_number: String,
) -> Result<KeyPathOutcome, AdminError> {
    let cfg_text = std::fs::read_to_string(config_path)
        .map_err(|e| AdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| AdminError::Infrastructure(format!("parse config: {e}")))?;

    let _lock = crate::runtime::singleton::acquire(&cfg.database.db_path)
        .map_err(|e| AdminError::Infrastructure(format!("singleton lock: {e}")))?;
    let pool_main = crate::db::open_pool(&cfg.database.db_path)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("open main pool: {e}")))?;
    let pool_secure = crate::db::open_secure_pool(&cfg.database.secure_db_path)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("open secure pool: {e}")))?;

    // A key-only container whose `.cer` did not travel with it: fetch the certificate from
    // the CA and keep it beside the key at its new place.
    if let Ok(Some(row)) = crate::db::repositories::operators::find_active_operator(
        &pool_secure,
        &fiscal_number,
        &operator_id,
    )
    .await
    {
        let opened = std::fs::read(&key_path).ok().and_then(|data| {
            let password = crate::runtime::coding::Coding::decode(&row.key_pass_enc).ok()?;
            let password = std::str::from_utf8(&password).ok()?;
            crate::crypto::key_file::open(Path::new(&key_path), &data, password).ok()
        });
        if let Some(saved) = fetch_missing_operator_certificate(
            &pool_main,
            &crate::crypto::InProcessProvider::new(),
            opened,
        )
        .await?
        {
            eprintln!(
                "the key file carries no certificate; fetched it from the CA and saved it to {}",
                saved.display()
            );
        }
    }

    let outcome = set_operator_key_path(
        &pool_main,
        &pool_secure,
        &crate::runtime::key_loader::JksOperatorKeyLoader,
        &fiscal_number,
        &operator_id,
        &key_path,
        chrono::Utc::now(),
    )
    .await?;

    pool_secure.close().await;
    pool_main.close().await;
    Ok(outcome)
}

/// CLI entry-point for `prro admin add-operator`.  Reads config,
/// opens singleton lock + both pools (main + secure), detects TTY
/// mode from stdin, prompts for password via [`acquire_password`],
/// then dispatches to [`add_operator`].  Returns BSD sysexits-aligned
/// exit code.
///
/// Synchronous prompt path is executed BEFORE re-entering the tokio
/// runtime — `acquire_password` blocks the calling thread but the
/// runtime is not actively serving anything (this is an admin CLI).
/// The databases a command that only writes SETTINGS works on, and how it got to them
/// (`runtime::singleton::acquire_for_settings`).
pub struct SettingsPools {
    pub main: sqlx::SqlitePool,
    pub secure: sqlx::SqlitePool,
    /// A gateway is serving on these databases: the command runs beside it, and the
    /// gateway picks the change up by itself.
    pub beside_service: bool,
    _lock: crate::runtime::singleton::SettingsLock,
}

/// Open the databases for a settings command.
///
/// With nobody on the database: as every admin command does — the main lock, a migrating
/// open. Beside a serving gateway: NO migration (the gateway owns the schema), and only
/// when both databases are at exactly the schema this program knows — an older or a newer
/// `prro` must not write settings under a running one.
pub async fn open_for_settings(
    cfg: &crate::config::AppConfig,
) -> Result<SettingsPools, AdminError> {
    use crate::db::restore::DatabaseKind;
    use crate::runtime::singleton::SettingsLock;
    let infra =
        |what: &str, e: &dyn std::fmt::Display| AdminError::Infrastructure(format!("{what}: {e}"));
    let lock = crate::runtime::singleton::acquire_for_settings(&cfg.database.db_path)
        .map_err(|e| infra("singleton lock", &e))?;
    match lock {
        SettingsLock::Alone(_) => {
            let main = crate::db::open_pool(&cfg.database.db_path)
                .await
                .map_err(|e| infra("open main pool", &e))?;
            let secure = crate::db::open_secure_pool(&cfg.database.secure_db_path)
                .await
                .map_err(|e| infra("open secure pool", &e))?;
            Ok(SettingsPools {
                main,
                secure,
                beside_service: false,
                _lock: lock,
            })
        }
        SettingsLock::BesideService(_) => {
            let main = crate::db::open_pool_no_migrate(&cfg.database.db_path)
                .await
                .map_err(|e| infra("open main pool", &e))?;
            let secure = crate::db::open_secure_pool_no_migrate(&cfg.database.secure_db_path)
                .await
                .map_err(|e| infra("open secure pool", &e))?;
            for (pool, kind, name) in [
                (&main, DatabaseKind::Main, "main"),
                (&secure, DatabaseKind::Secure, "secure"),
            ] {
                let applied = crate::db::applied_schema_version(pool).await;
                let known = kind.known_schema_version();
                if applied != Some(known) {
                    return Err(AdminError::Infrastructure(format!(
                        "a gateway is serving on this database and its {name} schema is \
                         {applied:?}, while this program knows {known}: beside a running \
                         gateway a settings command must be the SAME version as the gateway \
                         — use the gateway's own prro, or stop the gateway first"
                    )));
                }
            }
            Ok(SettingsPools {
                main,
                secure,
                beside_service: true,
                _lock: lock,
            })
        }
    }
}

pub async fn run_add_operator(
    config_path: &Path,
    operator_id: String,
    name: String,
    key_path: String,
    fiscal_number: String,
) -> Result<(), AdminError> {
    use std::io::IsTerminal;

    let cfg_text = std::fs::read_to_string(config_path)
        .map_err(|e| AdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| AdminError::Infrastructure(format!("parse config: {e}")))?;

    // A cashier is settings: with a gateway serving, the command runs beside it.
    let pools = open_for_settings(&cfg).await?;
    let (pool_main, pool_secure) = (pools.main.clone(), pools.secure.clone());
    if pools.beside_service {
        eprintln!(
            "the gateway is running: the cashier is added beside it, and it picks the \
             change up by itself within a few seconds"
        );
    }

    let is_tty = std::io::stdin().is_terminal();
    let mut prompter = if is_tty {
        StdinPasswordPrompter::tty()
    } else {
        StdinPasswordPrompter::stdin_pipe()
    };
    let password = acquire_password(&mut prompter, is_tty)?;

    let input = AddOperatorInput {
        operator_id,
        name,
        key_path,
        fiscal_number,
        password,
    };
    // The one implementation the admin page uses too: certificate from the CA when the key
    // file carries none, the key opened with the service's loader, then the insert.
    let key = register_operator(
        &pool_main,
        &pool_secure,
        &crate::crypto::InProcessProvider::new(),
        &crate::runtime::key_loader::JksOperatorKeyLoader,
        input,
        chrono::Utc::now(),
        None,
    )
    .await
    .map_err(AdminError::from)?;
    if let Some(saved) = &key.fetched_certificate {
        eprintln!(
            "the key file carries no certificate; fetched it from the CA and saved it to {}",
            saved.display()
        );
    }
    if let Some(valid_to) = key.valid_to {
        // stderr: stdout carries the one-line result the caller prints.
        eprintln!(
            "key opened; certificate valid until {}",
            valid_to.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        );
    }

    pool_secure.close().await;
    pool_main.close().await;
    Ok(())
}

/// `prro admin add-operator` with `--dry-run`, `--if-absent`, `--test-register-only` or
/// `--outcome-codes` ([`add_operator_outcome`]). The password as for the plain command (a
/// terminal: twice; otherwise one line of stdin). Prints for a person what the plain command
/// prints (the success line on stdout, the refusal on stderr); with `outcome_codes` the FIRST
/// line it prints on stdout is [`OperatorOutcome::token_line`] and the exit code is
/// [`OperatorOutcome::exit_code`], otherwise 0 for a success and the refusal's own code.
/// Returns the exit code.
#[allow(clippy::too_many_arguments)]
pub async fn run_add_operator_outcome(
    config_path: &Path,
    operator_id: String,
    name: String,
    key_path: String,
    fiscal_number: String,
    options: AddOperatorOptions,
    outcome_codes: bool,
) -> i32 {
    use std::io::IsTerminal;

    let finish = |outcome: OperatorOutcome, beside_service: bool| -> i32 {
        if outcome_codes {
            println!("{}", outcome.token_line(beside_service));
        }
        let code = outcome.exit_code();
        match &outcome {
            OperatorOutcome::Registered {
                valid_to,
                certificate_saved_to,
            } => {
                println!("ADMIN_OPERATOR_REGISTERED OK fiscal_number={fiscal_number}");
                if let Some(saved) = certificate_saved_to {
                    eprintln!(
                        "the key file carries no certificate; fetched it from the CA and saved it \
                         to {}",
                        saved.display()
                    );
                }
                if let Some(valid_to) = valid_to {
                    eprintln!(
                        "key opened; certificate valid until {}",
                        valid_to.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                    );
                }
            }
            OperatorOutcome::WouldRegister {
                valid_to,
                certificate_from_ca,
            } => {
                println!(
                    "ADMIN_OPERATOR_WOULD_REGISTER OK fiscal_number={fiscal_number} (dry run: \
                     nothing was written)"
                );
                if *certificate_from_ca {
                    eprintln!(
                        "the key file carries no certificate: the real run fetches it from the CA \
                         and checks the key's validity and holder then"
                    );
                }
                if let Some(valid_to) = valid_to {
                    eprintln!(
                        "key opened; certificate valid until {}",
                        valid_to.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                    );
                }
            }
            OperatorOutcome::AlreadySameKey { .. } => println!(
                "ADMIN_OPERATOR_ALREADY_REGISTERED OK fiscal_number={fiscal_number} (with this \
                 key; nothing was changed)"
            ),
            _ => {}
        }
        match outcome.refusal(&fiscal_number) {
            None => code,
            Some(err) => {
                eprintln!("prro admin add-operator: {err}");
                if outcome_codes {
                    code
                } else {
                    err.exit_code()
                }
            }
        }
    };

    let cfg = std::fs::read_to_string(config_path)
        .map_err(|e| AdminError::Infrastructure(format!("read config: {e}")))
        .and_then(|text| {
            crate::config::AppConfig::from_toml(&text)
                .map_err(|e| AdminError::Infrastructure(format!("parse config: {e}")))
        });
    let cfg = match cfg {
        Ok(cfg) => cfg,
        Err(e) => return finish(OperatorOutcome::Failed(e), false),
    };
    let pools = match open_for_settings(&cfg).await {
        Ok(pools) => pools,
        Err(e) => return finish(OperatorOutcome::Failed(e), false),
    };
    if pools.beside_service {
        eprintln!(
            "the gateway is running: the cashier is added beside it, and it picks the change up \
             by itself within a few seconds"
        );
    }
    let is_tty = std::io::stdin().is_terminal();
    let mut prompter = if is_tty {
        StdinPasswordPrompter::tty()
    } else {
        StdinPasswordPrompter::stdin_pipe()
    };
    let outcome = match acquire_password(&mut prompter, is_tty) {
        Err(e @ (AdminError::EmptyPassword | AdminError::PasswordMismatch)) => {
            OperatorOutcome::InvalidInput(e)
        }
        Err(e) => OperatorOutcome::Failed(e),
        Ok(password) => {
            add_operator_outcome(
                &pools.main,
                &pools.secure,
                &crate::crypto::InProcessProvider::new(),
                &crate::runtime::key_loader::JksOperatorKeyLoader,
                AddOperatorInput {
                    operator_id,
                    name,
                    key_path,
                    fiscal_number: fiscal_number.clone(),
                    password,
                },
                chrono::Utc::now(),
                None,
                options,
            )
            .await
        }
    };
    let beside_service = pools.beside_service;
    pools.secure.close().await;
    pools.main.close().await;
    finish(outcome, beside_service)
}

/// For an operator key that was just opened and has no certificate — neither in its
/// container nor in the `.cer` beside it: fetch it from the CA (addresses: `ca_endpoints`)
/// and save it there. Returns the path it was saved to, or `None` when there was nothing to
/// do — including `opened == None`, a key file that could not be opened at all:
/// `verify_operator_key` runs next and names that failure the way it always has.
pub async fn fetch_missing_operator_certificate(
    pool_main: &SqlitePool,
    provider: &dyn crate::crypto::CryptoProvider,
    opened: Option<crate::crypto::key_file::OpenedKey>,
) -> Result<Option<std::path::PathBuf>, AdminError> {
    use crate::crypto::key_file::{self, CertificateSource};

    let Some(mut opened) = opened else {
        return Ok(None);
    };
    if !matches!(opened.certificate, CertificateSource::Missing { .. }) {
        return Ok(None);
    }
    let ca_urls = crate::services::cert_refresher::load_ca_urls(pool_main)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("read the CA address list: {e}")))?;
    key_file::fetch_certificate_if_missing(
        provider,
        &ca_urls,
        std::time::Duration::from_secs(10),
        &mut opened,
    )
    .await
    .map_err(|e| {
        AdminError::Infrastructure(format!(
            "the key file carries no certificate and it could not be fetched from the CA: {e}"
        ))
    })
}

/// Production [`PasswordPrompter`].
///
/// Two paths based on construction:
///
///   - [`Self::tty`] uses `rpassword::prompt_password` — no-echo input
///     (the terminal is put into a no-echo mode for the read; the
///     password never appears on the operator's screen or in scrollback).
///   - [`Self::stdin_pipe`] reads a single stdin line via [`std::io::stdin`] —
///     for non-TTY contexts (CI, scripted use); echo is irrelevant
///     because there is no terminal.
///
/// Callers select the correct flavor based on
/// [`std::io::IsTerminal::is_terminal()`] for stdin; see
/// [`run_add_operator`] for the production wiring.
pub enum StdinPasswordPrompter {
    Tty,
    StdinPipe,
}

impl StdinPasswordPrompter {
    pub fn tty() -> Self {
        Self::Tty
    }
    pub fn stdin_pipe() -> Self {
        Self::StdinPipe
    }
}

impl PasswordPrompter for StdinPasswordPrompter {
    fn prompt(&mut self, msg: &str) -> std::io::Result<String> {
        match self {
            Self::Tty => {
                // rpassword writes `msg` to /dev/tty (NOT stderr) and
                // reads the password with terminal echo disabled.  No
                // plaintext lands in the terminal scrollback or in any
                // captured stderr stream.
                rpassword::prompt_password(msg)
            }
            Self::StdinPipe => {
                use std::io::{stderr, stdin, BufRead, Write};
                if !msg.is_empty() {
                    let mut err = stderr().lock();
                    err.write_all(msg.as_bytes())?;
                    err.flush()?;
                }
                let mut line = String::new();
                let stdin = stdin();
                let mut handle = stdin.lock();
                handle.read_line(&mut line)?;
                // Strip the trailing newline (LF or CRLF) so the typed
                // password matches what the operator entered, not the
                // terminal's line-discipline artifact.
                if line.ends_with('\n') {
                    line.pop();
                    if line.ends_with('\r') {
                        line.pop();
                    }
                }
                Ok(line)
            }
        }
    }
}

/// CLI entry-point for `prro admin reset-stop-mode`.  Reads config,
/// opens pool (runs migrations), executes `reset_stop_mode`, prints
/// outcome to stdout.  Returns BSD sysexits-aligned exit code.
pub async fn run_reset_stop_mode(
    config_path: &Path,
    fiscal_number: &str,
    reason: &str,
) -> Result<ResetOutcome, AdminError> {
    let cfg_text = std::fs::read_to_string(config_path)
        .map_err(|e| AdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| AdminError::Infrastructure(format!("parse config: {e}")))?;
    // Acquire singleton lock before touching DB (consistent з doctor
    // pattern: refuses to race з `prro serve`).
    let _lock = crate::runtime::singleton::acquire(&cfg.database.db_path)
        .map_err(|e| AdminError::Infrastructure(format!("singleton lock: {e}")))?;
    let pool = crate::db::open_pool(&cfg.database.db_path)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("open db pool: {e}")))?;
    let outcome = reset_stop_mode(&pool, fiscal_number, reason).await?;
    drop(pool);
    Ok(outcome)
}

/// CLI entry-point for `prro admin resolve-operator-pending` (B1 part 2, §4.1).
pub async fn run_resolve_operator_pending(
    config_path: &Path,
    fiscal_number: &str,
    reservation_id: ReservationId,
    resolution: OperatorResolution,
) -> Result<ResolveOutcome, AdminError> {
    let accepted = matches!(resolution, OperatorResolution::Accepted { .. });
    let (lock, pool) = open_admin_pool(config_path).await?;
    let mut outcome =
        resolve_operator_pending(&pool, fiscal_number, reservation_id, resolution).await?;
    pool.close().await;
    drop(pool);
    drop(lock);
    // bd `PRRO_GATE-6bj` step 2 — after an `Accepted` ruling, the SAME convergence the automatic
    // resolver runs, with the register's own key and tax-service address (as `recheck-tip` builds
    // them). The ruling is committed either way: if the register cannot be reached now, the
    // document stays `SENT`, `document_state_after` stays `None`, and the service's convergence
    // tick picks it up.
    if accepted {
        match boot_register(config_path, fiscal_number).await {
            Ok((app, registry, fn_sign)) => {
                if let Some(binding) = registry.get(fiscal_number) {
                    let view = crate::services::reconciliation::RuntimeView {
                        dps: binding.dps.as_ref(),
                        signing_ctx: &binding.sign_ctx,
                        fn_sign: &fn_sign,
                    };
                    match crate::services::reconciliation::held_resolution::converge_after_accept_for_reservation(
                        app.db(),
                        &view,
                        fiscal_number,
                        reservation_id,
                    )
                    .await
                    {
                        Ok(state) => outcome.document_state_after = Some(state),
                        Err(e) => tracing::warn!(
                            fiscal_number,
                            error = %e,
                            "resolve-operator-pending: convergence after Accepted failed"
                        ),
                    }
                }
            }
            Err(e) => tracing::warn!(
                fiscal_number,
                error = %e,
                "resolve-operator-pending: register not reachable for convergence after Accepted"
            ),
        }
    }
    Ok(outcome)
}

/// Boot the app the way the service does and load the register's key and tax-service channel
/// (shared by `recheck-tip`, `check-held` and the convergence after `resolve-operator-pending`).
/// `App::boot` takes the singleton lock — the service must be stopped.
async fn boot_register(
    config_path: &Path,
    fiscal_number: &str,
) -> Result<
    (
        crate::App,
        crate::runtime::bindings::BindingsRegistry,
        crate::transports::dps::dto::CheckSignBlob,
    ),
    AdminError,
> {
    let infra =
        |what: &str, e: &dyn std::fmt::Display| AdminError::Infrastructure(format!("{what}: {e}"));
    let cfg_text = std::fs::read_to_string(config_path).map_err(|e| infra("read config", &e))?;
    let cfg =
        crate::config::AppConfig::from_toml(&cfg_text).map_err(|e| infra("parse config", &e))?;
    let app = crate::App::boot(cfg)
        .await
        .map_err(|e| infra("App::boot failed", &e))?;
    let (registry, fn_sign) = load_register(&app, fiscal_number).await?;
    let registry = std::sync::Arc::try_unwrap(registry).map_err(|_| {
        AdminError::Infrastructure("the register's bindings are shared unexpectedly".to_string())
    })?;
    Ok((app, registry, fn_sign))
}

/// The register's key and tax-service channel, loaded the way the SERVICE loads them, for an
/// already booted `app` (the command line with the service stopped — the service itself has
/// them in its registry). The register's address by the routing, opened by the supervisor's
/// own `open_dps_channel`; its PRIMARY operator key through the production loader; no loaded
/// key → [`AdminError::NoOperatorKey`]. Shared by [`boot_register`] and
/// [`crate::operator_actions`].
pub(crate) async fn load_register(
    app: &crate::App,
    fiscal_number: &str,
) -> Result<
    (
        std::sync::Arc<crate::runtime::bindings::BindingsRegistry>,
        crate::transports::dps::dto::CheckSignBlob,
    ),
    AdminError,
> {
    use crate::runtime::bindings::BindingsRegistry;
    use crate::runtime::key_loader::{build_fn_sign, JksOperatorKeyLoader};

    let infra =
        |what: &str, e: &dyn std::fmt::Display| AdminError::Infrastructure(format!("{what}: {e}"));
    // The register's address, decided exactly as the supervisor decides it.
    let supervisor_cfg = app.config().supervisor.clone();
    let registers: Vec<(String, crate::db::models::enums::FiscalMode)> =
        crate::db::repositories::fiscal_number_config::list_all(app.db())
            .await
            .map_err(|e| infra("list registers", &e))?
            .into_iter()
            .map(|r| (r.fiscal_number, r.fiscal_mode))
            .collect();
    let register_endpoint = service_endpoint_for(&supervisor_cfg, &registers, fiscal_number)?;
    let (timeout_secs, _) = supervisor_cfg.dps.clamped_request_timeout_seconds();
    let channel = crate::runtime::supervisor::open_dps_channel(
        app,
        &register_endpoint,
        std::time::Duration::from_secs(timeout_secs),
    )
    .await
    .map_err(|e| infra("open the tax-service channel", &e))?;

    // The register's key, loaded exactly as the service loads it.
    let registry =
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), channel, &JksOperatorKeyLoader)
            .await
            .map_err(|e| infra("load operator keys", &e))?
            // The address is recorded with the registry, as the service records it, so an
            // action can name the address it asked (`adopt-register`).
            .with_main_endpoint(&register_endpoint);
    let binding = registry
        .get(fiscal_number)
        .ok_or_else(|| AdminError::NoOperatorKey(fiscal_number.to_string()))?;
    let fn_sign = build_fn_sign(&binding.sign_ctx.session, fiscal_number)
        .map_err(|e| AdminError::Infrastructure(format!("fn_sign build failed: {e:?}")))?;
    Ok((std::sync::Arc::new(registry), fn_sign))
}

/// Shared CLI boot for the A′.3 offline admin commands: read config, acquire
/// the singleton lock (refuses to race `prro serve`), open the pool (runs
/// migrations).  The returned guard MUST be held for the pool's lifetime.
async fn open_admin_pool(
    config_path: &Path,
) -> Result<(crate::runtime::singleton::PidLock, SqlitePool), AdminError> {
    let cfg_text = std::fs::read_to_string(config_path)
        .map_err(|e| AdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| AdminError::Infrastructure(format!("parse config: {e}")))?;
    let lock = crate::runtime::singleton::acquire(&cfg.database.db_path)
        .map_err(|e| AdminError::Infrastructure(format!("singleton lock: {e}")))?;
    let pool = crate::db::open_pool(&cfg.database.db_path)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("open db pool: {e}")))?;
    Ok((lock, pool))
}

/// CLI entry-point for `prro admin go-offline`.
pub async fn run_go_offline(
    config_path: &Path,
    fiscal_number: &str,
    reason: &str,
) -> Result<GoOfflineOutcome, AdminError> {
    let (_lock, pool) = open_admin_pool(config_path).await?;
    let outcome = go_offline(&pool, fiscal_number, reason).await?;
    drop(pool);
    Ok(outcome)
}

/// CLI entry-point for `prro admin go-online`.
pub async fn run_go_online(
    config_path: &Path,
    fiscal_number: &str,
    reason: &str,
) -> Result<GoOnlineOutcome, AdminError> {
    let (_lock, pool) = open_admin_pool(config_path).await?;
    let outcome = go_online(&pool, fiscal_number, reason).await?;
    drop(pool);
    Ok(outcome)
}

/// CLI entry-point for `prro admin seed-codes`.
pub async fn run_seed_offline_codes(
    config_path: &Path,
    fiscal_number: &str,
    first_lnd: i64,
    last_lnd: i64,
    reason: &str,
) -> Result<SeedCodesOutcome, AdminError> {
    let (_lock, pool) = open_admin_pool(config_path).await?;
    let outcome = seed_offline_codes(&pool, fiscal_number, first_lnd, last_lnd, reason).await?;
    drop(pool);
    Ok(outcome)
}

/// CLI entry-point for `prro admin request-offline-codes`.
///
/// ## Boot model
///
/// Calls `App::boot` (same as `prro serve` / `prro migrate`) which acquires
/// the singleton advisory lock.  **`prro serve` must be stopped before
/// running this command** — the singleton lock prevents two processes from
/// holding it simultaneously.  In-process / auto-replenish is a deferred
/// follow-up; this command is a maintenance-time trigger.
///
/// ## Key loading
///
/// Mirrors `doctor::live::run_live_from_env` (file:
/// `src/doctor/live.rs:344`): reads `PRRO_LIVE_DPS_JKS_PATH` +
/// `PRRO_LIVE_DPS_JKS_PASS`, calls `extract_private_key` +
/// `SigningSession::from_extracted` + assembles `SigningContext`.
///
/// ## Replenish call
///
/// Passes the assembled `App` / `Arc<dyn DpsChannel>` / `Arc<SigningContext>`
/// to `OfflineCodeReplenishService::new` and calls `replenish`.  The service
/// acquires the per-FN `fn_write_gate` internally (invariant #2).
pub async fn run_request_offline_codes(
    config_path: &Path,
    fiscal_number: &str,
    explicit_size: Option<u32>,
    host: &str,
    di: u32,
) -> Result<ReplenishOutcome, AdminError> {
    use crate::config::AppConfig;
    use crate::crypto::in_process::InProcessProvider;
    use crate::crypto::provider::CryptoProvider;
    use crate::crypto::session::SigningSession;
    use crate::runtime::key_loader::build_fn_sign;
    use crate::services::offline_sync::offline_code_replenish::OfflineCodeReplenishService;
    use crate::services::write_path::stage_sign::SigningContext;
    use crate::transports::dps::channel::DpsChannel;
    use crate::transports::dps::grpc::GrpcDpsChannel;
    use prro_crypto::cms::profile::CmsProfile;
    use std::sync::Arc;
    use std::time::Duration;

    // ── 1. Boot App (reads config, acquires singleton lock, migrates DB) ─────
    // Pattern identical to `boot_from_path_or_exit` in main.rs.
    let cfg_text = std::fs::read_to_string(config_path)
        .map_err(|e| AdminError::Infrastructure(format!("read config: {e}")))?;
    let cfg = AppConfig::from_toml(&cfg_text)
        .map_err(|e| AdminError::Infrastructure(format!("parse config: {e}")))?;
    let app = crate::App::boot(cfg)
        .await
        .map_err(|e| AdminError::Infrastructure(format!("App::boot failed: {e}")))?;

    // ── 2. Resolve tax_number + effective size from fiscal_number_config ─────
    let (tax_number, max_offline_codes) =
        lookup_fn_config_for_replenish(app.db(), fiscal_number).await?;
    let general = app.config().offline.auto_replenish();
    let size = resolve_replenish_size(&general, max_offline_codes, explicit_size);

    // ── 3. Load JKS key (mirrors doctor::live::run_live_from_env) ────────────
    let jks_path = std::env::var("PRRO_LIVE_DPS_JKS_PATH").map_err(|_| {
        AdminError::Infrastructure(
            "PRRO_LIVE_DPS_JKS_PATH not set (required for request-offline-codes)".to_string(),
        )
    })?;
    let jks_pass = std::env::var("PRRO_LIVE_DPS_JKS_PASS").map_err(|_| {
        AdminError::Infrastructure(
            "PRRO_LIVE_DPS_JKS_PASS not set (required for request-offline-codes)".to_string(),
        )
    })?;
    let jks_data = std::fs::read(&jks_path)
        .map_err(|e| AdminError::Infrastructure(format!("cannot read JKS at {jks_path}: {e}")))?;
    let extracted =
        crate::crypto::key_file::open(std::path::Path::new(&jks_path), &jks_data, &jks_pass)
            .map_err(|e| AdminError::Infrastructure(format!("JKS load/decrypt failed: {e:?}")))?
            .key;

    // Build SigningContext — same profile as write-path stage_sign and
    // the production JksOperatorKeyLoader (src/runtime/key_loader.rs:82).
    let session =
        SigningSession::from_extracted(fiscal_number.to_string(), extracted).map_err(|_| {
            AdminError::Infrastructure("no signing certificate found in JKS container".to_string())
        })?;
    let sign_ctx = Arc::new(SigningContext {
        provider: Arc::new(InProcessProvider::new()) as Arc<dyn CryptoProvider>,
        session,
        profile: CmsProfile::Dstu4145WithGost34311Pb,
    });

    // Validate key health early (same check as doctor --live).
    let _fn_sign = build_fn_sign(&sign_ctx.session, fiscal_number)
        .map_err(|e| AdminError::Infrastructure(format!("fn_sign build failed: {e:?}")))?;

    // ── 4. Connect DPS gRPC channel ───────────────────────────────────────────
    // Pattern from doctor::live::run_live_from_env (src/doctor/live.rs:392).
    let dps = GrpcDpsChannel::connect(host, Duration::from_secs(30))
        .await
        .map_err(|e| AdminError::Infrastructure(format!("DPS connect to {host} failed: {e:?}")))?;
    let dps: Arc<dyn DpsChannel> = Arc::new(dps);

    // ── 5. Run replenish via OfflineCodeReplenishService ──────────────────────
    // `new(app, dps, sign_ctx)` — same constructor as C4 tests
    // (tests/offline_code_replenish.rs:132).  The service acquires the
    // per-FN fn_write_gate internally (invariant #2).
    let svc = OfflineCodeReplenishService::new(app.clone(), dps, sign_ctx);
    let summary = svc
        .replenish(fiscal_number, &tax_number, di, size)
        .await
        .map_err(replenish_error)?;
    Ok(replenish_outcome(fiscal_number, tax_number, summary))
}

/// A failed offline-code request as the operator commands report it.
pub(crate) fn replenish_error(
    e: crate::services::offline_sync::offline_code_replenish::ReplenishError,
) -> AdminError {
    use crate::services::offline_sync::offline_code_replenish::ReplenishError;
    // bd PRRO_GATE-knk — split the pre-wire "drain first" refusal out of the EX_TEMPFAIL
    // bucket. It is a precondition the operator must clear, not something to retry.
    match e {
        ReplenishError::UndrainedOfflineBacklog { .. } => {
            AdminError::ReplenishRefusedDrainFirst(e.to_string())
        }
        ReplenishError::RegisterDeregistered { fiscal_number } => {
            AdminError::RegisterDeregistered(fiscal_number)
        }
        ReplenishError::RegistrationNotConfirmed { fiscal_number } => {
            AdminError::RegistrationNotConfirmed(fiscal_number)
        }
        _ => AdminError::ReplenishFailed(e.to_string()),
    }
}

/// A granted offline-code request as the operator commands report it.
pub(crate) fn replenish_outcome(
    fiscal_number: &str,
    tax_number: String,
    summary: crate::services::offline_sync::offline_code_replenish::ReplenishSummary,
) -> ReplenishOutcome {
    ReplenishOutcome {
        fiscal_number: fiscal_number.to_string(),
        tax_number,
        codes_received: summary.codes_received,
        inserted: summary.inserted,
        deduped: summary.deduped,
        new_seed_hex: summary.new_seed_hex,
        request_xml: summary.request_xml,
    }
}

/// The tax-service address the SERVICE uses for `fiscal_number` — the supervisor's decision
/// at start (`supervisor::run`: `require_dps_endpoint`, then `environment_guard::route` over
/// every register and its mode), for one register. No I/O.
///
/// - supervisor disabled, or enabled without an endpoint → refused (`Infrastructure`): the
///   service would not reach the tax service either;
/// - `fiscal_number` not among `registers` → `FiscalNumberNotInConfig`;
/// - a register and its address of different kinds → refused, as the service refuses to start;
/// - a test register with a separate test address (configured, or the demo server when the
///   main address is a production one) → that address; every other register → the main one.
pub fn service_endpoint_for(
    supervisor: &crate::config::SupervisorCfg,
    registers: &[(String, crate::db::models::enums::FiscalMode)],
    fiscal_number: &str,
) -> Result<String, AdminError> {
    let infra =
        |what: &str, e: &dyn std::fmt::Display| AdminError::Infrastructure(format!("{what}: {e}"));
    let endpoint = supervisor
        .require_dps_endpoint()
        .map_err(|e| infra("supervisor DPS endpoint", &e))?
        .ok_or_else(|| {
            AdminError::Infrastructure(
                "no supervisor DPS endpoint configured (supervisor.enabled = false) — the \
                 service would not reach the tax service either"
                    .to_string(),
            )
        })?;
    if !registers.iter().any(|(f, _)| f == fiscal_number) {
        return Err(AdminError::FiscalNumberNotInConfig(
            fiscal_number.to_string(),
        ));
    }
    let routing = crate::runtime::environment_guard::route(
        registers.iter().cloned(),
        &endpoint,
        supervisor.dps_test_endpoint().as_deref(),
    )
    .map_err(|e| infra("routing", &e))?;
    Ok(match routing.test_route {
        Some((test_endpoint, test_registers))
            if test_registers.iter().any(|f| f == fiscal_number) =>
        {
            test_endpoint
        }
        _ => endpoint,
    })
}

/// CLI entry-point for `prro admin recheck-tip` — [`recheck_tip`] with the register's key
/// and tax-service channel assembled the way the SERVICE assembles them:
///
/// - `App::boot` (singleton lock — the service must be stopped — and migrations);
/// - the address the routing gives this register (`environment_guard::route` over the
///   configured `supervisor` endpoint and test endpoint — a test register talks to its test
///   address), opened by the supervisor's own `open_dps_channel`;
/// - the register's PRIMARY operator key from the operators table through the production
///   loader (`BindingsRegistry::build_from_db` + `JksOperatorKeyLoader`); no loaded key →
///   refused. No environment variables, no host flag.
pub async fn run_recheck_tip(
    config_path: &Path,
    fiscal_number: &str,
) -> Result<RecheckTipOutcome, AdminError> {
    let (app, registry, fn_sign) = boot_register(config_path, fiscal_number).await?;
    let binding = registry
        .get(fiscal_number)
        .ok_or_else(|| AdminError::NoOperatorKey(fiscal_number.to_string()))?;
    recheck_tip(app.db(), fiscal_number, binding.dps.as_ref(), &fn_sign).await
}

// ── `prro admin dps-query` — the tax service's command API, read-only ─────────────────────────

/// A question `prro admin dps-query` puts to the tax service's command API about a register
/// (`crate::transports::dps_cmd`). Every one only reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DpsQuery {
    /// `TransactionsRegistrarState`.
    State {
        offline_session_id: Option<i64>,
        offline_seed: Option<i64>,
    },
    /// `DocumentInfoByLocalNum` — what the tax service holds under local number `local`.
    Doc { local: i64 },
    /// `Documents` — a shift's documents.
    Docs {
        shift_id: Option<String>,
        open_shift_fiscal_num: Option<String>,
    },
    /// `Shifts` in a period.
    Shifts { from: String, to: String },
    /// `LastShiftTotals`.
    Totals,
    /// `ServerState` — the tax service's clock.
    ServerTime,
    /// `Objects` — the places of business and registers of the register's key.
    Objects,
    /// `Operators` — the cashiers.
    Operators,
}

/// Put `query` about register `num_fiscal` through `client`; the typed answer, as JSON.
pub async fn dps_query(
    client: &dyn crate::transports::dps_cmd::DpsCommandClient,
    num_fiscal: u64,
    query: &DpsQuery,
) -> crate::transports::dps_cmd::CmdOutcome<serde_json::Value> {
    use crate::transports::dps_cmd::CmdOutcome;
    fn as_json<T: serde::Serialize>(outcome: CmdOutcome<T>) -> CmdOutcome<serde_json::Value> {
        outcome.map(|answer| serde_json::to_value(answer).unwrap_or(serde_json::Value::Null))
    }
    match query {
        DpsQuery::State {
            offline_session_id,
            offline_seed,
        } => as_json(
            client
                .registrar_state(num_fiscal, *offline_session_id, *offline_seed)
                .await,
        ),
        DpsQuery::Doc { local } => {
            as_json(client.document_info_by_local_num(num_fiscal, *local).await)
        }
        DpsQuery::Docs {
            shift_id,
            open_shift_fiscal_num,
        } => as_json(
            client
                .documents(num_fiscal, shift_id.clone(), open_shift_fiscal_num.clone())
                .await,
        ),
        DpsQuery::Shifts { from, to } => {
            as_json(client.shifts(num_fiscal, from.clone(), to.clone()).await)
        }
        DpsQuery::Totals => as_json(client.last_shift_totals(num_fiscal).await),
        DpsQuery::ServerTime => as_json(client.server_state().await),
        DpsQuery::Objects => as_json(client.objects().await),
        DpsQuery::Operators => as_json(client.operators().await),
    }
}

/// The exit code of `prro admin dps-query` for an outcome (BSD sysexits): 0 when the tax
/// service answered — "not found" and "not registered" included — or, for a demo register,
/// nothing was to be asked; 65 (EX_DATAERR) when an answer came that the command cannot be
/// read from; 75 (EX_TEMPFAIL) when the tax service could not be asked or answered with an
/// unexpected status — retry later.
pub fn dps_query_exit_code<T>(outcome: &crate::transports::dps_cmd::CmdOutcome<T>) -> i32 {
    use crate::transports::dps_cmd::CmdOutcome;
    match outcome {
        _ if outcome.is_answer() => 0,
        CmdOutcome::Decode(_) => 65,
        _ => 75,
    }
}

/// Whether `fiscal_number` may be asked about at the command API — the demo rule
/// ([`crate::transports::dps_cmd::command_api_access`]) over the register's configuration as
/// the service reads it: its mode, and the fiscal address the service gives it
/// ([`service_endpoint_for`]; an address the routing refuses is no evidence, the mode decides).
/// No I/O.
pub fn register_command_access(
    supervisor: &crate::config::SupervisorCfg,
    registers: &[(String, crate::db::models::enums::FiscalMode)],
    fiscal_number: &str,
) -> Result<crate::transports::dps_cmd::CommandApiAccess, AdminError> {
    let mode = registers
        .iter()
        .find(|(f, _)| f == fiscal_number)
        .map(|(_, mode)| *mode)
        .ok_or_else(|| AdminError::FiscalNumberNotInConfig(fiscal_number.to_string()))?;
    let endpoint = service_endpoint_for(supervisor, registers, fiscal_number).ok();
    Ok(crate::transports::dps_cmd::command_api_access(
        mode,
        endpoint.as_deref(),
    ))
}

/// The register's PRIMARY operator key, loaded the way the service loads it (as `recheck-tip`
/// does: its address by the routing, `BindingsRegistry::build_from_db` + `JksOperatorKeyLoader`).
/// The fiscal channel the registry needs is a LAZY one: it never dials — the command API is
/// not the fiscal service.
async fn register_signing_session(
    app: &crate::App,
    registers: &[(String, crate::db::models::enums::FiscalMode)],
    fiscal_number: &str,
) -> Result<crate::crypto::session::SigningSession, AdminError> {
    use crate::runtime::bindings::BindingsRegistry;
    use crate::runtime::key_loader::JksOperatorKeyLoader;
    use crate::transports::dps::grpc::GrpcDpsChannel;

    let infra =
        |what: &str, e: &dyn std::fmt::Display| AdminError::Infrastructure(format!("{what}: {e}"));
    let supervisor_cfg = app.config().supervisor.clone();
    let endpoint = service_endpoint_for(&supervisor_cfg, registers, fiscal_number)?;
    let (timeout_secs, _) = supervisor_cfg.dps.clamped_request_timeout_seconds();
    let channel =
        GrpcDpsChannel::connect_lazy(&endpoint, std::time::Duration::from_secs(timeout_secs))
            .map_err(|e| infra("the tax-service channel", &format!("{e:?}")))?;
    let registry = BindingsRegistry::build_from_db(
        app.db_secure(),
        app.db(),
        std::sync::Arc::new(channel),
        &JksOperatorKeyLoader,
    )
    .await
    .map_err(|e| infra("load operator keys", &e))?;
    let binding = registry
        .get(fiscal_number)
        .ok_or_else(|| AdminError::NoOperatorKey(fiscal_number.to_string()))?;
    Ok(binding.sign_ctx.session.clone())
}

/// CLI entry-point for `prro admin dps-query` — [`dps_query`] for `fiscal_number`, through the
/// client the demo rule gives it ([`register_command_access`]):
///
/// - `App::boot` (singleton lock — the service must be stopped);
/// - a register in demo mode: nothing is sent and no key is loaded — the outcome is
///   `NotSupportedInDemo`;
/// - a production register: its primary operator key ([`register_signing_session`]) signs the
///   question, sent to `settings.url`.
///
/// Read-only: nothing is written but what loading the keys audits, as for every admin command
/// that loads them.
pub async fn run_dps_query(
    config_path: &Path,
    fiscal_number: &str,
    query: &DpsQuery,
    settings: crate::transports::dps_cmd::CommandClientSettings,
) -> Result<crate::transports::dps_cmd::CmdOutcome<serde_json::Value>, AdminError> {
    let infra =
        |what: &str, e: &dyn std::fmt::Display| AdminError::Infrastructure(format!("{what}: {e}"));
    let cfg_text = std::fs::read_to_string(config_path).map_err(|e| infra("read config", &e))?;
    let cfg =
        crate::config::AppConfig::from_toml(&cfg_text).map_err(|e| infra("parse config", &e))?;
    let app = crate::App::boot(cfg)
        .await
        .map_err(|e| infra("App::boot failed", &e))?;

    let registers: Vec<(String, crate::db::models::enums::FiscalMode)> =
        crate::db::repositories::fiscal_number_config::list_all(app.db())
            .await
            .map_err(|e| infra("list registers", &e))?
            .into_iter()
            .map(|r| (r.fiscal_number, r.fiscal_mode))
            .collect();
    let access = register_command_access(&app.config().supervisor, &registers, fiscal_number)?;
    let num_fiscal: u64 = fiscal_number.trim().parse().map_err(|_| {
        AdminError::Infrastructure(format!(
            "the register's fiscal number {fiscal_number:?} is not a number"
        ))
    })?;
    let client = crate::transports::dps_cmd::client_for(settings, access, || {
        register_signing_session(&app, &registers, fiscal_number)
    })
    .await?;
    Ok(dps_query(client.as_ref(), num_fiscal, query).await)
}

#[cfg(test)]
mod tests {
    fn resolve_outcome(sfn: Option<&str>, after: Option<&str>) -> super::ResolveOutcome {
        super::ResolveOutcome {
            fiscal_number: "4001601370".into(),
            reservation_id_hex: "00".into(),
            applied: true,
            mode_target: "ONLINE",
            seed_advanced: sfn.is_some(),
            server_fiscal_no: sfn.map(str::to_string),
            cancelled_cohort_count: 0,
            kept_tail_count: 0,
            orphaned_shift_escalated: false,
            document_state_after: after.map(str::to_string),
            delivery_resume: None,
        }
    }

    #[test]
    fn only_an_accepted_document_without_a_confirmation_is_reported_unconfirmed() {
        assert!(resolve_outcome(Some("SFN-1"), None).accepted_but_unconfirmed());
        assert!(!resolve_outcome(Some("SFN-1"), Some("ACK")).accepted_but_unconfirmed());
        assert!(!resolve_outcome(None, None).accepted_but_unconfirmed());
        assert!(!resolve_outcome(None, Some("ACK")).accepted_but_unconfirmed());
    }

    use super::*;

    /// Helper для test harness — minimal pool з migrations applied.
    async fn fresh_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let pool = crate::db::open_pool(&dir.path().join("admin_test.db"))
            .await
            .expect("open_pool runs migrations");
        sqlx::query(
            "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES ('1234567890', '12345678', 'test')",
        )
        .execute(&pool)
        .await
        .unwrap();
        (dir, pool)
    }

    async fn seed_node_state(pool: &SqlitePool, mode: &str) {
        sqlx::query(
            "INSERT INTO node_state(fiscal_number, mode, shift_state, next_lnd) \
             VALUES ('1234567890', ?, 'OPENED', 100)",
        )
        .bind(mode)
        .execute(pool)
        .await
        .unwrap();
    }

    /// **Phase 2a.2 unit test 1**: успішний reset переводить mode +
    /// emit audit + повертає docs_reset_count=0 коли немає held docs.
    #[tokio::test]
    async fn reset_stop_mode_happy_path_transitions_to_going_online() {
        let (_d, pool) = fresh_pool().await;
        seed_node_state(&pool, "STOP_MODE").await;

        let outcome = reset_stop_mode(&pool, "1234567890", "operator restored DPS")
            .await
            .unwrap();
        assert_eq!(outcome.fiscal_number, "1234567890");
        assert_eq!(outcome.docs_reset_count, 0);

        // Mode transitioned.
        let mode: String =
            sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
                .bind("1234567890")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(mode, "ONLINE");

        // Audit row emitted з Critical severity.
        let audit: (String, String) = sqlx::query_as(
            // ordering-justified: `audit_log.audit_id` is `INTEGER PRIMARY KEY AUTOINCREMENT` —
            // globally unique and monotonic, so it is a total order on its own.
            "SELECT severity, event_payload_json FROM audit_log \
             WHERE event_type = 'ADMIN_STOP_MODE_RESET' \
             ORDER BY audit_id DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audit.0, "CRITICAL");
        let payload: serde_json::Value = serde_json::from_str(&audit.1).unwrap();
        assert_eq!(payload["fiscal_number"], "1234567890");
        assert_eq!(payload["reason"], "operator restored DPS");
        assert_eq!(payload["mode_before"], "STOP_MODE");
        assert_eq!(payload["mode_after"], "ONLINE");
        assert_eq!(payload["tier"], 3);
    }

    /// **Phase 2a.2 unit test 2**: refuses to mutate коли current mode
    /// != STOP_MODE (NotInStopMode error з actionable diagnostic).
    #[tokio::test]
    async fn reset_stop_mode_refuses_when_not_in_stop_mode() {
        let (_d, pool) = fresh_pool().await;
        seed_node_state(&pool, "ONLINE").await;

        let err = reset_stop_mode(&pool, "1234567890", "valid reason")
            .await
            .expect_err("non-STOP_MODE MUST be rejected");
        match err {
            AdminError::NotInStopMode {
                fiscal_number,
                observed_mode,
            } => {
                assert_eq!(fiscal_number, "1234567890");
                assert_eq!(observed_mode, "ONLINE");
            }
            other => panic!("expected NotInStopMode, got: {other:?}"),
        }

        // Mode unchanged.
        let mode: String =
            sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
                .bind("1234567890")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(mode, "ONLINE");

        // No audit row emitted (refused before tx).
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE event_type = 'ADMIN_STOP_MODE_RESET'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 0);
    }

    /// **Phase 2a.2 unit test 3**: empty reason rejected up-front
    /// (EmptyReason error; no DB touch).
    #[tokio::test]
    async fn reset_stop_mode_refuses_empty_reason() {
        let (_d, pool) = fresh_pool().await;
        seed_node_state(&pool, "STOP_MODE").await;

        let err = reset_stop_mode(&pool, "1234567890", "   ")
            .await
            .expect_err("empty/whitespace reason MUST be rejected");
        assert!(matches!(err, AdminError::EmptyReason));

        // Mode unchanged (refused before any DB write).
        let mode: String =
            sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
                .bind("1234567890")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(mode, "STOP_MODE");
    }

    /// **Phase 2a.2 unit test 4**: missing FN row → FiscalNumberNotFound.
    #[tokio::test]
    async fn reset_stop_mode_refuses_missing_fiscal_number() {
        let (_d, pool) = fresh_pool().await;
        // No seed_node_state — FN absent.

        let err = reset_stop_mode(&pool, "9999999999", "valid reason")
            .await
            .expect_err("missing FN MUST be rejected");
        match err {
            AdminError::FiscalNumberNotFound(fn_id) => {
                assert_eq!(fn_id, "9999999999");
            }
            other => panic!("expected FiscalNumberNotFound, got: {other:?}"),
        }
    }

    // ─── A′.3 PR-O1 — offline operator surface ─────────────────────────

    async fn read_offline_session_state(pool: &SqlitePool, fn_id: &str) -> Option<String> {
        sqlx::query_scalar("SELECT state FROM offline_sessions WHERE fiscal_number = ?")
            .bind(fn_id)
            .fetch_optional(pool)
            .await
            .unwrap()
    }

    async fn latest_audit(pool: &SqlitePool, event_type: &str) -> Option<(String, String)> {
        // ordering-justified: `audit_log.audit_id` is `INTEGER PRIMARY KEY AUTOINCREMENT` —
        // globally unique and monotonic, so it is a total order on its own.
        sqlx::query_as(
            "SELECT severity, event_payload_json FROM audit_log \
             WHERE event_type = ? ORDER BY audit_id DESC LIMIT 1",
        )
        .bind(event_type)
        .fetch_optional(pool)
        .await
        .unwrap()
    }

    /// RP-O1-8 (gated-pin): the DOOR stays shut while the surface flag is
    /// false — GO_OFFLINE refuses without mutating.
    ///
    /// O2 flip: inverted from the O1 gated-pin per its own contract — the
    /// DOOR is now LIVE.  GO_OFFLINE (public, gated) flips ONLINE→OFFLINE and
    /// opens an OPEN session.  RED against `FULL_OFFLINE_SURFACE_READY=false`
    /// (the door refuses) — this is the flip's teeth.
    #[tokio::test]
    async fn go_offline_via_open_door_flips_and_opens_session() {
        let (_d, pool) = fresh_pool().await;
        seed_node_state(&pool, "ONLINE").await;

        let outcome = go_offline(&pool, "1234567890", "operator net drop")
            .await
            .expect("door is live after the O2 flip");
        assert_eq!(outcome.fiscal_number, "1234567890");

        let mode: String =
            sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
                .bind("1234567890")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(mode, "OFFLINE");
        assert_eq!(
            read_offline_session_state(&pool, "1234567890")
                .await
                .as_deref(),
            Some("OPEN")
        );
    }

    /// RP-O1-1 / RP-O1-2: the gate-free GO_OFFLINE machinery flips
    /// ONLINE→OFFLINE (mode-only), opens an OPEN session in the SAME envelope
    /// (no Offline-but-no-session window), and emits ADMIN_GO_OFFLINE.
    #[tokio::test]
    async fn go_offline_inner_flips_offline_opens_session_and_audits() {
        let (_d, pool) = fresh_pool().await;
        seed_node_state(&pool, "ONLINE").await;

        let outcome = go_offline_inner(
            &pool,
            "1234567890",
            "operator net drop 2026-07-07",
            "ADMIN_GO_OFFLINE",
            None,
        )
        .await
        .unwrap();
        assert_eq!(outcome.fiscal_number, "1234567890");
        assert!(!outcome.offline_session_id.is_empty());

        let (mode, shift): (String, String) =
            sqlx::query_as("SELECT mode, shift_state FROM node_state WHERE fiscal_number = ?")
                .bind("1234567890")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(mode, "OFFLINE");
        assert_eq!(
            shift, "OPENED",
            "GO_OFFLINE must not touch shift_state (Frozen #3)"
        );

        assert_eq!(
            read_offline_session_state(&pool, "1234567890")
                .await
                .as_deref(),
            Some("OPEN"),
            "an OPEN session must exist before any offline doc"
        );

        let (sev, payload) = latest_audit(&pool, "ADMIN_GO_OFFLINE")
            .await
            .expect("ADMIN_GO_OFFLINE audit row");
        assert_eq!(sev, "CRITICAL");
        let p: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(p["mode_before"], "ONLINE");
        assert_eq!(p["mode_after"], "OFFLINE");
        assert_eq!(p["reason"], "operator net drop 2026-07-07");
    }

    /// GO_OFFLINE mode-guard: a non-ONLINE node is refused, unmutated.
    #[tokio::test]
    async fn go_offline_inner_refuses_non_online() {
        let (_d, pool) = fresh_pool().await;
        seed_node_state(&pool, "BLOCKED").await;

        let err = go_offline_inner(&pool, "1234567890", "reason", "ADMIN_GO_OFFLINE", None)
            .await
            .expect_err("must refuse non-ONLINE");
        match err {
            AdminError::NotInExpectedMode {
                observed_mode,
                expected,
                ..
            } => {
                assert_eq!(observed_mode, "BLOCKED");
                assert_eq!(expected, "ONLINE");
            }
            other => panic!("expected NotInExpectedMode, got {other:?}"),
        }
        let mode: String =
            sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
                .bind("1234567890")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(mode, "BLOCKED");
    }

    /// GO_OFFLINE rejects an empty/whitespace reason (forensic trail).
    #[tokio::test]
    async fn go_offline_inner_refuses_empty_reason() {
        let (_d, pool) = fresh_pool().await;
        seed_node_state(&pool, "ONLINE").await;
        assert!(matches!(
            go_offline_inner(&pool, "1234567890", "  ", "ADMIN_GO_OFFLINE", None)
                .await
                .expect_err("empty reason"),
            AdminError::EmptyReason
        ));
    }

    /// O2 flip: the recovery DOOR is now LIVE — GO_ONLINE (public, gated)
    /// flips OFFLINE→GOING_ONLINE.  RED against `FULL_OFFLINE_SURFACE_READY=
    /// false` (the flip's teeth).
    #[tokio::test]
    async fn go_online_via_open_door_flips_to_going_online() {
        let (_d, pool) = fresh_pool().await;
        seed_node_state(&pool, "OFFLINE").await;
        go_online(&pool, "1234567890", "dps back")
            .await
            .expect("recovery door is live after the O2 flip");
        let mode: String =
            sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
                .bind("1234567890")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(mode, "GOING_ONLINE");
    }

    /// RP-O1-10: GO_ONLINE machinery flips OFFLINE→GOING_ONLINE + audits.
    /// (Convergence drain→ONLINE is NOT asserted here — inert until O2.)
    #[tokio::test]
    async fn go_online_inner_flips_offline_to_going_online() {
        let (_d, pool) = fresh_pool().await;
        seed_node_state(&pool, "OFFLINE").await;

        let outcome = go_online_inner(&pool, "1234567890", "dps connectivity restored", None)
            .await
            .unwrap();
        assert_eq!(outcome.fiscal_number, "1234567890");
        let mode: String =
            sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
                .bind("1234567890")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(mode, "GOING_ONLINE");
        let (sev, payload) = latest_audit(&pool, "ADMIN_GO_ONLINE")
            .await
            .expect("ADMIN_GO_ONLINE audit");
        assert_eq!(sev, "CRITICAL");
        let p: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(p["mode_before"], "OFFLINE");
        assert_eq!(p["mode_after"], "GOING_ONLINE");
    }

    /// RP-O1-6 / RP-O1-7: seed-codes populates the pool + Critical audit
    /// with the range in the payload.
    #[tokio::test]
    async fn seed_offline_codes_populates_pool_and_audits() {
        let (_d, pool) = fresh_pool().await;

        let outcome = seed_offline_codes(&pool, "1234567890", 100, 104, "cabinet range 2026-07")
            .await
            .unwrap();
        assert_eq!(outcome.inserted_count, 5);
        assert_eq!(outcome.first_lnd, 100);
        assert_eq!(outcome.last_lnd, 104);

        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ?")
                .bind("1234567890")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 5);

        let (sev, payload) = latest_audit(&pool, "ADMIN_SEED_OFFLINE_CODES")
            .await
            .expect("ADMIN_SEED_OFFLINE_CODES audit");
        assert_eq!(sev, "CRITICAL");
        let p: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(p["first_lnd"], 100);
        assert_eq!(p["last_lnd"], 104);
        assert_eq!(p["inserted_count"], 5);
    }

    /// FW-1 mutation teeth — the `seed_offline_codes` range guard
    /// `if first_lnd < 1 || first_lnd > last_lnd` (admin.rs). The `< 1`→`<= 1`
    /// mutant wrongly rejects `first_lnd == 1` (the FIRST legal offline code); the
    /// `> last`→`>= last` mutant wrongly rejects a single-code range
    /// (`first == last`). Both are FALSE-POSITIVE rejections of valid provisioning
    /// the operator legitimately needs. The populates test (100,104) and the
    /// rejects test (5,3 / 0,4) never touch either boundary, so both survive.
    #[tokio::test]
    async fn seed_offline_codes_accepts_min_lnd_and_single_code_boundaries() {
        let (_d, pool) = fresh_pool().await;
        // first_lnd == 1 (the first legal offline code) must be ACCEPTED —
        // mutant `first_lnd <= 1` wrongly rejects it.
        let out = seed_offline_codes(&pool, "1234567890", 1, 3, "min-lnd boundary")
            .await
            .expect("first_lnd==1 is a valid range");
        assert_eq!(out.first_lnd, 1);
        assert_eq!(out.inserted_count, 3);
        // Single-code range first_lnd == last_lnd must be ACCEPTED —
        // mutant `first_lnd >= last_lnd` wrongly rejects it. Same (registered) FN,
        // a non-overlapping range so the overlap pre-check stays clear.
        let out2 = seed_offline_codes(&pool, "1234567890", 100, 100, "single-code boundary")
            .await
            .expect("single-code range (first==last) is valid");
        assert_eq!(out2.first_lnd, 100);
        assert_eq!(out2.last_lnd, 100);
        assert_eq!(out2.inserted_count, 1);
    }

    /// seed-codes rejects a non-positive / inverted range.
    #[tokio::test]
    async fn seed_offline_codes_rejects_invalid_range() {
        let (_d, pool) = fresh_pool().await;
        assert!(matches!(
            seed_offline_codes(&pool, "1234567890", 5, 3, "r")
                .await
                .expect_err("inverted"),
            AdminError::InvalidCodeRange { .. }
        ));
        assert!(matches!(
            seed_offline_codes(&pool, "1234567890", 0, 4, "r")
                .await
                .expect_err("non-positive"),
            AdminError::InvalidCodeRange { .. }
        ));
    }

    /// RP-O1-6: seed-codes LOUD-rejects an overlap with the existing pool
    /// (the primitive is INSERT OR IGNORE; the command surfaces the overlap).
    #[tokio::test]
    async fn seed_offline_codes_rejects_overlap() {
        let (_d, pool) = fresh_pool().await;
        seed_offline_codes(&pool, "1234567890", 100, 104, "first")
            .await
            .unwrap();

        let err = seed_offline_codes(&pool, "1234567890", 103, 106, "overlapping")
            .await
            .expect_err("overlap must be rejected loudly");
        match err {
            AdminError::CodeRangeOverlapsExistingPool { overlap_count, .. } => {
                assert_eq!(overlap_count, 2, "codes 103, 104 overlap");
            }
            other => panic!("expected CodeRangeOverlapsExistingPool, got {other:?}"),
        }
    }

    // ─── C5: request-offline-codes tests ─────────────────────────────────────

    /// C5 pin (a): `resolve_replenish_size` — when `--size` omitted it falls
    /// back to `max_offline_codes`; explicit `--size` passes through unchanged.
    #[test]
    fn resolve_replenish_size_from_config_when_not_specified() {
        let general = crate::config::OfflineCfg::default().auto_replenish();
        // None → falls back to max_offline_codes (100).
        assert_eq!(resolve_replenish_size(&general, 100, None), 100);
    }

    #[test]
    fn resolve_replenish_size_explicit_overrides_config() {
        let general = crate::config::OfflineCfg::default().auto_replenish();
        // Some(42) → 42, regardless of config value.
        assert_eq!(resolve_replenish_size(&general, 100, Some(42)), 42);
    }

    #[test]
    fn resolve_replenish_size_zero_config_falls_back_to_default() {
        // Config 0 → the gateway's own number, as the settings page shows it.
        let mut general = crate::config::OfflineCfg::default().auto_replenish();
        assert_eq!(resolve_replenish_size(&general, 0, None), 500);
        general.batch = 900;
        assert_eq!(resolve_replenish_size(&general, 0, None), 900);
        assert_eq!(resolve_replenish_size(&general, 0, Some(1)), 1);
    }

    /// C5 pin (b): missing FN in `fiscal_number_config` → typed error, not panic.
    #[tokio::test]
    async fn request_offline_codes_missing_fn_config_returns_typed_error() {
        let (_d, pool) = fresh_pool().await;
        // No fiscal_number_config row for "9999999999".
        let err = lookup_fn_config_for_replenish(&pool, "9999999999")
            .await
            .expect_err("must fail");
        assert!(
            matches!(err, AdminError::FiscalNumberNotInConfig(_)),
            "expected FiscalNumberNotInConfig, got {err:?}"
        );
    }

    /// C5 pin (c): `ReplenishError` → `AdminError::ReplenishFailed` maps to
    /// non-zero exit code, and the message contains the error description.
    #[test]
    fn replenish_error_maps_to_nonzero_exit_code() {
        let err = AdminError::ReplenishFailed("node_state row missing for FN".to_string());
        assert_ne!(err.exit_code(), 0, "ReplenishFailed must be non-zero exit");
        let msg = format!("{err}");
        assert!(
            msg.contains("node_state row missing"),
            "message must carry detail"
        );
    }

    /// bd PRRO_GATE-knk — the "drain first" refusal must NOT wear `EX_TEMPFAIL`.
    ///
    /// 75 means "transient, retry", and a retry here fails identically forever — a wrapper that
    /// retries on 75 would spin against a permanent precondition. It must share the `EX_USAGE`
    /// bucket with the other "clear this first" refusals, and it must carry the remedy in its text.
    #[test]
    fn replenish_drain_first_refusal_is_ex_usage_not_tempfail() {
        let err = AdminError::ReplenishRefusedDrainFirst(
            "replenish refused: FN 4000162280 has 3 undrained offline document(s) … DRAIN THE \
             BACKLOG FIRST …"
                .to_string(),
        );
        assert_eq!(
            err.exit_code(),
            64,
            "a precondition the operator must clear is EX_USAGE, like PendingResolutionRequired"
        );
        assert_ne!(
            err.exit_code(),
            AdminError::ReplenishFailed(String::new()).exit_code(),
            "it must NOT share the EX_TEMPFAIL 'retry me' code"
        );
        assert!(
            format!("{err}").to_lowercase().contains("drain"),
            "the operator-visible text must name the remedy"
        );
    }
}
