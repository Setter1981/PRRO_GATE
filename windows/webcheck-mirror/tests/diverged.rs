//! A call that diverged can be analysed from the heartbeat alone: counters by the gateway's
//! code and by WebCheck's call, and an entry per call — its key, what each side answered, the
//! gateway's message with `--heartbeat-detail full` only. Never a person, a tax or register
//! number, goods. Every value here is invented.

mod common;

use std::time::Duration;

use common::*;
use prro_webcheck_mirror::heartbeat::{counter, Detail, Heartbeat};
use prro_webcheck_mirror::run::{spool_files, Gateway, Reply, Retry, Runner};
use prro_webcheck_mirror::translate::Config;
use serde_json::{json, Value};

/// A refusal of the first sale naming everything it must not leak, with a sum.
fn leaky_message() -> String {
    format!(
        "register {GW_FN} (cashier {CASHIER_NAME}, {CASHIER_ID}, owner {TAX_NUMBER}) cannot sell {} for 100.00: the tax service is unreachable",
        GOODS[0]
    )
}

/// The gateway: the shift open accepted; the cash sale refused 503 `DPS_UNREACHABLE`; the card
/// sale refused with a code that is not a safe name; the Z refused without a code.
struct Refusing;

impl Gateway for Refusing {
    fn post(&mut self, command: &Value) -> Result<Reply, String> {
        let key = command["idempotency_key"].as_str().unwrap_or("");
        let (status, body) = match command["command_type"].as_str() {
            Some("SHIFT_OPEN") => (
                200,
                json!({"ok": true, "document_state": "ACK", "fiscal_id": "F-1"}),
            ),
            Some("SELL") if key.ends_with(":2") => (
                503,
                json!({"ok": false, "error_code": "DPS_UNREACHABLE", "error_message": leaky_message()}),
            ),
            Some("SELL") => (
                422,
                json!({"ok": false, "error_code": "cash cap!", "error_message": "cash 5000001 kop exceeds 4999999"}),
            ),
            _ => (
                409,
                json!({"ok": false, "document_state": "REJECTED", "error_message": "the shift is not open"}),
            ),
        };
        Ok(Reply {
            status,
            body,
            retry_after: None,
        })
    }
}

/// One pass over [`shift`] against [`Refusing`], with a heartbeat of `detail`.
fn diverged_day(detail: Detail) -> (tempfile::TempDir, Heartbeat) {
    let dir = tempfile::tempdir().unwrap();
    write_spool(&dir.path().join("spool"), &shift(None));
    let heartbeat = Heartbeat::with_detail(&dir.path().join("companions"), detail).unwrap();
    let mut config = Config::new();
    config.fn_map.insert(WC_FN.to_owned(), GW_FN.to_owned());
    let files = spool_files(&dir.path().join("spool")).unwrap();
    let counts = Runner {
        gateway: &mut Refusing,
        config: &config,
        retry: Retry {
            attempts: 1,
            pause: Duration::ZERO,
        },
        state_path: &dir.path().join("state.json"),
        journal_path: &dir.path().join("journal.jsonl"),
        heartbeat: Some(&heartbeat),
    }
    .pass(&files)
    .unwrap();
    assert_eq!((counts.matched, counts.diverged), (1, 3));
    (dir, heartbeat)
}

fn key(ts: &str, n: u64) -> String {
    format!("wcmirror:{ts}:{PID}:{n}")
}

