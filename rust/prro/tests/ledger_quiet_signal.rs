//! "The ledger became quiet" (`db::ledger_signal`): pulsed when a shift reached `CLOSED`, by
//! the one place every write transaction commits (`db::tx::with_immediate`), AFTER the commit;
//! marked by the shifts repository's transitions. Never for another move, never for a
//! transaction rolled back.

use std::time::Duration;

use prro::db::models::enums::ShiftState;
use prro::db::models::ids::{CashierId, DocumentId, ShiftId};
use prro::db::repositories::shifts::{self, SeniorCloseOutcome, TransitionOutcome};
use prro::db::tx::with_immediate;
use sqlx::SqlitePool;

const FN: &str = "4000000001";

/// A migrated main database with the register `FN` configured (a shift row needs it).
async fn pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .unwrap();
    prro::db::repositories::fiscal_number_config::insert(
        &pool,
        &prro::db::repositories::fiscal_number_config::NewFnConfig {
            fiscal_number: FN.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: prro::db::models::enums::FiscalMode::Test,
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
    (dir, pool)
}

/// A shift of `FN` brought to `to` through the whitelisted edges (each its own transaction).
async fn shift_in(pool: &SqlitePool, to: ShiftState) -> ShiftId {
    let id = ShiftId::new();
    shifts::insert_created(pool, id, FN, "ONLINE", "c-1", 0)
        .await
        .unwrap();
    let path = [
        ShiftState::Created,
        ShiftState::Opening,
        ShiftState::Opened,
        ShiftState::Closing,
    ];
    for pair in path.windows(2) {
        if pair[0] == to {
            break;
        }
        move_shift(pool, id, pair[0], pair[1]).await;
        if pair[1] == to {
            break;
        }
    }
    id
}

async fn move_shift(pool: &SqlitePool, id: ShiftId, from: ShiftState, to: ShiftState) {
    let outcome = with_immediate(pool, move |tx| {
        Box::pin(async move { Ok(shifts::transition_state(tx, id, from, to).await?) })
    })
    .await
    .unwrap();
    assert_eq!(outcome, TransitionOutcome::Applied, "{from:?} -> {to:?}");
}

/// Did a pulse come within a short while?
async fn pulsed(quiet: &mut prro::db::ledger_signal::LedgerQuiet) -> bool {
    tokio::time::timeout(Duration::from_millis(300), quiet.changed())
        .await
        .is_ok()
}

async fn state_of(pool: &SqlitePool, id: ShiftId) -> ShiftState {
    shifts::get(pool, id).await.unwrap().unwrap().state
}

/// `Closing → Closed` committed: one pulse, after the commit — the listener, woken, already
/// sees the shift closed from another connection. The moves before it pulse nothing.
#[tokio::test]
async fn a_shift_closed_pulses_after_its_commit_and_other_moves_do_not() {
    let (_dir, pool) = pool().await;
    let mut quiet = prro::db::ledger_signal::subscribe();
    let id = shift_in(&pool, ShiftState::Closing).await;
    assert!(
        !pulsed(&mut quiet).await,
        "opening and closing are not quiet"
    );

    let reader = pool.clone();
    let woken = tokio::spawn(async move {
        let mut quiet = prro::db::ledger_signal::subscribe();
        quiet.changed().await;
        state_of(&reader, id).await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    move_shift(&pool, id, ShiftState::Closing, ShiftState::Closed).await;
    assert!(pulsed(&mut quiet).await, "a shift closed is a pulse");
    let seen = tokio::time::timeout(Duration::from_secs(5), woken)
        .await
        .expect("the listener was woken")
        .unwrap();
    assert_eq!(seen, ShiftState::Closed, "the pulse comes after the commit");
    assert!(!pulsed(&mut quiet).await, "one close, one pulse");
}

/// A transaction that closes a shift and then fails is rolled back: no pulse, the shift open.
#[tokio::test]
async fn a_close_rolled_back_pulses_nothing() {
    let (_dir, pool) = pool().await;
    let id = shift_in(&pool, ShiftState::Closing).await;
    let mut quiet = prro::db::ledger_signal::subscribe();
    let failed: anyhow::Result<()> = with_immediate(&pool, move |tx| {
        Box::pin(async move {
            let outcome =
                shifts::transition_state(tx, id, ShiftState::Closing, ShiftState::Closed).await?;
            assert_eq!(outcome, TransitionOutcome::Applied);
            anyhow::bail!("something later in the same transaction failed")
        })
    })
    .await;
    assert!(failed.is_err());
    assert_eq!(state_of(&pool, id).await, ShiftState::Closing);
    assert!(!pulsed(&mut quiet).await, "a rolled-back close is no pulse");
}

/// A move that does not apply (another state than the expected one) pulses nothing.
#[tokio::test]
async fn a_close_that_did_not_apply_pulses_nothing() {
    let (_dir, pool) = pool().await;
    let id = shift_in(&pool, ShiftState::Opened).await;
    let mut quiet = prro::db::ledger_signal::subscribe();
    let outcome = with_immediate(&pool, move |tx| {
        Box::pin(async move {
            Ok(shifts::transition_state(tx, id, ShiftState::Closing, ShiftState::Closed).await?)
        })
    })
    .await
    .unwrap();
    assert_eq!(
        outcome,
        TransitionOutcome::Conflict {
            observed: ShiftState::Opened
        }
    );
    assert!(!pulsed(&mut quiet).await);
}

/// The other two repository ways to `CLOSED` mark their transaction too: the plain
/// `transition` (true / false) and the senior cashier's close.
#[tokio::test]
async fn the_plain_transition_and_the_senior_close_pulse_too() {
    let (_dir, pool) = pool().await;
    let mut quiet = prro::db::ledger_signal::subscribe();

    let plain = shift_in(&pool, ShiftState::Closing).await;
    let moved = with_immediate(&pool, move |tx| {
        Box::pin(async move {
            Ok(shifts::transition(tx, plain, ShiftState::Closing, ShiftState::Closed).await?)
        })
    })
    .await
    .unwrap();
    assert!(moved);
    assert!(pulsed(&mut quiet).await, "transition(.., Closed)");

    // `transition` to another state: none.
    let other = shift_in(&pool, ShiftState::Opened).await;
    let moved = with_immediate(&pool, move |tx| {
        Box::pin(async move {
            Ok(shifts::transition(tx, other, ShiftState::Opened, ShiftState::Closing).await?)
        })
    })
    .await
    .unwrap();
    assert!(moved);
    assert!(!pulsed(&mut quiet).await, "transition(.., Closing)");
    // (One shift open at a time per register: this one is closed before the next.)
    move_shift(&pool, other, ShiftState::Closing, ShiftState::Closed).await;
    assert!(pulsed(&mut quiet).await);

    // The senior cashier's close of an OPENED shift: refused for a cashier the register does
    // not know (nothing closed, no pulse), applied for one it knows (a pulse).
    let senior = shift_in(&pool, ShiftState::Opened).await;
    let close = |cashier: &'static str| {
        let pool = pool.clone();
        async move {
            let cashier = CashierId::new(cashier).unwrap();
            with_immediate(&pool, move |tx| {
                Box::pin(async move {
                    Ok(shifts::senior_cashier_close_shift_with_audit(
                        tx,
                        senior,
                        &cashier,
                        DocumentId::new(),
                        "{}",
                    )
                    .await?)
                })
            })
            .await
            .unwrap()
        }
    };
    let refused = close("senior-unknown").await;
    assert!(
        matches!(
            refused,
            SeniorCloseOutcome::RefusedCashierNotRegistered { .. }
        ),
        "{refused:?}"
    );
    assert!(!pulsed(&mut quiet).await, "a refused senior close");
    // A cashier the register knows: its certificate, then the cashier's binding to it.
    sqlx::query(
        "INSERT INTO operator_certs (ski_hex, fiscal_number, cert_fingerprint, cert_der, \
         fetched_at, source) VALUES (?, ?, 'fp', x'00', '2026-12-20T00:00:00Z', 'manual')",
    )
    .bind("ab".repeat(32))
    .bind(FN)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO cashier_certs (cashier_id, fiscal_number, primary_cert_ski_hex) VALUES (?, ?, ?)",
    )
    .bind("senior-1")
    .bind(FN)
    .bind("ab".repeat(32))
    .execute(&pool)
    .await
    .unwrap();
    let applied = close("senior-1").await;
    assert!(
        matches!(applied, SeniorCloseOutcome::Applied),
        "{applied:?}"
    );
    assert_eq!(state_of(&pool, senior).await, ShiftState::Closed);
    assert!(pulsed(&mut quiet).await, "the senior close");
}
