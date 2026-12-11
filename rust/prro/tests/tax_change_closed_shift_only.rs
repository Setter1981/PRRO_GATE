//! Operator 2026-12-11 ("запрещать, конечно"): a tax group's rates do not change, and a tax
//! group is not removed, while the register has a shift that is not closed. The guard is in
//! the shared settings functions, so the command line (`update-tax-rate`,
//! `remove-tax-group`) and the admin page refuse alike. A refusal changes nothing and audits
//! nothing; adding a NEW group stays allowed.

use prro::admin_w4_z0::{self as cli, CfgAdminError};
use prro::db::models::enums::FiscalMode;
use prro::db::models::ids::ShiftId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, shifts};
use prro::db::{open_pool, open_secure_pool};
use sqlx::SqlitePool;

const FN: &str = "4000000001";

struct Pools {
    _dir: tempfile::TempDir,
    main: SqlitePool,
    secure: SqlitePool,
}

async fn register_with_one_tax_group() -> Pools {
    let dir = tempfile::tempdir().unwrap();
    let main = open_pool(&dir.path().join("prro.db")).await.unwrap();
    let secure = open_secure_pool(&dir.path().join("secure.db"))
        .await
        .unwrap();
    fn_cfg::insert(
        &main,
        &fn_cfg::NewFnConfig {
            fiscal_number: FN.to_string(),
            tax_number: "TN-test".to_string(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 50,
            max_offline_codes: 1000,
        },
    )
    .await
    .unwrap();
    cli::add_tax_group(&main, &secure, group(1, "А"))
        .await
        .unwrap();
    Pools {
        _dir: dir,
        main,
        secure,
    }
}

fn group(tx_num: i64, letter: &str) -> cli::AddTaxGroupArgs {
    cli::AddTaxGroupArgs {
        fn_id: FN.to_string(),
        tx_num,
        letter: letter.to_string(),
        dtpr: 0.0,
        txpr: 20.0,
        txal: 0,
    }
}

/// A shift of the register in `state` (test-only direct state write).
async fn shift_in(pools: &Pools, state: &str) {
    let id = ShiftId::new();
    shifts::insert_created(&pools.main, id, FN, "ONLINE", "cashier-1", 0)
        .await
        .unwrap();
    sqlx::query("UPDATE shifts SET state = ? WHERE fiscal_number = ?")
        .bind(state)
        .bind(FN)
        .execute(&pools.main)
        .await
        .unwrap();
}

async fn audit_count(pools: &Pools, event: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE event_type = ?")
        .bind(event)
        .fetch_one(&pools.main)
        .await
        .unwrap()
}

async fn rate_change(pools: &Pools) -> Result<(), CfgAdminError> {
    cli::update_tax_rate(&pools.main, &pools.secure, FN, 1, None, Some(7.0), None).await
}

async fn removal(pools: &Pools) -> Result<(), CfgAdminError> {
    cli::remove_tax_group(&pools.main, &pools.secure, FN, 1).await
}

#[tokio::test]
async fn with_a_shift_not_closed_the_rate_does_not_change_and_the_group_stays() {
    for state in [
        "CREATED",
        "OPENING",
        "OPENED",
        "OPENED_LOCAL_PENDING_DRAIN",
        "CLOSING_LOCAL_PENDING_DRAIN",
        "CLOSING",
        "REQUIRES_MANUAL_RECONCILIATION",
    ] {
        let pools = register_with_one_tax_group().await;
        shift_in(&pools, state).await;

        let err = rate_change(&pools).await.expect_err(state);
        assert!(
            matches!(&err, CfgAdminError::TaxChangeWithShiftNotClosed(f, s) if f == FN && s == state),
            "{state}: {err:?}"
        );
        let err = removal(&pools).await.expect_err(state);
        assert!(
            matches!(err, CfgAdminError::TaxChangeWithShiftNotClosed(..)),
            "{state}: {err:?}"
        );

        let groups = cli::list_tax_groups(&pools.secure, FN).await.unwrap();
        assert_eq!(groups.len(), 1, "{state}: the group is still there");
        assert_eq!(groups[0].txpr, 20.0, "{state}: the rate is unchanged");
        assert_eq!(audit_count(&pools, "ADMIN_TAX_GROUP_UPDATED").await, 0);
        assert_eq!(audit_count(&pools, "ADMIN_TAX_GROUP_REMOVED").await, 0);
    }
}

#[tokio::test]
async fn with_no_shift_or_a_closed_one_the_rate_changes_and_the_group_can_be_removed() {
    for state in [None, Some("CLOSED"), Some("ERROR")] {
        let pools = register_with_one_tax_group().await;
        if let Some(state) = state {
            shift_in(&pools, state).await;
        }
        rate_change(&pools).await.expect("rate change allowed");
        assert_eq!(
            cli::list_tax_groups(&pools.secure, FN).await.unwrap()[0].txpr,
            7.0,
            "{state:?}"
        );
        removal(&pools).await.expect("removal allowed");
        assert_eq!(audit_count(&pools, "ADMIN_TAX_GROUP_UPDATED").await, 1);
        assert_eq!(audit_count(&pools, "ADMIN_TAX_GROUP_REMOVED").await, 1);
    }
}

#[tokio::test]
async fn a_new_tax_group_can_be_added_during_an_open_shift() {
    let pools = register_with_one_tax_group().await;
    shift_in(&pools, "OPENED").await;
    cli::add_tax_group(&pools.main, &pools.secure, group(2, "Б"))
        .await
        .expect("adding a group is not a change of rates");
    assert_eq!(
        cli::list_tax_groups(&pools.secure, FN).await.unwrap().len(),
        2
    );
}

#[test]
fn the_refusal_names_the_register_and_the_state() {
    let text = CfgAdminError::TaxChangeWithShiftNotClosed(FN.into(), "OPENED".into()).to_string();
    assert!(
        text.contains(FN) && text.contains("OPENED") && text.contains("Z report"),
        "{text}"
    );
}
