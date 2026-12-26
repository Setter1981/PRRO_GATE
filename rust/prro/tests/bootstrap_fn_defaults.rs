//! W4-Z0 piece 7 — `runtime::bootstrap::bootstrap_fn_defaults` per-FN seeding.
//!
//! Per `docs/superpowers/specs/2026-05-26-w4-z0-config-storage-spec.md`
//! §2.  On first `add-operator` for a brand-new FN, seed 11 tax_groups
//! (WebCheck defaults), 4 payment_methods (WebCheck defaults),
//! `fn_outgress_profile = FSCO_ZZD`, and `useecheckmegovua = '0'`.
//!
//! Idempotency: bootstrap MUST be safe to call repeatedly.  Existing
//! rows (operator-customized via admin CLI) are NOT overwritten —
//! INSERT OR IGNORE pattern at the SQL layer.

mod admin_ui_common;
mod admin_ui_write_common;
mod common;
mod console_stand;

use console_stand::Stand;
use prro::admin_w4_z0::{self as cli, CfgAdminError};
use prro::db::open_secure_pool;
use prro::db::repositories::fn_outgress_profile::OutgressProfile;
use prro::db::repositories::{
    fn_integration_flags, fn_outgress_profile, payment_methods, tax_groups,
};
use prro::runtime::bootstrap::{bootstrap_fn_defaults, restore_fn_defaults};
use sqlx::SqlitePool;

async fn fresh_secure_pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = open_secure_pool(&dir.path().join("secure.db"))
        .await
        .expect("open_secure_pool");
    (dir, pool)
}

#[tokio::test]
async fn bootstrap_empty_fn_seeds_11_tax_groups() {
    let (_dir, pool) = fresh_secure_pool().await;

    bootstrap_fn_defaults(&pool, "4000000001")
        .await
        .expect("bootstrap");

    let rows = tax_groups::list_active_for_fn(&pool, "4000000001")
        .await
        .expect("list");
    assert_eq!(rows.len(), 11, "expected 11 WebCheck-default tax groups");

    // Spot-check the canonical mapping (per spec §2.1):
    //   tx_num=1, letter=А, txpr=20.0  (ПДВ 20% standard)
    //   tx_num=4, letter=ГА, dtpr=5.0, txpr=20.0, txal=2 (excise)
    //   tx_num=11, letter=К, txpr=14.0
    let a = rows.iter().find(|r| r.tx_num == 1).expect("tx_num=1");
    assert_eq!(a.letter, "А");
    assert_eq!(a.txpr, 20.0);
    assert_eq!(a.dtpr, 0.0);

    let ga = rows.iter().find(|r| r.tx_num == 4).expect("tx_num=4");
    assert_eq!(ga.letter, "ГА");
    assert_eq!(ga.dtpr, 5.0);
    assert_eq!(ga.txpr, 20.0);
    assert_eq!(ga.txal, 2);

    let k = rows.iter().find(|r| r.tx_num == 11).expect("tx_num=11");
    assert_eq!(k.letter, "К");
    assert_eq!(k.txpr, 14.0);
}

#[tokio::test]
async fn bootstrap_empty_fn_seeds_4_payment_methods() {
    let (_dir, pool) = fresh_secure_pool().await;

    bootstrap_fn_defaults(&pool, "4000000001")
        .await
        .expect("bootstrap");

    let rows = payment_methods::list_active_for_fn(&pool, "4000000001")
        .await
        .expect("list");
    assert_eq!(rows.len(), 4, "expected 4 WebCheck-default payment methods");

    // Per spec §2.2: 1=Готівка (cash), 2=Картка, 3=Кредит, 4=Сертифікат
    let names: Vec<String> = rows.iter().map(|r| r.name.clone()).collect();
    assert_eq!(
        rows.iter().find(|r| r.pay_index == 1).unwrap().name,
        "Готівка"
    );
    assert!(rows.iter().find(|r| r.pay_index == 1).unwrap().iscash);
    assert_eq!(
        rows.iter().find(|r| r.pay_index == 2).unwrap().name,
        "Картка"
    );
    assert_eq!(
        rows.iter().find(|r| r.pay_index == 3).unwrap().name,
        "Кредит"
    );
    assert_eq!(
        rows.iter().find(|r| r.pay_index == 4).unwrap().name,
        "Сертифікат"
    );
    for r in &rows {
        if r.pay_index != 1 {
            assert!(!r.iscash, "{} must be cashless", r.name);
        }
    }
    let _ = names;
}

