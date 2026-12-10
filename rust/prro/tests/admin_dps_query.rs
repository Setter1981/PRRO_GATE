//! `prro admin dps-query` — the command API questions an operator can put, the demo rule over a
//! register's configuration, and the command line. Nothing here reaches the real tax service:
//! the command line is pointed at a local server that must stay silent.
//!
//! All names and numbers below are invented.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;

use async_trait::async_trait;
use prro::admin::{self, AdminError, DpsQuery};
use prro::config::AppConfig;
use prro::db::models::enums::FiscalMode;
use prro::transports::dps_cmd::{CmdOutcome, CommandApiAccess, DpsCommand, DpsCommandClient};
use serde_json::json;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

const FN: u64 = 4_000_000_001;

/// Records every command and answers each with `{}`.
#[derive(Default)]
struct Recorder {
    sent: Mutex<Vec<DpsCommand>>,
}

#[async_trait]
impl DpsCommandClient for Recorder {
    async fn send(&self, command: &DpsCommand) -> CmdOutcome<Vec<u8>> {
        self.sent.lock().unwrap().push(command.clone());
        CmdOutcome::Ok(b"{}".to_vec())
    }
}

#[tokio::test]
async fn every_query_is_the_command_it_names_about_the_register() {
    let cases = [
        (
            DpsQuery::State {
                offline_session_id: Some(7),
                offline_seed: None,
            },
            DpsCommand::TransactionsRegistrarState {
                num_fiscal: FN,
                offline_session_id: Some(7),
                offline_seed: None,
            },
        ),
        (
            DpsQuery::Doc { local: 57 },
            DpsCommand::DocumentInfoByLocalNum {
                num_fiscal: FN,
                num_local: 57,
            },
        ),
        (
            DpsQuery::Docs {
                shift_id: Some("987654".into()),
                open_shift_fiscal_num: None,
            },
            DpsCommand::Documents {
                num_fiscal: FN,
                shift_id: Some("987654".into()),
                open_shift_fiscal_num: None,
            },
        ),
        (
            DpsQuery::Shifts {
                from: "2026-12-01T00:00:00.000+02:00".into(),
                to: "2026-12-10T00:00:00.000+02:00".into(),
            },
            DpsCommand::Shifts {
                num_fiscal: FN,
                from: "2026-12-01T00:00:00.000+02:00".into(),
                to: "2026-12-10T00:00:00.000+02:00".into(),
            },
        ),
        (
            DpsQuery::Totals,
            DpsCommand::LastShiftTotals { num_fiscal: FN },
        ),
        (DpsQuery::ServerTime, DpsCommand::ServerState),
        (DpsQuery::Objects, DpsCommand::Objects),
        (DpsQuery::Operators, DpsCommand::Operators),
    ];
    for (query, command) in cases {
        let client = Recorder::default();

        let outcome = admin::dps_query(&client, FN, &query).await;

        assert_eq!(outcome, CmdOutcome::Ok(json!({})), "{query:?}");
        assert_eq!(*client.sent.lock().unwrap(), [command], "{query:?}");
    }
}

#[tokio::test]
async fn the_typed_answer_comes_back_as_json() {
    struct Answers;
    #[async_trait]
    impl DpsCommandClient for Answers {
        async fn send(&self, _: &DpsCommand) -> CmdOutcome<Vec<u8>> {
            CmdOutcome::Ok(
                br#"{"NumFiscal":"1234567890123","DocClass":0,"CheckDocType":0,"Unknown":1}"#
                    .to_vec(),
            )
        }
    }

    let outcome = admin::dps_query(&Answers, FN, &DpsQuery::Doc { local: 57 }).await;

    assert_eq!(
        outcome.to_json(),
        json!({"outcome": "ok", "answer": {"NumFiscal": "1234567890123", "DocClass": 0, "CheckDocType": 0}})
    );
}

// ── the demo rule over a register's configuration ────────────────────────────────────────────

fn supervisor(endpoint: Option<&str>) -> prro::config::SupervisorCfg {
    let section = match endpoint {
        Some(e) => {
            format!("[supervisor]\nenabled = true\n\n[supervisor.dps]\nendpoint = \"{e}\"\n")
        }
        None => String::new(),
    };
    AppConfig::from_toml(&format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"x.db\"\n\
         secure_db_path = \"x.db_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n\n\
         {section}"
    ))
    .unwrap()
    .supervisor
}

fn registers() -> Vec<(String, FiscalMode)> {
    vec![
        ("4000000001".to_string(), FiscalMode::Prod),
        ("4000000009".to_string(), FiscalMode::Test),
    ]
}

