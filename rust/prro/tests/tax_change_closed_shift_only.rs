//! Operator 2026-12-11 ("запрещать, конечно"): a tax group's rates do not change, and a tax
//! group is not removed, while the register has a shift that is not closed. The guard is in
//! the shared settings functions, so the command line (`update-tax-rate`,
//! `remove-tax-group`) and the admin page refuse alike. A refusal changes nothing and audits
//! nothing; adding a NEW group stays allowed.

mod admin_ui_common;
mod common;
mod console_stand;

use axum::body::Body;
use axum::http::Request;
use console_stand::Stand;
use prro::admin_w4_z0::{self as cli, CfgAdminError};
use prro::db::models::enums::FiscalMode;
use prro::db::models::ids::ShiftId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, shifts, tax_groups};
use prro::db::{open_pool, open_secure_pool};
use prro::runtime::tax_snapshot::load_for_document;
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

// ── what no document can carry ──────────────────────────────────────────────

/// `(what, VAT %, levy %, algorithm)` — the tax snapshot (`TaxResolutionSnapshot::try_from_live`)
/// refuses a negative rate and one of three decimals, the tax arithmetic (`calc_tax`) the
/// algorithm 3.
const UNUSABLE: [(&str, f64, f64, i64); 3] = [
    ("a negative rate", -5.0, 0.0, 0),
    ("a rate of three decimals", 7.125, 0.0, 0),
    ("algorithm 3", 20.0, 5.0, 3),
];

/// Every entrance refuses each of them: `prro admin add-tax-group` / `update-tax-rate` (their
/// `run_*` functions, over the config file) and the settings page's two forms.
#[tokio::test]
async fn a_rate_or_an_algorithm_no_document_can_carry_is_refused_by_every_setter() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("prro.toml");
    std::fs::write(&config, console_stand::config_toml(dir.path())).unwrap();
    let main = open_pool(&dir.path().join("main.db")).await.unwrap();
    let secure = open_secure_pool(&dir.path().join("secure.db"))
        .await
        .unwrap();
    let new = cli::AddFnArgs {
        fiscal_number: console_stand::FN.into(),
        tax_number: "12345678".into(),
        fiscal_mode: "test".into(),
        vat_payer_inn: None,
        org_name: None,
        point_name: None,
        org_address: None,
        no_offline: false,
        national_check: false,
        tsp: false,
        min_offline_codes: 0,
        max_offline_codes: 0,
    }
    .into_new_fn_config()
    .unwrap();
    cli::add_fn(&main, &secure, &new).await.unwrap();
    main.close().await;
    secure.close().await;

    let s = console_stand::stand_with(false).await;
    let (cookie, csrf) = console_stand::sign_in(&s.router).await;
    let page = format!("/kasa/{}/nalashtuvannia/podatky", console_stand::FN);

    let mut accepted = Vec::new();
    for (i, (what, txpr, dtpr, txal)) in UNUSABLE.into_iter().enumerate() {
        let (number, letter) = (12 + i as i64, ["Л", "М", "Н"][i]);
        let register = console_stand::FN.to_string();
        let added = cli::run_add_tax_group(
            &config,
            register.clone(),
            number,
            letter.into(),
            dtpr,
            txpr,
            txal,
        );
        if added.await.is_ok() {
            accepted.push(format!("add-tax-group: {what}"));
        }
        let changed =
            cli::run_update_tax_rate(&config, register, 8, Some(dtpr), Some(txpr), Some(txal));
        if changed.await.is_ok() {
            accepted.push(format!("update-tax-rate: {what}"));
        }
        let (number, txpr, dtpr, txal) = (
            number.to_string(),
            txpr.to_string(),
            dtpr.to_string(),
            txal.to_string(),
        );
        for (form, path) in [("add", page.clone()), ("change", format!("{page}/8"))] {
            let fields: [(&str, &str); 6] = [
                ("csrf", csrf.as_str()),
                ("tx_num", &number),
                ("letter", letter),
                ("txpr", &txpr),
                ("dtpr", &dtpr),
                ("txal", &txal),
            ];
            let request = admin_ui_common::post(&path, Some(&cookie), &fields);
            if admin_ui_common::send(&s.router, request).await.status == 200 {
                accepted.push(format!("the page's {form} form: {what}"));
            }
        }
    }
    let count = accepted.len();
    assert_eq!(count, 0, "of 12 accepted: {}", accepted.join("; "));
}