#[tokio::test]
async fn bootstrap_empty_fn_sets_profile_to_fsco_zzd() {
    let (_dir, pool) = fresh_secure_pool().await;

    bootstrap_fn_defaults(&pool, "4000000001")
        .await
        .expect("bootstrap");

    let profile = fn_outgress_profile::get_profile(&pool, "4000000001")
        .await
        .expect("query")
        .expect("profile present");
    assert_eq!(profile, OutgressProfile::FscoZzd);
}

#[tokio::test]
async fn bootstrap_empty_fn_sets_useecheckmegovua_flag_off() {
    let (_dir, pool) = fresh_secure_pool().await;

    bootstrap_fn_defaults(&pool, "4000000001")
        .await
        .expect("bootstrap");

    let v = fn_integration_flags::get_flag(&pool, "4000000001", "useecheckmegovua")
        .await
        .expect("query")
        .expect("flag present");
    assert_eq!(v, "0", "Національний чек integration off by default");
}

#[tokio::test]
async fn bootstrap_is_idempotent() {
    let (_dir, pool) = fresh_secure_pool().await;

    bootstrap_fn_defaults(&pool, "4000000001").await.unwrap();
    bootstrap_fn_defaults(&pool, "4000000001")
        .await
        .expect("second bootstrap call must be no-op, not error");

    // Counts must remain at defaults — no duplicate rows
    let tax_rows = tax_groups::list_active_for_fn(&pool, "4000000001")
        .await
        .unwrap();
    assert_eq!(tax_rows.len(), 11);
    let pay_rows = payment_methods::list_active_for_fn(&pool, "4000000001")
        .await
        .unwrap();
    assert_eq!(pay_rows.len(), 4);
}

#[tokio::test]
async fn bootstrap_does_not_overwrite_operator_customised_tax_rate() {
    let (_dir, pool) = fresh_secure_pool().await;

    // Operator pre-customises tax_group А (tx_num=1) to txpr=18.0
    // (hypothetical wartime VAT rate change) before bootstrap fires.
    tax_groups::insert(
        &pool,
        &tax_groups::NewTaxGroup {
            fn_id: "4000000001".to_string(),
            tx_num: 1,
            letter: "А".to_string(),
            dtpr: 0.0,
            txpr: 18.0,
            txal: 0,
            txty: 0,
        },
    )
    .await
    .unwrap();

    bootstrap_fn_defaults(&pool, "4000000001")
        .await
        .expect("bootstrap must not error");

    // Operator's 18.0 stays — bootstrap respects pre-existing row
    let row = tax_groups::find(&pool, "4000000001", 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.txpr, 18.0, "operator customisation preserved");

    // Other defaults still seeded
    let rows = tax_groups::list_active_for_fn(&pool, "4000000001")
        .await
        .unwrap();
    assert_eq!(rows.len(), 11);
}

