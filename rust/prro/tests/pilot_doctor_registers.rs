//! `prro doctor --registers` — which registers may this key work with?
//!
//! The answer comes from DPS (the signed command `{"Command":"Objects"}`, as WebCheck sends it
//! when a key is added). The network round trip is not driven here; what is pinned is how an
//! answer is turned into the operator's report, and the command line around it.
//!
//! All names, numbers and addresses below are invented.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use prro::doctor::live::{render_registers, DEFAULT_REGISTERS_URL};

/// The shape DPS answered with on 2026-12-06: one object per place of business, each carrying
/// the taxpayer and its registers.
const ANSWER: &str = r#"{"TaxObjects":[
  {"Entity":1,"SingleTax":true,"Name":"Магазин","Address":"М. КИЇВ, ВУЛ. ТЕСТОВА, БУД. 1","Tin":"1234567890","Ipn":"","OrgName":"ТЕСТЕНКО ТЕСТ ТЕСТОВИЧ",
   "TransactionsRegistrars":[{"NumFiscal":4000000002,"NumLocal":2,"Name":"Виїзд","Closed":false}]},
  {"Entity":2,"Name":"Кіоск","Address":"М. КИЇВ, ВУЛ. ТЕСТОВА, БУД. 1-А","Tin":"1234567890","OrgName":"ТЕСТЕНКО ТЕСТ ТЕСТОВИЧ",
   "TransactionsRegistrars":[
     {"NumFiscal":"4000000001","NumLocal":"1","Name":"каса №1","Closed":false},
     {"NumFiscal":"4000000003","NumLocal":"3","Name":"стара каса","Closed":true}]}
]}"#;

#[test]
fn an_answer_becomes_the_taxpayer_and_the_registers_with_closed_ones_marked() {
    assert_eq!(
        render_registers(ANSWER),
        [
            "[INFO] taxpayer / places of business:",
            "  1234567890  ТЕСТЕНКО ТЕСТ ТЕСТОВИЧ  М. КИЇВ, ВУЛ. ТЕСТОВА, БУД. 1",
            "  1234567890  ТЕСТЕНКО ТЕСТ ТЕСТОВИЧ  М. КИЇВ, ВУЛ. ТЕСТОВА, БУД. 1-А",
            "[INFO] registers available to this key: 3 (2 open)",
            "  4000000002  Виїзд  (local number 2)",
            "  4000000001  каса №1  (local number 1)",
            "  4000000003  стара каса  (local number 3)  [CLOSED]",
        ]
    );
}

#[test]
fn the_older_flat_list_shape_is_read_the_same_way() {
    // The shape WebCheck's own code expects: a flat array, taxpayer first, registers after.
    let flat = r#"[{"Entity":true,"OrgName":"ТОВ ТЕСТ","Tin":"12345678","Ipn":"123456789012","Address":"м. Київ"},
                   {"NumFiscal":"4000000001","Name":"Каса №1","Closed":false},
                   {"NumFiscal":"4000000002","Name":"","Closed":true}]"#;

    assert_eq!(
        render_registers(flat),
        [
            "[INFO] taxpayer / places of business:",
            "  12345678  ТОВ ТЕСТ  м. Київ",
            "[INFO] registers available to this key: 2 (1 open)",
            "  4000000001  Каса №1",
            "  4000000002    [CLOSED]",
        ]
    );
}

#[test]
fn registers_without_a_taxpayer_block_are_still_listed() {
    let only = r#"[{"NumFiscal":"4000000001","Name":"Каса"}]"#;

    assert_eq!(
        render_registers(only),
        [
            "[INFO] registers available to this key: 1 (1 open)",
            "  4000000001  Каса"
        ]
    );
}