/// `(status, error code)` of a request of the stand's register.
async fn ask(s: &Stand, kind: &str, idem: &str, group: i64) -> (u16, String) {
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
                       "tax_group_1": group, "tax_group_2": 0, "article_code": 7,
                       "uktzed": "2203001000"}],
            "payments": [{"type": "CASH", "amount_kopecks": 5000}],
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
    let request = Request::post("/v1/ingress/webcheck")
        .header("content-type", "application/json")
        .body(Body::from(cmd.to_string()))
        .unwrap();
    let answer = r.oneshot(request).await.unwrap();
    let status = answer.status().as_u16();
    let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&bytes).expect("a JSON answer");
    let code = v["error_code"].as_str().unwrap_or("-");
    (status, code.to_string())
}

/// A tax group no receipt uses, added inside the open shift (allowed), never stops the register:
/// whatever the setter said to it, the next sale in ANOTHER group and the shift's Z are issued.
#[tokio::test]
async fn a_group_no_receipt_uses_stops_neither_the_next_sale_nor_the_z() {
    let mut stopped = Vec::new();
    let mut told = Vec::new();
    for (what, txpr, dtpr, txal) in UNUSABLE {
        let s = console_stand::stand_with(false).await;
        let fine = (200, "-".to_string());
        assert_eq!(ask(&s, "SHIFT_OPEN", "open", 0).await, fine);
        assert_eq!(ask(&s, "SELL", "before", 1).await, fine);
        let args = cli::AddTaxGroupArgs {
            fn_id: console_stand::FN.into(),
            tx_num: 12,
            letter: "Л".into(),
            dtpr,
            txpr,
            txal,
        };
        let setter = cli::add_tax_group(s.db(), s.app.db_secure(), args).await;

        let sale = ask(&s, "SELL", "after", 1).await;
        let z = ask(&s, "Z_REPORT", "z", 0).await;
        if sale != fine || z != fine {
            stopped.push(what);
        }
        // Can a person get out of it, the shift still open?
        let (main, secure, register) = (s.db(), s.app.db_secure(), console_stand::FN);
        let zero = Some(0.0);
        let corrected = cli::update_tax_rate(main, secure, register, 12, zero, zero, Some(0)).await;
        let removed = cli::remove_tax_group(main, secure, register, 12).await;
        told.push(format!(
            "{what}: the setter {setter:?}; the next sale {sale:?}; the Z {z:?}; shift {}; then \
             update-tax-rate {corrected:?}, remove-tax-group {removed:?}",
            console_stand::shift_state(s.db()).await
        ));
    }
    assert!(stopped.is_empty(), "stopped by {stopped:?}: {told:#?}");
}

/// The algorithm the table takes and the arithmetic does not, in the group a receipt DOES use:
/// the setter refuses it, or the receipt is issued.
#[tokio::test]
async fn an_algorithm_the_setter_takes_is_one_a_receipt_can_be_issued_with() {
    let s = console_stand::stand_with(false).await;
    let args = cli::AddTaxGroupArgs {
        fn_id: console_stand::FN.into(),
        tx_num: 12,
        letter: "Л".into(),
        dtpr: 7.5,
        txpr: 20.0,
        txal: 3,
    };
    let setter = cli::add_tax_group(s.db(), s.app.db_secure(), args).await;
    ask(&s, "SHIFT_OPEN", "open", 0).await;
    let sale = ask(&s, "SELL", "sale", 12).await;
    let minted: Vec<String> =
        sqlx::query_scalar("SELECT state FROM fiscal_documents WHERE doc_type = 'SELL'")
            .fetch_all(s.db())
            .await
            .unwrap();
    assert!(
        setter.is_err() || sale.0 == 200,
        "the setter {setter:?}, the sale {sale:?}, minted {minted:?}"
    );
}

/// The group 12 of the console stand's register, stored past the setters — as an older gateway,
/// which refused nothing, may have stored it.
async fn stored_before(s: &Stand, txpr: f64, dtpr: f64, txal: i64) {
    tax_groups::insert(
        s.app.db_secure(),
        &tax_groups::NewTaxGroup {
            fn_id: console_stand::FN.into(),
            tx_num: 12,
            letter: "Л".into(),
            dtpr,
            txpr,
            txal,
            txty: 0,
        },
    )
    .await
    .unwrap();
}

