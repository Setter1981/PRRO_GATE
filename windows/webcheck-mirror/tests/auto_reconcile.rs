//! The mirror compares each shift it has closed on the gateway by itself (`auto_reconcile`):
//! once, with `reconcile`'s own code, the verdict in `reconcile.jsonl` and the heartbeat, never
//! in the way of the mirroring. Every recording, journal and Z here is invented.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use prro_webcheck_mirror::auto_reconcile::{AutoReconcile, RESULTS_FILE};
use prro_webcheck_mirror::heartbeat::{self, Detail, Heartbeat};
use prro_webcheck_mirror::run::{Gateway, Reply, Retry};
use prro_webcheck_mirror::service::{Follow, StopSignal, Timing};
use prro_webcheck_mirror::translate::Config;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_prro-webcheck-mirror");
const AGAIN: Duration = Duration::from_secs(300);

struct Rig {
    dir: tempfile::TempDir,
}

impl Rig {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }
    fn spool(&self) -> PathBuf {
        self.dir.path().join("spool")
    }
    fn journal(&self) -> PathBuf {
        self.dir.path().join("journal.jsonl")
    }
    fn results(&self) -> PathBuf {
        self.dir.path().join(RESULTS_FILE)
    }
    fn heartbeat(&self) -> Heartbeat {
        Heartbeat::new(&self.dir.path().join("companions")).unwrap()
    }
    /// A reconciler over this rig, with no wait for a status read and [`AGAIN`] after a failure.
    fn reconciler(&self, reader: Reader, heartbeat: Option<&Heartbeat>) -> AutoReconcile {
        AutoReconcile::new(
            &self.spool(),
            &self.journal(),
            vec![pair()],
            Box::new(reader),
            heartbeat,
        )
        .with_timing(Duration::ZERO, AGAIN)
    }
}

fn counters(heartbeat: &Heartbeat) -> (u64, u64, u64, u64) {
    let c = heartbeat.counters();
    (
        c["shifts_equal"],
        c["shifts_differ"],
        c["shifts_not_compared"],
        c["reconcile_failed"],
    )
}

fn said(line: &str) -> Value {
    serde_json::from_str::<Value>(line).unwrap()["reconcile"].clone()
}

#[test]
fn a_shift_closed_on_both_sides_is_compared_once_by_itself_and_not_again_after_a_restart() {
    let rig = Rig::new();
    write_spool(&rig.spool(), &shift(Some(&webcheck_standard())));
    write_lines(&rig.journal(), &journal_before_z());
    let reader = Reader::answering(gateway_standard(), 10_000);
    let asked = Arc::clone(&reader.asked);
    let heartbeat = rig.heartbeat();
    let mut reconcile = rig.reconciler(reader, Some(&heartbeat));
    assert_eq!(reconcile.results(), rig.results().as_path());
    // On from the start: the four counters are there, at 0.
    assert_eq!(counters(&heartbeat), (0, 0, 0, 0));

    // The shift is open on the gateway: nothing to compare, nothing asked.
    assert!(reconcile.step().is_empty());
    assert!(asked.lock().unwrap().is_empty());
    assert!(!rig.results().exists());

    // The mirror journals the Z the gateway issued.
    append_lines(&rig.journal(), &[journal_z()]);
    let log = reconcile.step();

    assert_eq!(*asked.lock().unwrap(), [GATEWAY_Z]);
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(
        said(&log[0]),
        json!({"webcheck": WC_FN, "gateway": GW_FN, "z_at": z_ts(), "verdict": "EQUAL"})
    );
    let results = json_lines(&rig.results());
    assert_eq!(results.len(), 1);
    let line = &results[0];
    assert_eq!(line["verdict"], "EQUAL");
    assert_eq!(line["webcheck"], WC_FN);
    assert_eq!(line["gateway"], GW_FN);
    assert_eq!(line["opened_at"], open_ts());
    assert_eq!(line["z_at"], z_ts());
    assert_eq!(line["z_call"], json!({"ts": z_ts(), "pid": PID, "n": Z_N}));
    assert_eq!(line["webcheck_side"], "z_report");
    assert_eq!(line["differing"], json!([]));
    assert_eq!(counters(&heartbeat), (1, 0, 0, 0));

    // Once: the next passes compare nothing.
    append_lines(
        &rig.journal(),
        &[journal_line(
            &z_ts(),
            99,
            "ReportX",
            "match",
            true,
            json!([]),
        )],
    );
    assert!(reconcile.step().is_empty());
    assert!(reconcile.step().is_empty());
    assert_eq!(asked.lock().unwrap().len(), 1);
    assert_eq!(counters(&heartbeat), (1, 0, 0, 0));

    // A restart reads the whole journal again: the shift is in reconcile.jsonl, not compared.
    let reader = Reader::answering(gateway_standard(), 10_000);
    let asked_after = Arc::clone(&reader.asked);
    let heartbeat = rig.heartbeat();
    let mut reconcile = rig.reconciler(reader, Some(&heartbeat));
    assert!(reconcile.step().is_empty());
    assert!(asked_after.lock().unwrap().is_empty());
    assert_eq!(json_lines(&rig.results()).len(), 1);
    assert_eq!(counters(&heartbeat), (0, 0, 0, 0));
}

