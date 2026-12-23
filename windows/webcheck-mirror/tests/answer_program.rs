//! `answer` as it runs at a till: the BUILT PROGRAM over HTTP. (`answer_service.rs` drives the
//! engine inside the test's own process, and cannot see what the program does around it.)
//! Every register, person and sum here is invented.

mod program;

use std::io::{BufRead, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use program::Running;
use serde_json::{json, Value};

/// 1C's registers and the gateway's.
const FIRST: (&str, &str) = ("4000000001", "4000000011");
const SECOND: (&str, &str) = ("4000000002", "4000000012");
/// Within this every answer must have come.
const ANSWER_WITHIN: Duration = Duration::from_secs(20);

/// A gateway that issues everything, each request on a thread of its own; `slow`: the register
/// whose documents take 300 ms.
fn gateway(slow: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            std::thread::spawn(move || answer(stream, slow));
        }
    });
    base
}

fn answer(mut stream: TcpStream, slow: &str) -> Option<()> {
    let mut reader = std::io::BufReader::new(stream.try_clone().ok()?);
    let mut first = String::new();
    reader.read_line(&mut first).ok()?;
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        if line.trim().is_empty() {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    let answer = if first.starts_with("POST ") {
        let command: Value = serde_json::from_slice(&body).ok()?;
        if command["fiscal_number"] == slow {
            std::thread::sleep(Duration::from_millis(300));
        }
        // The fiscal number names the register and the call it was issued for.
        let (register, key) = (&command["fiscal_number"], &command["idempotency_key"]);
        let fiscal_id = format!("{}/{}", register.as_str()?, key.as_str()?);
        json!({"ok": true, "document_state": "ACK", "document_id": "d", "fiscal_id": fiscal_id})
    } else {
        json!({"node_mode": "ONLINE", "shift_state": "OPENED", "next_local_number": 2,
               "next_z_report_number": 1, "offline_backlog": 0})
    };
    let answer = answer.to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
        answer.len()
    )
    .ok()
}

