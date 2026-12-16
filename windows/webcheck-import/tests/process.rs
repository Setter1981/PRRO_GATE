//! The REAL tool binary against a stand-in gateway PROGRAM (`src/bin/gateway-stand-in.rs`): the
//! password reaches the gateway on its standard input and nowhere else — not its command line,
//! not its environment, not a line the tool prints; the gateway's own words (which name the key
//! file) are never relayed; the token line is found after a log line; a gateway that gives no
//! outcome, or an exit code that does not belong to its token, stops the import.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::*;
use prro_webcheck_import::gateway::{parse_answer, Answer, GatewayError, Outcome};

const TOOL: &str = env!("CARGO_BIN_EXE_prro-webcheck-import");
const STAND_IN: &str = env!("CARGO_BIN_EXE_gateway-stand-in");

/// One call the stand-in recorded.
#[derive(Debug)]
struct Call {
    args: Vec<String>,
    stdin: Vec<u8>,
    env: Vec<String>,
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn calls(record: &Path) -> Vec<Call> {
    let text = std::fs::read_to_string(record).unwrap_or_default();
    text.lines()
        .map(|line| {
            let field = |name: &str| {
                line.split(' ')
                    .find_map(|w| w.strip_prefix(&format!("{name}=")))
                    .map(unhex)
                    .unwrap()
            };
            let split = |bytes: Vec<u8>| {
                String::from_utf8(bytes)
                    .unwrap()
                    .split('\u{1f}')
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            };
            Call {
                args: split(field("args")),
                stdin: field("stdin"),
                env: split(field("env")),
            }
        })
        .collect()
}

/// The tool, run on `pc`'s WebCheck register `WC` → gateway register `FN`, the stand-in as the
/// gateway answering by `answers` (lines `<inn> <exit> <token ...>`), `extra` arguments added.
fn tool(pc: &Pc, answers: &str, extra: &[&str]) -> (Output, Vec<Call>) {
    let record = pc.dir.path().join("stand-in.record");
    let answers_file = pc.dir.path().join("stand-in.answers");
    std::fs::write(&answers_file, answers).unwrap();
    let out = Command::new(TOOL)
        .arg("--gateway")
        .arg(STAND_IN)
        .args(["--config", "prro.toml", "--fn", FN, "--webcheck-dir"])
        .arg(pc.webcheck())
        .args(["--webcheck-fn", WC])
        .args(extra)
        .env("STAND_IN_RECORD", &record)
        .env("STAND_IN_ANSWERS", &answers_file)
        .output()
        .expect("the tool must start");
    (out, calls(&record))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn the_password_reaches_the_gateway_on_its_stdin_only() {
    let pc = Pc::new();
    pc.two_cashiers();

    let (out, calls) = tool(&pc, "", &[]);

    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert_eq!(calls.len(), 2, "{calls:?}");
    for (call, (inn, name, pw, key)) in calls.iter().zip([
        (IVAN, IVAN_NAME, IVAN_PW, pc.key("ivan.jks")),
        (PETRO, PETRO_NAME, PETRO_PW, pc.key("petro.jks")),
    ]) {
        // On stdin: the password, one line.
        assert_eq!(call.stdin, format!("{pw}\n").as_bytes());
        // On the command line: the generic entrance, the cashier, the key path — no password.
        let key = key.display().to_string();
        assert_eq!(
            call.args,
            vec![
                "admin",
                "add-operator",
                "--config",
                "prro.toml",
                "--fn",
                FN,
                "--inn",
                inn,
                "--name",
                name,
                "--key-path",
                key.as_str(),
                "--if-absent",
                "--outcome-codes",
                "--test-register-only",
            ]
        );
        for secret in [pw.to_string(), stored(pw)] {
            assert!(
                !call.args.iter().any(|a| a.contains(&secret)),
                "the password on the command line: {:?}",
                call.args
            );
            assert!(
                !call.env.iter().any(|v| v.contains(&secret)),
                "the password in the environment"
            );
        }
    }
    // What the tool printed: the report — no password, no full tax number, no key path (the
    // stand-in's stderr named the key file: never relayed).
    assert!(stdout.contains("imported 2, already on the gateway 0, skipped 0, left out 0"));
    assert_no_secrets(
        &[("stdout", &stdout), ("stderr", &stderr)],
        &[IVAN_PW, PETRO_PW],
        &[IVAN, PETRO],
    );
    for printed in [&stdout, &stderr] {
        assert!(!printed.contains("ivan.jks") && !printed.contains("petro.jks"));
        assert!(!printed.contains("key opened from"), "{printed}");
    }
}

/// The error path: the gateway says the key does not open with WebCheck's password. Neither the
/// tool's output nor what the gateway was given outside its stdin carries a password (as
/// typed or as stored) or a full tax number.
#[test]
fn a_key_that_does_not_open_shows_no_password_and_no_full_tax_number_anywhere() {
    let pc = Pc::new();
    pc.two_cashiers();
    let answers = format!("{PETRO} 83 KEY_DOES_NOT_OPEN reason=WrongPassword\n");

    let (out, calls) = tool(&pc, &answers, &[]);

    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert!(stdout.contains(&format!(
        "  skipped       {PETRO_NAME} (…7654): key file exists, but the key does not open with \
         the password WebCheck holds"
    )));
    assert_no_secrets(
        &[("stdout", &stdout), ("stderr", &stderr)],
        &[IVAN_PW, PETRO_PW],
        &[IVAN, PETRO],
    );
    for call in &calls {
        let outside_stdin = format!("{:?} {:?}", call.args, call.env);
        assert_no_secrets(&[("argv/env", &outside_stdin)], &[IVAN_PW, PETRO_PW], &[]);
    }
}

/// The real binary, a register whose database is not in WebCheck's DB folder: refused by its
/// number, nothing else found there named, the gateway never asked.
#[test]
fn the_binary_refuses_a_missing_database_by_its_register_without_listing_the_folder() {
    let pc = Pc::new();
    write_register(
        &pc.webcheck(),
        WC_OTHER,
        &[Row::new(OLENA_NAME, &pc.key("olena.jks"), OLENA_PW, OLENA)],
    );

    let (out, calls) = tool(&pc, "", &[]);

    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(66), "{stdout}{stderr}");
    assert!(
        stderr.contains(&format!(
            "prro-webcheck-import: WebCheck has no database of register {WC} in"
        )),
        "{stderr}"
    );
    assert!(!stderr.contains(WC_OTHER) && !stdout.contains(WC_OTHER));
    assert!(calls.is_empty(), "the gateway is never asked");
}

#[test]
fn a_dry_run_asks_the_gateway_for_a_dry_run() {
    let pc = Pc::new();
    pc.two_cashiers();
    let answers = format!(
        "{IVAN} 0 WOULD_REGISTER valid_to=2049-12-31\n{PETRO} 0 WOULD_REGISTER certificate=from-ca\n"
    );

    let (out, calls) = tool(&pc, &answers, &["--dry-run"]);

    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", text(&out.stderr));
    assert!(calls
        .iter()
        .all(|c| c.args.iter().any(|a| a == "--dry-run")));
    assert!(stdout.contains("would import 2, already on the gateway 0, skipped 0, left out 0"));
}

#[test]
fn the_gateways_refusals_come_back_as_the_imports_skips() {
    let pc = Pc::new();
    pc.two_cashiers();
    let answers = format!(
        "{IVAN} 85 KEY_OF_ANOTHER_PERSON holder_last4=7666\n{PETRO} 84 CERTIFICATE_EXPIRED \
         valid_to=2023-11-14\n"
    );

    let (out, _) = tool(&pc, &answers, &[]);

    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(65), "{stdout}{}", text(&out.stderr));
    assert!(stdout.contains(&format!(
        "  skipped       {IVAN_NAME} (…7321): the key's certificate is issued to another person \
         (tax number …7666), not to this cashier"
    )));
    assert!(stdout.contains(&format!(
        "  skipped       {PETRO_NAME} (…7654): key file exists and opens, but its certificate \
         expired on 2023-11-14"
    )));
}