#[test]
fn a_registers_access_follows_its_mode_and_the_address_the_service_gives_it() {
    // A production gateway: the production register is asked; the test one — on the demo
    // server by the routing — is not.
    let cfg = supervisor(Some("https://fs.example.test:8443"));
    assert_eq!(
        admin::register_command_access(&cfg, &registers(), "4000000001").unwrap(),
        CommandApiAccess::Production
    );
    assert_eq!(
        admin::register_command_access(&cfg, &registers(), "4000000009").unwrap(),
        CommandApiAccess::Demo
    );

    // No fiscal address at all: the mode decides.
    let cfg = supervisor(None);
    assert_eq!(
        admin::register_command_access(&cfg, &registers(), "4000000009").unwrap(),
        CommandApiAccess::Demo
    );
    assert_eq!(
        admin::register_command_access(&cfg, &registers(), "4000000001").unwrap(),
        CommandApiAccess::Production
    );

    // A register this gateway does not have.
    assert!(matches!(
        admin::register_command_access(&cfg, &registers(), "4000000002"),
        Err(AdminError::FiscalNumberNotInConfig(f)) if f == "4000000002"
    ));
}

// ── the command line ─────────────────────────────────────────────────────────────────────────

fn write_config(dir: &Path) -> PathBuf {
    let slashes = |p: PathBuf| p.display().to_string().replace('\\', "/");
    let cfg = dir.join("prro.toml");
    std::fs::write(
        &cfg,
        format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\nsecure_db_path = \"{}\"\n\n\
             [admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n",
            slashes(dir.join("main.db")),
            slashes(dir.join("secure.db")),
        ),
    )
    .unwrap();
    cfg
}

async fn add_register(dir: &Path, fiscal_number: &str, mode: &str) {
    let pool = prro::db::open_pool(&dir.join("main.db")).await.unwrap();
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', ?)",
    )
    .bind(fiscal_number)
    .bind(mode)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
}

async fn prro(args: Vec<String>) -> Output {
    tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_prro"))
            .args(&args)
            .env("RUST_LOG", "error")
            .output()
            .expect("the prro binary must start")
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_register_prints_the_demo_explanation_sends_nothing_and_exits_0() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_config(dir.path());
    add_register(dir.path(), "4000000009", "test").await;
    // Where the command would go, were it sent.
    let dps = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&dps)
        .await;

    for query in [["state"].as_slice(), &["doc", "--local", "5"], &["objects"]] {
        let mut args: Vec<String> = [
            "admin",
            "dps-query",
            "--config",
            cfg.to_str().unwrap(),
            "--fn",
            "4000000009",
            "--url",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.push(format!("{}/fs/cmd", dps.uri()));
        args.extend(query.iter().map(|s| s.to_string()));

        let out = prro(args).await;

        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{query:?}: {stdout} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let printed: serde_json::Value = serde_json::from_str(&stdout).expect("JSON on stdout");
        assert_eq!(
            printed,
            json!({
                "outcome": "not_supported_in_demo",
                "text": "у демо-режимі не підтримується: демо-сервер ДПС не надає командного API"
            }),
            "{query:?}"
        );
    }
    assert!(
        dps.received_requests().await.unwrap().is_empty(),
        "nothing may be sent for a test register"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_register_the_gateway_does_not_have_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_config(dir.path());
    add_register(dir.path(), "4000000009", "test").await;

    let out = prro(
        [
            "admin",
            "dps-query",
            "--config",
            cfg.to_str().unwrap(),
            "--fn",
            "4000000002",
            "totals",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
    )
    .await;

    assert_eq!(out.status.code(), Some(64));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("prro admin dps-query:"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
}

#[test]
fn the_exit_code_says_answered_unreadable_or_retry() {
    let code = |outcome: CmdOutcome<()>| admin::dps_query_exit_code(&outcome);
    // The tax service answered (or, for a demo register, nothing was to be asked).
    assert_eq!(code(CmdOutcome::Ok(())), 0);
    assert_eq!(code(CmdOutcome::NotFound), 0);
    assert_eq!(code(CmdOutcome::NotRegistered("x".into())), 0);
    assert_eq!(code(CmdOutcome::NotSupportedInDemo), 0);
    // EX_DATAERR: an answer this command cannot be read from.
    assert_eq!(code(CmdOutcome::Decode("x".into())), 65);
    // EX_TEMPFAIL: not asked, or an unexpected status — retry later.
    assert_eq!(code(CmdOutcome::Transport("x".into())), 75);
    assert_eq!(
        code(CmdOutcome::Http {
            status: 500,
            text: "x".into()
        }),
        75
    );
}
