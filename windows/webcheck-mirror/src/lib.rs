//! Parallel-run rig, gateway side: replays the calls a POS made to WebCheck — recorded by the
//! tee (`windows/webcheck-tee`) — against the local PRRO gateway on a TEST fiscal number.
//!
//! This crate is a client of the gateway's public HTTP ingress and nothing else.

pub mod answer;
pub mod answer_service;
pub mod auto_reconcile;
pub mod build_info;
pub mod decimal;
pub mod heartbeat;
pub mod printing;
pub mod reconcile;
pub mod run;
pub mod server;
pub mod service;
#[cfg(windows)]
pub mod service_windows;
pub mod spool;
pub mod translate;
