//! The program as the operator runs it: `prro-webcheck-mirror translate …`.

use std::path::PathBuf;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_prro-webcheck-mirror");
const PROD_FN: &str = "4000000001";

fn line(n: u64, verb: &str, xml: &str) -> String {
    serde_json::json!({
        "v": 1, "ts": "2026-12-07T10:30:15.1230000+02:00", "pid": 4242, "n": n,
        "verb": verb, "args": [xml], "ret": "true", "error": null, "elapsed_ms": 5,
    })
    .to_string()
}

/// An invented day: open, one sale, one receipt the gateway cannot take, a status read, Z —
/// and a last line cut off mid-write.
fn spool(name: &str) -> PathBuf {
    let params = |attrs: &str| {
        format!("<InputParameters><Parameters FN='{PROD_FN}' {attrs}/></InputParameters>")
    };
    let lines = [
        line(1, "OpenShift", &params("OperatorID='3123456789'")),
        line(2, "FiscalReceipt", &format!(
            "<check fn=\"{PROD_FN}\" operationtype=\"0\"><good code=\"42\" name=\"SecretBread\" price=\"12.50\" sum=\"12.50\" taxrate=\"A\"/><payments><payment id=\"1\" sum=\"12.50\"/></payments></check>"
        )),
        line(3, "FiscalReceipt", &format!(
            "<check fn=\"{PROD_FN}\" operationtype=\"0\"><good code=\"X-1\" name=\"SecretCheese\" price=\"1\" sum=\"1\" taxrate=\"A\"/></check>"
        )),
        line(4, "StatusBarXML", ""),
        line(5, "ReportZ", &params("OperatorID='3123456789'")),
        "{\"v\":1,\"ts\":\"t\",\"pid\":1,\"n\":6,\"verb\":\"Fisc".to_owned(),
    ];
    let path = std::env::temp_dir().join(format!(
        "prro-mirror-cli-{}-{name}.jsonl",
        std::process::id()
    ));
    std::fs::write(&path, lines.join("\n")).unwrap();
    path
}

fn run(args: &[&str]) -> Output {
    Command::new(BIN).args(args).output().unwrap()
}

fn stdout_lines(output: &Output) -> Vec<serde_json::Value> {
    String::from_utf8(output.stdout.clone())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn translate_prints_one_line_per_fiscal_call_and_a_summary() {
    let path = spool("full");
    let output = run(&[
        "translate",
        "--fn-map",
        "4000000001=4000162280",
        path.to_str().unwrap(),
    ]);
    std::fs::remove_file(&path).unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = stdout_lines(&output);
    // Four fiscal calls (the status read is not printed) + the summary.
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0]["verb"], "OpenShift");
    assert_eq!(lines[0]["steps"][0]["post"]["command_type"], "SHIFT_OPEN");
    assert_eq!(lines[1]["steps"][0]["post"]["fiscal_number"], "4000162280");
    assert_eq!(
        lines[1]["steps"][0]["post"]["payload"]["goods"][0]["name"],
        "SecretBread"
    );
    assert_eq!(lines[2]["outcome"], "not_mirrored");
    assert_eq!(lines[2]["code"], "NON_NUMERIC_ITEM_CODE");
    assert_eq!(lines[3]["steps"][0]["post"]["command_type"], "Z_REPORT");
    assert_eq!(
        lines[4],
        serde_json::json!({
            "summary": {
                "ignored": 1,
                "mirror:FiscalReceipt": 1,
                "mirror:OpenShift": 1,
                "mirror:ReportZ": 1,
                "not_mirrored:NON_NUMERIC_ITEM_CODE": 1,
            },
            "unreadable_lines": 1,
        })
    );
}

#[test]
fn summary_mode_prints_counts_and_nothing_from_the_receipts() {
    let path = spool("summary");
    let output = run(&[
        "translate",
        "--summary",
        "--fn-map",
        "4000000001=4000162280",
        path.to_str().unwrap(),
    ]);
    std::fs::remove_file(&path).unwrap();

    assert!(output.status.success());
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    assert_eq!(stdout_lines(&output).len(), 1);
    for secret in [
        "SecretBread",
        "SecretCheese",
        "3123456789",
        PROD_FN,
        "4000162280",
        "12.50",
        "1250",
    ] {
        assert!(!text.contains(secret), "summary leaks {secret:?}: {text}");
    }
    assert!(text.contains("\"mirror:FiscalReceipt\":1"), "{text}");
}

#[test]
fn without_a_mapping_nothing_is_mirrored() {
    let path = spool("unmapped");
    let output = run(&["translate", "--summary", path.to_str().unwrap()]);
    std::fs::remove_file(&path).unwrap();

    assert!(output.status.success());
    assert_eq!(
        stdout_lines(&output)[0]["summary"],
        serde_json::json!({"ignored": 1, "not_mirrored:FN_NOT_MAPPED": 4})
    );
}

