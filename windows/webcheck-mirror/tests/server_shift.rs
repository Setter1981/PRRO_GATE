//! The comparison of a shift worked through WebCheck's server variant: found by the mirror
//! itself, summed over every 1C process that worked the register, with the Z the register's own
//! reply carries. Every recording, journal and Z here is invented.

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::*;
use prro_webcheck_mirror::auto_reconcile::{AutoReconcile, RESULTS_FILE};
use prro_webcheck_mirror::reconcile::{
    not_recorded_code, reconcile, webcheck_shifts, Day, WebcheckZ,
};
use serde_json::{json, Value};

const OTHER_FN: &str = "4000000003";

/// A recorded call of process `pid`.
fn by(pid: u32, ts: &str, n: u64, verb: &str, arg: String, ret: &str) -> String {
    json!({
        "v": 1, "ts": ts, "pid": pid, "n": n, "verb": verb, "args": [arg],
        "ret": ret, "error": null, "elapsed_ms": 5,
    })
    .to_string()
}

fn cashier() -> String {
    params(&format!("OperatorID='{CASHIER_ID}'"))
}

/// The shift of [`shift`], through the server class: opened and closed by [`PID`], the sales
/// made by processes 7 and 8.
fn server_shift(prefix: &str) -> Vec<String> {
    let (open, close) = (open_ts(), z_ts());
    let verb = |method: &str| format!("{prefix}{method}");
    let (cash, card) = (
        receipt(GOODS[0], "100.00", 1),
        receipt(GOODS[1], "50.00", 2),
    );
    vec![
        by(PID, &open, 1, &verb("OpenShift"), cashier(), "true"),
        by(7, &open, 1, &verb("FiscalReceipt"), cash, "true"),
        by(8, &open, 1, &verb("FiscalReceipt"), card, "true"),
        by(PID, &close, Z_N, &verb("ReportZ"), cashier(), "true"),
    ]
}

/// Process `pid` reads what the server variant keeps for the register.
fn read_reply(pid: u32, n: u64, answer: &str) -> String {
    by(pid, &z_ts(), n, "Server.StatusBarXML", params(""), answer)
}

fn journal_z_as(verb: &str) -> String {
    let step = json!({"command_type": "Z_REPORT", "ok": true, "fiscal_id": GATEWAY_Z});
    journal_line(&z_ts(), Z_N, verb, "match", true, json!([step]))
}

struct Rig {
    dir: tempfile::TempDir,
}

impl Rig {
    fn new(lines: &[String]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        write_spool(&dir.path().join("spool"), lines);
        Self { dir }
    }
    fn files(&self) -> Vec<PathBuf> {
        vec![self.dir.path().join("spool").join("calls-20261207.jsonl")]
    }
    /// What the mirror itself writes to `reconcile.jsonl` when its journal holds a Z of `verb`.
    fn compared(&self, verb: &str) -> Vec<Value> {
        let journal = self.dir.path().join("journal.jsonl");
        write_lines(&journal, &[journal_z_as(verb)]);
        AutoReconcile::new(
            &self.dir.path().join("spool"),
            &journal,
            vec![pair()],
            Box::new(Reader::answering(gateway_standard(), 10_000)),
            None,
        )
        .with_timing(Duration::ZERO, Duration::from_secs(300))
        .step();
        json_lines(&self.dir.path().join(RESULTS_FILE))
    }
    /// The Z of each shift of `register`: the recorded one, or the code of why there is none.
    fn zs(&self, register: &str) -> Vec<String> {
        webcheck_shifts(&self.files(), register)
            .unwrap()
            .iter()
            .filter_map(|shift| Some(shift.closed.as_ref()?.z.clone()))
            .map(|z| match z {
                WebcheckZ::Recorded(xml) => xml,
                WebcheckZ::NotRecorded(why) => not_recorded_code(why).to_owned(),
            })
            .collect()
    }
}