#[test]
fn only_a_z_webcheck_accepted_and_the_gateway_issued_is_compared() {
    let rig = Rig::new();
    write_spool(&rig.spool(), &shift(Some(&webcheck_standard())));
    let ts = z_ts();
    write_lines(
        &rig.journal(),
        &[
            // The gateway refused the Z.
            journal_line(&ts, Z_N, "ReportZ", "diverged", true,
                json!([{"command_type": "Z_REPORT", "ok": false, "error_code": "Z_REFUSED"}])),
            // A rehearsal: WebCheck refused it.
            journal_line(&ts, Z_N + 10, "ReportZ", "rehearsal", false,
                json!([{"command_type": "Z_REPORT", "ok": true, "fiscal_id": "Z-9"}])),
            // Not sent.
            json!({"ts": ts, "pid": PID, "n": Z_N + 11, "verb": "ReportZ", "result": "not_mirrored",
                   "code": "WEBCHECK_REFUSED", "detail": ""}).to_string(),
            // Another kind of call issued under a Z-like step.
            journal_line(&ts, Z_N + 12, "ReportX", "match", true,
                json!([{"command_type": "X_REPORT", "ok": true, "fiscal_id": "Z-8"}])),
        ],
    );
    let reader = Reader::answering(gateway_standard(), 10_000);
    let asked = Arc::clone(&reader.asked);
    let heartbeat = rig.heartbeat();
    let mut reconcile = rig.reconciler(reader, Some(&heartbeat));

    assert!(reconcile.step().is_empty());
    assert!(asked.lock().unwrap().is_empty());
    assert!(!rig.results().exists());
    assert_eq!(counters(&heartbeat), (0, 0, 0, 0));
}

/// A day the gateway does not agree with: WebCheck took 4387.19 in cash and 50.00 by card
/// (and 200.00 deposited), the gateway's Z has 4380.00 in cash.
fn differing_day() -> (String, String) {
    let webcheck = webcheck_z(
        "<TXS TX=\"1\" N=\"А\" TXPR=\"20.00\" TXI=\"739.53\" TXO=\"0.00\" SMI=\"4437.19\" SMO=\"0.00\"/>\
         <M T=\"0\" NM=\"Готівка\" SMI=\"4387.19\" SMO=\"0.00\"/><M T=\"1\" NM=\"Картка\" SMI=\"50.00\" SMO=\"0.00\"/>\
         <NC NI=\"2\" NO=\"0\"/><IO NM=\"ГОТІВКА\" SMI=\"200.00\" SMO=\"0.00\"/>",
    );
    let gateway = gateway_z(
        "<TXS SMI=\"443000\" SMO=\"0\" TX=\"1\" TXI=\"73953\" TXO=\"0\" TXPR=\"20.00\"></TXS>\
         <M NM=\"ГОТІВКА\" SMI=\"438000\" SMO=\"0\" T=\"0\"></M><M NM=\"КАРТКА\" SMI=\"5000\" SMO=\"0\" T=\"1\"></M>\
         <IO NM=\"ГОТІВКА\" SMI=\"20000\" SMO=\"0\" T=\"0\"></IO><NC NI=\"2\" NO=\"0\"></NC>",
    );
    (webcheck, gateway)
}

