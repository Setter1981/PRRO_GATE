//! What the tests of the mirror's own reconciliation share: an invented recording, journal and
//! Z reports, a stand-in for the gateway's reprint route, and a stand-in gateway on the
//! loopback. Every register, person, good and sum here is invented.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use prro_webcheck_mirror::reconcile::{GatewayReader, GatewayZ, Pair, ZReadError};
use serde_json::{json, Value};

pub const WC_FN: &str = "4000000001";
pub const GW_FN: &str = "4000000002";
pub const PID: u32 = 4242;
/// The owner's tax number in both Z headers (`<DAT TN>`).
pub const TAX_NUMBER: &str = "1234567890";
/// The cashier's tax number and name in the recording.
pub const CASHIER_ID: &str = "3123456789";
pub const CASHIER_NAME: &str = "Петренко Марія";
/// Goods names in the recording.
pub const GOODS: [&str; 2] = ["Хліб Таємний", "SecretCheese"];
pub const DAY: &str = "2026-12-07";
/// The `n` of the recorded `ReportZ` of [`shift`].
pub const Z_N: u64 = 6;
/// The gateway's number of its Z of that shift.
pub const GATEWAY_Z: &str = "Z-1";

pub fn open_ts() -> String {
    format!("{DAY}T08:00:00.0000000+02:00")
}

pub fn z_ts() -> String {
    format!("{DAY}T21:05:13.0000000+02:00")
}

pub fn pair() -> Pair {
    Pair {
        webcheck: WC_FN.to_owned(),
        gateway: GW_FN.to_owned(),
    }
}

// ── the recording ───────────────────────────────────────────────────────────

pub fn call(ts: &str, n: u64, verb: &str, args: &[String], ret: &str) -> String {
    json!({
        "v": 1, "ts": ts, "pid": PID, "n": n, "verb": verb, "args": args,
        "ret": ret, "error": null, "elapsed_ms": 5,
    })
    .to_string()
}

pub fn params(attrs: &str) -> String {
    format!("<InputParameters><Parameters FN='{WC_FN}' {attrs}/></InputParameters>")
}

pub fn status(check_id: &str) -> String {
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><StatusBar Err=\"0\" FN=\"{WC_FN}\" CheckID=\"{check_id}\"/>")
}

/// A sale of one line paid with one form, the card terminal's slip beside it.
pub fn receipt(good: &str, sum: &str, payment_id: u32) -> String {
    format!(
        "<check fn=\"{WC_FN}\" operationtype=\"0\"><good code=\"42\" name=\"{good}\" price=\"{sum}\" sum=\"{sum}\" taxrate=\"А\"/>\
         <payments><payment id=\"{payment_id}\" sum=\"{sum}\"/></payments><l pd=\"4111****1111\" rrn=\"777\"/></check>"
    )
}

/// WebCheck's Z as `StatusBarXML` hands it to 1C after `ReportZ`: sums in hryvnias.
pub fn webcheck_z(rows: &str) -> String {
    format!(
        "<RQ V=\"1\"><DAT FN=\"{WC_FN}\" TN=\"{TAX_NUMBER}\" DI=\"41\" ZN=\"0\" V=\"1\"><Z NO=\"15\">{rows}</Z>\
         <TS>20261207210513</TS></DAT><MAC ID=\"40\">a1b2</MAC></RQ>"
    )
}

/// The gateway's stored Z XML: sums in kopecks.
pub fn gateway_z(rows: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"windows-1251\"?><RQ NDv=\"prro\" PrV=\"1\" V=\"1\">\
         <DAT DI=\"9\" FN=\"{GW_FN}\" TN=\"{TAX_NUMBER}\" V=\"1\" ZN=\"3\"><Z NO=\"3\">{rows}</Z>\
         <TS>20261207210520</TS></DAT></RQ>"
    )
}

/// WebCheck's Z of [`shift`]: 100.00 cash and 50.00 card in group А.
pub fn webcheck_standard() -> String {
    webcheck_z(
        "<TXS TX=\"1\" N=\"А\" TXPR=\"20.00\" TXI=\"25.00\" TXO=\"0.00\" SMI=\"150.00\" SMO=\"0.00\" DTI=\"0.00\" DTO=\"0\"/>\
         <M T=\"0\" NM=\"Готівка\" SMI=\"100.00\" SMO=\"0.00\"/><M T=\"1\" NM=\"Картка\" SMI=\"50.00\" SMO=\"0.00\"/>\
         <NC NI=\"2\" NO=\"0\"/><EPZ EPC=\"0\" EPCS=\"0\" EPSM=\"0\"></EPZ>",
    )
}