#[test]
fn a_gateway_without_outcome_codes_stops_the_import_69() {
    let pc = Pc::new();
    pc.two_cashiers();

    let (out, calls) = tool(&pc, &format!("{IVAN} 2 NO_TOKEN\n"), &[]);

    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(69), "{stderr}");
    assert!(
        stderr.contains("without an outcome line (exit code 2)"),
        "{stderr}"
    );
    assert_eq!(calls.len(), 1, "nothing more is asked");
}

#[test]
fn an_exit_code_that_does_not_belong_to_the_token_is_not_trusted() {
    let pc = Pc::new();
    pc.two_cashiers();

    let (out, calls) = tool(&pc, &format!("{IVAN} 0 KEY_FILE_MISSING\n"), &[]);

    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(69), "{stderr}");
    assert!(
        stderr.contains("KEY_FILE_MISSING with exit code 0"),
        "{stderr}"
    );
    assert_eq!(calls.len(), 1);
}

#[test]
fn a_gateway_program_that_is_not_there_stops_the_import_69() {
    let pc = Pc::new();
    pc.two_cashiers();

    let out = Command::new(TOOL)
        .arg("--gateway")
        .arg(pc.dir.path().join("no-such-prro.exe"))
        .args(["--config", "prro.toml", "--fn", FN, "--webcheck-dir"])
        .arg(pc.webcheck())
        .args(["--webcheck-fn", WC])
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(69), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("the gateway program did not start"));
}