/// The people, goods, registers and tax numbers the mirror read for [`differing_day`], and the
/// card's number and RRN: never in the heartbeat, in any detail.
const NEVER: [&str; 12] = [
    GOODS[0],
    GOODS[1],
    CASHIER_NAME,
    "Петренко",
    "Марія",
    CASHIER_ID,
    TAX_NUMBER,
    WC_FN,
    GW_FN,
    "4111****1111",
    "4111",
    "rrn",
];

/// The sums of [`differing_day`] as the report prints them, and in kopecks.
const SUMS: [&str; 7] = [
    "4437.19", "4387.19", "4430.00", "4380.00", "4587.19", "4580.00", "-7.19",
];
const KOPECKS: [&str; 7] = [
    "443719", "438719", "443000", "438000", "458719", "458000", "73953",
];

/// The heartbeat as written, and the part of it that is the mirror's own words (counters and
/// errors: the pid and the memory size may hold any digits).
fn written(heartbeat: &Heartbeat) -> (String, String) {
    heartbeat.write().unwrap();
    let file = std::fs::read_to_string(heartbeat.path()).unwrap();
    let document: Value = serde_json::from_str(&file).unwrap();
    let words = format!("{}{}", document["counters"], document["last_errors"]);
    (file, words)
}

#[test]
fn a_shift_that_differs_is_told_to_the_heartbeat_as_far_as_its_detail_allows() {
    let labels = [
        "Оборот продажу, група А",
        "Оплата «ГОТІВКА», продаж",
        "Готівка в касі",
    ];
    for detail in [Detail::Full, Detail::Names, Detail::Off] {
        let rig = Rig::new();
        let (webcheck, gateway) = differing_day();
        let lines = shift(Some(&webcheck));
        write_spool(&rig.spool(), &lines);
        write_lines(
            &rig.journal(),
            &[journal_before_z(), vec![journal_z()]].concat(),
        );
        // The recording and the Z reports do hold what must not leave — or this proves nothing.
        let read = format!("{}{webcheck}{gateway}", lines.join("\n"));
        for secret in NEVER {
            assert!(read.contains(secret), "{secret}");
        }
        let heartbeat = Heartbeat::with_detail(&rig.dir.path().join("companions"), detail).unwrap();
        // The gateway's closing drawer: 4580.00 against WebCheck's 4587.19.
        let mut reconcile = rig.reconciler(Reader::answering(gateway, 458_000), Some(&heartbeat));

        let log = reconcile.step();

        assert_eq!(counters(&heartbeat), (0, 1, 0, 0), "{detail:?}");
        assert_eq!(
            said(&log[0]),
            json!({"webcheck": WC_FN, "gateway": GW_FN, "z_at": z_ts(), "verdict": "DIFFERS",
                   "differing": labels})
        );
        // The values stay on the PC, in reconcile.jsonl, whatever the heartbeat carries.
        assert_eq!(
            json_lines(&rig.results())[0]["differing"],
            json!([
                {"line": labels[0], "webcheck": "4437.19", "gateway": "4430.00", "difference": "-7.19"},
                {"line": labels[1], "webcheck": "4387.19", "gateway": "4380.00", "difference": "-7.19"},
                {"line": labels[2], "webcheck": "4587.19", "gateway": "4580.00", "difference": "-7.19"},
            ])
        );

        let errors = heartbeat.errors();
        match detail {
            Detail::Full => {
                assert_eq!(errors.len(), 1, "{errors:?}");
                assert_eq!(errors[0].kind, "z_differs");
                assert_eq!(
                    errors[0].text,
                    "Z 2026-12-07 21:05:13 (opened 2026-12-07 08:00:00, WebCheck by its Z) differs in 3 lines, \
                     WebCheck → gateway (difference): Оборот продажу, група А 4437.19 → 4430.00 (-7.19); \
                     Оплата «ГОТІВКА», продаж 4387.19 → 4380.00 (-7.19); Готівка в касі 4587.19 → 4580.00 (-7.19)"
                );
            }
            Detail::Names => {
                assert_eq!(errors.len(), 1, "{errors:?}");
                assert_eq!(errors[0].kind, "z_differs");
                assert_eq!(
                    errors[0].text,
                    "Z 2026-12-07 21:05:13 differs in 3 lines: \
                     Оборот продажу, група А; Оплата «ГОТІВКА», продаж; Готівка в касі"
                );
            }
            Detail::Off => assert!(errors.is_empty(), "{errors:?}"),
        }

        let (file, words) = written(&heartbeat);
        for secret in NEVER {
            assert!(!file.contains(secret), "{detail:?}: {secret:?} in {file}");
        }
        for kopecks in KOPECKS {
            assert!(!words.contains(kopecks), "{detail:?}: {kopecks} in {words}");
        }
        for sum in SUMS {
            // Sums go off the PC with `full` only.
            assert_eq!(
                words.contains(sum),
                detail == Detail::Full,
                "{detail:?}: {sum} in {words}"
            );
        }
    }
}