#[test]
fn a_diverged_call_is_counted_by_code_and_by_call_and_told_with_its_key() {
    // The gateway's message does name them — or the check below proves nothing.
    for secret in [CASHIER_NAME, CASHIER_ID, TAX_NUMBER, GW_FN, GOODS[0]] {
        assert!(leaky_message().contains(secret), "{secret}");
    }
    for detail in [Detail::Full, Detail::Names, Detail::Off] {
        let (_dir, heartbeat) = diverged_day(detail);

        let counters = heartbeat.counters();
        for (name, value) in [
            ("diverged", 3),
            ("diverged.DPS_UNREACHABLE", 1),
            // Not a safe name: counted, under the fixed fallback.
            ("diverged.other", 1),
            ("diverged.no_code", 1),
            ("diverged_verb.FiscalReceipt", 2),
            ("diverged_verb.ReportZ", 1),
            ("gateway_5xx", 1),
        ] {
            assert_eq!(
                counters.get(name),
                Some(&value),
                "{detail:?} {name}: {counters:?}"
            );
        }
        assert!(
            !counters.keys().any(|k| k.contains("cash cap")),
            "{counters:?}"
        );

        let errors = heartbeat.errors();
        let kinds: Vec<&str> = errors.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(
            kinds,
            ["gateway_5xx", "diverged", "diverged", "diverged"],
            "{detail:?}"
        );
        let (open, z) = (open_ts(), z_ts());
        let full = detail == Detail::Full;
        let message = |text: &str| {
            if full {
                format!(": {text}")
            } else {
                String::new()
            }
        };
        let cleaned = "register … (cashier …, …, owner …) cannot sell … for 100.00: the tax service is unreachable";
        assert_eq!(
            errors[0].text,
            format!(
                "HTTP 503 to SELL {}: DPS_UNREACHABLE{}",
                key(&open, 2),
                message(cleaned)
            )
        );
        assert_eq!(
            errors[1].text,
            format!(
                "FiscalReceipt {}: WebCheck accepted; the gateway refused SELL (step 1 of 1): HTTP 503 DPS_UNREACHABLE{}",
                key(&open, 2),
                message(cleaned)
            )
        );
        assert_eq!(
            errors[2].text,
            format!(
                "FiscalReceipt {}: WebCheck accepted; the gateway refused SELL (step 1 of 1): HTTP 422 ?{}",
                key(&open, 4),
                message("cash 5000001 kop exceeds 4999999")
            )
        );
        assert_eq!(
            errors[3].text,
            format!(
                "ReportZ {}: WebCheck accepted; the gateway refused Z_REPORT (step 1 of 1): HTTP 409 no_code, document REJECTED{}",
                key(&z, Z_N),
                message("the shift is not open")
            )
        );

        // Never, in any detail: the people, the tax and register numbers, the goods.
        heartbeat.write().unwrap();
        let file = std::fs::read_to_string(heartbeat.path()).unwrap();
        for secret in [
            CASHIER_NAME,
            "Петренко",
            CASHIER_ID,
            TAX_NUMBER,
            WC_FN,
            GW_FN,
            GOODS[0],
            GOODS[1],
        ] {
            assert!(!file.contains(secret), "{detail:?}: {secret:?} in {file}");
        }
        // The sum of the gateway's message: with `full` only.
        assert_eq!(file.contains("100.00"), full, "{detail:?}");
    }
}

#[test]
fn codes_past_the_cap_are_counted_as_other_never_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let heartbeat = Heartbeat::new(dir.path()).unwrap();
    for i in 0..counter::BY_CODE_KEPT + 3 {
        heartbeat.count_by(
            counter::DIVERGED_BY_CODE,
            &format!("CODE_{i}"),
            counter::BY_CODE_KEPT,
        );
    }
    // The fallbacks do not take a place.
    heartbeat.count_by(
        counter::DIVERGED_BY_CODE,
        counter::NO_CODE,
        counter::BY_CODE_KEPT,
    );
    // A name held before the cap still counts as itself.
    heartbeat.count_by(counter::DIVERGED_BY_CODE, "CODE_0", counter::BY_CODE_KEPT);

    let counters = heartbeat.counters();
    let named: Vec<&String> = counters
        .keys()
        .filter(|k| k.starts_with("diverged.CODE_"))
        .collect();
    assert_eq!(named.len(), counter::BY_CODE_KEPT, "{counters:?}");
    assert_eq!(counters["diverged.CODE_0"], 2);
    assert_eq!(counters["diverged.other"], 3);
    assert_eq!(counters["diverged.no_code"], 1);
    let total: u64 = counters
        .iter()
        .filter(|(k, _)| k.starts_with("diverged."))
        .map(|(_, v)| v)
        .sum();
    assert_eq!(total, counter::BY_CODE_KEPT as u64 + 3 + 1 + 1);
    // Another family has a cap of its own.
    heartbeat.count_by(
        counter::NOT_MIRRORED_BY_CODE,
        "NO_SHIFT_SEEN",
        counter::BY_CODE_KEPT,
    );
    assert_eq!(heartbeat.counters()["not_mirrored.NO_SHIFT_SEEN"], 1);
}
