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

/// The tax of a group is compared on its own: the same turnover with a VAT a kopeck apart is a
/// difference of that one line, with both amounts and the difference — the cheap real-world check
/// of the gateway's tax against the reference program's (2026-12-20).
#[test]
fn a_vat_that_differs_alone_is_one_differing_line_with_its_amounts() {
    let (_dir, files, journal) = standard_day();
    let off_by_a_kopeck = gateway_z(
        3,
        "<TXS DTPR=\"0\" SMI=\"15000\" SMO=\"0\" TS=\"20261207\" TX=\"1\" TXAL=\"0\" TXI=\"2499\" TXO=\"0\" TXPR=\"20.00\" TXTY=\"0\"></TXS>\
         <M NM=\"ГОТІВКА\" SMI=\"10000\" SMO=\"0\" T=\"0\"></M>\
         <M NM=\"КАРТКА\" SMI=\"5000\" SMO=\"0\" T=\"1\"></M>\
         <IO NM=\"ГОТІВКА\" SMI=\"20000\" SMO=\"0\" T=\"0\"></IO>\
         <NC NI=\"2\" NO=\"0\"></NC>",
    );
    let mut gateway = Gateway::default().with("Z-1", off_by_a_kopeck, Some(30_000), "RESET");
    let report = reconcile(&files, &journal, &pair(), &Day::Last, &mut gateway).unwrap();

    assert_eq!(
        cells(&report, "Оборот продажу, група А"),
        ["150.00", "150.00"]
    );
    assert_eq!(
        cells(&report, "ПДВ продажу, група А"),
        ["25.00", "24.99", "-0.01"]
    );
    assert!(
        report.ends_with("  Підсумок: DIFFERS (1 lines)\n"),
        "{report}"
    );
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
    let mut gateway = Gateway::default().with("Z-1", gateway_standard(3), Some(30_000), "RESET");

    // WebCheck's Z is in the recording but cannot be read: said, not replaced by a sum.
    let unreadable = webcheck_z(15, "<IO NM='ГОТІВКА' SMI='1.234.56' SMO='0.00'/>");
    let (lines, z_n) = shift(DAY, 1, &standard_receipts(), &unreadable);
    let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", lines)]);
    let journal = journal_z(DAY, z_n, "Z-1");
    let report = reconcile(&files, &journal, &pair(), &Day::Last, &mut gateway).unwrap();
    assert!(
        report.contains("  WebCheck: за Z-звітом із запису\n"),
        "{report}"
    );
    assert!(
        report.contains(
            "  Не звірено: Z-звіт WebCheck у записі не читається (<IO> SMI: not a sum)\n"
        ),
        "{report}"
    );
    assert!(report.ends_with("  Підсумок: NOT COMPARED\n"), "{report}");
    assert!(gateway.asked.is_empty());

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

// ── no Z in the recording: WebCheck's side summed from the shift's receipts ──

/// A call through the equipment-driver add-in (`AddIn.Call`, method `method`): what 1C passed
/// (with the cashier) and `out`, the parameters as the add-in left them — its XML for WebCheck.
fn add_in_call(ts: &str, n: u64, method: &str, out: &[String], ret: Option<&str>) -> String {
    let given = format!(
        "<InputParameters><Parameters CashierVATIN=\"{CASHIER_ID}\" CashierName=\"{CASHIER_NAME}\"/></InputParameters>"
    );
    // No answer: WebCheck threw.
    let error = ret.map_or_else(|| json!("COMException: WebCheck"), |_| json!(null));
    json!({
        "v": 1, "ts": ts, "pid": PID, "n": n, "verb": "AddIn.Call",
        "args": [method, "", "dev", given, "", "0", "0"], "out": out,
        "ret": ret, "error": error, "elapsed_ms": 5,
    })
    .to_string()
}

/// The `<Check>` the add-in builds from 1C's driver XML (`Vk.XMLvkToCom`): one line, one payment.
fn add_in_check(operation: u32, good: &str, sum: &str, tax: &str, payment_id: u32) -> String {
    format!(
        "<Check FN='{WC_FN}' OperationType='{operation}'><Goods><Good Code ='000' Name='{good}' Quantity='1' Price='{sum}' Sum='{sum}' TaxRate='{tax}' Uktzed='' Excisestamp=''/></Goods>\
         <Payments><Payment ID ='{payment_id}' Sum='{sum}'/></Payments></Check>"
    )
}

/// `ProcessCheck` (method 14) of `check`, answered `ret`.
fn add_in_receipt(ts: &str, n: u64, check: String, ret: Option<&str>) -> String {
    let out = [
        WC_FN.to_owned(),
        "False".to_owned(),
        check,
        "1".to_owned(),
        "15".to_owned(),
        format!("9{n}"),
        String::new(),
    ];
    add_in_call(ts, n, "14", &out, ret)
}

fn add_in_params(attrs: &str) -> String {
    format!("<inputparameters><parameters {attrs} fn='{WC_FN}' operatorid='{CASHIER_ID}'/></inputparameters>")
}

/// An add-in day: open, a 200.00 deposit, sales of 100.00 cash and 50.00 card (group А), a
/// 10.00 cash return, `extra` calls, the Z (WebCheck's shift 15). Returns the lines and the n
/// of the `CloseShift`.
fn add_in_day(extra: Vec<String>) -> (Vec<String>, u64) {
    let open = format!("{DAY}T08:00:00.0000000+02:00");
    let mut lines = vec![
        add_in_call(
            &open,
            1,
            "5",
            &[
                WC_FN.to_owned(),
                add_in_params(""),
                String::new(),
                "0".to_owned(),
                "0".to_owned(),
            ],
            Some("true"),
        ),
        add_in_call(
            &open,
            2,
            "7",
            &[
                WC_FN.to_owned(),
                add_in_params("sumin='200'"),
                "200".to_owned(),
            ],
            Some("true"),
        ),
        add_in_receipt(
            &open,
            3,
            add_in_check(0, GOODS[0], "100.00", "А", 1),
            Some("true"),
        ),
        add_in_receipt(
            &open,
            4,
            add_in_check(0, GOODS[1], "50.00", "А", 2),
            Some("true"),
        ),
        add_in_receipt(
            &open,
            5,
            add_in_check(1, GOODS[0], "10.00", "А", 1),
            Some("true"),
        ),
    ];
    lines.extend(extra);
    let z_out = [
        WC_FN.to_owned(),
        add_in_params(""),
        "<OutputParameters><Parameters NumberOfChecks='3' NumberOfDocuments='0'/></OutputParameters>".to_owned(),
        "15".to_owned(),
        "9100".to_owned(),
    ];
    lines.push(add_in_call(&z_ts(DAY), 100, "6", &z_out, Some("true")));
    (lines, 100)
}

/// The gateway's Z of the add-in day.
fn gateway_add_in_day(z_no: u32) -> String {
    gateway_z(
        z_no,
        "<TXS DTPR=\"0\" SMI=\"15000\" SMO=\"1000\" TX=\"1\" TXAL=\"0\" TXI=\"2500\" TXO=\"167\" TXPR=\"20.00\" TXTY=\"0\"></TXS>\
         <M NM=\"Готівка\" SMI=\"10000\" SMO=\"1000\" T=\"0\"></M>\
         <M NM=\"Картка\" SMI=\"5000\" SMO=\"0\" T=\"1\"></M>\
         <IO NM=\"Готівка\" SMI=\"20000\" SMO=\"0\" T=\"0\"></IO>\
         <NC NI=\"2\" NO=\"1\"></NC>",
    )
}

const SUMMED: &str = "  WebCheck: за сумою чеків запису (Z у записі немає)\n";

#[test]
fn an_add_in_shift_is_summed_from_its_receipts_and_agrees() {
    let (lines, z_n) = add_in_day(Vec::new());
    let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", lines)]);
    let mut gateway = Gateway::default().with("Z-1", gateway_add_in_day(3), Some(29_000), "RESET");
    let report = reconcile(
        &files,
        &journal_z(DAY, z_n, "Z-1"),
        &pair(),
        &Day::Last,
        &mut gateway,
    )
    .unwrap();

    assert!(report.contains(SUMMED), "{report}");
    assert!(
        report.contains("  Чому: 1С працює з WebCheck через драйвер обладнання"),
        "{report}"
    );
    assert!(!report.contains("за Z-звітом із запису"), "{report}");
    assert_eq!(gateway.asked, ["Z-1"]);
    // The add-in hands the Z's number back (`CloseShift` parameter 3).
    assert_eq!(cells(&report, "Номер Z")[..2], ["15", "3"]);
    assert_eq!(cells(&report, "Чеків продажу"), ["2", "2"]);
    assert_eq!(cells(&report, "Чеків повернення"), ["1", "1"]);
    assert_eq!(
        cells(&report, "Оборот продажу, група А"),
        ["150.00", "150.00"]
    );
    assert_eq!(
        cells(&report, "Оборот повернень, група А"),
        ["10.00", "10.00"]
    );
    // WebCheck's VAT is in no recorded call: shown, neither equal nor different.
    assert_eq!(
        cells(&report, "ПДВ продажу, група А"),
        ["—", "25.00", "немає", "в", "записі"]
    );
    assert_eq!(
        cells(&report, "ПДВ повернень, група А"),
        ["—", "1.67", "немає", "в", "записі"]
    );
    assert_eq!(
        cells(&report, "Оплата «ГОТІВКА», продаж"),
        ["100.00", "100.00"]
    );
    assert_eq!(
        cells(&report, "Оплата «ГОТІВКА», повернення"),
        ["10.00", "10.00"]
    );
    assert_eq!(
        cells(&report, "Оплата «КАРТКА», продаж"),
        ["50.00", "50.00"]
    );
    assert_eq!(cells(&report, "Службове внесення"), ["200.00", "200.00"]);
    // The shift's own cash: 100.00 − 10.00 + 200.00.
    assert_eq!(cells(&report, "Готівка в касі"), ["290.00", "290.00"]);
    assert!(!has_line(&report, "Оплата «КАРТКА», код форми"), "{report}");
    assert!(report.ends_with("  Підсумок: EQUAL\n"), "{report}");
}

#[test]
fn a_receipt_the_gateway_did_not_issue_shows_in_the_summed_shift_too() {
    let (lines, z_n) = add_in_day(Vec::new());
    let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", lines)]);
    // The gateway never got the 50.00 card sale.
    let short = gateway_z(
        3,
        "<TXS DTPR=\"0\" SMI=\"10000\" SMO=\"1000\" TX=\"1\" TXAL=\"0\" TXI=\"1667\" TXO=\"167\" TXPR=\"20.00\" TXTY=\"0\"></TXS>\
         <M NM=\"Готівка\" SMI=\"10000\" SMO=\"1000\" T=\"0\"></M>\
         <IO NM=\"Готівка\" SMI=\"20000\" SMO=\"0\" T=\"0\"></IO>\
         <NC NI=\"1\" NO=\"1\"></NC>",
    );
    let mut gateway = Gateway::default().with("Z-1", short, Some(29_000), "RESET");
    let report = reconcile(
        &files,
        &journal_z(DAY, z_n, "Z-1"),
        &pair(),
        &Day::Last,
        &mut gateway,
    )
    .unwrap();

    assert!(report.contains(SUMMED), "{report}");
    assert_eq!(cells(&report, "Чеків продажу"), ["2", "1", "-1"]);
    assert_eq!(
        cells(&report, "Оборот продажу, група А"),
        ["150.00", "100.00", "-50.00"]
    );
    assert_eq!(
        cells(&report, "Оплата «КАРТКА», продаж"),
        ["50.00", "—", "-50.00"]
    );
    assert_eq!(
        cells(&report, "ПДВ продажу, група А"),
        ["—", "16.67", "немає", "в", "записі"]
    );
    assert_eq!(cells(&report, "Готівка в касі"), ["290.00", "290.00"]);
    assert!(
        report.ends_with("  Підсумок: DIFFERS (3 lines)\n"),
        "{report}"
    );
}

#[test]
fn a_z_the_status_read_does_not_carry_falls_back_to_the_receipts() {
    // Through the COM object: a 200.00 deposit, 100.00 cash and 50.00 card, a Z that takes all
    // cash out first — and then the Z is not what the next status read carries.
    let open = format!("{DAY}T08:00:00.0000000+02:00");
    let z = z_ts(DAY);
    let head = vec![
        call(
            &open,
            1,
            "OpenShift",
            &[params(&format!("OperatorID='{CASHIER_ID}'"))],
            "true",
        ),
        call(&open, 2, "CashInOut", &[params("SumIn='200.00'")], "true"),
        call(
            &open,
            3,
            "FiscalReceipt",
            &[receipt(GOODS[0], "100.00", 1)],
            "true",
        ),
        call(
            &open,
            4,
            "FiscalReceipt",
            &[receipt(GOODS[1], "50.00", 2)],
            "true",
        ),
        call(
            &z,
            5,
            "ReportZ",
            &[params(&format!(
                "OperatorID='{CASHIER_ID}' shiftCashInOut='1'"
            ))],
            "true",
        ),
    ];
    let ours = gateway_z(
        3,
        "<TXS DTPR=\"0\" SMI=\"15000\" SMO=\"0\" TX=\"1\" TXAL=\"0\" TXI=\"2500\" TXO=\"0\" TXPR=\"20.00\" TXTY=\"0\"></TXS>\
         <M NM=\"ГОТІВКА\" SMI=\"10000\" SMO=\"0\" T=\"0\"></M><M NM=\"КАРТКА\" SMI=\"5000\" SMO=\"0\" T=\"1\"></M>\
         <IO NM=\"ГОТІВКА\" SMI=\"20000\" SMO=\"30000\" T=\"0\"></IO><NC NI=\"2\" NO=\"0\"></NC>",
    );
    let tails = [
        (
            vec![
                call(&z, 6, "ReportX", &[params("")], "true"),
                call(&z, 7, "StatusBarXML", &[], &webcheck_standard(15)),
            ],
            "між ReportZ і StatusBarXML був ще один звіт",
        ),
        (Vec::new(), "після ReportZ 1С не запитала StatusBarXML"),
        (
            vec![call(&z, 6, "StatusBarXML", &[], &status("1"))],
            "відповідь StatusBarXML після ReportZ — не Z-звіт цієї каси",
        ),
    ];
    for (tail, why) in tails {
        let mut lines = head.clone();
        lines.extend(tail);
        let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", lines)]);
        let mut gateway = Gateway::default().with("Z-1", ours.clone(), Some(0), "RESET");
        let report = reconcile(
            &files,
            &journal_z(DAY, 5, "Z-1"),
            &pair(),
            &Day::Last,
            &mut gateway,
        )
        .unwrap();
        assert!(report.contains(SUMMED), "{why}: {report}");
        assert!(report.contains(&format!("  Чому: {why}")), "{report}");
        // Not in the recording through the COM object: the Z's number.
        assert_eq!(cells(&report, "Номер Z")[..2], ["—", "3"], "{report}");
        assert_eq!(
            cells(&report, "Оборот продажу, група А"),
            ["150.00", "150.00"]
        );
        // WebCheck's own "take all cash out" before the Z: what its drawer held.
        assert_eq!(
            cells(&report, "Службова видача"),
            ["300.00", "300.00"],
            "{report}"
        );
        assert_eq!(cells(&report, "Готівка в касі"), ["0.00", "0.00"]);
        assert!(report.ends_with("  Підсумок: EQUAL\n"), "{why}: {report}");
    }
}

#[test]
fn only_what_webcheck_accepted_in_the_shift_s_own_process_is_summed() {
    let open = format!("{DAY}T08:00:00.0000000+02:00");
    let (lines, z_n) = add_in_day(vec![
        // WebCheck refused a sale, threw on another, refused a deposit.
        add_in_receipt(&open, 10, add_in_check(0, GOODS[0], "77.00", "А", 1), Some("false")),
        add_in_receipt(&open, 11, add_in_check(0, GOODS[0], "66.00", "А", 1), None),
        add_in_call(&open, 12, "7", &[WC_FN.to_owned(), add_in_params("sumin='55'"), "55".to_owned()], Some("false")),
        // Another 1C process sold on the same register in between.
        json!({"v": 1, "ts": open, "pid": 9999, "n": 1, "verb": "FiscalReceipt",
               "args": [receipt(GOODS[1], "33.00", 1)], "ret": "true", "error": null, "elapsed_ms": 5})
        .to_string(),
    ]);
    let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", lines)]);
    let mut gateway = Gateway::default().with("Z-1", gateway_add_in_day(3), Some(29_000), "RESET");
    let report = reconcile(
        &files,
        &journal_z(DAY, z_n, "Z-1"),
        &pair(),
        &Day::Last,
        &mut gateway,
    )
    .unwrap();

    assert!(
        report.contains("  Не враховано викликів цієї каси з іншого процесу 1С: 1\n"),
        "{report}"
    );
    assert_eq!(cells(&report, "Чеків продажу"), ["2", "2"]);
    assert_eq!(cells(&report, "Службове внесення"), ["200.00", "200.00"]);
    assert!(report.ends_with("  Підсумок: EQUAL\n"), "{report}");
}

#[test]
fn a_form_the_recording_does_not_name_is_shown_and_not_compared() {
    let open = format!("{DAY}T08:00:00.0000000+02:00");
    // A fifth form of WebCheck's: a receipt names it by id 5 only.
    let (lines, z_n) = add_in_day(vec![add_in_receipt(
        &open,
        10,
        add_in_check(0, GOODS[1], "20.00", "А", 5),
        Some("true"),
    )]);
    let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", lines)]);
    let ours = gateway_z(
        3,
        "<TXS DTPR=\"0\" SMI=\"17000\" SMO=\"1000\" TX=\"1\" TXAL=\"0\" TXI=\"2833\" TXO=\"167\" TXPR=\"20.00\" TXTY=\"0\"></TXS>\
         <M NM=\"Готівка\" SMI=\"10000\" SMO=\"1000\" T=\"0\"></M><M NM=\"Картка\" SMI=\"5000\" SMO=\"0\" T=\"1\"></M>\
         <M NM=\"Подарунок\" SMI=\"2000\" SMO=\"0\" T=\"1\"></M>\
         <IO NM=\"Готівка\" SMI=\"20000\" SMO=\"0\" T=\"0\"></IO><NC NI=\"3\" NO=\"1\"></NC>",
    );
    let mut gateway = Gateway::default().with("Z-1", ours, Some(29_000), "RESET");
    let report = reconcile(
        &files,
        &journal_z(DAY, z_n, "Z-1"),
        &pair(),
        &Day::Last,
        &mut gateway,
    )
    .unwrap();

    assert_eq!(
        cells(&report, "Оплата «ФОРМА 5», продаж"),
        ["20.00", "—", "назви", "форми", "немає", "в", "записі"]
    );
    assert_eq!(
        cells(&report, "Оплата «ПОДАРУНОК», продаж"),
        [
            "—",
            "20.00",
            "не",
            "зіставити:",
            "у",
            "WebCheck",
            "форма",
            "без",
            "назви",
            "в",
            "записі"
        ]
    );
    assert!(report.ends_with("  Підсумок: EQUAL\n"), "{report}");
}

/// A receipt of `operation` with one line per sum of `lines` (group А) and the payments
/// (form id, sum) as 1C recorded them — a cash payment as the amount handed over.
fn paid_receipt(operation: u32, lines: &[&str], payments: &[(u32, &str)]) -> String {
    let goods: String = lines
        .iter()
        .map(|sum| {
            format!(
                "<good code=\"42\" name=\"{}\" price=\"{sum}\" sum=\"{sum}\" taxrate=\"А\"/>",
                GOODS[0]
            )
        })
        .collect();
    let paid: String = payments
        .iter()
        .map(|(id, sum)| format!("<payment id=\"{id}\" sum=\"{sum}\"/>"))
        .collect();
    format!("<check fn=\"{WC_FN}\" operationtype=\"{operation}\">{goods}<payments>{paid}</payments></check>")
}

/// A shift through the COM object with no status read after its Z (so WebCheck's side is summed
/// from the receipts): open, `receipts`, Z. The Z is call 99.
fn summed_shift(receipts: &[String]) -> Vec<String> {
    let open = format!("{DAY}T08:00:00.0000000+02:00");
    let mut lines = vec![call(
        &open,
        1,
        "OpenShift",
        &[params(&format!("OperatorID='{CASHIER_ID}'"))],
        "true",
    )];
    for (at, receipt) in receipts.iter().enumerate() {
        lines.push(call(
            &open,
            2 + at as u64,
            "FiscalReceipt",
            std::slice::from_ref(receipt),
            "true",
        ));
    }
    lines.push(call(
        &z_ts(DAY),
        99,
        "ReportZ",
        &[params(&format!("OperatorID='{CASHIER_ID}'"))],
        "true",
    ));
    lines
}

#[test]
fn change_given_back_is_not_cash_taken_nor_cash_in_the_drawer_when_the_receipts_are_summed() {
    let receipts = [
        // 61.50 owed, 100.00 handed over in cash: 38.50 change.
        paid_receipt(0, &["61.50"], &[(1, "100.00")]),
        // Paid exactly: 20.00 in cash.
        paid_receipt(0, &["20.00"], &[(1, "20.00")]),
        // 80.00 owed, 50.00 by card and 50.00 in cash: 20.00 change, from the cash.
        paid_receipt(0, &["30.00", "50.00"], &[(2, "50.00"), (1, "50.00")]),
        // A return pays back exactly what it returns.
        paid_receipt(1, &["10.00"], &[(1, "10.00")]),
    ];
    let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", summed_shift(&receipts))]);
    // The gateway was sent the same payments; it gives the change back and counts the cash net.
    let ours = gateway_z(
        3,
        "<TXS DTPR=\"0\" SMI=\"16150\" SMO=\"1000\" TX=\"1\" TXAL=\"0\" TXI=\"2692\" TXO=\"167\" TXPR=\"20.00\" TXTY=\"0\"></TXS>\
         <M NM=\"Готівка\" SMI=\"11150\" SMO=\"1000\" T=\"0\"></M><M NM=\"Картка\" SMI=\"5000\" SMO=\"0\" T=\"1\"></M>\
         <NC NI=\"3\" NO=\"1\"></NC>",
    );
    let mut gateway = Gateway::default().with("Z-1", ours, Some(10_150), "RESET");
    let report = reconcile(
        &files,
        &journal_z(DAY, 99, "Z-1"),
        &pair(),
        &Day::Last,
        &mut gateway,
    )
    .unwrap();

    assert!(report.contains(SUMMED), "{report}");
    assert_eq!(
        cells(&report, "Оборот продажу, група А"),
        ["161.50", "161.50"]
    );
    // 61.50 + 20.00 + 30.00: what the cash settled, not the 170.00 handed over.
    assert_eq!(
        cells(&report, "Оплата «ГОТІВКА», продаж"),
        ["111.50", "111.50"]
    );
    assert_eq!(
        cells(&report, "Оплата «ГОТІВКА», повернення"),
        ["10.00", "10.00"]
    );
    assert_eq!(
        cells(&report, "Оплата «КАРТКА», продаж"),
        ["50.00", "50.00"]
    );
    assert_eq!(cells(&report, "Готівка в касі"), ["101.50", "101.50"]);
    assert!(report.ends_with("  Підсумок: EQUAL\n"), "{report}");

    // More handed over than there is cash to give change from: what WebCheck counted is not
    // guessed — a card paid above the total, and cash smaller than the change.
    for receipt in [
        paid_receipt(0, &["40.00"], &[(2, "50.00")]),
        paid_receipt(0, &["40.00"], &[(2, "50.00"), (1, "5.00")]),
    ] {
        let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", summed_shift(&[receipt]))]);
        let mut gateway = Gateway::default().with("Z-1", gateway_z(3, ""), Some(0), "RESET");
        let report = reconcile(
            &files,
            &journal_z(DAY, 99, "Z-1"),
            &pair(),
            &Day::Last,
            &mut gateway,
        )
        .unwrap();
        assert!(
            report.contains(
                "  Не звірено: виклик WebCheck у записі не читається (CHANGE_WITHOUT_CASH)\n"
            ),
            "{report}"
        );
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
    // No Z in the recording: an add-in day summed from its receipts, and one with a line whose
    // tax rate cannot be read.
    let open = format!("{DAY}T08:00:00.0000000+02:00");
    let unreadable_line = add_in_receipt(
        &open,
        10,
        add_in_check(0, GOODS[1], "5.00", "Х", 1),
        Some("true"),
    );
    let mut summed = Vec::new();
    for extra in [Vec::new(), vec![unreadable_line]] {
        let (lines, z_n) = add_in_day(extra);
        let recorded = lines.join("\n");
        for private in GOODS.iter().copied().chain([CASHIER_NAME, CASHIER_ID]) {
            assert!(recorded.contains(private), "{private}");
        }
        let (_dir, files) = spool_dir(&[("calls-20261207.jsonl", lines)]);
        let mut gateway =
            Gateway::default().with("Z-1", gateway_add_in_day(3), Some(29_000), "RESET");
        let journal = journal_z(DAY, z_n, "Z-1");
        let report = reconcile(&files, &journal, &pair(), &Day::Last, &mut gateway).unwrap();
        summed.push(report.clone());
        reports.push(report);
    }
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
    assert!(summed[0].contains(SUMMED), "{}", summed[0]);
    assert!(summed[0].ends_with("  Підсумок: EQUAL\n"), "{}", summed[0]);
    assert!(
        summed[1]
            .contains("  Не звірено: виклик WebCheck у записі не читається (TAX_GROUP_UNKNOWN)\n"),
        "{}",
        summed[1]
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