#[test]
fn a_shift_with_more_differing_lines_than_fit_says_how_many_are_left_out() {
    let rig = Rig::new();
    // WebCheck sold in eleven groups; the gateway's Z has none of it.
    let groups = [1, 2, 3, 4, 5, 6, 8, 9, 10, 11, 12];
    let rows: String = groups
        .iter()
        .map(|tx| format!("<TXS TX=\"{tx}\" SMI=\"1234567.89\" SMO=\"0.00\"/>"))
        .collect();
    write_spool(
        &rig.spool(),
        &shift(Some(&webcheck_z(&format!("{rows}<NC NI=\"2\" NO=\"0\"/>")))),
    );
    write_lines(&rig.journal(), &[journal_z()]);
    let heartbeat = rig.heartbeat();
    let mut reconcile = rig.reconciler(
        Reader::answering(gateway_z("<NC NI=\"2\" NO=\"0\"></NC>"), 0),
        Some(&heartbeat),
    );

    reconcile.step();

    let text = heartbeat.errors()[0].text.clone();
    assert!(text.chars().count() <= heartbeat::TEXT_MAX_CHARS, "{text}");
    let total = groups.len();
    assert!(
        text.contains(&format!("differs in {total} lines")),
        "{text}"
    );
    let shown = text.matches("1234567.89 → ").count();
    assert!(shown >= 3 && shown < total, "{text}");
    assert!(
        text.ends_with(&format!("; +{} more lines", total - shown)),
        "{text}"
    );
    // Every line is in reconcile.jsonl.
    assert_eq!(
        json_lines(&rig.results())[0]["differing"]
            .as_array()
            .unwrap()
            .len(),
        total
    );
}

#[test]
fn a_shift_not_compared_is_told_with_its_reason_unless_off() {
    for detail in [Detail::Full, Detail::Names, Detail::Off] {
        let rig = Rig::new();
        // WebCheck's Z is there and cannot be read.
        write_spool(
            &rig.spool(),
            &shift(Some(&webcheck_z("<TXS TX=\"1\" SMI=\"1.234.56\"/>"))),
        );
        write_lines(&rig.journal(), &[journal_z()]);
        let heartbeat = Heartbeat::with_detail(&rig.dir.path().join("companions"), detail).unwrap();
        let mut reconcile = rig.reconciler(
            Reader::answering(gateway_standard(), 10_000),
            Some(&heartbeat),
        );

        assert_eq!(said(&reconcile.step()[0])["verdict"], "NOT COMPARED");

        assert_eq!(counters(&heartbeat), (0, 0, 1, 0));
        let errors = heartbeat.errors();
        let reason = "Z-звіт WebCheck у записі не читається (<TXS> SMI: not a sum)";
        match detail {
            Detail::Full => assert_eq!(
                errors[0].text,
                format!(
                    "Z 2026-12-07 21:05:13 (opened 2026-12-07 08:00:00, WebCheck by its Z) was not compared: {reason}"
                )
            ),
            Detail::Names => assert_eq!(
                errors[0].text,
                format!("Z 2026-12-07 21:05:13 was not compared: {reason}")
            ),
            Detail::Off => assert!(errors.is_empty(), "{errors:?}"),
        }
        if detail != Detail::Off {
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0].kind, "z_not_compared");
        }
    }
}

