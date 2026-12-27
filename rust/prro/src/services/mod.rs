//! Service-layer modules.
//!
//! Per ADR-M2-6, `services::*` MAY take a `SqlitePool` because their job
//! is to orchestrate DB writes around crypto + transport calls.  The
//! `crypto` and `transports` modules themselves do NOT see DB handles —
//! W5's static check enforces that boundary at build time.

pub mod cash_ledger;
pub mod cashier_roles;
pub mod cert_refresher;
pub mod deregistered;
pub mod dps_probe;
pub mod offline_regime;
pub mod offline_session;
pub mod offline_sync;
pub mod period_report;
pub mod print_view;
pub mod printable;
pub mod reconciliation;
pub mod register_header;
pub mod register_health;
pub mod registration_check;
pub mod registration_watch;
pub mod shift;
pub mod stopped_register;
pub mod time_budget;
pub mod vat_number_check;
pub mod write_path;
