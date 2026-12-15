//! `reconcile`: a day's shifts, WebCheck's Z (from the recording) beside the gateway's (over its
//! read-only reprint route). Every recording, journal and Z here is invented.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use prro_webcheck_mirror::reconcile::{reconcile, Day, GatewayReader, GatewayZ, Pair};
use serde_json::json;

const BIN: &str = env!("CARGO_BIN_EXE_prro-webcheck-mirror");
const WC_FN: &str = "4000000001";
const GW_FN: &str = "4000000002";
const PID: u32 = 4242;
/// The owner's tax number in both Z headers (`<DAT TN>`) — never printed.
const TAX_NUMBER: &str = "1234567890";
/// The cashier's tax number and name in the recording — never printed.
const CASHIER_ID: &str = "3123456789";
const CASHIER_NAME: &str = "Петренко Марія";
/// Goods names in the recording — never printed.
const GOODS: [&str; 2] = ["Хліб Таємний", "SecretCheese"];

// ── the recording ───────────────────────────────────────────────────────────

fn call(ts: &str, n: u64, verb: &str, args: &[String], ret: &str) -> String {
    json!({
        "v": 1, "ts": ts, "pid": PID, "n": n, "verb": verb, "args": args,
        "ret": ret, "error": null, "elapsed_ms": 5,
    })
    .to_string()
}

fn params(attrs: &str) -> String {
    format!("<InputParameters><Parameters FN='{WC_FN}' {attrs}/></InputParameters>")
}

fn status(check_id: &str) -> String {
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><StatusBar Err=\"0\" FN=\"{WC_FN}\" CheckID=\"{check_id}\"/>")
}

fn receipt(good: &str, sum: &str, payment_id: u32) -> String {
    format!(
        "<check fn=\"{WC_FN}\" operationtype=\"0\"><good code=\"42\" name=\"{good}\" price=\"{sum}\" sum=\"{sum}\" taxrate=\"А\"/>\
         <payments><payment id=\"{payment_id}\" sum=\"{sum}\"/></payments><l pd=\"4111****1111\" rrn=\"777\"/></check>"
    )
}

/// WebCheck's Z as `StatusBarXML` hands it to 1C after `ReportZ` (`StringXML.cs`, `ReportXZ`):
/// sums in hryvnias.
fn webcheck_z(z_no: u32, rows: &str) -> String {
    format!(
        "<RQ V=\"1\"><DAT FN=\"{WC_FN}\" TN=\"{TAX_NUMBER}\" DI=\"41\" ZN=\"0\" V=\"1\"><Z NO=\"{z_no}\">{rows}</Z>\
         <TS>20261207210513</TS></DAT><MAC ID=\"40\">a1b2</MAC></RQ>"
    )
}

/// The gateway's stored Z XML (the protocol's form): sums in kopecks.
fn gateway_z(z_no: u32, rows: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"windows-1251\"?><RQ NDv=\"prro\" PrV=\"1\" V=\"1\">\
         <DAT DI=\"9\" FN=\"{GW_FN}\" TN=\"{TAX_NUMBER}\" V=\"1\" ZN=\"{z_no}\"><Z NO=\"{z_no}\">{rows}</Z>\
         <TS>20261207210520</TS></DAT></RQ>"
    )
}

/// One recorded shift: open, the receipts (each followed by 1C's status read), Z, and the status
/// read that carries WebCheck's Z. Returns the lines and the `n` of the `ReportZ`.
fn shift(day: &str, first_n: u64, receipts: &[String], z: &str) -> (Vec<String>, u64) {
    let open_ts = format!("{day}T08:00:00.0000000+02:00");
    let z_ts = format!("{day}T21:05:13.0000000+02:00");
    let mut n = first_n;
    let mut lines = vec![call(
        &open_ts,
        n,
        "OpenShift",
        &[params(&format!(
            "OperatorID='{CASHIER_ID}' OperatorName='{CASHIER_NAME}'"
        ))],
        "true",
    )];
    n += 1;
    lines.push(call(&open_ts, n, "StatusBarXML", &[], &status("")));
    for (i, r) in receipts.iter().enumerate() {
        n += 1;
        lines.push(call(
            &open_ts,
            n,
            "FiscalReceipt",
            std::slice::from_ref(r),
            "true",
        ));
        n += 1;
        lines.push(call(
            &open_ts,
            n,
            "StatusBarXML",
            &[],
            &status(&format!("90{i}")),
        ));
    }
    n += 1;
    let z_n = n;
    lines.push(call(
        &z_ts,
        z_n,
        "ReportZ",
        &[params(&format!("OperatorID='{CASHIER_ID}'"))],
        "true",
    ));
    n += 1;
    lines.push(call(&z_ts, n, "StatusBarXML", &[], z));
    (lines, z_n)
}

fn z_ts(day: &str) -> String {
    format!("{day}T21:05:13.0000000+02:00")
}