/// Audit Round-1 (2026-05-27): a removed default can be switched on
/// again WITHOUT overwriting operator customisations — by the explicit
/// command (`restore_fn_defaults`) only.  The bootstrap of a new
/// register or cashier leaves it removed (W3, 2026-12-26).
#[tokio::test]
async fn bootstrap_reactivates_soft_deleted_default() {
    let (_dir, pool) = fresh_secure_pool().await;

    bootstrap_fn_defaults(&pool, "4000000001").await.unwrap();
    // Operator soft-deletes the default tax_group А (tx_num=1)
    tax_groups::soft_delete(&pool, "4000000001", 1)
        .await
        .unwrap();
    let active_count = tax_groups::list_active_for_fn(&pool, "4000000001")
        .await
        .unwrap()
        .len();
    assert_eq!(active_count, 10, "А soft-deleted, 10 remain active");

    // Re-running bootstrap leaves it removed; the explicit road reactivates it and names it.
    bootstrap_fn_defaults(&pool, "4000000001").await.unwrap();
    let active = tax_groups::list_active_for_fn(&pool, "4000000001")
        .await
        .unwrap();
    assert_eq!(active.len(), 10, "still removed");
    let restored = restore_fn_defaults(&pool, "4000000001").await;
    restored.outcome.expect("recovery via re-bootstrap");
    assert_eq!(restored.tax_groups, [(1, "А".to_string())]);
    assert_eq!(restored.payment_forms, []);

    let active = tax_groups::list_active_for_fn(&pool, "4000000001")
        .await
        .unwrap();
    assert_eq!(active.len(), 11, "soft-deleted default reactivated");
    assert!(active.iter().any(|r| r.letter == "А"), "А present again");
}

/// Audit Round-3 (2026-05-27): partial failures (per-row collisions)
/// surface as typed `BootstrapError::PartialFailure` carrying the
/// per-row failure details.  Caller's audit emission can serialise
/// the full forensic trail.
#[tokio::test]
async fn bootstrap_partial_failure_surfaces_row_details() {
    let (_dir, pool) = fresh_secure_pool().await;

    // Pre-seed default А (tx_num=1) — operator soft-deletes it, then
    // claims letter А at a different tx_num=50 (custom).  Now the
    // re-bootstrap attempt to reactivate tx_num=1 will collide with
    // the partial unique idx (fn, letter) on the active row tx_num=50.
    tax_groups::insert(
        &pool,
        &tax_groups::NewTaxGroup {
            fn_id: "4000000001".to_string(),
            tx_num: 1,
            letter: "А".to_string(),
            dtpr: 0.0,
            txpr: 20.0,
            txal: 0,
            txty: 0,
        },
    )
    .await
    .unwrap();
    tax_groups::soft_delete(&pool, "4000000001", 1)
        .await
        .unwrap();
    tax_groups::insert(
        &pool,
        &tax_groups::NewTaxGroup {
            fn_id: "4000000001".to_string(),
            tx_num: 50,
            letter: "А".to_string(),
            dtpr: 0.0,
            txpr: 18.0,
            txal: 0,
            txty: 0,
        },
    )
    .await
    .unwrap();

    // Re-bootstrap.  The tx_num=1 reactivation MUST collide with the
    // active tx_num=50 active row holding the same letter.  Per-row
    // continue means OTHER defaults still seed, but the typed error
    // surfaces.  (The explicit road only, W3: a new cashier's bootstrap
    // leaves the removed row alone and has nothing to collide.)
    let err = restore_fn_defaults(&pool, "4000000001")
        .await
        .outcome
        .expect_err("expected PartialFailure on letter collision");

    match err {
        prro::runtime::bootstrap::BootstrapError::PartialFailure {
            count, failures, ..
        } => {
            assert!(count >= 1, "at least one row failure");
            assert!(
                failures
                    .iter()
                    .any(|f| f.table == "tax_groups" && f.identifier.contains("letter=А")),
                "letter-А collision must be reported in failures: {failures:?}"
            );
        }
        other => panic!("expected PartialFailure, got: {other:?}"),
    }

    // Other defaults still seeded (per-row continue)
    let rows = tax_groups::list_active_for_fn(&pool, "4000000001")
        .await
        .unwrap();
    assert!(
        rows.len() >= 10,
        "remaining defaults seeded despite collision"
    );
    bootstrap_fn_defaults(&pool, "4000000001")
        .await
        .expect("nothing left to create");
}

