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
use prro::runtime::environment_guard::{
    check, demo_endpoint, endpoint_kind, route, EndpointKind, EnvironmentError, Routing,
};
use prro::runtime::supervisor;
use prro::App;
use sqlx::Row;

const MISMATCH: &str = "SUPERVISOR_ENVIRONMENT_MISMATCH";

/// Reserve a loopback port and release it: nothing listens there afterwards.
/// A loopback address where nothing listens, for the rest of this test process.
///
/// The former helper bound a listener and dropped it, leaving the port free: under load another
/// process could take it and start listening, so the "unreachable" tax service answered and the
/// boot did not record the outage (a CI flake, 2026-12-10). The port is now held by a socket that
/// is bound (no `SO_REUSEADDR`, so no one else can bind it) and never listens: a connect to it is
/// refused for the whole test.
async fn closed_loopback_port() -> SocketAddr {
    let socket = tokio::net::TcpSocket::new_v4().expect("socket");
    socket
        .bind("127.0.0.1:0".parse().expect("addr"))
        .expect("bind ephemeral port");
    let addr = socket.local_addr().expect("local_addr");
    // Held, never listening, until the test process exits.
    std::mem::forget(socket);
    addr
}

fn slashes(p: &Path) -> String {
    // TOML basic strings treat `\` as an escape — normalise for the windows-msvc leg.
    p.display().to_string().replace('\\', "/")
}

fn cfg_toml_routed(dir: &Path, endpoint: &str, test_endpoint: Option<&str>) -> String {
    let test_line = test_endpoint
        .map(|t| format!("test_endpoint = \"{t}\"\n"))
        .unwrap_or_default();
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
{test_line}request_timeout_seconds = 2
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
    start_routed(dir, endpoint, None, list).await
}

/// As [`start`], with an address for the TEST registers.
async fn start_routed(
    dir: &Path,
    endpoint: &str,
    test_endpoint: Option<&str>,
    list: &[(&str, FiscalMode)],
) -> anyhow::Result<()> {
    let cfg =
        AppConfig::from_toml(&cfg_toml_routed(dir, endpoint, test_endpoint)).expect("parse cfg");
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

/// A production-like address nothing answers at: a name that never resolves (RFC 6761).
const PRODUCTION_LIKE: &str = "https://fiscal.prod.invalid:443";

/// The addresses of the "DPS unreachable at boot" rows — one per channel that was opened.
async fn unreachable_endpoints(db: &Path) -> Vec<String> {
    let pool = prro::db::open_pool_no_migrate(db).await.expect("open");
    let payloads: Vec<String> = sqlx::query_scalar(
        "SELECT event_payload_json FROM audit_log \
         WHERE event_type = 'SUPERVISOR_DPS_UNREACHABLE_AT_BOOT' ORDER BY audit_id",
    )
    .fetch_all(&pool)
    .await
    .expect("rows");
    pool.close().await;
    payloads
        .iter()
        .map(|p| {
            serde_json::from_str::<serde_json::Value>(p).expect("json")["endpoint"]
                .as_str()
                .expect("endpoint")
                .to_string()
        })
        .collect()
}

#[tokio::test]
async fn a_test_register_beside_a_production_address_starts_and_talks_to_its_own_test_address() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dead = closed_loopback_port().await;
    let test_address = format!("http://{dead}");

    let result = start_routed(
        dir.path(),
        PRODUCTION_LIKE,
        Some(&test_address),
        &[
            ("4000000001", FiscalMode::Test),
            ("4000000007", FiscalMode::Prod),
        ],
    )
    .await;

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(audit_rows(&dir.path().join("main.db"), MISMATCH).await, 0);
    // Two channels were opened - the main one and the test registers' own - and neither
    // address answers here.
    assert_eq!(
        unreachable_endpoints(&dir.path().join("main.db")).await,
        vec![PRODUCTION_LIKE.to_string(), test_address]
    );
}

#[tokio::test]
async fn registers_of_one_kind_open_one_channel() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dead = closed_loopback_port().await;
    let address = format!("http://{dead}");

    // Test registers on a test address, with the same address named for test registers.
    let result = start_routed(
        dir.path(),
        &address,
        Some(&address),
        &[("4000000001", FiscalMode::Test)],
    )
    .await;

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        unreachable_endpoints(&dir.path().join("main.db")).await,
        vec![address]
    );
}

#[tokio::test]
async fn test_registers_on_a_local_address_stay_on_it_without_being_told() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dead = closed_loopback_port().await;
    let address = format!("http://{dead}");

    // No address for test registers is configured: the main one is a test address, so
    // they use it - one channel, and not one to the demo server.
    let result = start(dir.path(), &address, &[("4000000001", FiscalMode::Test)]).await;

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        unreachable_endpoints(&dir.path().join("main.db")).await,
        vec![address]
    );
}

