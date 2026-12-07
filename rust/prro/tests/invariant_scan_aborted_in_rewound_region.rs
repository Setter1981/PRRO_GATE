//! A document ABORTED before a `NotAcceptedOffline` rewind is not a chain break.
//!
//! Found by the invariant fuzzer at a random CI seed
//! (`[OnlineSell, OfflineServiceIn, OfflineEpz, GoOnline([Reject]), OperatorComplete(NotAcceptedOffline)]`):
//! the offline EPZ was refused after signing (ABORTED) while its `previous_hash` pointed at the
//! then-live tip; the operator's ruling later cancelled that tip's documents and rewound the
//! seed. The scan kept the aborted document in the ACTIVE walk and compared it with the rewound
//! tip → a false `ChainBreak`. Production did nothing wrong: the abort simply predates the rewind.
//!
//! An aborted document inside a rewound region may therefore chain onto EITHER the live tip
//! (aborted after the rewind) or the tip as it was when it was signed (the voided sub-chain).
//! Anything else is still a break.

use prro::db::invariant_scan::{scan, Violation};
use prro::db::models::enums::{FiscalMode, NodeMode, ShiftState};
use prro::db::models::ids::{DocumentId, OfflineSessionId, RequestId, ShiftId};
use prro::db::open_pool;
use prro::db::repositories::{fiscal_number_config as fn_repo, fiscal_number_config::NewFnConfig};
use prro::db::types::{DbDocumentId, DbOfflineSessionId, DbShiftId};
use sqlx::SqlitePool;

const FN: &str = "4000000001";
const SESSION: [u8; 16] = [0x5E; 16];

async fn fresh_pool() -> SqlitePool {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scan.db");
    std::mem::forget(dir);
    open_pool(&path).await.unwrap()
}

async fn seed_fn(pool: &SqlitePool) -> ShiftId {
    fn_repo::insert(
        pool,
        &NewFnConfig {
            fiscal_number: FN.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .unwrap();
    let shift_id = ShiftId::new();
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, serial, state, open_mode, \
            cash_balance_kop, opened_by_cashier_id) \
         VALUES (?, ?, 1, 'OPENED', 'ONLINE', 0, 'cashier')",
    )
    .bind(DbShiftId(shift_id))
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO offline_sessions(offline_session_id, fiscal_number, state, opened_at) \
         VALUES (?, ?, 'DRAINING', '2026-07-24T00:00:00Z')",
    )
    .bind(DbOfflineSessionId(OfflineSessionId::from_bytes(SESSION)))
    .bind(FN)
    .execute(pool)
    .await
    .unwrap();
    shift_id
}

async fn seed_node_state(pool: &SqlitePool, shift_id: ShiftId, seed: Option<[u8; 32]>) {
    sqlx::query(
        "INSERT INTO node_state \
         (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
          backend_profile_id, transport_profile_id, last_known_unsigned_xml_sha256) \
         VALUES (?, ?, ?, ?, 10, 'b', 't', ?)",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Opened.as_str())
    .bind(DbShiftId(shift_id))
    .bind(seed.map(|s| s.to_vec()))
    .execute(pool)
    .await
    .unwrap();
}

/// One offline-origin fiscal-document row, with an optional `chain_superseded_at` marker and an
/// optional backing offline code (so the OfflineFiscalNoUnbacked check stays silent).
#[allow(clippy::too_many_arguments)]
async fn seed_off(
    pool: &SqlitePool,
    shift: ShiftId,
    lnd: i64,
    state: &str,
    previous_hash: Option<[u8; 32]>,
    unsigned_sha: [u8; 32],
    superseded: bool,
) -> DocumentId {
    seed_doc(
        pool,
        shift,
        lnd,
        state,
        previous_hash,
        unsigned_sha,
        superseded,
        true,
    )
    .await
}