/// A default whose letter another active group already has, on a register that never had the
/// default: the bootstrap reports the row and creates the rest.
#[tokio::test]
async fn a_default_that_cannot_be_created_is_reported() {
    let (_dir, pool) = fresh_secure_pool().await;
    let taken = tax_groups::NewTaxGroup {
        fn_id: "4000000001".to_string(),
        tx_num: 50,
        letter: "А".to_string(),
        dtpr: 0.0,
        txpr: 18.0,
        txal: 0,
        txty: 0,
    };
    tax_groups::insert(&pool, &taken).await.unwrap();
    let err = bootstrap_fn_defaults(&pool, "4000000001")
        .await
        .expect_err("the letter is taken");
    let text = err.to_string();
    assert!(
        text.contains("1 row(s) failed") && text.contains("tx_num=1 letter=А"),
        "{text}"
    );
    let rows = tax_groups::list_active_for_fn(&pool, "4000000001").await;
    assert_eq!(rows.unwrap().len(), 11, "ten defaults and the taken letter");
}

/// The reactivation must NOT overwrite a customised rate on an
/// already-active row.  Pin the no-overwrite guarantee.
#[tokio::test]
async fn bootstrap_reactivation_does_not_overwrite_active_customised_rate() {
    let (_dir, pool) = fresh_secure_pool().await;

    bootstrap_fn_defaults(&pool, "4000000001").await.unwrap();
    // Operator customises А txpr 20→18 (hypothetical VAT change)
    tax_groups::update_rates(&pool, "4000000001", 1, 0.0, 18.0, 0, 0)
        .await
        .unwrap();

    bootstrap_fn_defaults(&pool, "4000000001")
        .await
        .expect("bootstrap re-run");

    let row = tax_groups::find(&pool, "4000000001", 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.txpr, 18.0,
        "active customisation NOT overwritten by re-bootstrap"
    );
}

#[tokio::test]
async fn bootstrap_does_not_overwrite_existing_profile() {
    let (_dir, pool) = fresh_secure_pool().await;

    // Operator pre-sets EVPZ_DPS (forward-looking, even though
    // dispatch is unimplemented in pilot).
    fn_outgress_profile::set_profile(&pool, "4000000001", OutgressProfile::EvpzDps)
        .await
        .unwrap();

    bootstrap_fn_defaults(&pool, "4000000001").await.unwrap();

    let profile = fn_outgress_profile::get_profile(&pool, "4000000001")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        profile,
        OutgressProfile::EvpzDps,
        "operator's explicit profile choice preserved"
    );
}

#[tokio::test]
async fn bootstrap_different_fns_independent() {
    let (_dir, pool) = fresh_secure_pool().await;

    bootstrap_fn_defaults(&pool, "4000000001").await.unwrap();
    bootstrap_fn_defaults(&pool, "4000000002").await.unwrap();

    let a = tax_groups::list_active_for_fn(&pool, "4000000001")
        .await
        .unwrap();
    let b = tax_groups::list_active_for_fn(&pool, "4000000002")
        .await
        .unwrap();
    assert_eq!(a.len(), 11);
    assert_eq!(b.len(), 11);
}

