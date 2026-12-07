//! Test or production: a gateway does not start when its registers and its DPS endpoint are
//! not of one kind (`runtime::environment_guard`, called by `supervisor::run`).
//!
//! * a test endpoint = the demo server `cabinet.tax.gov.ua:9443` or a loopback address;
//! * a TEST register works with a test endpoint only (anything else might be production);
//! * a PRODUCTION register never works with a test endpoint.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use prro::config::AppConfig;
use prro::db::models::enums::FiscalMode;
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::runtime::environment_guard::{check, endpoint_kind, EndpointKind, EnvironmentError};
use prro::runtime::supervisor;
use prro::App;
use sqlx::Row;

const MISMATCH: &str = "SUPERVISOR_ENVIRONMENT_MISMATCH";

/// Reserve a loopback port and release it: nothing listens there afterwards.
async fn closed_loopback_port() -> SocketAddr {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    l.local_addr().expect("local_addr")
}

fn slashes(p: &Path) -> String {
    // TOML basic strings treat `\` as an escape — normalise for the windows-msvc leg.
    p.display().to_string().replace('\\', "/")
}

fn cfg_toml(dir: &Path, endpoint: &str) -> String {
    format!(
        r#"
app_name = "prro"
version = "0.1.0"

[database]
db_path = "{db}"
secure_db_path = "{secure}"

[admin_ui]
enabled = false
listen = "127.0.0.1:8081"

[supervisor]
enabled = true

[supervisor.dps]
endpoint = "{endpoint}"
request_timeout_seconds = 2
"#,
        db = slashes(&dir.join("main.db")),
        secure = slashes(&dir.join("secure.db")),
    )
}

async fn audit_rows(db: &Path, event_type: &str) -> i64 {
    let pool = prro::db::open_pool(db).await.expect("reopen main db");
    let n: i64 = sqlx::query("SELECT COUNT(*) AS n FROM audit_log WHERE event_type = ?")
        .bind(event_type)
        .fetch_one(&pool)
        .await
        .expect("count audit rows")
        .get("n");
    pool.close().await;
    n
}

fn registers(list: &[(&str, FiscalMode)]) -> Vec<(String, FiscalMode)> {
    list.iter()
        .map(|(number, mode)| (number.to_string(), *mode))
        .collect()
}

// ── which endpoint is a test one ───────────────────────────────────────────

#[test]
fn the_demo_server_and_loopback_addresses_are_test_endpoints() {
    for endpoint in [
        "https://cabinet.tax.gov.ua:9443",
        "  https://cabinet.tax.gov.ua:9443/  ",
        "https://CABINET.TAX.GOV.UA:9443",
        "http://cabinet.tax.gov.ua:9443",
        "http://127.0.0.1:50051",
        "http://127.0.0.1",
        "https://127.8.9.10:443",
        "http://localhost:8080",
        "http://LOCALHOST:8080",
        "http://[::1]:50051",
    ] {
        assert_eq!(
            endpoint_kind(endpoint),
            Ok(EndpointKind::Test),
            "{endpoint}"
        );
    }
}

#[test]
fn everything_else_is_not_a_test_endpoint() {
    for endpoint in [
        // The same host on another port is not the demo server.
        "https://cabinet.tax.gov.ua",
        "https://cabinet.tax.gov.ua:443",
        "http://cabinet.tax.gov.ua",
        "https://cabinet.tax.gov.ua:9444",
        // Other hosts of the tax service, and look-alikes of the demo one.
        "https://fs.tax.gov.ua:8609",
        "https://prro.tax.gov.ua:443",
        "https://cabinet.tax.gov.ua.example.com:9443",
        "https://xcabinet.tax.gov.ua:9443",
        "https://tax.gov.ua:9443",
        // Addresses that are not loopback.
        "http://10.0.0.5:9443",
        "http://192.168.1.10:50051",
        "http://0.0.0.0:50051",
        "http://128.0.0.1:50051",
        "http://[2001:db8::1]:50051",
        "http://localhost.example.com:8080",
    ] {
        assert_eq!(
            endpoint_kind(endpoint),
            Ok(EndpointKind::NotTest),
            "{endpoint}"
        );
    }
}

#[test]
fn an_address_that_cannot_be_read_is_an_error_not_a_guess() {
    for endpoint in ["", "   ", "not an address", "https://", "/only/a/path"] {
        assert_eq!(
            endpoint_kind(endpoint),
            Err(EnvironmentError::UnreadableEndpoint {
                endpoint: endpoint.to_string()
            }),
            "{endpoint:?}"
        );
    }
}

// ── registers against the endpoint ─────────────────────────────────────────

const DEMO: &str = "https://cabinet.tax.gov.ua:9443";
const OTHER: &str = "https://fs.example.net:443";

#[test]
fn registers_of_the_endpoints_kind_pass() {
    let tests = registers(&[
        ("4000000001", FiscalMode::Test),
        ("4000000002", FiscalMode::Test),
    ]);
    let production = registers(&[
        ("4000000001", FiscalMode::Prod),
        ("4000000002", FiscalMode::Prod),
    ]);

    assert_eq!(check(tests, DEMO), Ok(EndpointKind::Test));
    assert_eq!(check(production, OTHER), Ok(EndpointKind::NotTest));
    // A gateway without registers yet has nothing to mismatch.
    assert_eq!(check(Vec::new(), DEMO), Ok(EndpointKind::Test));
    assert_eq!(check(Vec::new(), OTHER), Ok(EndpointKind::NotTest));
}