/// As [`seed_off`], but `issued_offline = false` leaves the row without an offline fiscal number
/// — a document aborted after signing never took one.
#[allow(clippy::too_many_arguments)]
async fn seed_doc(
    pool: &SqlitePool,
    shift: ShiftId,
    lnd: i64,
    state: &str,
    previous_hash: Option<[u8; 32]>,
    unsigned_sha: [u8; 32],
    superseded: bool,
    issued_offline: bool,
) -> DocumentId {
    let doc_id = DocumentId::new();
    let request_id: [u8; 16] = *RequestId::new().as_bytes();
    sqlx::query(
        "INSERT INTO fiscal_documents( \
            document_id, request_id, fiscal_number, shift_id, lnd, doc_type, state, \
            backend_profile_id, transport_profile_id, fs_mode, business_ts, payload_json, \
            payload_sha256_canonical, previous_hash, unsigned_xml_sha256, offline_fiscal_no, \
            offline_session_id, chain_superseded_at) \
         VALUES (?, ?, ?, ?, ?, 'SELL', ?, 'b', 't', 'OFFLINE', '2026-07-24T00:00:00Z', '{}', \
            ?, ?, ?, ?, ?, ?)",
    )
    .bind(DbDocumentId(doc_id))
    .bind(&request_id[..])
    .bind(FN)
    .bind(DbShiftId(shift))
    .bind(lnd)
    .bind(state)
    .bind(&[0u8; 32][..])
    .bind(previous_hash.map(|h| h.to_vec()))
    .bind(&unsigned_sha[..])
    .bind(issued_offline.then_some(lnd)) // offline_fiscal_no
    .bind(&SESSION[..])
    .bind(if superseded {
        Some("2026-07-24T00:00:01Z")
    } else {
        None
    })
    .execute(pool)
    .await
    .unwrap();
    if !issued_offline {
        return doc_id;
    }
    // Back the offline code so check 6b (OfflineFiscalNoUnbacked) stays silent.
    sqlx::query(
        "INSERT INTO offline_codes(fiscal_number, code_lnd, consumed_at, consumed_by_document_id) \
         VALUES (?, ?, '2026-07-24T00:00:02Z', ?)",
    )
    .bind(FN)
    .bind(lnd)
    .bind(DbDocumentId(doc_id))
    .execute(pool)
    .await
    .unwrap();
    doc_id
}

fn h(b: u8) -> [u8; 32] {
    [b; 32]
}

/// The chain breaks the scan reports, as `(lnd, expected, found)` first bytes.
async fn breaks(pool: &SqlitePool) -> Vec<(i64, String, String)> {
    scan(pool)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|v| match v {
            Violation::ChainBreak {
                lnd,
                expected_hex,
                found_hex,
                ..
            } => Some((lnd, expected_hex, found_hex)),
            _ => None,
        })
        .collect()
}

/// lnd 9 survives; lnd 10 is the held document (marked); lnd 11 and 12 are its cancelled cohort.
/// The seed is rewound to lnd 9's hash.
async fn rewound(pool: &SqlitePool) -> ShiftId {
    let shift = seed_fn(pool).await;
    seed_node_state(pool, shift, Some(h(9))).await;
    seed_off(pool, shift, 9, "OFFLINE_LOCAL_ACK", None, h(9), false).await;
    seed_off(
        pool,
        shift,
        10,
        "REQUIRES_MANUAL_RECONCILIATION",
        Some(h(9)),
        h(10),
        true,
    )
    .await;
    seed_off(pool, shift, 11, "CANCELLED", Some(h(10)), h(11), false).await;
    seed_off(pool, shift, 12, "CANCELLED", Some(h(11)), h(12), false).await;
    shift
}

#[tokio::test]
async fn a_document_aborted_before_the_rewind_chains_onto_the_voided_tip_and_that_is_clean() {
    let pool = fresh_pool().await;
    let shift = rewound(&pool).await;
    // Signed when lnd 12 was the live tip, then refused. Never issued, never took a code.
    seed_doc(
        &pool,
        shift,
        13,
        "ABORTED",
        Some(h(12)),
        h(13),
        false,
        false,
    )
    .await;

    assert_eq!(scan(&pool).await.unwrap(), vec![]);
}