/// The mirror's journal line of a `ReportZ` it sent: the gateway issued Z `fiscal_id`.
fn journal_z(day: &str, n: u64, fiscal_id: &str) -> String {
    let ts = z_ts(day);
    json!({
        "ts": ts, "pid": PID, "n": n, "verb": "ReportZ", "result": "match",
        "webcheck_accepted": true, "gateway_accepted": true,
        "steps": [{"command_type": "Z_REPORT", "idempotency_key": format!("wcmirror:{ts}:{PID}:{n}"),
                   "http": 200, "ok": true, "document_state": "ACK", "fiscal_id": fiscal_id}],
        "notes": [],
    })
    .to_string()
}

fn spool_dir(files: &[(&str, Vec<String>)]) -> (tempfile::TempDir, Vec<PathBuf>) {
    let dir = tempfile::tempdir().unwrap();
    let mut paths = Vec::new();
    for (name, lines) in files {
        let path = dir.path().join(name);
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        paths.push(path);
    }
    paths.sort();
    (dir, paths)
}

// ── the gateway ─────────────────────────────────────────────────────────────

/// The gateway's reprint route, by Z number; it remembers what it was asked.
#[derive(Default)]
struct Gateway {
    answers: BTreeMap<String, GatewayZ>,
    asked: Vec<String>,
}

impl Gateway {
    fn with(mut self, number: &str, xml: String, drawer: Option<i64>, mode: &str) -> Self {
        self.answers.insert(
            number.to_owned(),
            GatewayZ {
                report_xml: Some(xml),
                cash_in_safe_kop: drawer,
                opening_cash_mode: Some(mode.to_owned()),
            },
        );
        self
    }
}

impl GatewayReader for Gateway {
    fn z_report(&mut self, gateway_fn: &str, number: &str) -> Result<GatewayZ, String> {
        assert_eq!(gateway_fn, GW_FN, "asked for the gateway's own register");
        self.asked.push(number.to_owned());
        self.answers
            .get(number)
            .cloned()
            .ok_or_else(|| "HTTP 404 DOCUMENT_NOT_FOUND".to_owned())
    }
}

fn pair() -> Pair {
    Pair {
        webcheck: WC_FN.to_owned(),
        gateway: GW_FN.to_owned(),
    }
}

