//! What a report says a register is like — its settings and the NUMBER of its cashiers — over real
//! migrated databases: every setting as the product itself reads it (never set: its default), one
//! that cannot be read left out alone while the report still goes, and no cashier's name, tax
//! number or key beside the number.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use prro::config::AppConfig;
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::cash_carry_settings::{self, CashCarryMode};
use prro::db::repositories::excise_sale_settings::{self, ExciseSaleSettings};
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::operators::{self, NewOperator};
use prro::db::tx::with_immediate;
use prro::runtime::bindings::{
    BindingsRegistry, KeyLoadFailure, OperatorKeyLoader, RegistryHandle,
};
use prro::runtime::coding::Coding;
use prro::services::write_path::stage_sign::SigningContext;
use prro::telemetry::build::{build, Inputs};
use prro::telemetry::TelemetryHandle;
use prro::transports::dps::channel::DpsChannel;
use prro_telemetry_contract as c;
use sqlx::SqlitePool;

/// Never set up beyond its cashiers: two, with their keys.
const PLAIN: &str = "4000000001";
/// Every setting turned to the other side; no cashier.
const SET: &str = "4000000002";
/// One cashier, whose key does not open.
const NO_KEY: &str = "4000000003";
const CASHIER_NAME: &str = "Касир Перша";

/// The keys of the cashiers, but `LOCKED_C`'s.
struct Keys;

#[async_trait]
impl OperatorKeyLoader for Keys {
    async fn load(
        &self,
        operator_id: &str,
        key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        if operator_id == "LOCKED_C" {
            return Err(KeyLoadFailure::WrongPassword(key_path.into()));
        }
        Ok(common::det_signing_ctx_for(operator_id))
    }
}

struct Stand {
    _dir: tempfile::TempDir,
    main: SqlitePool,
    secure: SqlitePool,
    handle: TelemetryHandle,
}