#[test]
fn a_failure_is_counted_and_said_and_the_shift_is_compared_after_the_pause() {
    let rig = Rig::new();
    write_spool(&rig.spool(), &shift(Some(&webcheck_standard())));
    write_lines(&rig.journal(), &[journal_z()]);
    let mut reader = Reader::answering(gateway_standard(), 10_000);
    reader.unanswered = 1;
    let asked = Arc::clone(&reader.asked);
    let heartbeat = rig.heartbeat();
    let mut reconcile = rig.reconciler(reader, Some(&heartbeat));
    let t0 = Instant::now();

    let log = reconcile.step_at(t0);

    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(
        log[0],
        format!(
            "reconcile: the shift closed by call {}:{PID}:{Z_N} was not compared: the gateway did not answer the query for its Z: \
             шлюз не віддав свій Z: connection refused; trying again in 300 s",
            z_ts()
        )
    );
    assert_eq!(counters(&heartbeat), (0, 0, 0, 1));
    let errors = heartbeat.errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, "reconcile_failed");
    assert_eq!(
        errors[0].text,
        "the shift closed 2026-12-07 21:05:13 was not compared: the gateway did not answer the query for its Z; tried again in 300 s"
    );
    assert!(!rig.results().exists());

    // Not asked again before the pause is over...
    assert!(reconcile
        .step_at(t0 + AGAIN - Duration::from_secs(1))
        .is_empty());
    assert_eq!(asked.lock().unwrap().len(), 1);
    // ...and then compared, once.
    let log = reconcile.step_at(t0 + AGAIN);
    assert_eq!(said(&log[0])["verdict"], "EQUAL");
    assert_eq!(asked.lock().unwrap().len(), 2);
    assert_eq!(counters(&heartbeat), (1, 0, 0, 1));
    assert_eq!(json_lines(&rig.results()).len(), 1);
}

#[test]
fn a_recording_or_a_results_file_that_cannot_be_read_is_a_failure_and_nothing_more() {
    // No spool folder at all: the shift cannot be found.
    let rig = Rig::new();
    write_lines(&rig.journal(), &[journal_z()]);
    let heartbeat = rig.heartbeat();
    let mut reconcile = rig.reconciler(
        Reader::answering(gateway_standard(), 10_000),
        Some(&heartbeat),
    );
    let t0 = Instant::now();
    let log = reconcile.step_at(t0);
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(
        log[0].contains("was not compared: the recording could not be read: "),
        "{}",
        log[0]
    );
    assert_eq!(counters(&heartbeat), (0, 0, 0, 1));
    // The recording appears: compared after the pause.
    write_spool(&rig.spool(), &shift(Some(&webcheck_standard())));
    assert_eq!(said(&reconcile.step_at(t0 + AGAIN)[0])["verdict"], "EQUAL");

    // reconcile.jsonl is a folder: nothing is compared, it is said once per pause.
    let rig = Rig::new();
    write_spool(&rig.spool(), &shift(Some(&webcheck_standard())));
    write_lines(&rig.journal(), &[journal_z()]);
    std::fs::create_dir_all(rig.results()).unwrap();
    let heartbeat = rig.heartbeat();
    let mut reconcile = rig.reconciler(
        Reader::answering(gateway_standard(), 10_000),
        Some(&heartbeat),
    );
    let log = reconcile.step_at(t0);
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(
        log[0].starts_with("reconcile: no shift is compared: reconcile.jsonl could not be read: "),
        "{}",
        log[0]
    );
    assert!(reconcile.step_at(t0 + Duration::from_secs(1)).is_empty());
    assert_eq!(counters(&heartbeat), (0, 0, 0, 1));
    assert_eq!(
        heartbeat.errors()[0].text,
        "no shift is compared: reconcile.jsonl could not be read; tried again in 300 s"
    );
}

