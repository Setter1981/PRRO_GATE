//! Which backend and which transport a register works through.
//!
//! Every fiscal document is stamped with a backend profile and a transport profile
//! (`fiscal_documents.backend_profile_id` / `transport_profile_id`, both NOT NULL), copied
//! from the register's `node_state` at allocation; a register whose `node_state` has none is
//! refused before anything is signed (`MissingProfileBinding`, `stage_acquire` step 3b).
//!
//! Until 2026-12-06 nothing in the service ever WROTE that binding: `admin add-fn` created the
//! register, boot created its `node_state` row with the two columns empty, and the first
//! request of a register provisioned with the documented commands answered
//! `500 MISSING_PROFILE_BINDING` (found by the first live cycle through the real binary; the
//! tests had been putting labels into `node_state` by hand).
//!
//! [`ensure`] is the one writer. It is called when a register is added and at every boot for
//! every configured register, and it only ever FILLS: a register that already has a binding —
//! in `prro_bindings` or in `node_state` — is left exactly as it is. Changing the channel of
//! a register is a different operation with its own rule (never with an open shift,
//! invariant 3) and is not something a provisioning step may do in passing.

use crate::db::models::enums::FiscalMode;
use crate::db::tx::with_immediate;
use sqlx::SqlitePool;

/// The one backend the gateway speaks to: the tax service's PRRO fiscal server.
pub const BACKEND_DPS_PRRO: &str = "dps-prro";
/// The tax service's gRPC channel, test (demo) registers.
pub const TRANSPORT_CABINET_TEST: &str = "grpc-cabinet-test";
/// The tax service's gRPC channel, production registers.
pub const TRANSPORT_CABINET_PROD: &str = "grpc-cabinet-prod";

/// The transport profile a register of this fiscal mode is bound to.
pub fn transport_for(mode: FiscalMode) -> &'static str {
    match mode {
        FiscalMode::Test => TRANSPORT_CABINET_TEST,
        FiscalMode::Prod => TRANSPORT_CABINET_PROD,
    }
}

/// What [`ensure`] found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ensured {
    /// `node_state` already names a backend and a transport. Nothing was touched.
    AlreadyBound,
    /// The binding is recorded; the register has no `node_state` row yet (boot creates it).
    Recorded,
    /// The binding is recorded and `node_state`, which had none, now carries it.
    Filled,
    /// `node_state` names only ONE of the two. Left as it is: that is not a state this
    /// function may repair by guessing, and the write path keeps refusing it.
    Inconsistent,
}

/// Make sure the register `fn_id` has a backend / transport binding, without ever changing
/// one that exists. One short write transaction; idempotent.
pub async fn ensure(pool: &SqlitePool, fn_id: &str, mode: FiscalMode) -> anyhow::Result<Ensured> {
    let fn_id = fn_id.to_owned();
    let transport = transport_for(mode);
    let (test_mode, transport_name): (i64, &'static str) = match mode {
        FiscalMode::Test => (1, "DPS gRPC, test registers"),
        FiscalMode::Prod => (0, "DPS gRPC, production registers"),
    };
    with_immediate(pool, move |tx| {
        Box::pin(async move {
            let current: Option<(Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT backend_profile_id, transport_profile_id FROM node_state \
                 WHERE fiscal_number = ?",
            )
            .bind(&fn_id)
            .fetch_optional(&mut **tx)
            .await?;
            match &current {
                Some((Some(_), Some(_))) => return Ok(Ensured::AlreadyBound),
                Some((Some(_), None) | (None, Some(_))) => return Ok(Ensured::Inconsistent),
                Some((None, None)) | None => {}
            }

            sqlx::query(
                "INSERT OR IGNORE INTO backend_profiles(backend_profile_id, name, kind) \
                 VALUES (?, 'DPS PRRO fiscal server', 'DPS_PRRO')",
            )
            .bind(BACKEND_DPS_PRRO)
            .execute(&mut **tx)
            .await?;
            sqlx::query(
                "INSERT OR IGNORE INTO transport_profiles(transport_profile_id, name, channel_kind, test_mode) \
                 VALUES (?, ?, 'grpc_cabinet', ?)",
            )
            .bind(transport)
            .bind(transport_name)
            .bind(test_mode)
            .execute(&mut **tx)
            .await?;
            // OR IGNORE: a binding recorded earlier — by this function or by an operator —
            // wins over the default derived here.
            sqlx::query(
                "INSERT OR IGNORE INTO prro_bindings(fiscal_number, backend_profile_id, transport_profile_id) \
                 VALUES (?, ?, ?)",
            )
            .bind(&fn_id)
            .bind(BACKEND_DPS_PRRO)
            .bind(transport)
            .execute(&mut **tx)
            .await?;

            if current.is_none() {
                return Ok(Ensured::Recorded);
            }
            // From `prro_bindings`, not from the defaults above: the recorded binding is the
            // truth. Guarded on both columns being empty, so a concurrent writer cannot be
            // overwritten.
            let filled = sqlx::query(
                "UPDATE node_state SET \
                    backend_profile_id = (SELECT backend_profile_id FROM prro_bindings WHERE fiscal_number = ?1), \
                    transport_profile_id = (SELECT transport_profile_id FROM prro_bindings WHERE fiscal_number = ?1) \
                 WHERE fiscal_number = ?1 \
                   AND backend_profile_id IS NULL AND transport_profile_id IS NULL",
            )
            .bind(&fn_id)
            .execute(&mut **tx)
            .await?
            .rows_affected();
            Ok(if filled == 1 {
                Ensured::Filled
            } else {
                Ensured::AlreadyBound
            })
        })
    })
    .await
}