#[test]
fn the_command_line_is_checked_before_anything_is_read() {
    let out = Command::new(TOOL)
        .args(["--fn", FN, "--webcheck-fn", WC])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("--gateway is required"));

    let out = Command::new(TOOL).arg("--password").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("unexpected argument --password"));

    let out = Command::new(TOOL).arg("--help").output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(text(&out.stdout).contains("usage: prro-webcheck-import"));
}

// ── the token line ─────────────────────────────────────────────────────────────────────────

#[test]
fn the_token_line_is_read_after_a_log_line_with_its_fields() {
    let answer = parse_answer(
        "2026-12-15T09:00:00Z  INFO prro: migrations applied\n\
         ADD_OPERATOR_OUTCOME REGISTERED valid_to=2049-12-31 certificate=fetched service=running\n\
         ADMIN_OPERATOR_REGISTERED OK fiscal_number=4000000001\n",
        Some(0),
    );
    assert_eq!(
        answer,
        Ok(Answer {
            outcome: Outcome::Registered {
                valid_to: Some("2049-12-31".into())
            },
            service_running: true,
        })
    );
    for (line, code, outcome) in [
        (
            "ALREADY_SAME_KEY valid_to=2049-12-31",
            0,
            Outcome::AlreadySameKey,
        ),
        ("ALREADY_REGISTERED", 80, Outcome::AlreadyRegistered),
        ("ALREADY_OTHER_KEY", 81, Outcome::AlreadyOtherKey),
        ("KEY_FILE_MISSING", 82, Outcome::KeyFileMissing),
        (
            "KEY_DOES_NOT_OPEN reason=WrongPassword",
            83,
            Outcome::KeyDoesNotOpen,
        ),
        (
            "KEY_OF_ANOTHER_PERSON holder_last4=7666",
            85,
            Outcome::KeyOfAnotherPerson {
                holder_last4: "7666".into(),
            },
        ),
        ("NO_CERTIFICATE", 86, Outcome::NoCertificate),
        ("REGISTER_UNKNOWN", 87, Outcome::RegisterUnknown),
        ("REGISTER_NOT_TEST", 88, Outcome::RegisterNotTest),
        ("INVALID_INPUT", 64, Outcome::InvalidInput),
        ("FAILED", 70, Outcome::Failed),
    ] {
        assert_eq!(
            parse_answer(&format!("ADD_OPERATOR_OUTCOME {line}\n"), Some(code)),
            Ok(Answer {
                outcome,
                service_running: false
            }),
            "{line}"
        );
    }
    assert_eq!(
        parse_answer("ADD_OPERATOR_OUTCOME SOMETHING_NEW\n", Some(0)),
        Err(GatewayError::Unexpected {
            token: "SOMETHING_NEW".into(),
            exit_code: Some(0)
        })
    );
    assert_eq!(
        parse_answer("ADMIN_OPERATOR_REGISTERED OK fiscal_number=1\n", Some(0)),
        Err(GatewayError::NoOutcome { exit_code: Some(0) })
    );
}