#[test]
fn a_z_the_status_read_has_not_brought_yet_is_waited_for_then_compared_with_what_is_there() {
    let settle = Duration::from_secs(60);
    for status_comes in [true, false] {
        let rig = Rig::new();
        write_spool(&rig.spool(), &shift(None));
        write_lines(&rig.journal(), &[journal_z()]);
        let reader = Reader::answering(gateway_standard(), 10_000);
        let asked = Arc::clone(&reader.asked);
        let mut reconcile = AutoReconcile::new(
            &rig.spool(),
            &rig.journal(),
            vec![pair()],
            Box::new(reader),
            None,
        )
        .with_timing(settle, AGAIN);
        let t0 = Instant::now();

        // 1C has not asked its status read yet: not compared, the gateway not asked.
        assert!(reconcile.step_at(t0).is_empty());
        assert!(asked.lock().unwrap().is_empty());
        if status_comes {
            append_spool(
                &rig.spool(),
                &[call(
                    &z_ts(),
                    Z_N + 1,
                    "StatusBarXML",
                    &[],
                    &webcheck_standard(),
                )],
            );
        }
        assert!(reconcile
            .step_at(t0 + settle - Duration::from_secs(1))
            .is_empty());
        assert!(asked.lock().unwrap().is_empty());

        let log = reconcile.step_at(t0 + settle);
        assert_eq!(said(&log[0])["verdict"], "EQUAL", "{status_comes}: {log:?}");
        let line = &json_lines(&rig.results())[0];
        if status_comes {
            assert_eq!(line["webcheck_side"], "z_report");
        } else {
            // Still no Z: the sum of the receipts, and why.
            assert_eq!(line["webcheck_side"], "receipts");
            assert_eq!(
                line["receipts_because"],
                "після ReportZ 1С не запитала StatusBarXML, а WebCheck віддає Z-звіт лише у відповіді на нього"
            );
        }
    }
}

#[test]
fn a_z_the_journal_names_and_the_recording_does_not_hold_is_not_compared_and_said_so() {
    let rig = Rig::new();
    // Another register's shift only.
    let other: Vec<String> = shift(Some(&webcheck_standard()))
        .into_iter()
        .map(|l| l.replace(WC_FN, "4000000009"))
        .collect();
    write_spool(&rig.spool(), &other);
    write_lines(&rig.journal(), &[journal_z()]);
    let heartbeat = rig.heartbeat();
    let mut reconcile = rig.reconciler(
        Reader::answering(gateway_standard(), 10_000),
        Some(&heartbeat),
    );

    let log = reconcile.step();

    assert_eq!(said(&log[0])["verdict"], "NOT COMPARED");
    assert_eq!(counters(&heartbeat), (0, 0, 1, 0));
    let line = &json_lines(&rig.results())[0];
    assert_eq!(line["verdict"], "NOT COMPARED");
    assert_eq!(line["webcheck"], Value::Null);
    assert_eq!(
        line["reason"],
        "цього ReportZ немає серед змін кас --fn-map у записі"
    );
    let errors = heartbeat.errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].kind, "z_not_compared");
    assert_eq!(
        errors[0].text,
        "Z 2026-12-07 21:05:13 was not compared: цього ReportZ немає серед змін кас --fn-map у записі"
    );
    // Not looked for again.
    assert!(reconcile.step().is_empty());
}

#[test]
fn a_torn_last_line_of_reconcile_jsonl_does_not_swallow_the_next_verdict() {
    let rig = Rig::new();
    write_spool(&rig.spool(), &shift(Some(&webcheck_standard())));
    write_lines(&rig.journal(), &[journal_z()]);
    std::fs::write(rig.results(), "{\"z_call\":{\"ts\":\"cut").unwrap();
    let mut reconcile = rig.reconciler(Reader::answering(gateway_standard(), 10_000), None);

    assert_eq!(said(&reconcile.step()[0])["verdict"], "EQUAL");

    let text = std::fs::read_to_string(rig.results()).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert_eq!(lines[0], "{\"z_call\":{\"ts\":\"cut");
    assert_eq!(
        serde_json::from_str::<Value>(lines[1]).unwrap()["verdict"],
        "EQUAL"
    );
}

// ── never in the way of the mirroring ───────────────────────────────────────

/// A gateway's ingress in-process: everything accepted, a `Z_REPORT` issued as [`GATEWAY_Z`];
/// `on_post` is told each key.
struct Ingress<F: FnMut(&str)> {
    on_post: F,
    keys: Vec<String>,
}

impl<F: FnMut(&str)> Gateway for Ingress<F> {
    fn post(&mut self, command: &Value) -> Result<Reply, String> {
        let key = command["idempotency_key"].as_str().unwrap().to_owned();
        (self.on_post)(&key);
        self.keys.push(key);
        let fiscal_id = if command["command_type"] == "Z_REPORT" {
            GATEWAY_Z.to_owned()
        } else {
            format!("F-{}", self.keys.len())
        };
        Ok(Reply {
            status: 200,
            body: json!({"ok": true, "document_state": "ACK", "fiscal_id": fiscal_id}),
            retry_after: None,
        })
    }
}

