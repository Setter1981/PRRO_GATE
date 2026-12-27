//! The ledger oracle's checks of the shifts that stand beside each other during a long outage
//! (`invariant_scan` O1–O4; design "a new shift during a long outage", slice 5): each on a ledger
//! that breaks exactly it.
//!
//! The ledger is made by the REAL write path (three shifts of one offline session, the test-only
//! seam open), the oracle finds it clean, and one fact is then changed by hand. The WHOLE list the
//! scan gives back is asserted, so a neighbouring check that also speaks is named in the test.

mod admin_ui_common;
mod common;
mod drain_stop_common;

use drain_stop_common::*;
use prro::db::invariant_scan::{assert_clean, scan, Violation};
use prro::db::models::ids::ShiftId;
use prro::db::repositories::cash_carry_settings::CashCarryMode;
use sqlx::SqlitePool;

/// The cash of one [`CASH_SALE`].
const KOP: i64 = 1500;

/// Offline: two shifts closed by an offline Z and detached, the third one current and open; one
/// cash sale in each. Oldest first.
async fn three_shifts(mode: CashCarryMode) -> (Gateway, [ShiftId; 3]) {
    let g = gateway(Seam::Open).await;
    let pool = g.app.db();
    prro::admin_w4_z0::set_cash_carry_by(pool, FN, mode, None)
        .await
        .expect("the cash mode");
    go_offline(&g, 24).await;
    let mut shifts = Vec::new();
    for (day, cashier) in [(1, CASHIER_A), (2, CASHIER_B), (3, CASHIER_A)] {
        issue(&g, cashier, "SHIFT_OPEN", &format!("open-{day}"), NO_GOODS).await;
        shifts.push(current(pool).await);
        issue(&g, cashier, "SELL", &format!("sell-{day}"), CASH_SALE).await;
        if day < 3 {
            issue(&g, cashier, "Z_REPORT", &format!("z-{day}"), NO_GOODS).await;
        }
    }
    assert_clean(pool).await;
    (g, shifts.try_into().expect("three"))
}

async fn craft(pool: &SqlitePool, sql: &str) {
    sqlx::raw_sql(sql).execute(pool).await.expect(sql);
}

/// `sql` with `$1`, `$2`, `$3` — the three shifts' ids as SQL literals.
async fn craft_on(pool: &SqlitePool, shifts: &[ShiftId; 3], sql: &str) {
    let mut sql = sql.to_string();
    for (n, id) in shifts.iter().enumerate() {
        sql = sql.replace(&format!("${}", n + 1), &format!("X'{}'", hex(*id)));
    }
    craft(pool, &sql).await;
}

/// The id of the document a request made, as an SQL literal.
fn made_by(idem: &str) -> String {
    format!(
        "(SELECT fd.document_id FROM fiscal_documents fd \
          JOIN ingress_inbox i ON i.request_id = fd.request_id WHERE i.idempotency_key = '{idem}')"
    )
}

fn without_its_z(id: ShiftId, state: &str, live: i64, in_live_session: i64) -> Violation {
    Violation::DetachedShiftWithoutItsZ {
        fiscal_number: FN.into(),
        shift_id_hex: hex(id),
        state: state.into(),
        live,
        in_live_session,
    }
}

fn newer(id: ShiftId, state: &str) -> Violation {
    Violation::ShiftNewerThanTheCurrent {
        fiscal_number: FN.into(),
        shift_id_hex: hex(id),
        state: state.into(),
    }
}

// ─── O1 ──────────────────────────────────────────────────────────────────────

/// A detached shift in manual reconciliation with no closing document (check 15 looks at the
/// pending-drain states only, so nothing else sees it).
#[tokio::test]
async fn o1_a_detached_shift_with_no_closing_document() {
    let (g, shifts) = three_shifts(CashCarryMode::Reset).await;
    let pool = g.app.db();
    craft_on(
        pool,
        &shifts,
        &format!(
            "UPDATE shifts SET state = 'REQUIRES_MANUAL_RECONCILIATION' WHERE shift_id = $1; \
             UPDATE fiscal_documents SET doc_type = 'SHIFT_OPEN' WHERE document_id = {}",
            made_by("z-1")
        ),
    )
    .await;
    assert_eq!(
        scan(pool).await.unwrap(),
        vec![without_its_z(shifts[0], RMR, 0, 0)]
    );
}

/// Two closing documents of one detached shift.
#[tokio::test]
async fn o1_a_detached_shift_with_two_closing_documents() {
    let (g, shifts) = three_shifts(CashCarryMode::Reset).await;
    let pool = g.app.db();
    craft(
        pool,
        &format!(
            "UPDATE fiscal_documents SET doc_type = 'SHIFT_CLOSE' WHERE document_id = {}",
            made_by("sell-2")
        ),
    )
    .await;
    assert_eq!(
        scan(pool).await.unwrap(),
        vec![without_its_z(shifts[1], CLPD, 2, 2)]
    );
}