/// The values printed after `label` on its line of the report (label, WebCheck, gateway,
/// difference), split on blanks; panics when there is no such line.
fn cells(report: &str, label: &str) -> Vec<String> {
    let line = report
        .lines()
        .find(|l| l.trim_start().starts_with(label))
        .unwrap_or_else(|| panic!("no line {label:?} in\n{report}"));
    line.trim_start()[label.len()..]
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn has_line(report: &str, label: &str) -> bool {
    report.lines().any(|l| l.trim_start().starts_with(label))
}

// ── one day: two sales, a service deposit ───────────────────────────────────

/// WebCheck's Z of the standard day: 100.00 cash + 50.00 card in group А (VAT 25.00), a
/// 200.00 service deposit.
fn webcheck_standard(z_no: u32) -> String {
    webcheck_z(
        z_no,
        "<TXS TX=\"1\" wchkain=\"25.00\" wchkaout=\"0.00\" TS=\"20261207\" N=\"А\" TXPR=\"20.00\" TXI=\"25.00\" TXO=\"0.00\" SMI=\"150.00\" SMO=\"0.00\" DTPR=\"0.00\" DTI=\"0.00\" DTO=\"0\" TXTY=\"0\" TXAL=\"0\"/>\
         <M T=\"0\" NM=\"Готівка\" SMI=\"100.00\" SMO=\"0.00\"/>\
         <M T=\"1\" NM=\"Картка\" SMI=\"50.00\" SMO=\"0.00\"/>\
         <NC NI=\"2\" NO=\"0\"/>\
         <IO  NM = 'ГОТІВКА' SMI=\"200.00\" SMO=\"0.00\"/>\
         <EPZ EPC=\"0\" EPCS=\"0\" EPSM=\"0\"></EPZ>",
    )
}

/// The gateway's Z of the same day.
fn gateway_standard(z_no: u32) -> String {
    gateway_z(
        z_no,
        "<TXS DTPR=\"0\" SMI=\"15000\" SMO=\"0\" TS=\"20261207\" TX=\"1\" TXAL=\"0\" TXI=\"2500\" TXO=\"0\" TXPR=\"20.00\" TXTY=\"0\"></TXS>\
         <M NM=\"ГОТІВКА\" SMI=\"10000\" SMO=\"0\" T=\"0\"></M>\
         <M NM=\"КАРТКА\" SMI=\"5000\" SMO=\"0\" T=\"1\"></M>\
         <IO NM=\"ГОТІВКА\" SMI=\"20000\" SMO=\"0\" T=\"0\"></IO>\
         <NC NI=\"2\" NO=\"0\"></NC>",
    )
}

fn standard_receipts() -> Vec<String> {
    vec![
        receipt(GOODS[0], "100.00", 1),
        receipt(GOODS[1], "50.00", 2),
    ]
}

const DAY: &str = "2026-12-07";

fn standard_day() -> (tempfile::TempDir, Vec<PathBuf>, String) {
    let (lines, z_n) = shift(DAY, 1, &standard_receipts(), &webcheck_standard(15));
    let (dir, files) = spool_dir(&[("calls-20261207.jsonl", lines)]);
    (dir, files, journal_z(DAY, z_n, "Z-1"))
}

#[test]
fn a_shift_both_sides_agree_on_is_equal_line_by_line() {
    let (_dir, files, journal) = standard_day();
    let mut gateway = Gateway::default().with("Z-1", gateway_standard(3), Some(30_000), "RESET");
    let report = reconcile(
        &files,
        &journal,
        &pair(),
        &Day::Date(DAY.into()),
        &mut gateway,
    )
    .unwrap();

    assert!(
        report.starts_with(&format!(
            "Звірка Z-звітів за {DAY}: каса WebCheck {WC_FN} — каса шлюзу {GW_FN}\n"
        )),
        "{report}"
    );
    assert!(
        report.contains("Зміна 1: відкрита 2026-12-07 08:00:00, Z WebCheck 2026-12-07 21:05:13"),
        "{report}"
    );
    assert_eq!(gateway.asked, ["Z-1"], "the gateway's Z the journal names");
    assert_eq!(
        cells(&report, "Номер Z"),
        [
            "15",
            "3",
            "не",
            "порівнюється:",
            "у",
            "кожної",
            "каси",
            "своя",
            "нумерація"
        ]
    );
    assert_eq!(cells(&report, "Чеків продажу"), ["2", "2"]);
    assert_eq!(cells(&report, "Чеків повернення"), ["0", "0"]);
    assert_eq!(
        cells(&report, "Оборот продажу, група А"),
        ["150.00", "150.00"]
    );
    assert_eq!(cells(&report, "ПДВ продажу, група А"), ["25.00", "25.00"]);
    assert_eq!(
        cells(&report, "Оплата «ГОТІВКА», продаж"),
        ["100.00", "100.00"]
    );
    assert_eq!(
        cells(&report, "Оплата «КАРТКА», продаж"),
        ["50.00", "50.00"]
    );
    assert_eq!(cells(&report, "Службове внесення"), ["200.00", "200.00"]);
    assert_eq!(cells(&report, "Службова видача"), ["0.00", "0.00"]);
    assert_eq!(cells(&report, "Готівка в касі"), ["300.00", "300.00"]);
    // Lines that are zero on both sides are left out; nothing is allowed, nothing differs.
    for absent in [
        "Оборот повернень",
        "Акциз/збір",
        "Видано готівки",
        "Допустимі відмінності",
    ] {
        assert!(!has_line(&report, absent), "{absent}: {report}");
    }
    assert!(report.ends_with("  Підсумок: EQUAL\n"), "{report}");
}

#[test]
fn a_receipt_the_gateway_does_not_have_shows_in_every_line_it_moves() {
    let (_dir, files, journal) = standard_day();
    // The gateway never got the 100.00 cash sale.
    let short = gateway_z(
        3,
        "<TXS DTPR=\"0\" SMI=\"5000\" SMO=\"0\" TS=\"20261207\" TX=\"1\" TXAL=\"0\" TXI=\"833\" TXO=\"0\" TXPR=\"20.00\" TXTY=\"0\"></TXS>\
         <M NM=\"КАРТКА\" SMI=\"5000\" SMO=\"0\" T=\"1\"></M>\
         <IO NM=\"ГОТІВКА\" SMI=\"20000\" SMO=\"0\" T=\"0\"></IO>\
         <NC NI=\"1\" NO=\"0\"></NC>",
    );
    let mut gateway = Gateway::default().with("Z-1", short, Some(20_000), "RESET");
    let report = reconcile(&files, &journal, &pair(), &Day::Last, &mut gateway).unwrap();

    assert_eq!(cells(&report, "Чеків продажу"), ["2", "1", "-1"]);
    assert_eq!(
        cells(&report, "Оборот продажу, група А"),
        ["150.00", "50.00", "-100.00"]
    );
    assert_eq!(
        cells(&report, "ПДВ продажу, група А"),
        ["25.00", "8.33", "-16.67"]
    );
    assert_eq!(
        cells(&report, "Оплата «ГОТІВКА», продаж"),
        ["100.00", "—", "-100.00"]
    );
    assert_eq!(
        cells(&report, "Готівка в касі"),
        ["300.00", "200.00", "-100.00"]
    );
    // What agrees stays without a difference.
    assert_eq!(
        cells(&report, "Оплата «КАРТКА», продаж"),
        ["50.00", "50.00"]
    );
    assert_eq!(cells(&report, "Службове внесення"), ["200.00", "200.00"]);
    assert!(
        report.ends_with("  Підсумок: DIFFERS (5 lines)\n"),
        "{report}"
    );
}

#[test]
fn the_zero_vat_row_of_an_excise_group_and_the_old_card_code_are_allowed() {
    // One 105.00 sale of «ГБ» goods (excise 5 %) by card. WebCheck adds a zero row «Б» — the
    // VAT letter of «ГБ» — and, before ~April 2025, wrote the card's code as 2.
    let wc = webcheck_z(
        15,
        "<TXS TX=\"2\" wchkain=\"0.00\" wchkaout=\"0.00\" TS=\"20261207\" N=\"Б\" TXPR=\"0.00\" TXI=\"0.00\" TXO=\"0.00\" SMI=\"0.00\" SMO=\"0.00\" DTPR=\"0.00\" DTI=\"0.00\" DTO=\"0\" TXTY=\"0\" TXAL=\"0\"/>\
         <TXS TX=\"5\" TS=\"20261207\" N=\"ГБ\" TXPR=\"0.00\" TXI=\"0.00\" TXO=\"0.00\" SMI=\"105.00\" SMO=\"0.00\" DTPR=\"5.00\" DTI=\"5.00\" DTO=\"0.00\" TXTY=\"0\" TXAL=\"2\"/>\
         <M T=\"2\" NM=\"Картка\" SMI=\"105.00\" SMO=\"0.00\"/>\
         <NC NI=\"1\" NO=\"0\"/>\
         <IO  NM = 'ГОТІВКА' SMI=\"0.00\" SMO=\"0.00\"/>\
         <EPZ EPC=\"0\" EPCS=\"0\" EPSM=\"0\"></EPZ>",
    );
    let ours = gateway_z(
        3,
        "<TXS DTI=\"500\" DTPR=\"5.00\" SMI=\"10500\" SMO=\"0\" TS=\"20261207\" TX=\"5\" TXAL=\"2\" TXI=\"0\" TXO=\"0\" TXPR=\"0.00\" TXTY=\"0\"></TXS>\
         <M NM=\"КАРТКА\" SMI=\"10500\" SMO=\"0\" T=\"1\"></M>\
         <NC NI=\"1\" NO=\"0\"></NC>",
    );
    let (lines, z_n) = shift(DAY, 1, &[receipt(GOODS[0], "105.00", 2)], &wc);
    let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", lines)]);
    let mut gateway = Gateway::default().with("Z-1", ours, Some(0), "RESET");
    let report = reconcile(
        &files,
        &journal_z(DAY, z_n, "Z-1"),
        &pair(),
        &Day::Last,
        &mut gateway,
    )
    .unwrap();

    assert_eq!(
        cells(&report, "Оборот продажу, група ГБ"),
        ["105.00", "105.00"]
    );
    assert_eq!(
        cells(&report, "Акциз/збір продажу, група ГБ"),
        ["5.00", "5.00"]
    );
    assert_eq!(
        cells(&report, "Оплата «КАРТКА», продаж"),
        ["105.00", "105.00"]
    );
    assert!(
        !has_line(&report, "Група Б"),
        "the zero row is not a difference: {report}"
    );
    assert!(!has_line(&report, "Оплата «КАРТКА», код форми"), "{report}");
    assert!(
        report.contains("  Допустимі відмінності (не рахуються):\n"),
        "{report}"
    );
    assert!(
        report.contains(
            "    (а) група Б: рядок з нулями є лише у WebCheck — це літера ПДВ складеної групи ГБ"
        ),
        "{report}"
    );
    assert!(
        report.contains("    (б) оплата «КАРТКА»: код форми 2 у WebCheck, 1 у шлюзу"),
        "{report}"
    );
    assert!(report.ends_with("  Підсумок: EQUAL\n"), "{report}");
}

#[test]
fn a_zero_row_no_composite_explains_and_another_code_are_differences() {
    // The same, but the zero row is «В» (no «ГВ» exists) and the card is code 0 on the gateway.
    let wc = webcheck_z(
        15,
        "<TXS TX=\"3\" N=\"В\" TXPR=\"7.00\" TXI=\"0.00\" TXO=\"0.00\" SMI=\"0.00\" SMO=\"0.00\" DTPR=\"0.00\" DTI=\"0.00\" DTO=\"0\"/>\
         <M T=\"1\" NM=\"Картка\" SMI=\"10.00\" SMO=\"0.00\"/><NC NI=\"1\" NO=\"0\"/>",
    );
    let ours = gateway_z(
        3,
        "<M NM=\"Картка\" SMI=\"1000\" SMO=\"0\" T=\"0\"></M><NC NI=\"1\" NO=\"0\"></NC>",
    );
    let (lines, z_n) = shift(DAY, 1, &[], &wc);
    let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", lines)]);
    let mut gateway = Gateway::default().with("Z-1", ours, Some(1_000), "RESET");
    let report = reconcile(
        &files,
        &journal_z(DAY, z_n, "Z-1"),
        &pair(),
        &Day::Last,
        &mut gateway,
    )
    .unwrap();

    assert_eq!(cells(&report, "Група В: рядок з нулями"), ["є", "—", "≠"]);
    assert_eq!(
        cells(&report, "Оплата «КАРТКА», код форми"),
        ["1", "0", "≠"]
    );
    // The gateway took the card as cash: 10.00 in its drawer that WebCheck's has not.
    assert_eq!(
        cells(&report, "Готівка в касі"),
        ["0.00", "10.00", "+10.00"]
    );
    assert!(!report.contains("Допустимі відмінності"), "{report}");
    assert!(
        report.ends_with("  Підсумок: DIFFERS (3 lines)\n"),
        "{report}"
    );
}

#[test]
fn a_drawer_the_gateway_carries_between_shifts_is_not_compared() {
    let (_dir, files, journal) = standard_day();
    // 1000.00 carried in from the day before, on top of the shift's own 300.00.
    let mut gateway = Gateway::default().with("Z-1", gateway_standard(3), Some(130_000), "CARRY");
    let report = reconcile(&files, &journal, &pair(), &Day::Last, &mut gateway).unwrap();

    assert_eq!(
        cells(&report, "Готівка в касі"),
        [
            "300.00",
            "1300.00",
            "не",
            "порівнюється",
            "(шлюз",
            "переносить",
            "залишок)"
        ]
    );
    assert!(
        report
            .contains("    (в) готівка в касі: шлюз переносить залишок між змінами (режим carry)"),
        "{report}"
    );
    assert!(report.ends_with("  Підсумок: EQUAL\n"), "{report}");

    // A drawer the gateway does not know yet (its shift is not closed) is not compared either —
    // and is no allowed difference.
    let (_dir, files, journal) = standard_day();
    let mut gateway = Gateway::default().with("Z-1", gateway_standard(3), None, "RESET");
    let report = reconcile(&files, &journal, &pair(), &Day::Last, &mut gateway).unwrap();
    assert_eq!(
        cells(&report, "Готівка в касі"),
        [
            "300.00",
            "—",
            "невідомо:",
            "зміна",
            "шлюзу",
            "ще",
            "не",
            "закрита"
        ]
    );
    assert!(!report.contains("Допустимі відмінності"), "{report}");
    assert!(report.ends_with("  Підсумок: EQUAL\n"), "{report}");
}

#[test]
fn two_shifts_of_a_day_are_two_tables_each_with_its_own_gateway_z() {
    let (mut lines, z1) = shift(DAY, 1, &standard_receipts(), &webcheck_standard(15));
    // The evening shift: one 20.00 cash sale.
    let evening_wc = webcheck_z(
        16,
        "<TXS TX=\"1\" N=\"А\" TXPR=\"20.00\" TXI=\"3.33\" TXO=\"0.00\" SMI=\"20.00\" SMO=\"0.00\" DTPR=\"0.00\" DTI=\"0.00\" DTO=\"0\"/>\
         <M T=\"0\" NM=\"Готівка\" SMI=\"20.00\" SMO=\"0.00\"/><NC NI=\"1\" NO=\"0\"/><IO NM='ГОТІВКА' SMI='0.00' SMO='0.00'/>",
    );
    let evening_gw = gateway_z(
        4,
        "<TXS DTPR=\"0\" SMI=\"2000\" SMO=\"0\" TX=\"1\" TXAL=\"0\" TXI=\"333\" TXO=\"0\" TXPR=\"20.00\" TXTY=\"0\"></TXS>\
         <M NM=\"ГОТІВКА\" SMI=\"2000\" SMO=\"0\" T=\"0\"></M><NC NI=\"1\" NO=\"0\"></NC>",
    );
    // Its calls carry the evening's time (the shift helper stamps 08:00 / 21:05; here 22:xx).
    let (evening, z2) = shift(DAY, 100, &[receipt(GOODS[1], "20.00", 1)], &evening_wc);
    let evening: Vec<String> = evening
        .into_iter()
        .map(|l| {
            l.replace("T08:00:00", "T22:00:00")
                .replace("T21:05:13", "T22:30:00")
        })
        .collect();
    lines.extend(evening);
    // And a shift of the day before, in its own file.
    let (before, z0) = shift(
        "2026-12-06",
        500,
        &[receipt(GOODS[0], "100.00", 1)],
        &webcheck_standard(14),
    );
    let (_dir, files) = spool_dir(&[
        ("calls-20261206.jsonl", before),
        ("calls-20261207.jsonl", lines),
    ]);
    let journal = [
        journal_z("2026-12-06", z0, "Z-0"),
        journal_z(DAY, z1, "Z-1"),
        journal_z(DAY, z2, "Z-2").replace("T21:05:13", "T22:30:00"),
    ]
    .join("\n");
    let gateway = || {
        Gateway::default()
            .with("Z-0", gateway_standard(2), Some(30_000), "RESET")
            .with("Z-1", gateway_standard(3), Some(30_000), "RESET")
            .with("Z-2", evening_gw.clone(), Some(2_000), "RESET")
    };

    let mut last = gateway();
    let report = reconcile(&files, &journal, &pair(), &Day::Last, &mut last).unwrap();
    assert_eq!(last.asked, ["Z-1", "Z-2"], "{report}");
    assert!(
        report.starts_with(&format!("Звірка Z-звітів за {DAY}:")),
        "{report}"
    );
    assert!(
        report.contains("Зміна 1: відкрита 2026-12-07 08:00:00, Z WebCheck 2026-12-07 21:05:13\n"),
        "{report}"
    );
    assert!(
        report.contains("Зміна 2: відкрита 2026-12-07 22:00:00, Z WebCheck 2026-12-07 22:30:00\n"),
        "{report}"
    );
    assert!(!report.contains("Зміна 3"), "{report}");
    assert_eq!(report.matches("  Підсумок: EQUAL\n").count(), 2, "{report}");
    let second = &report[report.find("Зміна 2").unwrap()..];
    assert_eq!(cells(second, "Номер Z")[..2], ["16", "4"]);
    assert_eq!(
        cells(second, "Оплата «ГОТІВКА», продаж"),
        ["20.00", "20.00"]
    );

    // The day before, by its date: its one shift only.
    let mut before = gateway();
    let report = reconcile(
        &files,
        &journal,
        &pair(),
        &Day::Date("2026-12-06".into()),
        &mut before,
    )
    .unwrap();
    assert_eq!(before.asked, ["Z-0"], "{report}");
    assert_eq!(report.matches("Підсумок").count(), 1, "{report}");
    assert_eq!(cells(&report, "Номер Z")[..2], ["14", "2"]);

    // A day without shifts.
    let mut none = gateway();
    let report = reconcile(
        &files,
        &journal,
        &pair(),
        &Day::Date("2026-12-01".into()),
        &mut none,
    )
    .unwrap();
    assert!(
        report.contains("Змін цієї каси за цей день у записі немає."),
        "{report}"
    );
    assert!(none.asked.is_empty());
}

#[test]
fn a_shift_still_open_is_said_to_be_open_and_nothing_is_compared() {
    let (mut lines, z_n) = shift(DAY, 1, &standard_receipts(), &webcheck_standard(15));
    let next = "2026-12-08T08:00:00.0000000+02:00";
    lines.push(call(
        next,
        50,
        "OpenShift",
        &[params(&format!("OperatorID='{CASHIER_ID}'"))],
        "true",
    ));
    lines.push(call(
        next,
        51,
        "FiscalReceipt",
        &[receipt(GOODS[0], "10.00", 1)],
        "true",
    ));
    let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", lines)]);
    let mut gateway = Gateway::default().with("Z-1", gateway_standard(3), Some(30_000), "RESET");
    let report = reconcile(
        &files,
        &journal_z(DAY, z_n, "Z-1"),
        &pair(),
        &Day::Last,
        &mut gateway,
    )
    .unwrap();

    assert_eq!(
        report,
        format!(
            "Звірка Z-звітів за 2026-12-08: каса WebCheck {WC_FN} — каса шлюзу {GW_FN}\n\n\
             Зміна 1: відкрита 2026-12-08 08:00:00, ще не закрита — звіряти нічого.\n"
        )
    );
    assert!(gateway.asked.is_empty(), "nothing asked of the gateway");
}

#[test]
fn what_cannot_be_compared_is_said_and_never_guessed() {
    // Through the add-in: WebCheck keeps its Z to itself.
    let ts = z_ts(DAY);
    let add_in = vec![
        json!({"v":1,"ts":ts,"pid":PID,"n":1,"verb":"AddIn.Call",
               "args":["5","OpenShift","dev","<InputParameters><Parameters CashierVATIN=\"3123456789\"/></InputParameters>","","0","0"],
               "out":[WC_FN, format!("<inputparameters><parameters fn='{WC_FN}' operatorid='3123456789'/></inputparameters>"), "", "0", "0"],
               "ret":"true","error":null,"elapsed_ms":5}).to_string(),
        json!({"v":1,"ts":ts,"pid":PID,"n":2,"verb":"AddIn.Call",
               "args":["6","CloseShift","dev","<InputParameters><Parameters CashierVATIN=\"3123456789\"/></InputParameters>","","0","0"],
               "out":[WC_FN, format!("<inputparameters><parameters fn='{WC_FN}' operatorid='3123456789'/></inputparameters>"), "<OutputParameters><Parameters NumberOfChecks='2'/></OutputParameters>", "7", "99"],
               "ret":"true","error":null,"elapsed_ms":5}).to_string(),
    ];
    let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", add_in)]);
    let mut gateway = Gateway::default().with("Z-1", gateway_standard(3), Some(30_000), "RESET");
    let journal = journal_z(DAY, 2, "Z-1");
    let report = reconcile(&files, &journal, &pair(), &Day::Last, &mut gateway).unwrap();
    assert!(report.contains("  Не звірено: Z-звіту WebCheck у записі немає: 1С працює з WebCheck через драйвер обладнання"), "{report}");
    assert!(report.ends_with("  Підсумок: NOT COMPARED\n"), "{report}");
    assert!(gateway.asked.is_empty());

    // Through the COM object, but no status read after the Z; then one that is a plain status.
    for answer in [None, Some(status("1"))] {
        let (mut lines, z_n) = shift(DAY, 1, &[], &webcheck_standard(15));
        lines.pop();
        if let Some(answer) = &answer {
            lines.push(call(&ts, z_n + 1, "StatusBarXML", &[], answer));
        }
        let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", lines)]);
        let report = reconcile(
            &files,
            &journal_z(DAY, z_n, "Z-1"),
            &pair(),
            &Day::Last,
            &mut gateway,
        )
        .unwrap();
        let why = match answer {
            None => "після ReportZ 1С не запитала StatusBarXML",
            Some(_) => "відповідь StatusBarXML після ReportZ — не Z-звіт цієї каси",
        };
        assert!(
            report.contains(&format!(
                "  Не звірено: Z-звіту WebCheck у записі немає: {why}"
            )),
            "{report}"
        );
    }

    // An X report between the Z and the status read takes the Z's place in WebCheck.
    let (mut lines, z_n) = shift(DAY, 1, &[], &webcheck_standard(15));
    let z_answer = lines.pop().unwrap();
    lines.push(call(&ts, z_n + 1, "ReportX", &[params("")], "true"));
    lines.push(z_answer);
    let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", lines)]);
    let report = reconcile(
        &files,
        &journal_z(DAY, z_n, "Z-1"),
        &pair(),
        &Day::Last,
        &mut gateway,
    )
    .unwrap();
    assert!(
        report.contains("  Не звірено: Z-звіту WebCheck у записі немає: після ReportZ"),
        "{report}"
    );

    // The mirror has not sent the Z yet; the gateway refused it; the gateway does not answer.
    let (_dir, files, _) = standard_day();
    let (_, z_n) = shift(DAY, 1, &standard_receipts(), "");
    let refused = json!({"ts": z_ts(DAY), "pid": PID, "n": z_n, "verb": "ReportZ", "result": "diverged",
        "steps": [{"command_type": "Z_REPORT", "ok": false, "http": 409, "error_code": "Z_QUIESCENCE_PENDING"}]})
    .to_string();
    for (journal, why) in [
        (String::new(), "зеркало ще не надсилало цей Z шлюзу"),
        (refused, "шлюз цього Z не видав (Z_QUIESCENCE_PENDING)"),
        (
            journal_z(DAY, z_n, "Z-404"),
            "шлюз не віддав свій Z: HTTP 404 DOCUMENT_NOT_FOUND",
        ),
    ] {
        let report = reconcile(&files, &journal, &pair(), &Day::Last, &mut gateway).unwrap();
        assert!(
            report.contains(&format!("  Не звірено: {why}")),
            "{why}: {report}"
        );
        assert!(report.ends_with("  Підсумок: NOT COMPARED\n"), "{report}");
    }
}

#[test]
fn the_report_carries_numbers_only_and_none_of_the_recording_s_people_goods_or_tax_numbers() {
    let (_dir, files, journal) = standard_day();
    let recording: String = files
        .iter()
        .map(|f| std::fs::read_to_string(f).unwrap())
        .collect();
    // The recording does hold them — the test would prove nothing otherwise.
    for private in
        GOODS
            .iter()
            .copied()
            .chain([CASHIER_NAME, CASHIER_ID, TAX_NUMBER, "4111****1111"])
    {
        assert!(recording.contains(private), "{private}");
    }
    // A Z the gateway refused, its message naming the goods and the cashier (as a gateway's
    // refusal may): only the refusal's code is printed.
    let (_, z_n) = shift(DAY, 1, &standard_receipts(), "");
    let refused = json!({"ts": z_ts(DAY), "pid": PID, "n": z_n, "verb": "ReportZ", "result": "diverged",
        "steps": [{"command_type": "Z_REPORT", "ok": false, "http": 422, "error_code": "Z_REFUSED",
                   "error_message": format!("{} sold by {CASHIER_NAME} ({CASHIER_ID})", GOODS[0])}]})
    .to_string();
    let mut reports = Vec::new();
    for (mode, drawer) in [("RESET", Some(30_000)), ("CARRY", Some(1)), ("RESET", None)] {
        let mut gateway = Gateway::default().with("Z-1", gateway_standard(3), drawer, mode);
        let report = reconcile(&files, &journal, &pair(), &Day::Last, &mut gateway).unwrap();
        reports.push(report);
    }
    let mut nothing = Gateway::default();
    let refusal = reconcile(&files, &refused, &pair(), &Day::Last, &mut nothing).unwrap();
    reports.push(refusal.clone());
    for report in &reports {
        for private in GOODS.iter().copied().chain([
            CASHIER_NAME,
            "Петренко",
            "Марія",
            CASHIER_ID,
            TAX_NUMBER,
            "4111",
            "rrn",
        ]) {
            assert!(
                !report.contains(private),
                "{private:?} in the report:\n{report}"
            );
        }
    }
    assert!(
        refusal.contains("  Не звірено: шлюз цього Z не видав (Z_REFUSED)\n"),
        "{refusal}"
    );
}

// ── the program, against a stand-in reprint route ───────────────────────────

/// A gateway's reprint route: answers `GET /v1/print/<fn>?number=<n>` from `answers` (by the
/// request's path and query), 404 otherwise. Returns its base URL and the paths it was asked.
fn print_route(
    answers: BTreeMap<String, String>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = asked.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            while !String::from_utf8_lossy(&request).contains("\r\n\r\n") {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buffer[..n]),
                }
            }
            let text = String::from_utf8_lossy(&request).into_owned();
            let path = text.split_whitespace().nth(1).unwrap_or("").to_owned();
            sink.lock().unwrap().push(path.clone());
            let (status, body) = match answers.get(&path) {
                Some(body) => ("200 OK", body.clone()),
                None => (
                    "404 Not Found",
                    r#"{"ok":false,"error_code":"DOCUMENT_NOT_FOUND"}"#.to_owned(),
                ),
            };
            let _ = stream.write_all(
                format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes(),
            );
        }
    });
    (base, asked)
}