/// Integration test for the W4-Z0 piece 7 wiring into
/// `admin::add_operator`: registering a brand-new cashier on a
/// brand-new FN must seed the config defaults via bootstrap_fn_defaults.
#[tokio::test]
async fn add_operator_invokes_bootstrap_on_first_fn_registration() {
    use prro::admin::{add_operator, AddOperatorInput};
    use prro::db::models::enums::FiscalMode;
    use prro::db::open_pool;
    use prro::db::repositories::fiscal_number_config as fn_cfg;

    let main_dir = tempfile::tempdir().unwrap();
    let pool_main = open_pool(&main_dir.path().join("prro.db"))
        .await
        .expect("main pool");

    let (_secure_dir, pool_secure) = fresh_secure_pool().await;

    // Cross-DB FK pre-check requires the FN row to exist in
    // fiscal_number_config (main DB).
    fn_cfg::insert(
        &pool_main,
        &fn_cfg::NewFnConfig {
            fiscal_number: "4000000001".to_string(),
            tax_number: "TN-12345".to_string(),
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
    .expect("seed fiscal_number_config");

    // Pre-condition: secure DB has no config rows for this FN.
    assert_eq!(
        tax_groups::list_active_for_fn(&pool_secure, "4000000001")
            .await
            .unwrap()
            .len(),
        0
    );

    add_operator(
        &pool_main,
        &pool_secure,
        AddOperatorInput {
            operator_id: "OP-001".to_string(),
            name: "Test Cashier".to_string(),
            key_path: "/var/keys/c.dat".to_string(),
            fiscal_number: "4000000001".to_string(),
            password: b"hunter2".to_vec().into(),
        },
    )
    .await
    .expect("add_operator must succeed and bootstrap");

    // Post-condition: bootstrap fired — defaults seeded.
    let tg = tax_groups::list_active_for_fn(&pool_secure, "4000000001")
        .await
        .unwrap();
    assert_eq!(tg.len(), 11, "11 tax_groups seeded by bootstrap");
    let pm = payment_methods::list_active_for_fn(&pool_secure, "4000000001")
        .await
        .unwrap();
    assert_eq!(pm.len(), 4, "4 payment_methods seeded by bootstrap");
    let profile = fn_outgress_profile::get_profile(&pool_secure, "4000000001")
        .await
        .unwrap()
        .expect("profile seeded");
    assert_eq!(profile, OutgressProfile::FscoZzd);
    let flag = fn_integration_flags::get_flag(&pool_secure, "4000000001", "useecheckmegovua")
        .await
        .unwrap()
        .expect("flag seeded");
    assert_eq!(flag, "0");
}

// ── a second cashier, on a register a person has set up ─────────────────────

/// A form of the settings page of the stand's register; its answer's status.
async fn page(s: &Stand, form: &str) -> u16 {
    let (cookie, csrf) = console_stand::sign_in(&s.router).await;
    let path = format!("/kasa/{}/nalashtuvannia/{form}", console_stand::FN);
    let request = admin_ui_common::post(&path, Some(&cookie), &[("csrf", &csrf)]);
    let answer = admin_ui_common::send(&s.router, request).await;
    answer.status.as_u16()
}

/// Adds a second cashier with their key through THE one implementation of
/// `prro admin add-operator` and of the page's "Додати касира".
async fn add_a_second_cashier(s: &Stand) {
    use admin_ui_write_common::{cashier_jks, while_valid, NoNetwork};
    let key = s.dir.path().join("second.jks");
    std::fs::write(&key, cashier_jks("Kv1t-Pass-90417")).unwrap();
    prro::admin::register_operator(
        s.db(),
        s.app.db_secure(),
        &NoNetwork,
        &prro::runtime::key_loader::JksOperatorKeyLoader,
        prro::admin::AddOperatorInput {
            operator_id: "3456789012".into(),
            name: "Ірина Касирка".into(),
            key_path: key.display().to_string(),
            fiscal_number: console_stand::FN.into(),
            password: b"Kv1t-Pass-90417".to_vec().into(),
        },
        while_valid(),
        Some("admin_ui"),
    )
    .await
    .expect("the second cashier");
}

/// `status error-code` of a request of the stand's register: a sale in tax group `group` paid by
/// `pay`, or a document without goods.
async fn ask(s: &Stand, kind: &str, idem: &str, group: i64, pay: &str) -> String {
    use axum::body::Body;
    use prro::db::models::enums::Protocol;
    use prro::runtime::ingress::server::{router, IngressState};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    let r = router(IngressState {
        main_pool: s.db().clone(),
        secure_pool: s.app.db_secure().clone(),
        listener_fn: console_stand::FN.to_string(),
        driver_id: prro::db::models::ids::DriverId::new(console_stand::DRIVER).unwrap(),
        protocol: Protocol::Rest,
        write_path: s.write_path.clone(),
        key_valid_to: None,
        registry: None,
    });
    let payload = match kind {
        "SELL" => json!({
            "direction": "SALE",
            "goods": [{"name": "Хліб", "quantity_milli": 1000, "price_kopecks": 5000,
                       "tax_group_1": group, "tax_group_2": 0, "article_code": 7}],
            "payments": [{"type": pay, "amount_kopecks": 5000}],
            "totals": {"sale_kopecks": 5000, "return_kopecks": 0},
        }),
        _ => json!({"direction": "SALE", "totals": {"sale_kopecks": 0, "return_kopecks": 0}}),
    };
    let cmd = json!({
        "schema_version": "1.0",
        "fiscal_number": console_stand::FN,
        "command_type": kind,
        "idempotency_key": idem,
        "cashier_id": console_stand::OPENER,
        "department": null,
        "return_check_number": null,
        "payload": payload,
    });
    let request = axum::http::Request::post("/v1/ingress/webcheck")
        .header("content-type", "application/json")
        .body(Body::from(cmd.to_string()))
        .unwrap();
    let answer = r.oneshot(request).await.unwrap();
    let status = answer.status().as_u16();
    let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&bytes).expect("a JSON answer");
    format!("{status} {}", v["error_code"].as_str().unwrap_or("-"))
}

/// The numbers of the register's active tax groups and payment forms.
async fn in_force(s: &Stand) -> (Vec<i64>, Vec<i64>) {
    let (secure, register) = (s.app.db_secure(), console_stand::FN);
    let groups = tax_groups::list_active_for_fn(secure, register).await;
    let forms = payment_methods::list_active_for_fn(secure, register).await;
    (
        groups.unwrap().iter().map(|g| g.tx_num).collect(),
        forms.unwrap().iter().map(|p| p.pay_index).collect(),
    )
}

/// The events of the audit rows written after `rows` ones.
async fn audited_after(s: &Stand, rows: usize) -> Vec<String> {
    admin_ui_write_common::audit_after(s.db(), rows)
        .await
        .into_iter()
        .map(|row| row.2)
        .collect()
}

/// Every default a register can have, removed by a person: a new cashier brings none of them back,
/// `bootstrap-defaults` does — all of them, but not while a shift is open —, and its audit row
/// names each.
#[tokio::test]
async fn only_the_explicit_command_brings_the_removed_defaults_back() {
    let s = console_stand::stand_with(false).await;
    let (main, secure, register) = (s.db(), s.app.db_secure(), console_stand::FN);
    let whole = in_force(&s).await;
    let groups = tax_groups::list_active_for_fn(secure, register)
        .await
        .unwrap();
    let forms = payment_methods::list_active_for_fn(secure, register)
        .await
        .unwrap();
    assert_eq!((groups.len(), forms.len()), (11, 4));
    for g in &groups {
        tax_groups::soft_delete(secure, register, g.tx_num)
            .await
            .unwrap();
    }
    for f in &forms {
        payment_methods::soft_delete(secure, register, f.pay_index)
            .await
            .unwrap();
    }
    add_a_second_cashier(&s).await;
    let none = (Vec::new(), Vec::new());
    assert_eq!(in_force(&s).await, none);

    assert_eq!(ask(&s, "SHIFT_OPEN", "open", 0, "").await, "200 -");
    let rows = admin_ui_write_common::audit_rows(main).await.len();
    let refused = cli::bootstrap_defaults(main, secure, register).await;
    assert!(
        matches!(refused, Err(CfgAdminError::DefaultsWithShiftNotClosed(..))),
        "{refused:?}"
    );
    assert_eq!(in_force(&s).await, none);
    assert_eq!(audited_after(&s, rows).await, Vec::<String>::new());

    assert_eq!(ask(&s, "Z_REPORT", "z", 0, "").await, "200 -");
    let rows = admin_ui_write_common::audit_rows(main).await.len();
    cli::bootstrap_defaults(main, secure, register)
        .await
        .expect("the shift is closed");
    assert_eq!(in_force(&s).await, whole);
    let audited = admin_ui_write_common::audit_after(main, rows).await;
    assert_eq!(audited.len(), 1, "{audited:?}");
    assert_eq!(audited[0].2, "ADMIN_FN_DEFAULTS_BOOTSTRAPPED");
    let told = audited[0].5.as_deref().unwrap();
    let told: serde_json::Value = serde_json::from_str(told).unwrap();
    let named_groups = groups
        .iter()
        .map(|g| serde_json::json!({"tx_num": g.tx_num, "letter": g.letter}));
    let named_forms = forms
        .iter()
        .map(|f| serde_json::json!({"pay_index": f.pay_index, "name": f.name}));
    assert_eq!(
        told,
        serde_json::json!({
            "fn": register,
            "tax_groups_switched_on": named_groups.collect::<Vec<_>>(),
            "payment_forms_switched_on": named_forms.collect::<Vec<_>>(),
            "failed": null,
        })
    );
}

/// A default tax group a person removed stays removed when a second cashier is added — inside the
/// open shift above all, where the setters refuse any change of an existing group.
#[tokio::test]
async fn a_second_cashier_does_not_bring_back_a_removed_tax_group() {
    let s = console_stand::stand_with(false).await;
    assert_eq!(page(&s, "podatky/11/vydalyty").await, 200);
    assert_eq!(ask(&s, "SHIFT_OPEN", "open", 0, "").await, "200 -");
    let before = in_force(&s).await;
    assert!(!before.0.contains(&11), "{before:?}");
    let sale_before = ask(&s, "SELL", "removed-1", 11, "CASH").await;

    let rows = admin_ui_write_common::audit_rows(s.db()).await.len();
    add_a_second_cashier(&s).await;
    let after = in_force(&s).await;
    let audited = audited_after(&s, rows).await;

    let sales = [
        ask(&s, "SELL", "ordinary", 1, "CASH").await,
        ask(&s, "SELL", "removed-2", 11, "CASH").await,
    ];
    let z = ask(&s, "Z_REPORT", "z", 0, "").await;
    assert_eq!(
        after, before,
        "audited: {audited:?}; a sale in group 11 before: {sale_before}; after, in 1 and in 11: \
         {sales:?}; the Z: {z}"
    );
}

/// The same of a default payment form. Only a register WITHOUT a REST listener can have one
/// removed (forms 1–4 are fixed on a register that has one), so the requests of this test go to
/// the ingress core with no listener in the config.
#[tokio::test]
async fn a_second_cashier_does_not_bring_back_a_removed_payment_form() {
    // With a listener the default forms cannot be removed at all.
    let served = console_stand::stand_with(false).await;
    for form in 1..=4 {
        let path = format!("oplaty/{form}/vydalyty");
        assert_eq!(page(&served, &path).await, 400, "form {form}");
    }

    let s = console_stand::stand_from(false, |dir| {
        let text = console_stand::config_toml(dir);
        text.split("[[listeners]]").next().unwrap().to_string()
    })
    .await;
    assert_eq!(page(&s, "oplaty/4/vydalyty").await, 200);
    assert_eq!(ask(&s, "SHIFT_OPEN", "open", 0, "").await, "200 -");
    let before = in_force(&s).await;
    assert!(!before.1.contains(&4), "{before:?}");
    let sale_before = ask(&s, "SELL", "removed-1", 1, "CASHLESS_3").await;

    let rows = admin_ui_write_common::audit_rows(s.db()).await.len();
    add_a_second_cashier(&s).await;
    let after = in_force(&s).await;
    let audited = audited_after(&s, rows).await;

    let sale = ask(&s, "SELL", "removed-2", 1, "CASHLESS_3").await;
    let z = ask(&s, "Z_REPORT", "z", 0, "").await;
    assert_eq!(
        after, before,
        "audited: {audited:?}; a sale paid by form 4 before: {sale_before}, after: {sale}; the \
         Z: {z}"
    );
}
