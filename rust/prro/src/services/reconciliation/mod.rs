//! W9 boot reconciliation — per-FN decision tree dispatch.
//!
//! Module surface (per design freeze
//! `docs/superpowers/specs/2026-05-10-m3a-w9-boot-reconciliation-design.md`):
//!
//! - [`boot_phase`] — 6-branch dispatch (W9.3) + per-DocState helpers
//!   (`resume_sending_to_error_retryable`, `advance_sent_to_kvt1_from_probe`,
//!   `passive_hold_kvt1`).  W9.2 lands the helpers; W9.3 lands
//!   `run_boot_reconciliation` decision tree.
//! - [`last_chk_probe`] — SENT recovery probe (`DpsChannel::last_chk` +
//!   3-way classification).  W9.2 lands outcome classification; W9.3
//!   wires into branch (c)'s Sent dispatch.
//!
//! Active KVT2 polling (Kvt1 → Kvt2 advance) is **deferred to M3b**
//! per freeze HIGH 6 (option A); W9 uses `boot_phase::passive_hold_kvt1`
//! to emit a forensic audit row without state mutation.
//!
//! [`runtime`] (W11) — `ReconciliationRuntime<'a>` bundle that
//! `App::reconcile_pending_with` accepts; threaded through
//! `run_boot_reconciliation` and `dispatch_pending_doc` so PR-2 can
//! wire ctx-needy dispatch arms (PREPARED / SIGNED / SENT /
//! ERROR_RETRYABLE) without re-touching the dispatch tree shape.

/// An `Accepted` ruling on a document the offline drain holds is checked with the tax service
/// before it is stored — the drain replay's own question (bd `PRRO_GATE-frt` part 2).
pub mod accepted_check;
/// Adopt a register from the tax service: continue the chain of a register that never issued
/// a document here from the tax service's latest document (`prro admin adopt-register`).
pub mod adopt;
pub mod boot_phase;
/// "Resume delivery" after the operator's ruling on the held document of an offline drain's
/// stop: the register's shifts back to their states before the stop, one transaction
/// (`prro admin resume-delivery`, the maintenance page, and the ruling's own post-step).
pub mod delivery_resume;
/// «Передати ще раз» — the operator's action that sends an offline document the drain holds, or an
/// online one held after a lost answer, once more, the same stored bytes through the resend door,
/// after `lastChk` showed its predecessor
/// (`prro admin retry-delivery`, the maintenance page; bd `PRRO_GATE-frt` part 3).
pub mod delivery_retry;
/// May this register be taken off the tax service's books? — READ-ONLY
/// (`prro admin check-before-deregistration`): nothing written, nothing sent but two questions.
pub mod deregistration_check;
/// «Перевірити в ДПС ще раз» — the operator's action on a document the `SENT` probe sent to manual
/// reconciliation: back to `SENT`, and the same probe asks once more; nothing is sent
/// (`prro admin recheck-document`, the maintenance page; bd `PRRO_GATE-r2vs`).
pub mod document_recheck;
pub mod er_redrive_policy;
pub mod guard;
/// bd `PRRO_GATE-6bj` step 1 — ask DPS what it holds while a transient outcome is HELD, and record
/// the answer. Read-only by construction: no document transition, no `send_chk`, no mode change.
pub mod held_evidence_probe;
/// bd `PRRO_GATE-6bj` step 2, slice 1 — resolve a held send `Accepted` when the tax service's latest
/// check is provably OUR document (content hash); every other answer keeps the hold. Never sends.
pub mod held_resolution;
pub mod inbox_reaper;
pub mod last_chk_probe;
pub mod online_convergence;
pub mod operator_completion;
pub mod reservation_boot_pass;
pub mod runtime;
pub mod sent_not_found;
pub mod shift_release;
/// ONE reading of the tax service's answer: the wire answer, what is asked about, what the ledger
/// knows of the check that came back → what the answer says.
pub mod tax_answer;
/// The answer read about one document that waits for it, and the rows naming a document of ours that
/// a person ruled out or has yet to rule on.
pub mod tax_answer_document;
/// The journal rows every place writes about an answer, whatever it then does with the reading.
pub mod tax_answer_rows;
pub mod tip_block;

pub use guard::ReconcileGuard;
pub use runtime::{ReconciliationRuntime, RuntimeView};