#[tokio::test]
async fn an_aborted_document_between_cancelled_ones_does_not_break_the_one_after_it() {
    // lnd 11 issued, lnd 12 aborted (it did not move the seed), lnd 13 issued onto lnd 11.
    let pool = fresh_pool().await;
    let shift = seed_fn(&pool).await;
    seed_node_state(&pool, shift, Some(h(9))).await;
    seed_off(&pool, shift, 9, "OFFLINE_LOCAL_ACK", None, h(9), false).await;
    seed_off(
        &pool,
        shift,
        10,
        "REQUIRES_MANUAL_RECONCILIATION",
        Some(h(9)),
        h(10),
        true,
    )
    .await;
    seed_off(&pool, shift, 11, "CANCELLED", Some(h(10)), h(11), false).await;
    seed_doc(
        &pool,
        shift,
        12,
        "ABORTED",
        Some(h(11)),
        h(12),
        false,
        false,
    )
    .await;
    seed_off(&pool, shift, 13, "CANCELLED", Some(h(11)), h(13), false).await;

    assert_eq!(scan(&pool).await.unwrap(), vec![]);
}

#[tokio::test]
async fn a_document_aborted_after_the_rewind_chains_onto_the_live_tip() {
    let pool = fresh_pool().await;
    let shift = rewound(&pool).await;
    seed_doc(&pool, shift, 13, "ABORTED", Some(h(9)), h(13), false, false).await;

    assert_eq!(scan(&pool).await.unwrap(), vec![]);
}

#[tokio::test]
async fn an_aborted_document_that_chains_onto_neither_is_still_a_break() {
    let pool = fresh_pool().await;
    let shift = rewound(&pool).await;
    // Neither the live tip (9) nor the voided tip (12): the held document's own hash.
    seed_doc(
        &pool,
        shift,
        13,
        "ABORTED",
        Some(h(10)),
        h(13),
        false,
        false,
    )
    .await;

    let found = breaks(&pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, 13);
}

#[tokio::test]
async fn once_the_chain_has_moved_on_an_aborted_document_must_chain_onto_the_live_tip_again() {
    let pool = fresh_pool().await;
    let shift = seed_fn(&pool).await;
    // After the rewind a new document was issued onto the rewound tip: the region is over.
    seed_node_state(&pool, shift, Some(h(13))).await;
    seed_off(&pool, shift, 9, "OFFLINE_LOCAL_ACK", None, h(9), false).await;
    seed_off(
        &pool,
        shift,
        10,
        "REQUIRES_MANUAL_RECONCILIATION",
        Some(h(9)),
        h(10),
        true,
    )
    .await;
    seed_off(&pool, shift, 11, "CANCELLED", Some(h(10)), h(11), false).await;
    seed_off(
        &pool,
        shift,
        13,
        "OFFLINE_LOCAL_ACK",
        Some(h(9)),
        h(13),
        false,
    )
    .await;
    // An aborted document that points back at the voided tip is wrong now …
    seed_doc(
        &pool,
        shift,
        14,
        "ABORTED",
        Some(h(11)),
        h(14),
        false,
        false,
    )
    .await;
    let found = breaks(&pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, 14);

    // … and one that points at the live tip is right.
    sqlx::query("UPDATE fiscal_documents SET previous_hash = ? WHERE lnd = 14")
        .bind(&h(13)[..])
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(scan(&pool).await.unwrap(), vec![]);
}

#[tokio::test]
async fn without_any_rewind_an_aborted_document_is_held_to_the_live_tip_as_before() {
    let pool = fresh_pool().await;
    let shift = seed_fn(&pool).await;
    seed_node_state(&pool, shift, Some(h(10))).await;
    seed_off(&pool, shift, 9, "OFFLINE_LOCAL_ACK", None, h(9), false).await;
    seed_off(
        &pool,
        shift,
        10,
        "OFFLINE_LOCAL_ACK",
        Some(h(9)),
        h(10),
        false,
    )
    .await;
    // Chains onto lnd 9 although lnd 10 was the tip: a real break, no rewind to excuse it.
    seed_doc(&pool, shift, 11, "ABORTED", Some(h(9)), h(11), false, false).await;

    let found = breaks(&pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, 11);
}