#[tokio::test]
async fn the_gateway_does_not_start_when_the_address_for_test_registers_is_not_a_test_one() {
    let dir = tempfile::tempdir().expect("tempdir");

    let result = start_routed(
        dir.path(),
        PRODUCTION_LIKE,
        // A documentation address (TEST-NET-3): refused before any connection is attempted.
        Some("https://203.0.113.7:443"),
        &[("4000000001", FiscalMode::Test)],
    )
    .await;

    let error = result.expect_err("must not start").to_string();
    assert!(
        error.contains("203.0.113.7") && error.contains("TEST registers"),
        "{error}"
    );
    assert_eq!(audit_rows(&dir.path().join("main.db"), MISMATCH).await, 1);
    // Refused before any channel is opened.
    assert!(unreachable_endpoints(&dir.path().join("main.db"))
        .await
        .is_empty());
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

// ── an address per register ─────────────────────────────────────────────────

fn test_route(routing: &Routing) -> Option<(&str, Vec<&str>)> {
    routing
        .test_route
        .as_ref()
        .map(|(endpoint, list)| (endpoint.as_str(), list.iter().map(String::as_str).collect()))
}

#[test]
fn registers_that_share_the_main_address_need_no_route_of_their_own() {
    // Production registers on a production address.
    let production = route(registers(&[("4000000007", FiscalMode::Prod)]), OTHER, None).unwrap();
    assert_eq!(production.test_route, None);
    // Test registers on a test address: a test-only gateway, as before.
    let tests = route(registers(&[("4000000001", FiscalMode::Test)]), DEMO, None).unwrap();
    assert_eq!(tests.test_route, None);
    // … whichever test address it is: a local one is NOT swapped for the demo server.
    let local = route(
        registers(&[("4000000001", FiscalMode::Test)]),
        "http://127.0.0.1:50051",
        None,
    )
    .unwrap();
    assert_eq!(local.test_route, None);
    // No registers at all.
    assert_eq!(route(registers(&[]), OTHER, None).unwrap().test_route, None);
}

#[test]
fn a_test_register_beside_a_production_address_goes_to_the_demo_server() {
    let routing = route(
        registers(&[
            ("4000000001", FiscalMode::Test),
            ("4000000007", FiscalMode::Prod),
            ("4000000002", FiscalMode::Test),
        ]),
        OTHER,
        None,
    )
    .unwrap();

    assert_eq!(demo_endpoint(), DEMO);
    assert_eq!(
        test_route(&routing),
        Some((DEMO, vec!["4000000001", "4000000002"]))
    );
    // A gateway with ONLY test registers and a production address: the same.
    let only_tests = route(registers(&[("4000000001", FiscalMode::Test)]), OTHER, None).unwrap();
    assert_eq!(test_route(&only_tests), Some((DEMO, vec!["4000000001"])));
}

#[test]
fn a_configured_address_for_test_registers_is_the_one_used() {
    let local = "http://127.0.0.1:50051";
    let routing = route(
        registers(&[
            ("4000000001", FiscalMode::Test),
            ("4000000007", FiscalMode::Prod),
        ]),
        OTHER,
        Some(&format!("  {local}  ")),
    )
    .unwrap();
    assert_eq!(test_route(&routing), Some((local, vec!["4000000001"])));

    // The same address as the main one is no second route …
    let same = route(
        registers(&[("4000000001", FiscalMode::Test)]),
        local,
        Some(local),
    )
    .unwrap();
    assert_eq!(same.test_route, None);
    // … and a blank one is as good as none.
    let blank = route(
        registers(&[("4000000001", FiscalMode::Test)]),
        DEMO,
        Some("   "),
    )
    .unwrap();
    assert_eq!(blank.test_route, None);
    // A test-only gateway on the demo server with a local address for tests: the local one.
    let moved = route(
        registers(&[("4000000001", FiscalMode::Test)]),
        DEMO,
        Some(local),
    )
    .unwrap();
    assert_eq!(test_route(&moved), Some((local, vec!["4000000001"])));
}

#[test]
fn the_address_for_test_registers_must_be_a_test_one_even_before_there_is_a_test_register() {
    for list in [
        registers(&[]),
        registers(&[("4000000007", FiscalMode::Prod)]),
        registers(&[("4000000001", FiscalMode::Test)]),
    ] {
        assert_eq!(
            route(list, OTHER, Some(OTHER)),
            Err(EnvironmentError::TestEndpointNotTest {
                endpoint: OTHER.to_string()
            })
        );
    }
    assert!(matches!(
        route(registers(&[]), OTHER, Some("not an address at all")),
        Err(EnvironmentError::UnreadableEndpoint { .. })
    ));
}

#[test]
fn a_production_register_never_talks_to_a_test_address() {
    for main in [DEMO, "http://127.0.0.1:50051"] {
        // … whatever is configured for the test registers.
        for test_endpoint in [None, Some("http://127.0.0.1:50052")] {
            assert_eq!(
                route(
                    registers(&[
                        ("4000000001", FiscalMode::Test),
                        ("4000000007", FiscalMode::Prod)
                    ]),
                    main,
                    test_endpoint,
                ),
                Err(EnvironmentError::ProductionRegisterOnTestEndpoint {
                    fiscal_number: "4000000007".to_string(),
                    endpoint: main.to_string(),
                }),
                "{main} {test_endpoint:?}"
            );
        }
    }
}

#[test]
fn the_address_for_test_registers_is_read_from_the_config_trimmed_and_blank_is_none() {
    let dir = tempfile::tempdir().expect("tempdir");
    let read = |test_endpoint: Option<&str>| {
        AppConfig::from_toml(&cfg_toml_routed(dir.path(), DEMO, test_endpoint))
            .expect("parse cfg")
            .supervisor
            .dps_test_endpoint()
    };
    assert_eq!(read(None), None);
    assert_eq!(read(Some("   ")), None);
    assert_eq!(
        read(Some("  http://127.0.0.1:50051 ")),
        Some("http://127.0.0.1:50051".to_string())
    );
}