fn config() -> Config {
    let mut config = Config::new();
    config.fn_map.insert(WC_FN.to_owned(), GW_FN.to_owned());
    config
}

fn quick() -> Timing {
    Timing {
        retry: Retry {
            attempts: 1,
            pause: Duration::ZERO,
        },
        http_timeout: Duration::from_secs(5),
        between_passes: Duration::from_millis(10),
        after_failure: Duration::from_secs(20),
    }
}

/// The next day's first calls: a shift open and a sale.
fn next_day() -> Vec<String> {
    let ts = format!("{DAY}T22:00:00.0000000+02:00");
    vec![
        call(
            &ts,
            20,
            "OpenShift",
            &[params(&format!("OperatorID='{CASHIER_ID}'"))],
            "true",
        ),
        call(
            &ts,
            21,
            "FiscalReceipt",
            &[receipt(GOODS[0], "12.50", 1)],
            "true",
        ),
    ]
}

fn key(ts: &str, n: u64) -> String {
    format!("wcmirror:{ts}:{PID}:{n}")
}

/// Follow `folder` until the key `last` is sent, reconciling with `reader` when given; what was
/// sent and what went to the log.
fn follow_until(
    dir: &Path,
    last: &str,
    reconcile: Option<&mut AutoReconcile>,
    stop: &StopSignal,
) -> (Vec<String>, Vec<String>) {
    let asked = stop.clone();
    let last = last.to_owned();
    let mut ingress = Ingress {
        on_post: move |key: &str| {
            if key == last {
                asked.request();
            }
        },
        keys: Vec::new(),
    };
    let log = Mutex::new(Vec::new());
    let config = config();
    Follow {
        gateway: &mut ingress,
        config: &config,
        folder: &dir.join("spool"),
        state: &dir.join("state.json"),
        journal: &dir.join("journal.jsonl"),
        heartbeat: None,
        timing: &quick(),
    }
    .until_stopped_reconciling(
        stop,
        &|line: &str| log.lock().unwrap().push(line.to_owned()),
        reconcile,
    );
    (ingress.keys, log.into_inner().unwrap())
}

#[test]
fn the_mirror_goes_on_unchanged_whatever_the_reconciling_meets() {
    let next = format!("{DAY}T22:00:00.0000000+02:00");
    let expected_keys = [
        key(&open_ts(), 1),
        key(&open_ts(), 2),
        key(&open_ts(), 4),
        key(&z_ts(), Z_N),
        key(&next, 20),
        key(&next, 21),
    ];

    // With the reconciling: the gateway never answers the Z query, and while it is asked the
    // tee writes the next day's first calls.
    let rig = Rig::new();
    write_spool(&rig.spool(), &shift(Some(&webcheck_standard())));
    let mut reader = Reader::answering(gateway_standard(), 10_000);
    reader.unanswered = usize::MAX;
    let spool = rig.spool();
    reader.on_query = Box::new(move || append_spool(&spool, &next_day()));
    let asked = Arc::clone(&reader.asked);
    let heartbeat = rig.heartbeat();
    let mut reconcile = rig.reconciler(reader, Some(&heartbeat));
    let stop = StopSignal::new();
    let started = Instant::now();
    let (keys, log) = follow_until(
        rig.dir.path(),
        &expected_keys[5],
        Some(&mut reconcile),
        &stop,
    );

    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(keys, expected_keys);
    assert_eq!(*asked.lock().unwrap(), [GATEWAY_Z]);
    assert_eq!(counters(&heartbeat), (0, 0, 0, 1));
    assert_eq!(log.len(), 3, "{log:?}");
    assert!(log[0].starts_with("{\"pass\":"), "{}", log[0]);
    assert!(
        log[1].starts_with("reconcile: the shift closed by call "),
        "{}",
        log[1]
    );
    assert!(log[2].starts_with("{\"pass\":"), "{}", log[2]);
    assert!(!rig.results().exists());

    // Without it: the same calls sent, the same journal, the same state.
    let alone = Rig::new();
    write_spool(
        &alone.spool(),
        &[shift(Some(&webcheck_standard())), next_day()].concat(),
    );
    let (alone_keys, _) = follow_until(
        alone.dir.path(),
        &expected_keys[5],
        None,
        &StopSignal::new(),
    );
    assert_eq!(alone_keys, expected_keys);
    let read = |rig: &Rig, name: &str| std::fs::read_to_string(rig.dir.path().join(name)).unwrap();
    assert_eq!(read(&rig, "journal.jsonl"), read(&alone, "journal.jsonl"));
    assert_eq!(read(&rig, "state.json"), read(&alone, "state.json"));
}