#[test]
fn an_answer_that_names_nothing_or_is_not_json_is_shown_not_hidden() {
    let empty = render_registers(r#"{"TaxObjects":[]}"#);
    assert_eq!(empty.len(), 1);
    assert!(
        empty[0]
            .starts_with("[WARN] registers: DPS answered, but named no register and no taxpayer:"),
        "{empty:?}"
    );
    assert!(empty[0].contains("TaxObjects"), "{empty:?}");

    let refused = render_registers("Помилка перевірки підпису");
    assert_eq!(
        refused,
        ["[FAIL] registers: the DPS answer is not JSON: Помилка перевірки підпису"]
    );

    // A byte-order mark and surrounding whitespace do not turn JSON into "not JSON".
    let with_bom = format!(
        "\u{feff}  {}\n",
        r#"[{"NumFiscal":"4000000001","Name":"Каса"}]"#
    );
    assert_eq!(render_registers(&with_bom).len(), 2);
}

#[test]
fn the_query_goes_where_webcheck_sends_it() {
    assert_eq!(DEFAULT_REGISTERS_URL, "http://fs.tax.gov.ua:8609/fs/cmd");
}

// ── the command line ─────────────────────────────────────────────────────────────────────────

fn prro(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .env("RUST_LOG", "error")
        .env_remove("PRRO_LIVE_DPS_JKS_PATH")
        .env_remove("PRRO_LIVE_DPS_JKS_PASS")
        .output()
        .expect("the prro binary must start")
}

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

#[test]
fn registers_without_a_key_in_the_environment_is_refused_and_says_which_variable() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_config(dir.path());

    let out = prro(&["doctor", "--config", cfg.to_str().unwrap(), "--registers"]);

    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("PRRO_LIVE_DPS_JKS_PATH not set (required for --registers)"),
        "{stderr}"
    );
    // It got as far as the registers section — the flag is wired, not ignored.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("== prro doctor --registers (http://fs.tax.gov.ua:8609/fs/cmd) =="),
        "{stdout}"
    );
}

#[test]
fn registers_and_live_cannot_be_asked_for_together() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_config(dir.path());

    let out = prro(&[
        "doctor",
        "--config",
        cfg.to_str().unwrap(),
        "--registers",
        "--live",
        "--fn",
        "4000000001",
    ]);

    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot be used with"));
}

#[test]
fn a_plain_doctor_run_is_untouched_by_the_new_flag() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_config(dir.path());

    let out = prro(&["doctor", "--config", cfg.to_str().unwrap()]);

    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("== ALL LOCAL CHECKS PASSED =="), "{stdout}");
    assert!(!stdout.contains("--registers"), "{stdout}");
}

// ── empty fields in the answer ───────────────────────────────────────────────────────────────

#[test]
fn an_empty_string_is_an_absent_field_not_a_value() {
    // DPS sends `"Ipn":""`, `"OrgName":""` and the like for what it does not know.
    let answer = r#"[
      {"Tin":"1234567890","OrgName":"","Name":"Магазин на розі","Address":"  "},
      {"Tin":"","OrgName":"Ніхто"},
      {"NumFiscal":"","Name":"без номера"},
      {"NumFiscal":"4000000001","Name":"  ","NumLocal":""}
    ]"#;

    assert_eq!(
        render_registers(answer),
        [
            "[INFO] taxpayer / places of business:",
            // The empty OrgName does not hide the Name; the blank address adds nothing.
            "  1234567890  Магазин на розі",
            "[INFO] registers available to this key: 1 (1 open)",
            // No name, no local number: just the register.
            "  4000000001",
        ]
    );
}

// ── the request itself ───────────────────────────────────────────────────────────────────────

mod request {
    use prro::doctor::live::{post_signed_command, MAX_ANSWER_BYTES};
    use wiremock::matchers::{body_bytes, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn the_signed_command_is_posted_as_octets_and_the_answer_comes_back_as_text() {
        let dps = MockServer::start().await;
        let signed = vec![0x30, 0x82, 0x01, 0x02, 0xFF, 0x00, 0x7B];
        Mock::given(method("POST"))
            .and(path("/fs/cmd"))
            .and(header("Content-Type", "application/octet-stream"))
            .and(body_bytes(signed.clone()))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"[{"NumFiscal":"4000000001","Name":"Каса"}]"#),
            )
            .expect(1)
            .mount(&dps)
            .await;

        let answer = post_signed_command(&format!("{}/fs/cmd", dps.uri()), signed)
            .await
            .expect("answer");

        assert_eq!(answer, r#"[{"NumFiscal":"4000000001","Name":"Каса"}]"#);
    }

    #[tokio::test]
    async fn an_answer_is_read_up_to_the_limit_and_no_further() {
        let dps = MockServer::start().await;
        let limit = usize::try_from(MAX_ANSWER_BYTES).unwrap();
        assert_eq!(limit, 4 * 1024 * 1024);
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; limit + 1000]))
            .mount(&dps)
            .await;

        let answer = post_signed_command(&dps.uri(), vec![1, 2, 3])
            .await
            .expect("answer");

        assert_eq!(answer.len(), limit);
    }

    #[tokio::test]
    async fn a_refusal_or_a_dead_address_is_an_error_not_an_empty_answer() {
        let dps = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&dps)
            .await;

        let err = post_signed_command(&dps.uri(), vec![1]).await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("DPS did not answer the command:"),
            "{err}"
        );

        // Nothing listens here.
        let err = post_signed_command("http://127.0.0.1:1/fs/cmd", vec![1])
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("DPS did not answer the command:"),
            "{err}"
        );
    }
}