fn reprint_answer(xml: &str, drawer: i64, mode: &str) -> String {
    json!({"ok": true, "schema_version": "1.0", "print": {"kind": "Z_REPORT", "fiscal_id": "Z 1"},
           "z_report": {"report_xml": xml, "cash_in_safe_kop": drawer, "opening_cash_mode": mode}})
    .to_string()
}

fn write_journal(dir: &Path, text: &str) -> PathBuf {
    let path = dir.join("journal.jsonl");
    std::fs::write(&path, text).unwrap();
    path
}

#[test]
fn the_program_reads_the_gateway_s_z_over_its_reprint_route() {
    let (lines, z_n) = shift(DAY, 1, &standard_receipts(), &webcheck_standard(15));
    let (dir, _) = spool_dir(&[("calls-20261207.jsonl", lines)]);
    let journal = write_journal(dir.path(), &journal_z(DAY, z_n, "Z 1"));
    let mut answers = BTreeMap::new();
    answers.insert(
        format!("/v1/print/{GW_FN}?number=Z%201"),
        reprint_answer(&gateway_standard(3), 30_000, "RESET"),
    );
    let (base, asked) = print_route(answers);
    let base = base.as_str();
    let spool = dir.path().to_str().unwrap();
    let journal = journal.to_str().unwrap();
    let pair = format!("{WC_FN}={GW_FN}");
    let pair = pair.as_str();
    let own_address = format!("{GW_FN}={base}");

    let output = Command::new(BIN)
        .args([
            "reconcile",
            "--gateway",
            base,
            "--journal",
            journal,
            "--date",
            DAY,
            pair,
            spool,
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.ends_with("  Підсумок: EQUAL\n"), "{stdout}");
    assert_eq!(
        *asked.lock().unwrap(),
        [format!("/v1/print/{GW_FN}?number=Z%201")]
    );

    // The register's own address (`--gateway-map`) wins over --gateway; --last is the default.
    let output = Command::new(BIN)
        .args([
            "reconcile",
            "--gateway",
            "http://127.0.0.1:9",
            "--gateway-map",
            own_address.as_str(),
            "--journal",
            journal,
            "--last",
            pair,
            spool,
        ])
        .output()
        .unwrap();
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .ends_with("  Підсумок: EQUAL\n"));

    // A gateway that is not there: said for the shift, the program still answers.
    let output = Command::new(BIN)
        .args([
            "reconcile",
            "--gateway",
            "http://127.0.0.1:9",
            "--journal",
            journal,
            pair,
            spool,
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(
        stdout.contains("  Не звірено: шлюз не віддав свій Z: "),
        "{stdout}"
    );

    // Wrong use is refused with a reason.
    for args in [
        vec!["reconcile", "--journal", journal, pair, spool],
        vec!["reconcile", "--gateway", base, pair, spool],
        vec!["reconcile", "--gateway", base, "--journal", journal, spool],
        vec![
            "reconcile",
            "--gateway",
            base,
            "--journal",
            journal,
            "4000000001",
            spool,
        ],
        vec![
            "reconcile",
            "--gateway",
            base,
            "--journal",
            journal,
            "=4000000002",
            spool,
        ],
        vec![
            "reconcile",
            "--gateway",
            base,
            "--journal",
            journal,
            "--date",
            "2026-12-7",
            pair,
            spool,
        ],
        vec![
            "reconcile",
            "--gateway",
            base,
            "--journal",
            journal,
            "--date",
            DAY,
            "--last",
            pair,
            spool,
        ],
        vec![
            "reconcile",
            "--gateway",
            base,
            "--journal",
            journal,
            pair,
            "/nonexistent/prro-mirror-spool",
        ],
    ] {
        let output = Command::new(BIN).args(&args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(!output.stderr.is_empty(), "{args:?}");
    }
}