// ── the program ─────────────────────────────────────────────────────────────

fn run_args(dir: &Path, gateway: &str, extra: &[&str]) -> Vec<String> {
    let path = |name: &str| dir.join(name).to_str().unwrap().to_owned();
    let mut args: Vec<String> = ["run", "--gateway", gateway, "--state"]
        .iter()
        .map(|a| (*a).to_owned())
        .collect();
    args.push(path("state.json"));
    args.push("--journal".to_owned());
    args.push(path("journal.jsonl"));
    args.push("--fn-map".to_owned());
    args.push(format!("{WC_FN}={GW_FN}"));
    args.extend(extra.iter().map(|a| (*a).to_owned()));
    args.push(path("spool"));
    args
}

/// `run --follow …` in the background: its stdout lines as they come.
fn follow_program(args: &[String]) -> (std::process::Child, std::sync::mpsc::Receiver<String>) {
    use std::io::BufRead;
    let mut child = Command::new(BIN)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            let _ = tx.send(line);
        }
    });
    (child, rx)
}

#[test]
fn run_follow_compares_by_itself_a_single_run_and_no_reconcile_do_not() {
    let (gateway, sent) = loopback_gateway(gateway_standard());

    // A single pass: as before — one pass line, no reconcile.jsonl.
    let rig = Rig::new();
    write_spool(&rig.spool(), &shift(Some(&webcheck_standard())));
    let output = Command::new(BIN)
        .args(run_args(rig.dir.path(), &gateway, &[]))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed = String::from_utf8(output.stdout).unwrap();
    assert_eq!(printed.lines().count(), 1, "{printed}");
    assert!(printed.starts_with("{\"pass\":"), "{printed}");
    assert!(!rig.results().exists());
    assert_eq!(sent.lock().unwrap().len(), 4);

    // Following: the pass, then the shift's verdict.
    let rig = Rig::new();
    write_spool(&rig.spool(), &shift(Some(&webcheck_standard())));
    let (mut child, lines) = follow_program(&run_args(rig.dir.path(), &gateway, &["--follow"]));
    let first = lines
        .recv_timeout(Duration::from_secs(20))
        .expect("the pass line");
    let second = lines
        .recv_timeout(Duration::from_secs(20))
        .expect("the verdict line");
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(first.starts_with("{\"pass\":"), "{first}");
    assert_eq!(
        said(&second),
        json!({"webcheck": WC_FN, "gateway": GW_FN, "z_at": z_ts(), "verdict": "EQUAL"})
    );
    assert_eq!(json_lines(&rig.results())[0]["verdict"], "EQUAL");

    // Following with --no-reconcile: the pass, and nothing more.
    let rig = Rig::new();
    write_spool(&rig.spool(), &shift(Some(&webcheck_standard())));
    let (mut child, lines) = follow_program(&run_args(
        rig.dir.path(),
        &gateway,
        &["--follow", "--no-reconcile"],
    ));
    let first = lines
        .recv_timeout(Duration::from_secs(20))
        .expect("the pass line");
    let more = lines.recv_timeout(Duration::from_secs(3)).ok();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(first.starts_with("{\"pass\":"), "{first}");
    assert_eq!(more, None);
    assert!(!rig.results().exists());
    assert_eq!(json_lines(&rig.journal()).len(), 4);
}

#[test]
fn a_heartbeat_detail_that_is_not_one_of_the_three_is_refused_before_anything_is_done() {
    let rig = Rig::new();
    write_spool(&rig.spool(), &shift(Some(&webcheck_standard())));
    let output = Command::new(BIN)
        .args(run_args(
            rig.dir.path(),
            "http://127.0.0.1:1",
            &["--heartbeat-detail", "loud"],
        ))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "--heartbeat-detail loud: expected full | names | off\n"
    );
    assert!(!rig.journal().exists());
}