/// A register that already holds such a row sells on in its other groups and closes the shift; a
/// sale in THAT group is the one that fails, before anything is minted. Every letter of the table
/// is recorded with the documents. The shift closed, the row can be corrected.
#[tokio::test]
async fn a_row_no_document_can_carry_stops_only_a_sale_in_it() {
    for (what, txpr, dtpr, txal) in UNUSABLE {
        let s = console_stand::stand_with(false).await;
        stored_before(&s, txpr, dtpr, txal).await;
        // With a levy the group is an excise one: the sale in it must reach the snapshot.
        cli::set_excise_sale_by(s.db(), console_stand::FN, Some(true), None, None)
            .await
            .unwrap();
        let fine = (200, "-".to_string());
        assert_eq!(ask(&s, "SHIFT_OPEN", "open", 0).await, fine, "{what}");
        assert_eq!(ask(&s, "SELL", "other", 1).await, fine, "{what}");
        let in_it = ask(&s, "SELL", "in-it", 12).await;
        assert_eq!(in_it, (500, "ACQUIRE_INTERNAL".into()), "{what}");
        let sales: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents WHERE doc_type = 'SELL'")
                .fetch_one(s.db())
                .await
                .unwrap();
        assert_eq!(sales, 1, "{what}: the refused sale minted nothing");
        assert_eq!(ask(&s, "SELL", "again", 1).await, fine, "{what}");
        assert_eq!(ask(&s, "Z_REPORT", "z", 0).await, fine, "{what}");

        let without_the_letter: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM fiscal_documents d \
             JOIN document_header_snapshots h ON h.id = d.header_snapshot_id \
             WHERE COALESCE(json_extract(h.payload_json, '$.letters.\"12\"'), '') <> 'Л'",
        )
        .fetch_one(s.db())
        .await
        .unwrap();
        assert_eq!(without_the_letter, 0, "{what}");

        let (main, secure, register) = (s.db(), s.app.db_secure(), console_stand::FN);
        cli::update_tax_rate(main, secure, register, 12, Some(5.0), Some(20.0), Some(2))
            .await
            .unwrap_or_else(|e| panic!("{what}: {e}"));
    }
}

/// The setter and the snapshot of a document that uses the group agree on what a rate and an
/// algorithm may be; the refusal writes nothing.
#[tokio::test]
async fn the_setter_and_a_documents_snapshot_agree_on_every_row() {
    // `(VAT %, levy %, algorithm, usable)`
    let table = [
        (20.0, 0.0, 0, true),
        (19.99, 7.5, 2, true),
        (0.0, 5.0, 1, true),
        (-0.01, 0.0, 0, false),
        (20.0, -5.0, 2, false),
        (20.001, 0.0, 0, false),
        (20.0, 7.505, 2, false),
        (f64::INFINITY, 0.0, 0, false),
        (20.0, 5.0, 3, false),
    ];
    for (txpr, dtpr, txal, usable) in table {
        let what = format!("{txpr} / {dtpr} / {txal}");
        let pools = register_with_one_tax_group().await;
        let new = cli::AddTaxGroupArgs {
            dtpr,
            txpr,
            txal,
            ..group(2, "Б")
        };
        let added = cli::add_tax_group(&pools.main, &pools.secure, new).await;
        assert_eq!(added.is_ok(), usable, "{what}: {added:?}");
        let changed = cli::update_tax_rate(
            &pools.main,
            &pools.secure,
            FN,
            1,
            Some(dtpr),
            Some(txpr),
            Some(txal),
        )
        .await;
        assert_eq!(changed.is_ok(), usable, "{what}: {changed:?}");
        if !usable {
            for refused in [added, changed] {
                assert!(
                    matches!(refused, Err(CfgAdminError::UnusableTaxGroup(_))),
                    "{what}"
                );
            }
            let row = tax_groups::find(&pools.secure, FN, 1).await.unwrap();
            assert_eq!(row.map(|g| (g.txpr, g.txal)), Some((20.0, 0)), "{what}");
        }

        let used = register_with_one_tax_group().await;
        sqlx::query("UPDATE tax_groups SET txpr = ?, dtpr = ?, txal = ?")
            .bind(txpr)
            .bind(dtpr)
            .bind(txal)
            .execute(&used.secure)
            .await
            .unwrap();
        let line = r#"{"items":[{"tax_group_1":1}]}"#;
        let snapshot = load_for_document(&used.secure, FN, "maria304", line).await;
        assert_eq!(snapshot.is_ok(), usable, "{what}: {snapshot:?}");
    }
}

#[test]
fn the_refusal_names_the_register_and_the_state() {
    let text = CfgAdminError::TaxChangeWithShiftNotClosed(FN.into(), "OPENED".into()).to_string();
    assert!(
        text.contains(FN) && text.contains("OPENED") && text.contains("Z report"),
        "{text}"
    );
}