#[test]
fn a_shift_closed_through_the_server_class_is_compared_by_itself_with_its_own_z() {
    let mut lines = server_shift("Server.");
    lines.push(read_reply(PID, Z_N + 1, &webcheck_standard()));
    let results = Rig::new(&lines).compared("ReportZ (server)");

    assert_eq!(results.len(), 1, "{results:?}");
    let line = &results[0];
    assert_eq!(line["verdict"], "EQUAL", "{line}");
    assert_eq!(line["webcheck_side"], "z_report");
    assert_eq!(line["entrance"], "server");
    assert_eq!(line["processes"], 3);
}

#[test]
fn without_a_z_the_receipts_of_every_process_of_the_register_are_summed() {
    let rig = Rig::new(&server_shift("Server."));
    let results = rig.compared("ReportZ (server)");
    let line = &results[0];
    assert_eq!(line["verdict"], "EQUAL", "{line}");
    assert_eq!(line["webcheck_side"], "receipts");
    assert_eq!(line["processes"], 3);
    assert!(line.get("left_out").is_none(), "{line}");

    // The command says it too.
    let journal = journal_z_as("ReportZ (server)");
    let mut gateway = Reader::answering(gateway_standard(), 10_000);
    let text = reconcile(&rig.files(), &journal, &pair(), &Day::Last, &mut gateway).unwrap();
    assert!(text.contains("процесів 1С у зміні: 3"), "{text}");
    assert!(text.contains("Підсумок: EQUAL"), "{text}");

    // The first entrance: another process's calls stay out, and nothing new is said.
    let results = Rig::new(&server_shift("")).compared("ReportZ");
    let line = &results[0];
    assert_eq!(line["verdict"], "DIFFERS", "{line}");
    assert_eq!(line["left_out"], 2);
    assert!(line.get("processes").is_none() && line.get("entrance").is_none());
}

#[test]
fn a_first_entrance_call_of_another_process_stays_out_of_a_server_shift() {
    let mut lines = server_shift("Server.");
    let foreign = receipt(GOODS[0], "7.00", 1);
    lines.insert(3, by(9, &open_ts(), 1, "FiscalReceipt", foreign, "true"));
    let results = Rig::new(&lines).compared("ReportZ (server)");
    let line = &results[0];
    assert_eq!(line["verdict"], "EQUAL", "{line}");
    assert_eq!(line["left_out"], 1);
    assert_eq!(line["processes"], 4);
}

#[test]
fn two_registers_of_one_process_do_not_swap_their_zs() {
    let of = |lines: Vec<String>| -> Vec<String> {
        lines.iter().map(|l| l.replace(WC_FN, OTHER_FN)).collect()
    };
    let (first, second) = (webcheck_z("<NC NI=\"1\"/>"), webcheck_z("<NC NI=\"2\"/>"));
    let mut lines = Vec::new();
    for (mine, theirs) in server_shift("Server.")
        .into_iter()
        .zip(of(server_shift("Server.")))
    {
        lines.extend([mine, theirs]);
    }
    // Read in the other order than they were closed.
    lines.extend(of(vec![read_reply(PID, 8, &second)]));
    lines.push(read_reply(PID, 9, &first));
    let rig = Rig::new(&lines);
    assert_eq!(rig.zs(WC_FN), [first]);
    assert_eq!(rig.zs(OTHER_FN), [second.replace(WC_FN, OTHER_FN)]);
}