/// A T=112 replenish moved the seed to a value no document carries (migration 040 witness).
async fn replenish_witness(pool: &SqlitePool, lnd_at_write: i64, new_seed: [u8; 32]) {
    sqlx::query(
        "INSERT INTO chain_seed_transitions(fiscal_number, lnd_at_write, new_seed, source) \
         VALUES (?, ?, ?, 'T112')",
    )
    .bind(FN)
    .bind(lnd_at_write)
    .bind(&new_seed[..])
    .execute(pool)
    .await
    .unwrap();
}

/// The allowance is for a REWOUND region only. After a replenish the last document's hash is
/// no longer the tip either — but nothing was voided, so an aborted document that still points
/// at that document was signed against a stale seed: a break.
#[tokio::test]
async fn after_a_replenish_without_any_rewind_the_previous_documents_hash_is_not_an_excuse() {
    let pool = fresh_pool().await;
    let shift = seed_fn(&pool).await;
    seed_node_state(&pool, shift, Some(h(0xA1))).await;
    seed_off(&pool, shift, 9, "OFFLINE_LOCAL_ACK", None, h(9), false).await;
    seed_off(
        &pool,
        shift,
        10,
        "OFFLINE_LOCAL_ACK",
        Some(h(9)),
        h(10),
        false,
    )
    .await;
    replenish_witness(&pool, 11, h(0xA1)).await;
    seed_doc(
        &pool,
        shift,
        11,
        "ABORTED",
        Some(h(10)),
        h(11),
        false,
        false,
    )
    .await;

    let found = breaks(&pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, 11);

    // Signed against the replenished seed it is fine.
    sqlx::query("UPDATE fiscal_documents SET previous_hash = ? WHERE lnd = 11")
        .bind(&h(0xA1)[..])
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(breaks(&pool).await, vec![]);
}

/// The same once a rewound region is OVER (a document was issued after the rewind) and a
/// replenish then moved the seed: the allowance must not linger.
#[tokio::test]
async fn the_allowance_ends_with_the_rewound_region_even_when_a_replenish_follows() {
    let pool = fresh_pool().await;
    let shift = seed_fn(&pool).await;
    seed_node_state(&pool, shift, Some(h(0xA1))).await;
    seed_off(&pool, shift, 9, "OFFLINE_LOCAL_ACK", None, h(9), false).await;
    seed_off(
        &pool,
        shift,
        10,
        "REQUIRES_MANUAL_RECONCILIATION",
        Some(h(9)),
        h(10),
        true,
    )
    .await;
    seed_off(&pool, shift, 11, "CANCELLED", Some(h(10)), h(11), false).await;
    seed_off(
        &pool,
        shift,
        13,
        "OFFLINE_LOCAL_ACK",
        Some(h(9)),
        h(13),
        false,
    )
    .await;
    replenish_witness(&pool, 14, h(0xA1)).await;
    seed_doc(
        &pool,
        shift,
        14,
        "ABORTED",
        Some(h(13)),
        h(14),
        false,
        false,
    )
    .await;

    let found = breaks(&pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, 14);
}

/// Only an ABORTED document gets the allowance: a document ISSUED inside the rewound region
/// that chains onto the voided tip is the fork the rewind exists to make detectable.
#[tokio::test]
async fn an_issued_document_that_chains_onto_the_voided_tip_is_a_break() {
    let pool = fresh_pool().await;
    let shift = rewound(&pool).await;
    seed_off(
        &pool,
        shift,
        13,
        "OFFLINE_LOCAL_ACK",
        Some(h(12)),
        h(13),
        false,
    )
    .await;

    let found = breaks(&pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, 13);
}
