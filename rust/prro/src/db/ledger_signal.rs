//! "The ledger became quiet" — a general signal of the core: a shift reached `CLOSED`, by any
//! path (the write path's Z or shift close, the auto-Z, the drain's finalize of an offline
//! close, the operator's completion or ruling, a senior cashier's close, boot recovery).
//!
//! **Where it is pulsed — one place.** Every move of a shift row to `CLOSED` is made by the
//! shifts repository's transition (`shifts::transition_state`, `shifts::transition`,
//! `shifts::senior_cashier_close_shift_with_audit` — they take a `WriteTxConn`, which exists
//! only inside [`crate::db::tx::with_immediate`]); the transition only MARKS its transaction
//! ([`note_shift_closed`]), and `with_immediate` — the one place every write transaction
//! commits — pulses the signal AFTER its `COMMIT` succeeded, outside the transaction. A
//! transaction rolled back pulses nothing. The pulse never blocks and never fails: a counter in
//! a `watch` channel is bumped; nobody listening is fine.
//!
//! Whoever wants to look "now that a shift closed" [`subscribe`]s; a pulse only says "look":
//! the listener judges the ledger itself (a shift of another register may still be open).
//!
//! Process-wide (a `static`): the commit point has only the pool in hand, and a handle threaded
//! through every transaction would touch every caller. Several apps in one process (tests) at
//! worst wake each other's listeners — a wake changes no outcome.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use tokio::sync::watch;

tokio::task_local! {
    /// Set inside a `with_immediate` transaction: the flag a shift transition to `CLOSED`
    /// raises ([`note_shift_closed`]).
    static SHIFT_CLOSED_IN_TX: Arc<AtomicBool>;
}

fn sender() -> &'static watch::Sender<u64> {
    static SIGNAL: OnceLock<watch::Sender<u64>> = OnceLock::new();
    SIGNAL.get_or_init(|| watch::channel(0).0)
}

/// A listener of the signal: [`LedgerQuiet::changed`] resolves at the next pulse after the last
/// one it saw.
pub struct LedgerQuiet(watch::Receiver<u64>);

impl LedgerQuiet {
    /// Resolves at the next pulse (one that came since the last call, or since subscribing).
    pub async fn changed(&mut self) {
        // The sender is a static: it is never dropped, so this never errs.
        let _ = self.0.changed().await;
    }
}

/// Listen from now on (pulses before this call are not seen).
pub fn subscribe() -> LedgerQuiet {
    // A fresh receiver has seen the value in force: only later pulses wake it.
    LedgerQuiet(sender().subscribe())
}

/// Pulse: a shift reached `CLOSED` and its transaction is committed. Never blocks, never fails.
pub fn pulse() {
    sender().send_modify(|n| *n = n.wrapping_add(1));
}

/// Mark the transaction being run: a shift row of it moved to `CLOSED`. Called by the shifts
/// repository's transitions; outside a `with_immediate` transaction it does nothing.
pub fn note_shift_closed() {
    let _ = SHIFT_CLOSED_IN_TX.try_with(|flag| flag.store(true, Ordering::SeqCst));
}

/// Run `body` (a `with_immediate` transaction's) with its own flag; the flag is returned with
/// the body's result — `with_immediate` pulses only after its `COMMIT` succeeded.
pub(crate) async fn marking<F: std::future::Future>(body: F) -> (F::Output, bool) {
    let flag = Arc::new(AtomicBool::new(false));
    let output = SHIFT_CLOSED_IN_TX.scope(Arc::clone(&flag), body).await;
    (output, flag.load(Ordering::SeqCst))
}