/// The gateway's Z of the same shift; its closing drawer is 100.00.
pub fn gateway_standard() -> String {
    gateway_z(
        "<TXS SMI=\"15000\" SMO=\"0\" TX=\"1\" TXI=\"2500\" TXO=\"0\" TXPR=\"20.00\"></TXS>\
         <M NM=\"ГОТІВКА\" SMI=\"10000\" SMO=\"0\" T=\"0\"></M><M NM=\"КАРТКА\" SMI=\"5000\" SMO=\"0\" T=\"1\"></M>\
         <NC NI=\"2\" NO=\"0\"></NC>",
    )
}

/// One recorded shift: open, a 100.00 cash sale and a 50.00 card sale (each followed by 1C's
/// status read), the `ReportZ` (`n` = [`Z_N`]) and — when given — the status read carrying
/// WebCheck's Z.
pub fn shift(z: Option<&str>) -> Vec<String> {
    let (open, close) = (open_ts(), z_ts());
    let mut lines = vec![
        call(
            &open,
            1,
            "OpenShift",
            &[params(&format!(
                "OperatorID='{CASHIER_ID}' OperatorName='{CASHIER_NAME}'"
            ))],
            "true",
        ),
        call(
            &open,
            2,
            "FiscalReceipt",
            &[receipt(GOODS[0], "100.00", 1)],
            "true",
        ),
        call(&open, 3, "StatusBarXML", &[], &status("901")),
        call(
            &open,
            4,
            "FiscalReceipt",
            &[receipt(GOODS[1], "50.00", 2)],
            "true",
        ),
        call(&open, 5, "StatusBarXML", &[], &status("902")),
        call(
            &close,
            Z_N,
            "ReportZ",
            &[params(&format!("OperatorID='{CASHIER_ID}'"))],
            "true",
        ),
    ];
    if let Some(z) = z {
        lines.push(call(&close, Z_N + 1, "StatusBarXML", &[], z));
    }
    lines
}

/// Write `lines` as the spool file of [`DAY`] in `folder`.
pub fn write_spool(folder: &Path, lines: &[String]) {
    std::fs::create_dir_all(folder).unwrap();
    std::fs::write(
        folder.join("calls-20261207.jsonl"),
        lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
    )
    .unwrap();
}

/// Append `lines` to the spool file of [`DAY`] in `folder`.
pub fn append_spool(folder: &Path, lines: &[String]) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(folder.join("calls-20261207.jsonl"))
        .unwrap();
    for line in lines {
        writeln!(file, "{line}").unwrap();
    }
}

// ── the mirror's journal ────────────────────────────────────────────────────

/// A journal line of the recorded call `n` (at `ts`) as `run` writes it.
pub fn journal_line(
    ts: &str,
    n: u64,
    verb: &str,
    result: &str,
    webcheck_accepted: bool,
    steps: Value,
) -> String {
    json!({
        "ts": ts, "pid": PID, "n": n, "verb": verb, "result": result,
        "webcheck_accepted": webcheck_accepted, "gateway_accepted": result == "match",
        "steps": steps, "notes": [],
    })
    .to_string()
}

/// The journal line of the shift's `ReportZ`: the gateway issued its Z [`GATEWAY_Z`].
pub fn journal_z() -> String {
    let ts = z_ts();
    journal_line(
        &ts,
        Z_N,
        "ReportZ",
        "match",
        true,
        json!([{"command_type": "Z_REPORT", "idempotency_key": format!("wcmirror:{ts}:{PID}:{Z_N}"),
                "http": 200, "ok": true, "document_state": "ACK", "fiscal_id": GATEWAY_Z}]),
    )
}

/// The journal of the shift's calls before its Z.
pub fn journal_before_z() -> Vec<String> {
    let open = open_ts();
    vec![
        journal_line(
            &open,
            1,
            "OpenShift",
            "match",
            true,
            json!([{"command_type": "SHIFT_OPEN", "ok": true, "fiscal_id": "F-1"}]),
        ),
        journal_line(
            &open,
            2,
            "FiscalReceipt",
            "match",
            true,
            json!([{"command_type": "SELL", "ok": true, "fiscal_id": "F-2"}]),
        ),
        journal_line(
            &open,
            4,
            "FiscalReceipt",
            "match",
            true,
            json!([{"command_type": "SELL", "ok": true, "fiscal_id": "F-3"}]),
        ),
    ]
}

pub fn write_lines(path: &Path, lines: &[String]) {
    std::fs::write(
        path,
        lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
    )
    .unwrap();
}