/// The Z belongs to an offline session of the register that is finished: no drain will deliver it.
#[tokio::test]
async fn o1_a_detached_shifts_z_of_a_finished_session() {
    let (g, shifts) = three_shifts(CashCarryMode::Reset).await;
    let pool = g.app.db();
    craft(
        pool,
        &format!(
            "INSERT INTO offline_sessions \
                 (offline_session_id, fiscal_number, state, opened_at, closed_at) \
             SELECT X'0102030405060708090A0B0C0D0E0F10', fiscal_number, 'CLOSED', opened_at, \
                    opened_at FROM offline_sessions; \
             UPDATE fiscal_documents \
             SET offline_session_id = X'0102030405060708090A0B0C0D0E0F10' WHERE document_id = {}",
            made_by("z-2")
        ),
    )
    .await;
    assert_eq!(
        scan(pool).await.unwrap(),
        vec![without_its_z(shifts[1], CLPD, 1, 0)]
    );
}

// ─── O2, O3 ──────────────────────────────────────────────────────────────────

/// Two working shifts: only with migration 053's index gone. The one that is not current is O3's.
#[tokio::test]
async fn o2_two_working_shifts() {
    let (g, shifts) = three_shifts(CashCarryMode::Reset).await;
    let pool = g.app.db();
    craft_on(
        pool,
        &shifts,
        "DROP INDEX ux_shifts_one_working_per_fn; \
         UPDATE shifts SET state = 'OPENED' WHERE shift_id = $2",
    )
    .await;
    assert_eq!(
        scan(pool).await.unwrap(),
        vec![
            Violation::SeveralWorkingShifts {
                fiscal_number: FN.into(),
                count: 2,
            },
            newer(shifts[1], "OPENED"),
        ]
    );
}

/// The register points at a shift it has already left: the open one is not current.
#[tokio::test]
async fn o3_the_open_shift_is_not_the_current_one() {
    let (g, shifts) = three_shifts(CashCarryMode::Reset).await;
    let pool = g.app.db();
    craft_on(
        pool,
        &shifts,
        "UPDATE node_state SET current_shift_id = $2, \
                current_shift_state = 'CLOSING_LOCAL_PENDING_DRAIN'",
    )
    .await;
    assert_eq!(scan(pool).await.unwrap(), vec![newer(shifts[2], OLPD)]);
}

/// The same with no open shift: a detached shift newer than the current one.
#[tokio::test]
async fn o3_a_detached_shift_newer_than_the_current_one() {
    let (g, shifts) = three_shifts(CashCarryMode::Reset).await;
    let pool = g.app.db();
    issue(&g, CASHIER_A, "Z_REPORT", "z-3", NO_GOODS).await;
    assert_clean(pool).await;
    craft_on(
        pool,
        &shifts,
        "UPDATE node_state SET current_shift_id = $2",
    )
    .await;
    assert_eq!(scan(pool).await.unwrap(), vec![newer(shifts[2], CLPD)]);
}

// ─── O4 ──────────────────────────────────────────────────────────────────────

/// `CARRY`: the middle shift opened with one kopeck too many, and handed it on. Check 16 compares
/// the current shift with what the middle one handed on — equal — so only O4 sees it.
#[tokio::test]
async fn o4_the_middle_shift_did_not_take_the_drawer() {
    let (g, shifts) = three_shifts(CashCarryMode::Carry).await;
    let pool = g.app.db();
    craft_on(
        pool,
        &shifts,
        "UPDATE shifts SET cash_balance_kop = cash_balance_kop + 1 WHERE shift_id IN ($2, $3)",
    )
    .await;
    assert_eq!(
        scan(pool).await.unwrap(),
        vec![Violation::DetachedDrawerNotHandedOn {
            fiscal_number: FN.into(),
            shift_id_hex: hex(shifts[1]),
            stored: KOP + 1,
            handed_on: KOP,
        }]
    );
}

/// The register stopped, its current shift in manual reconciliation: check 16 judges no shift in
/// that state, O4 still does. Under `RESET` the opening is nothing.
#[tokio::test]
async fn o4_the_drawer_of_a_stopped_current_shift() {
    for (mode, handed_on) in [
        (CashCarryMode::Carry, 2 * KOP),
        (CashCarryMode::Reset, 0),
    ] {
        let (g, shifts) = three_shifts(mode).await;
        let pool = g.app.db();
        craft_on(
            pool,
            &shifts,
            "UPDATE shifts SET state = 'REQUIRES_MANUAL_RECONCILIATION', \
                    cash_balance_kop = cash_balance_kop - 1 WHERE shift_id = $3; \
             UPDATE node_state SET current_shift_state = 'REQUIRES_MANUAL_RECONCILIATION'",
        )
        .await;
        assert_eq!(
            scan(pool).await.unwrap(),
            vec![Violation::DetachedDrawerNotHandedOn {
                fiscal_number: FN.into(),
                shift_id_hex: hex(shifts[2]),
                stored: handed_on - 1,
                handed_on,
            }],
            "{mode:?}"
        );
    }
}