#[test]
fn a_test_register_is_refused_on_any_endpoint_that_is_not_a_test_one() {
    let list = registers(&[
        ("4000000001", FiscalMode::Test),
        ("4000000002", FiscalMode::Test),
    ]);

    assert_eq!(
        check(list, OTHER),
        Err(EnvironmentError::TestRegisterOnOtherEndpoint {
            fiscal_number: "4000000001".into(),
            endpoint: OTHER.into(),
        })
    );
}

#[test]
fn a_production_register_is_refused_on_a_test_endpoint() {
    for endpoint in [DEMO, "http://127.0.0.1:50051"] {
        let list = registers(&[("4000000007", FiscalMode::Prod)]);
        assert_eq!(
            check(list, endpoint),
            Err(EnvironmentError::ProductionRegisterOnTestEndpoint {
                fiscal_number: "4000000007".into(),
                endpoint: endpoint.into(),
            }),
            "{endpoint}"
        );
    }
}

#[test]
fn a_database_with_registers_of_both_kinds_fits_no_endpoint() {
    let mixed = || {
        registers(&[
            ("4000000001", FiscalMode::Test),
            ("4000000002", FiscalMode::Prod),
        ])
    };

    assert_eq!(
        check(mixed(), DEMO),
        Err(EnvironmentError::ProductionRegisterOnTestEndpoint {
            fiscal_number: "4000000002".into(),
            endpoint: DEMO.into(),
        })
    );
    assert_eq!(
        check(mixed(), OTHER),
        Err(EnvironmentError::TestRegisterOnOtherEndpoint {
            fiscal_number: "4000000001".into(),
            endpoint: OTHER.into(),
        })
    );
}

#[test]
fn an_unreadable_endpoint_is_refused_whatever_the_registers() {
    assert_eq!(
        check(
            registers(&[("4000000001", FiscalMode::Test)]),
            "not an address"
        ),
        Err(EnvironmentError::UnreadableEndpoint {
            endpoint: "not an address".into()
        })
    );
}

// ── at start-up ────────────────────────────────────────────────────────────

async fn add_register(app: &App, fiscal_number: &str, fiscal_mode: FiscalMode) {
    fn_repo::insert(
        app.db(),
        &NewFnConfig {
            fiscal_number: fiscal_number.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode,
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
    .expect("the register");
}

/// Boot with `endpoint`, add the registers, run the supervisor until a short shutdown.
async fn start(dir: &Path, endpoint: &str, list: &[(&str, FiscalMode)]) -> anyhow::Result<()> {
    let cfg = AppConfig::from_toml(&cfg_toml(dir, endpoint)).expect("parse cfg");
    let app = App::boot(cfg).await.expect("boot");
    for (fiscal_number, mode) in list {
        add_register(&app, fiscal_number, *mode).await;
    }
    let shutdown = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    tokio::time::timeout(Duration::from_secs(20), supervisor::run(app, shutdown))
        .await
        .expect("the supervisor must not hang")
}

#[tokio::test]
async fn the_gateway_does_not_start_with_a_test_register_on_another_endpoint() {
    let dir = tempfile::tempdir().expect("tempdir");
    // A documentation address (TEST-NET-3): refused before any connection is attempted.
    let result = start(
        dir.path(),
        "https://203.0.113.7:443",
        &[("4000000001", FiscalMode::Test)],
    )
    .await;

    let error = result.expect_err("must not start").to_string();
    assert!(
        error.contains("4000000001") && error.contains("TEST register"),
        "{error}"
    );
    // Refused before the channel is opened: no connection was attempted, so there is no
    // "DPS unreachable at boot" row — which an attempt to that address would have left.
    assert_eq!(
        audit_rows(
            &dir.path().join("main.db"),
            "SUPERVISOR_DPS_UNREACHABLE_AT_BOOT"
        )
        .await,
        0
    );
    assert_eq!(audit_rows(&dir.path().join("main.db"), MISMATCH).await, 1);
}

#[tokio::test]
async fn the_gateway_does_not_start_with_a_production_register_on_a_test_endpoint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dead = closed_loopback_port().await;

    let result = start(
        dir.path(),
        &format!("http://{dead}"),
        &[("4000000007", FiscalMode::Prod)],
    )
    .await;

    let error = result.expect_err("must not start").to_string();
    assert!(
        error.contains("4000000007") && error.contains("PRODUCTION register"),
        "{error}"
    );
    assert_eq!(audit_rows(&dir.path().join("main.db"), MISMATCH).await, 1);
}

#[tokio::test]
async fn the_gateway_starts_with_test_registers_on_a_test_endpoint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dead = closed_loopback_port().await;

    let result = start(
        dir.path(),
        &format!("http://{dead}"),
        &[
            ("4000000001", FiscalMode::Test),
            ("4000000002", FiscalMode::Test),
        ],
    )
    .await;

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(audit_rows(&dir.path().join("main.db"), MISMATCH).await, 0);
}
