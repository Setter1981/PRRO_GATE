//! Self-update, slice U1: a signed package, installed only between documents, pre-flighted
//! before the swap, rolled back if the new version does not come up.
//!
//! The pieces, in the order an update goes through them:
//!
//! * [`manifest`] — what a release says about itself (version, urgency, the package's size
//!   and SHA-256, the target it was built for) and the TRUST check: a detached Ed25519
//!   signature over the manifest's exact bytes, verified with release public keys compiled
//!   into the binary (`manifest::RELEASE_PUBLIC_KEYS`: the gateway's release key, from
//!   2026-12-16 on). A build with no key compiled in (every build before that) refuses every
//!   manifest and never updates itself. Nothing in the config can switch the check off.
//! * [`decision`] — WHEN an update may be installed: a pure function of the urgency and of
//!   what is in flight. A normal update waits for every shift to close; an urgent one goes in
//!   at the first quiet moment, open shift or not. Never over a document in flight.
//! * [`fetch`] — the update source (only what `[updates] manifest_url` names; there is no
//!   default address) and the download into the staging directory, resumed after a break.
//! * [`state`] — the state file next to the binary, written atomically at every step, from
//!   which a start after a power loss knows what was done.
//! * [`apply`] — the install (backup, pre-flight of the NEW program against a copy of the
//!   backup, swap by rename) and the start-up side (repair an interrupted swap, count the
//!   attempts, confirm, or roll the program and the database back).
//! * [`preflight`] — `prro update-preflight`, the subcommand the NEW program runs as a child
//!   of the old one. Its contract is frozen from U1 on (`docs/operations/self-update.md`).
//! * [`controller`] — the background loop the supervisor owns and the operator's three
//!   actions (`status`, `check`, `install`), one implementation behind the command line and
//!   the admin page.
//! * [`restart`] — how the process hands over to the new program.
//! * [`second_signature`] — the second signature file beside the manifest (design §12.2):
//!   fetched once the manifest is accepted and checked against the trust root; REQUIRED — a
//!   release is downloaded, staged and installed only when two distinct keys of the root sign
//!   it ([`second_signature::may_install`], the one decision every path asks).
//! * [`auto_install`] — "only by the button": the client's switch that forbids the loop's own
//!   install (checked, downloaded and staged as before; installed only by the operator).
//! * [`channel`] — which channel the releases come from: the config file's, or the one switched to
//!   (the command line, the admin page, the developer's collector).
//! * [`staged_release`] — the staged release's signed files kept on disk, so a start can verify
//!   it again and install it before it serves.
//! * [`pending`] — since when a release has been pending (a normal one waiting too long is
//!   installed as an urgent one).

pub mod apply;
pub mod auto_install;
pub mod channel;
pub mod controller;
pub mod decision;
pub mod fetch;
pub mod manifest;
pub mod pending;
pub mod preflight;
pub mod restart;
pub mod second_signature;
pub mod serve;
pub mod staged_release;
pub mod state;

pub use manifest::{Release, Trust, Urgency, Version};

/// The version this program reports (`prro --version`, the admin page): the crate's.
pub const RUNNING_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The target triple this program was built for (`x86_64-pc-windows-msvc`, …).
pub const BUILD_TARGET: &str = env!("PRRO_BUILD_TARGET");

/// Audit events of the self-update (all with `entity_type = "update"`).
pub mod events {
    pub const STAGED: &str = "UPDATE_STAGED";
    pub const REFUSED: &str = "UPDATE_REFUSED";
    pub const INSTALL_STARTED: &str = "UPDATE_INSTALL_STARTED";
    pub const BACKED_UP: &str = "UPDATE_BACKED_UP";
    pub const PREFLIGHT_PASSED: &str = "UPDATE_PREFLIGHT_PASSED";
    pub const PREFLIGHT_FAILED: &str = "UPDATE_PREFLIGHT_FAILED";
    pub const ABORTED: &str = "UPDATE_ABORTED";
    pub const SWAPPED: &str = "UPDATE_SWAPPED";
    pub const CONFIRMED: &str = "UPDATE_CONFIRMED";
    pub const ROLLED_BACK: &str = "UPDATE_ROLLED_BACK";
    pub const ROLLBACK_REFUSED: &str = "UPDATE_ROLLBACK_REFUSED";
    pub const RESOLVED: &str = "UPDATE_RESOLVED";
    pub const SWAP_REPAIRED: &str = "UPDATE_SWAP_REPAIRED";
    /// A check did not take again a package that failed its pre-flight or was rolled back
    /// (once per package per run of the service, not once per check).
    pub const NOT_RETRIED: &str = "UPDATE_NOT_RETRIED";
    /// What the second signature file showed for an accepted release (once per release and
    /// result per run of the service, not once per check). Anything but "enough" (a WARNING
    /// row): the release is not downloaded or installed — it waits.
    pub const SECOND_SIGNATURE: &str = "UPDATE_SECOND_SIGNATURE";
    /// The operator asked for an install (command line or admin page) and it was refused
    /// because the release's second signature is not enough: one row per such request.
    pub const INSTALL_REFUSED_SECOND_SIGNATURE: &str = "UPDATE_INSTALL_REFUSED_SECOND_SIGNATURE";
    /// The operator moved the automatic-install switch (`auto_install`): the old and the new
    /// position and the entrance. Not written when the position was already in force.
    pub const AUTO_INSTALL_SET: &str = "UPDATE_AUTO_INSTALL_SET";
    /// The update channel was switched (`channel`): from, to, who.
    pub const CHANNEL_SET: &str = "UPDATE_CHANNEL_SET";
    /// A request to switch it was refused: the channel, who, the reason's code. The collector's:
    /// once per wish and reason.
    pub const CHANNEL_REFUSED: &str = "UPDATE_CHANNEL_REFUSED";
    /// A normal release waited `[updates] escalate_after_days` for a moment with every shift
    /// closed and is installed as an urgent one from then on (WARNING, once per release — the
    /// problem journal's entry, `pending::report_waited`).
    pub const WAITED_FOR_CLOSED_SHIFT: &str = crate::problems::KIND_RELEASE_WAITED_FOR_CLOSED_SHIFT;
}

/// Write one `audit_log` row of the self-update. Best-effort: an update step stands or falls
/// on its own result, never on its audit row (the state file is the durable record).
pub async fn audit(
    pool: &sqlx::SqlitePool,
    event: &str,
    severity: crate::db::models::enums::Severity,
    payload: &serde_json::Value,
) {
    if let Err(e) = crate::db::repositories::audit_log::append(
        pool,
        "update",
        "gateway",
        event,
        severity,
        None,
        Some(&payload.to_string()),
    )
    .await
    {
        tracing::warn!(target: "prro::update", event, error = %e, "update audit row failed");
    }
}