#[test]
fn a_spool_of_a_newer_format_stops_the_run_with_a_clear_message() {
    let path =
        std::env::temp_dir().join(format!("prro-mirror-cli-{}-v2.jsonl", std::process::id()));
    std::fs::write(&path, "{\"v\":2,\"verb\":\"X\"}\n").unwrap();
    let output = run(&["translate", path.to_str().unwrap()]);
    std::fs::remove_file(&path).unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(":1: spool format version 2 is not supported"),
        "{stderr}"
    );
}

#[test]
fn wrong_usage_is_refused_with_the_usage_text() {
    for args in [
        &[][..],
        &["translate"],
        &["send", "x.jsonl"],
        &["translate", "--frobnicate", "x.jsonl"],
        &["translate", "--fn-map"],
        &["translate", "--fn-map", "4000000001", "x.jsonl"],
        &["translate", "--pay-map", "two=CASH", "x.jsonl"],
        &["translate", "--pay-map", "2=CARD", "x.jsonl"],
        &["translate", "/nonexistent/prro-mirror-no-such-file.jsonl"],
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(!output.stderr.is_empty(), "{args:?}");
    }
    // A mistyped option is named as such — not mistaken for a spool file that does not exist.
    let output = run(&["translate", "--frobnicate", "x.jsonl"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("unknown option --frobnicate"),
        "{stderr}"
    );
}

#[test]
fn a_payment_form_mapped_on_the_command_line_is_used() {
    let path =
        std::env::temp_dir().join(format!("prro-mirror-cli-{}-pay.jsonl", std::process::id()));
    let params =
        format!("<InputParameters><Parameters FN='{PROD_FN}' OperatorID='1'/></InputParameters>");
    let card = format!(
        "<check fn=\"{PROD_FN}\" operationtype=\"0\"><good code=\"1\" name=\"x\" price=\"5\" sum=\"5\" taxrate=\"A\"/><payments><payment id=\"3\" sum=\"5\"/></payments></check>"
    );
    std::fs::write(
        &path,
        [
            line(1, "OpenShift", &params),
            line(2, "FiscalReceipt", &card),
        ]
        .join("\n"),
    )
    .unwrap();
    let file = path.to_str().unwrap();

    let unmapped = run(&["translate", "--fn-map", "4000000001=4000162280", file]);
    let mapped = run(&[
        "translate",
        "--fn-map",
        "4000000001=4000162280",
        "--pay-map",
        "3=CASHLESS_2",
        file,
    ]);
    std::fs::remove_file(&path).unwrap();

    assert_eq!(
        stdout_lines(&unmapped)[1]["code"],
        "PAYMENT_FORM_NOT_MAPPED"
    );
    assert_eq!(
        stdout_lines(&mapped)[1]["steps"][0]["post"]["payload"]["payments"],
        serde_json::json!([{"type": "CASHLESS_2", "amount_kopecks": 500}])
    );
}

#[test]
fn calls_recorded_through_the_add_in_are_counted_under_the_webcheck_call_they_stand_for() {
    let path = std::env::temp_dir().join(format!(
        "prro-mirror-cli-{}-addin.jsonl",
        std::process::id()
    ));
    let converted = format!(
        "<inputparameters><parameters fn='{PROD_FN}' operatorid='3123456789'/></inputparameters>"
    );
    let add_in = |n: u64, method: &str, out: serde_json::Value| {
        serde_json::json!({
            "v": 1, "ts": "2026-12-07T10:30:15.1230000+02:00", "pid": 4242, "n": n,
            "verb": "AddIn.Call", "args": [method, null, "dev-1", "<x/>"], "out": out,
            "ret": "true", "error": null, "elapsed_ms": 5,
        })
        .to_string()
    };
    let lines = [
        add_in(1, "0", serde_json::json!(["fn", PROD_FN])),
        add_in(2, "5", serde_json::json!([PROD_FN, converted])),
        add_in(3, "18", serde_json::json!([PROD_FN, ""])),
        add_in(4, "6", serde_json::json!([PROD_FN, converted])),
    ];
    std::fs::write(&path, lines.join("\n")).unwrap();
    let output = run(&[
        "translate",
        "--summary",
        "--fn-map",
        "4000000001=4000162280",
        path.to_str().unwrap(),
    ]);
    std::fs::remove_file(&path).unwrap();

    assert!(output.status.success());
    assert_eq!(
        stdout_lines(&output)[0]["summary"],
        serde_json::json!({
            "ignored": 1,
            "mirror:OpenShift (add-in)": 1,
            "mirror:ReportX (add-in)": 1,
            "mirror:ReportZ (add-in)": 1,
        })
    );
}