/// The three registers in the order of their numbers; `offline` — the config's `[offline]`.
async fn stand(offline: &str) -> Stand {
    let dir = tempfile::tempdir().unwrap();
    let cfg = AppConfig::from_toml(&format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
         secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n\n\
         [offline]\n{offline}\n",
        dir.path().join("main.db").display(),
        dir.path().join("secure.db").display()
    ))
    .unwrap();
    let main = prro::db::open_pool(&cfg.database.db_path).await.unwrap();
    let secure = prro::db::open_secure_pool(&cfg.database.secure_db_path)
        .await
        .unwrap();
    for fiscal_number in [PLAIN, SET, NO_KEY] {
        fn_repo::insert(
            &main,
            &NewFnConfig {
                fiscal_number: fiscal_number.into(),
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
    }
    for (operator_id, fiscal_number) in [
        ("FIRST_A", PLAIN),
        ("SECOND_A", PLAIN),
        ("LOCKED_C", NO_KEY),
    ] {
        operators::insert(
            &secure,
            &NewOperator {
                operator_id: operator_id.into(),
                fiscal_number: fiscal_number.into(),
                name: CASHIER_NAME.into(),
                key_path: "/nonexistent/k.dat".into(),
                key_pass_enc: Coding::encode(b"pw").unwrap(),
            },
        )
        .await
        .unwrap();
    }
    let handle = TelemetryHandle::new(&cfg, Arc::new(tokio::sync::Notify::new()), Utc::now());
    Stand {
        _dir: dir,
        main,
        secure,
        handle,
    }
}

impl Stand {
    async fn with_the_keys_loaded(mut self) -> Self {
        let dps: Arc<dyn DpsChannel> = Arc::new(common::StubDpsChannel::with_queue(vec![]));
        let registry = BindingsRegistry::build_from_db(&self.secure, &self.main, dps, &Keys)
            .await
            .unwrap();
        self.handle = self
            .handle
            .with_registry(RegistryHandle::fixed(Arc::new(registry)));
        self
    }

    /// The registers of a report made now, and its text.
    async fn report(&self) -> (Vec<c::Register>, String) {
        let built = build(
            &self.main,
            Inputs {
                handle: &self.handle,
                level: 1,
                now: Utc::now(),
                refusals_before: &BTreeMap::new(),
                clock: None,
            },
        )
        .await
        .expect("a report");
        let numbers: Vec<_> = built
            .report
            .registers
            .iter()
            .map(|r| r.fiscal_number.as_str())
            .collect();
        assert_eq!(numbers, [PLAIN, SET, NO_KEY]);
        (
            built.report.registers,
            String::from_utf8(built.json).unwrap(),
        )
    }
}

fn settings(
    excise: Option<(bool, bool)>,
    cash: Option<&str>,
    lifted: bool,
    codes: bool,
) -> Option<c::RegisterSettings> {
    Some(c::RegisterSettings {
        excise_allowed: excise.map(|(allowed, _)| allowed),
        excise_whole_units_only: excise.map(|(_, whole)| whole),
        cash_between_shifts: cash.map(Into::into),
        offline_limits_lifted: Some(lifted),
        auto_code_request: Some(codes),
    })
}

/// A register never set up sends the defaults in force; one set up sends what was set, each
/// setting its own; the two settings of the gateway are the same on every register.
#[tokio::test]
async fn a_registers_settings_are_sent_as_the_product_reads_them() {
    let s = stand("").await;
    for (allowed, whole_units_only) in [(true, false), (false, true)] {
        with_immediate(&s.main, move |tx| {
            Box::pin(async move {
                let now = "2026-12-22T10:00:00Z";
                let excise = ExciseSaleSettings {
                    allowed,
                    whole_units_only,
                };
                excise_sale_settings::upsert(tx, SET, excise, now).await?;
                cash_carry_settings::upsert(tx, SET, CashCarryMode::Carry, now).await?;
                Ok(())
            })
        })
        .await
        .unwrap();
        let (registers, _) = s.report().await;
        // The automatic code request: on by default.
        let default = settings(Some((false, false)), Some("RESET"), false, true);
        assert_eq!(registers[0].settings, default);
        assert_eq!(
            registers[1].settings,
            settings(
                Some((allowed, whole_units_only)),
                Some("CARRY"),
                false,
                true
            )
        );
        assert_eq!(registers[2].settings, default);
    }
    for (offline, lifted, codes) in [
        ("emergency_regime = true", true, true),
        ("auto_replenish_codes = false", false, false),
        ("auto_replenish_codes = true", false, true),
    ] {
        let (registers, _) = stand(offline).await.report().await;
        for r in registers {
            assert_eq!(
                r.settings,
                settings(Some((false, false)), Some("RESET"), lifted, codes),
                "{offline}"
            );
        }
    }
}

/// A setting that cannot be read is absent — never its default — and takes neither the others nor
/// the report with it.
#[tokio::test]
async fn a_setting_that_cannot_be_read_is_left_out_and_the_report_goes() {
    let s = stand("").await;
    sqlx::query("DROP TABLE excise_sale_settings")
        .execute(&s.main)
        .await
        .unwrap();
    let (registers, text) = s.report().await;
    assert_eq!(
        registers[0].settings,
        settings(None, Some("RESET"), false, true)
    );
    assert!(!text.contains("excise_"), "{text}");
    sqlx::query("DROP TABLE cash_carry_settings")
        .execute(&s.main)
        .await
        .unwrap();
    let (registers, _) = s.report().await;
    assert_eq!(registers[0].settings, settings(None, None, false, true));
}

/// How many cashiers can sign on the register: the number alone; 0 when there is none or his key
/// did not open; absent where the keys are not known at all.
#[tokio::test]
async fn the_number_of_cashiers_is_sent_and_nothing_else_of_them() {
    let s = stand("").await;
    let (registers, text) = s.report().await;
    assert!(registers.iter().all(|r| r.cashiers.is_none()));
    assert!(!text.contains("\"cashiers\""), "{text}");

    let s = s.with_the_keys_loaded().await;
    let (registers, text) = s.report().await;
    let cashiers: Vec<_> = registers.iter().map(|r| r.cashiers).collect();
    assert_eq!(cashiers, [Some(2), Some(0), Some(0)]);
    for of_theirs in [
        "FIRST_A",
        "SECOND_A",
        "LOCKED_C",
        CASHIER_NAME,
        "Касир",
        "k.dat",
    ] {
        assert!(!text.contains(of_theirs), "{of_theirs}: {text}");
    }
}