fn arguments(folder: &Path, gateway: &str) -> Vec<String> {
    let path = |name: &str| folder.join(name).to_str().unwrap().to_owned();
    let (state, journal) = (path("state.json"), path("journal"));
    let maps = [FIRST, SECOND].map(|(ours, theirs)| format!("{ours}={theirs}"));
    [
        "answer",
        "--gateway",
        gateway,
        "--state",
        &state,
        "--journal-dir",
        &journal,
        "--fn-map",
        &maps[0],
        "--fn-map",
        &maps[1],
        "--listen",
        "127.0.0.1:0",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// The program answering, its address and what it prints after its first two lines.
fn answering(folder: &Path, gateway: &str, extra: &[&str]) -> (Running, String, Receiver<String>) {
    let mut args = arguments(folder, gateway);
    args.extend(extra.iter().map(|a| (*a).to_owned()));
    let (program, lines) = program::start(&args);
    let first = lines.recv_timeout(ANSWER_WITHIN).unwrap();
    let base = first.strip_prefix("ANSWERING on ").unwrap().to_owned();
    assert!(lines
        .recv_timeout(ANSWER_WITHIN)
        .unwrap()
        .starts_with("PRINTING"));
    (program, base, lines)
}

/// One call of an add-in object.
fn call(base: &str, session: &str, n: u64, method: u32, params: Value) -> Value {
    let request = json!({"v": 1, "session": session, "n": n, "method": method, "params": params});
    let response = ureq::post(&format!("{base}/v1/addin/call"))
        .timeout(ANSWER_WITHIN)
        .set("Content-Type", "application/json")
        .send_string(&request.to_string())
        .unwrap();
    serde_json::from_str(&response.into_string().unwrap()).unwrap()
}

/// A till: its register, its shift, `receipts` sales and a status; the sales' fiscal numbers.
fn a_till(base: &str, session: &str, register: &str, receipts: u64) -> Vec<String> {
    let opening = "<InputParameters><Parameters CashierName=\"Петренко Марія\" CashierVATIN=\"3123456789\"/></InputParameters>";
    let receipt = "<CheckPackage><Parameters PaymentType=\"1\"/><Positions><FiscalString Name=\"Хліб\" Quantity=\"1\" Price=\"5.00\" SumWithDiscount=\"5.00\" Tax=\"20\"/></Positions><Payments Cash=\"5.00\"/></CheckPackage>";
    let told = |n, method, params| {
        let answer = call(base, session, n, method, params);
        assert_eq!(
            answer["ret"], true,
            "{register}, call {n}, method {method}: {answer}"
        );
        answer
    };
    told(1, 0, json!(["fn", register]));
    told(2, 2, json!([""]));
    told(3, 5, json!(["id", opening, "", 0, ""]));
    let sold = (0..receipts)
        .map(|i| {
            let params = json!(["id", false, receipt, 0, 0, "", ""]);
            let answer = told(4 + i, 14, params);
            answer["params"][5].as_str().unwrap().to_owned()
        })
        .collect();
    told(4 + receipts, 13, json!(["", 0, 0, 0, ""]));
    sold
}

#[test]
fn two_registers_are_answered_in_a_row_and_at_once() {
    let folder = tempfile::tempdir().unwrap();
    let gateway = gateway(FIRST.1);
    let (_program, base, lines) = answering(folder.path(), &gateway, &[]);
    let started = Instant::now();
    std::thread::scope(|scope| {
        let tills = [("a", FIRST), ("b", SECOND), ("c", SECOND)].map(|(session, register)| {
            let base = &base;
            scope.spawn(move || {
                let sold = a_till(base, session, register.0, 5);
                let expected: Vec<String> = (4..9)
                    .map(|n| format!("{}/wcanswer:{session}:{n}", register.1))
                    .collect();
                assert_eq!(sold, expected);
            })
        });
        for till in tills {
            till.join().unwrap();
        }
    });
    assert!(started.elapsed() < ANSWER_WITHIN, "{:?}", started.elapsed());
    // Every call answered is a line of the console: 9 a till.
    for _ in 0..27 {
        let line = lines.recv_timeout(ANSWER_WITHIN).unwrap();
        assert!(line.contains("\"ok\":true"), "{line}");
    }
}

#[test]
fn a_console_nobody_reads_does_not_hold_1c() {
    let folder = tempfile::tempdir().unwrap();
    let mut program = program::spawn(&arguments(folder.path(), "http://127.0.0.1:1"));
    // Its address is read, and then nothing more; the pipe stays open and fills up.
    let mut out = std::io::BufReader::with_capacity(1, program.0.stdout.take().unwrap());
    let mut first = String::new();
    out.read_line(&mut first).unwrap();
    let base = first.trim().strip_prefix("ANSWERING on ").unwrap();
    // Past the pipe (64 KB, a line is over 100 bytes) and past the program's own queue of lines
    // (1000).
    for n in 1..=2000 {
        assert_eq!(
            call(base, "a", n, 12, json!(["", ""]))["error"],
            Value::Null
        );
    }
    drop(out);
}

#[test]
fn a_person_works_through_the_running_program() {
    let folder = tempfile::tempdir().unwrap();
    // A document left by an earlier run.
    std::fs::write(
        folder.path().join("state.json"),
        json!({"v": 1, "pending": {FIRST.0: {
            "key": "wcanswer:a:1", "register": FIRST.0, "kind": "SELL",
            "at": "2026-12-23T10:00:00Z", "sent": 1, "command": {"secret": "SecretBread"},
        }}})
        .to_string(),
    )
    .unwrap();
    let (_program, base, _lines) = answering(
        folder.path(),
        "http://127.0.0.1:1",
        &[
            "--answer-budget-seconds",
            "300",
            "--repeat-window-seconds",
            "3600",
            "--print-url",
            "http://127.0.0.1:9120",
            "--print-url-by-session",
            "9200",
            "--print-timeout-ms",
            "10000",
            "--printer-map",
            "4000000001=front",
        ],
    );
    let listen = base.strip_prefix("http://").unwrap();
    let asked = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_prro-webcheck-mirror"))
            .arg("answer-pending")
            .args(args)
            .args(["--listen", listen])
            .output()
            .unwrap();
        let text = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
        (output.status.success(), text)
    };
    let (done, listed) = asked(&["list"]);
    assert!(
        done && listed.starts_with("PENDING wcanswer:a:1 register 4000000001 SELL age "),
        "{listed}"
    );
    assert!(
        listed
            .trim_end()
            .ends_with("unknown, may never have arrived"),
        "{listed}"
    );
    // The gateway is not there: still not known.
    let (done, sent) = asked(&["resend", "wcanswer:a:1"]);
    assert_eq!((done, sent.as_str()), (true, "UNKNOWN wcanswer:a:1\n"));
    let (done, forgotten) = asked(&["forget", "wcanswer:a:1"]);
    assert_eq!(
        (done, forgotten.as_str()),
        (true, "FORGOTTEN wcanswer:a:1\n")
    );
    assert_eq!(
        asked(&["list"]),
        (true, "NOTHING PENDING, no orphans\n".to_owned())
    );
    let (done, refused) = asked(&["forget", "wcanswer:a:1"]);
    assert!(
        !done && refused.contains("no pending document"),
        "{refused}"
    );
}

/// The tests' own promise (`program/mod.rs`).
#[test]
fn a_program_ends_with_its_test_and_inherits_nothing() {
    let folder = tempfile::tempdir().unwrap();
    let panicked = std::panic::catch_unwind(|| {
        let (program, base, _lines) = answering(folder.path(), "http://127.0.0.1:1", &[]);
        #[cfg(target_os = "linux")]
        for entry in std::fs::read_dir(format!("/proc/{}/fd", program.0.id())).unwrap() {
            let entry = entry.unwrap();
            let number: u32 = entry.file_name().to_str().unwrap().parse().unwrap();
            let is = std::fs::read_link(entry.path()).unwrap();
            assert!(
                number <= 2 || is.to_str().unwrap().starts_with("socket:"),
                "{number} is {is:?}"
            );
        }
        let _ends_here = program;
        std::panic::panic_any(base);
    })
    .unwrap_err();
    let base = panicked
        .downcast::<String>()
        .expect("the program's address");
    let asked = ureq::get(&format!("{base}/v1/addin/state")).call();
    assert!(matches!(asked, Err(ureq::Error::Transport(_))));
}