pub fn append_lines(path: &Path, lines: &[String]) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    for line in lines {
        writeln!(file, "{line}").unwrap();
    }
}

/// The lines of a JSON-lines file; none when it is not there.
pub fn json_lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

// ── the gateway's reprint route, in-process ─────────────────────────────────

/// The gateway's Z reports by number. The first `unanswered` queries get no answer at all; it
/// remembers what it was asked (shared, so a test still sees it after handing the reader over).
pub struct Reader {
    pub answers: BTreeMap<String, GatewayZ>,
    pub unanswered: usize,
    pub asked: Arc<Mutex<Vec<String>>>,
    /// Called on every query, before it is answered.
    pub on_query: Box<dyn FnMut()>,
}

impl Reader {
    /// A reader that answers [`GATEWAY_Z`] with `xml`, a closing drawer of `drawer` kopecks,
    /// `RESET`.
    pub fn answering(xml: String, drawer: i64) -> Self {
        let mut answers = BTreeMap::new();
        answers.insert(
            GATEWAY_Z.to_owned(),
            GatewayZ {
                report_xml: Some(xml),
                cash_in_safe_kop: Some(drawer),
                opening_cash_mode: Some("RESET".to_owned()),
            },
        );
        Self {
            answers,
            unanswered: 0,
            asked: Arc::default(),
            on_query: Box::new(|| {}),
        }
    }
}

impl GatewayReader for Reader {
    fn z_report(&mut self, gateway_fn: &str, number: &str) -> Result<GatewayZ, String> {
        self.z_report_answered(gateway_fn, number)
            .map_err(|(ZReadError::Refused(e) | ZReadError::Unanswered(e))| e)
    }

    fn z_report_answered(
        &mut self,
        gateway_fn: &str,
        number: &str,
    ) -> Result<GatewayZ, ZReadError> {
        assert_eq!(gateway_fn, GW_FN, "asked for the gateway's own register");
        self.asked.lock().unwrap().push(number.to_owned());
        (self.on_query)();
        if self.unanswered > 0 {
            self.unanswered -= 1;
            return Err(ZReadError::Unanswered("connection refused".to_owned()));
        }
        self.answers
            .get(number)
            .cloned()
            .ok_or_else(|| ZReadError::Refused("HTTP 404 DOCUMENT_NOT_FOUND".to_owned()))
    }
}

// ── a gateway on the loopback ───────────────────────────────────────────────

/// A gateway that accepts every POST to its ingress (a `Z_REPORT` is issued as [`GATEWAY_Z`],
/// everything else as `F-<k>`) and answers `GET /v1/print/<GW_FN>?number=Z-1` with `z_xml`, a
/// closing drawer of 100.00 and `RESET`. Returns its base URL and the commands it was sent.
pub fn loopback_gateway(z_xml: String) -> (String, Arc<Mutex<Vec<Value>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&received);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut buffer = [0u8; 8192];
            let (head, body) = loop {
                let Ok(n) = stream.read(&mut buffer) else {
                    break (String::new(), String::new());
                };
                request.extend_from_slice(&buffer[..n]);
                let text = String::from_utf8_lossy(&request).into_owned();
                if let Some(head_end) = text.find("\r\n\r\n") {
                    let length = text[..head_end]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if request.len() >= head_end + 4 + length {
                        break (
                            text[..head_end].to_owned(),
                            String::from_utf8_lossy(&request[head_end + 4..]).into_owned(),
                        );
                    }
                }
                if n == 0 {
                    break (String::new(), String::new());
                }
            };
            let mut words = head.split_whitespace();
            let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
            let (status, answer) = match method {
                "POST" => {
                    let command: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let mut sent = sink.lock().unwrap();
                    sent.push(command.clone());
                    let fiscal_id = if command["command_type"] == "Z_REPORT" {
                        GATEWAY_Z.to_owned()
                    } else {
                        format!("F-{}", sent.len())
                    };
                    (
                        "200 OK",
                        json!({"ok": true, "document_state": "ACK", "fiscal_id": fiscal_id})
                            .to_string(),
                    )
                }
                "GET" if path == format!("/v1/print/{GW_FN}?number={GATEWAY_Z}") => (
                    "200 OK",
                    json!({"ok": true, "z_report": {"report_xml": z_xml, "cash_in_safe_kop": 10_000,
                                                   "opening_cash_mode": "RESET"}})
                    .to_string(),
                ),
                _ => (
                    "404 Not Found",
                    r#"{"ok":false,"error_code":"DOCUMENT_NOT_FOUND"}"#.to_owned(),
                ),
            };
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .as_bytes(),
            );
        }
    });
    (base, received)
}
