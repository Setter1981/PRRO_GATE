//! TEMPORARY — the test-only seam of the design "a new shift during a long outage", slice 2.
//! Slice 6 of the design deletes this module and makes the answer unconditional.
//!
//! [`shift_open_beside_closing_allowed`] is the ONLY place that answers "may a shift be opened
//! beside a shift closing in the offline drain" — the DETACHING open: the register is OFFLINE, its
//! current shift is `CLOSING_LOCAL_PENDING_DRAIN` (its Z issued offline, waiting for the drain),
//! and the next shift is opened beside it (`transition::create_shift_beside_closing_tx`).
//!
//! * In a build WITHOUT the `test-support` feature it is the constant `false`: the compiler drops
//!   every branch it guards, and [`BesideClosingSwitch`] has no state at all — no configuration
//!   key, no environment variable, nothing a production binary could be talked into. Such an open
//!   is refused exactly as before (`SHIFT_CLOSING_IN_FLIGHT`).
//! * In a `test-support` build it reads the switch a test sets on the write path's policy
//!   (`TimeBudgetGate::with_shift_open_beside_closing`, or the production binding's
//!   `InlineWritePath::with_shift_open_beside_closing`). The switch is closed by default, so every
//!   test that does not open it sees today's behaviour.
//!
//! The answer is read ONCE per request, in `inline::run_staged`, and handed down as a plain `bool`
//! to the pre-acquire lane and to `stage_acquire::run_with` (whose guard matrix stays pure).
//! `tests/shift_open_beside_closing_seam_pin.rs` pins both bodies and that single reader.

/// The switch of the seam, carried on the write path's policy (`TimeBudgetGate`). Closed by
/// default; only a `test-support` build can open it ([`BesideClosingSwitch::opened`]) — in any
/// other build the type holds nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BesideClosingSwitch {
    #[cfg(feature = "test-support")]
    open: bool,
}

impl BesideClosingSwitch {
    /// The switch opened. `test-support` builds only.
    #[cfg(feature = "test-support")]
    pub fn opened() -> Self {
        Self { open: true }
    }
}

/// May a shift be opened beside the register's shift closing in the offline drain? Without
/// `test-support`: never.
#[cfg(not(feature = "test-support"))]
pub const fn shift_open_beside_closing_allowed(_switch: BesideClosingSwitch) -> bool {
    false
}

/// May a shift be opened beside the register's shift closing in the offline drain? In a
/// `test-support` build: when the test opened the switch.
#[cfg(feature = "test-support")]
pub fn shift_open_beside_closing_allowed(switch: BesideClosingSwitch) -> bool {
    switch.open
}
