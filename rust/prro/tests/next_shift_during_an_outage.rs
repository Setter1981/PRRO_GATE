//! The next shift opened during an outage beside the one closed offline, through the PRODUCTION
//! write path (`production_write_path`, what the service itself is built with): there is no switch
//! to turn (slice 6 of the design "a new shift during a long outage"; its test-only seam and that
//! seam's source pin, `shift_open_beside_closing_seam_pin.rs`, are gone).
//!
//! Every condition of the open, and what becomes of the shifts at every kind of return, is in
//! `shift_open_beside_closing.rs`, `shift_detached_drain.rs` and `shift_detached_three_days.rs`.
//! Made-up register and names; nothing leaves the machine.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use std::path::{Path, PathBuf};

use drain_stop_common::*;
use prro::db::invariant_scan::assert_clean;
use prro::runtime::ingress::inline_binding::production_write_path;
use sqlx::SqlitePool;

const OPEN: &str = "SHIFT_OPEN";
const SELL: &str = "SELL";
const Z: &str = "Z_REPORT";

/// Every document of the register in order: its type and state.
async fn documents(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT doc_type, state FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd")
        .bind(FN)
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn codes_consumed(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NOT NULL",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `(sell_count, cash taken)` of the Z of request `idem`.
async fn z_totals(pool: &SqlitePool, idem: &str) -> (i64, i64) {
    sqlx::query_as(
        "SELECT json_extract(d.payload_json, '$.sell_count'), \
                json_extract(d.payload_json, '$.payments[0].sum_in_kop') \
         FROM fiscal_documents d JOIN ingress_inbox i ON i.request_id = d.request_id \
         WHERE i.idempotency_key = ?",
    )
    .bind(idem)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Two full days without the link: a shift opened offline, its sales, its offline Z; the next shift
/// opened beside it, its sale, its Z. (The first day is `drill_b…`'s of
/// `pilot_offline_shift_lifecycle_e2e.rs`, where the second open was refused.) The link returns:
/// everything is delivered in order — the BEGIN first, the END last — and both shifts are closed.
#[tokio::test]
async fn two_full_offline_days_the_second_shift_opens_and_both_drain() {
    let mut g = gateway(Seam::Open).await;
    g.wp = production_write_path(g.app.clone(), g.registry.clone());
    let pool = g.app.db();
    go_offline(&g, 12).await;

    issue(&g, CASHIER_A, OPEN, "open-1", NO_GOODS).await;
    let first = current(pool).await;
    assert_eq!(projection(pool).await.0, "OPENED_LOCAL_PENDING_DRAIN");
    issue(&g, CASHIER_A, SELL, "sell-1", CASH_SALE).await;
    issue(&g, CASHIER_A, SELL, "sell-2", CASH_SALE).await;
    issue(&g, CASHIER_A, Z, "z-1", NO_GOODS).await;
    assert_eq!(projection(pool).await.0, "CLOSING_LOCAL_PENDING_DRAIN");
    assert_eq!(z_totals(pool, "z-1").await, (2, 3000));
    assert_eq!(codes_consumed(pool).await, 5, "BEGIN, open, two sales, Z");
    assert_clean(pool).await;

    issue(&g, CASHIER_B, OPEN, "open-2", NO_GOODS).await;
    let second = current(pool).await;
    assert_ne!(first, second);
    assert_eq!(
        row_state(pool, first).await,
        "CLOSING_LOCAL_PENDING_DRAIN",
        "the first shift is left as it was"
    );
    assert_eq!(projection(pool).await.0, "OPENED_LOCAL_PENDING_DRAIN");
    issue(&g, CASHIER_B, SELL, "sell-3", CASH_SALE).await;
    issue(&g, CASHIER_B, Z, "z-2", NO_GOODS).await;
    assert_eq!(z_totals(pool, "z-2").await, (1, 1500));
    assert_eq!(codes_consumed(pool).await, 8);
    assert_clean(pool).await;

    link_back(&g).await;
    assert_eq!(tick(&g).await, (8, 8, true), "one drain delivers it all");
    let delivered = [
        "OFFLINE_SESSION_BEGIN",
        OPEN,
        SELL,
        SELL,
        Z,
        OPEN,
        SELL,
        Z,
        "OFFLINE_SESSION_END",
    ]
    .map(|t| (t.to_string(), "ACK".to_string()));
    assert_eq!(documents(pool).await, delivered);
    assert_eq!(row_state(pool, first).await, "CLOSED");
    assert_eq!(row_state(pool, second).await, "CLOSED");
    assert_eq!(projection(pool).await.0, "CLOSED");
    assert_eq!(node_mode(pool).await, "ONLINE");
    g.tax.assert_nothing_registered_twice();
    assert_clean(pool).await;
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read_dir src") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Nothing in the production source names the switch that kept the open refused.
#[test]
fn no_switch_of_the_shift_opened_beside_a_closing_one_is_left() {
    let mut files = Vec::new();
    sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(files.len() > 100, "the whole tree is read");
    for file in files {
        let text = std::fs::read_to_string(&file).expect("a source file");
        for word in [
            "BesideClosingSwitch",
            "shift_open_beside_closing",
            "shift_beside_closing::",
        ] {
            assert!(!text.contains(word), "{word} in {}", file.display());
        }
    }
}