#[test]
fn a_reply_that_is_not_the_z_is_not_taken_for_it() {
    let with = |more: Vec<String>| {
        let mut lines = server_shift("Server.");
        lines.extend(more);
        Rig::new(&lines).zs(WC_FN)
    };
    let z = webcheck_standard();
    // Read by nobody, or by another process, or before there was anything to read.
    assert_eq!(with(Vec::new()), ["NO_STATUS_READ"]);
    assert_eq!(with(vec![read_reply(7, 9, &z)]), ["NO_STATUS_READ"]);
    assert_eq!(
        with(vec![read_reply(PID, 8, ""), read_reply(PID, 9, &z)]),
        std::slice::from_ref(&z)
    );
    assert_eq!(
        with(vec![read_reply(PID, 9, &status("1"))]),
        ["NOT_A_REPORT"]
    );
    // The register's next operation, refused or not and whoever made it, took its place.
    for ret in ["true", "false"] {
        let next = by(7, &z_ts(), 8, "Server.ReportX", params(""), ret);
        assert_eq!(with(vec![next, read_reply(PID, 9, &z)]), ["REPLY_REPLACED"]);
    }
}

/// An add-in call: `out` in place of the first parameters.
fn add_in(ts: &str, n: u64, method: u32, input: &[&str], out: &[&str]) -> String {
    let mut args = vec![json!(method.to_string()), Value::Null];
    args.extend(input.iter().map(|p| json!(p)));
    json!({
        "v": 1, "ts": ts, "pid": PID, "n": n, "verb": "AddIn.Server.Call", "args": args,
        "out": out, "ret": "true", "error": null, "elapsed_ms": 5,
    })
    .to_string()
}

/// The shift of [`shift`] through the server add-in; the card sale's line has this `Tax`.
fn add_in_shift(tax: &str) -> Vec<String> {
    let (open, close) = (open_ts(), z_ts());
    let document = cashier().to_lowercase();
    let package = |tax: &str, sum: &str, payments: &str| {
        format!("<CheckPackage><Parameters PaymentType=\"1\"/><Positions><FiscalString Name=\"{}\" Quantity=\"1\" Price=\"{sum}\" SumWithDiscount=\"{sum}\" Tax=\"{tax}\"/></Positions><Payments {payments}/></CheckPackage>", GOODS[0])
    };
    let cash = package("А", "100.00", "Cash=\"100.00\"");
    let card = package(tax, "50.00", "ElectronicPayment=\"50.00\"");
    let sale = |n: u64, package: &str| {
        let parameters = [WC_FN, "false", package, "1", "1", "901", ""];
        add_in(&open, n, 14, &parameters, &parameters)
    };
    vec![
        add_in(&open, 1, 5, &[WC_FN, "<x/>"], &[WC_FN, &document]),
        sale(2, &cash),
        sale(3, &card),
        add_in(&close, Z_N, 6, &[WC_FN, "<x/>"], &[WC_FN, &document]),
    ]
}

#[test]
fn a_shift_through_the_server_add_in_is_compared_from_its_check_packages_or_its_z() {
    let line = Rig::new(&add_in_shift("а")).compared("ReportZ (server add-in)");
    assert_eq!(line[0]["verdict"], "EQUAL", "{line:?}");
    assert_eq!(line[0]["webcheck_side"], "receipts");
    assert_eq!(line[0]["processes"], 1);
    assert_eq!(Rig::new(&add_in_shift("а")).zs(WC_FN), ["NO_REPLY_READ"]);

    // `GetDataKKT` hands the kept reply out.
    let mut lines = add_in_shift("а");
    let z = webcheck_standard();
    lines.push(add_in(&z_ts(), 9, 12, &[WC_FN, ""], &[WC_FN, &z]));
    let line = Rig::new(&lines).compared("ReportZ (server add-in)");
    assert_eq!(line[0]["verdict"], "EQUAL", "{line:?}");
    assert_eq!(line[0]["webcheck_side"], "z_report");

    // A receipt WebCheck made and the mirror cannot read: no sum is made up.
    let line = Rig::new(&add_in_shift("5")).compared("ReportZ (server add-in)");
    assert_eq!(line[0]["verdict"], "NOT COMPARED");
    let reason = line[0]["reason"].as_str().unwrap();
    assert!(reason.contains("SERVER_TAX_RATE_UNMAPPED"), "{reason}");
}
