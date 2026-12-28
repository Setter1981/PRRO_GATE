//! Whether a network printer is ready: `status` in a look, `check_before_print` in a job. The bits of
//! the answers and the questions on a serial port are in `src/status.rs` and `tests/fuzz/status.rs`.

mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support::{refusing_address, Service, StubPrinter};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::task::JoinHandle;

const SOON: Duration = Duration::from_secs(10);

/// The answers of a printer that is well, and of one without paper.
const WELL: [u8; 4] = [0x12; 4];
const NO_PAPER: [u8; 4] = [0x1A, 0x32, 0x12, 0x72];

#[derive(Default)]
struct Seen {
    /// To `DLE EOT` 1 to 4. `None`: it is silent.
    answers: Option<[u8; 4]>,
    /// What it reads is left in the connection.
    asleep: bool,
    /// An answer to an earlier question, soon after the next connection is made.
    late: Option<u8>,
    /// It reads nothing and sends without end.
    noisy: bool,
    /// Each connection's bytes but the questions; and how many of these there were.
    got: Vec<Vec<u8>>,
    questions: usize,
}

/// A network printer that can be asked.
struct Printer {
    address: String,
    seen: Arc<Mutex<Seen>>,
    task: JoinHandle<()>,
}

impl Printer {
    async fn new(answers: Option<[u8; 4]>) -> Printer {
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(16).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let seen = Arc::new(Mutex::new(Seen {
            answers,
            ..Seen::default()
        }));
        let all = seen.clone();
        let task = tokio::spawn(async move {
            while let Ok((conn, _)) = listener.accept().await {
                tokio::spawn(serve(conn, all.clone()));
            }
        });
        Printer {
            address,
            seen,
            task,
        }
    }

    fn with<T>(&self, f: impl FnOnce(&mut Seen) -> T) -> T {
        f(&mut self.seen.lock().unwrap())
    }

    /// The jobs it got, when there are `n`.
    async fn jobs(&self, n: usize) -> Vec<Vec<u8>> {
        let until = Instant::now() + SOON;
        loop {
            let jobs = self.with(|s| s.got.clone());
            if jobs.len() >= n {
                break jobs;
            }
            assert!(Instant::now() < until, "{} jobs, not {n}", jobs.len());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

impl Drop for Printer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(mut conn: TcpStream, seen: Arc<Mutex<Seen>>) {
    let mut got = Vec::new();
    let mut buf = [0; 4096];
    let (late, noisy) = {
        let mut s = seen.lock().unwrap();
        (s.late.take(), s.noisy)
    };
    if let Some(byte) = late {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = conn.write_all(&[byte]).await;
    }
    while noisy && conn.write_all(&[0x12]).await.is_ok() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    loop {
        while seen.lock().unwrap().asleep {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let n = conn.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        match buf[..n] {
            // The service waits for the answer to each before it sends more.
            [0x10, 0x04, question @ 1..=4] => {
                let answer = {
                    let mut s = seen.lock().unwrap();
                    s.questions += 1;
                    s.answers.map(|a| a[usize::from(question) - 1])
                };
                if let Some(answer) = answer {
                    let _ = conn.write_all(&[answer]).await;
                }
            }
            _ => got.extend_from_slice(&buf[..n]),
        }
    }
    if !got.is_empty() {
        seen.lock().unwrap().got.push(got);
    }
}

fn asking() -> Value {
    json!({"base": "80mm", "status": "dle_eot"})
}

fn checking() -> Value {
    json!({"base": "80mm", "status": "dle_eot", "check_before_print": true})
}

fn job(address: &str, profile: &Value, text: &str) -> Value {
    let items = json!([{"kind": "text", "text": text}]);
    let mut body = support::described_job(address, profile, &items);
    body["job_id"] = json!(text);
    body
}

async fn print(svc: &Service, body: &Value) -> (u16, Value) {
    svc.post_raw("/v2/print", &body.to_string()).await
}

async fn look_at(svc: &Service, connection: Value, profile: &Value) -> Value {
    let body = json!({"schema_version": 2,
        "printer": {"connection": connection, "profile": profile}});
    let (code, st) = svc.post_raw("/v2/look", &body.to_string()).await;
    assert_eq!(code, 200, "{st}");
    st
}

async fn look(svc: &Service, address: &str, profile: &Value) -> Value {
    look_at(svc, json!({"kind": "tcp", "address": address}), profile).await
}

fn status(ready: &str, reasons: Value, source: &str) -> Value {
    json!({"ready": ready, "reasons": reasons, "source": source})
}

#[tokio::test]
async fn a_look_says_what_the_printer_answers() {
    let svc = Service::start("").await;
    let printer = Printer::new(Some(WELL)).await;
    let st = look(&svc, &printer.address, &asking()).await;
    assert_eq!(st["status"], status("yes", json!([]), "printer_answer"));
    assert_eq!(st["state"], "ready");
    assert_eq!(st["state_text"], "the printer answers that it is ready");

    printer.with(|s| s.answers = Some(NO_PAPER));
    let st = look(&svc, &printer.address, &asking()).await;
    let want = status("no", json!(["offline", "paper_out"]), "printer_answer");
    assert_eq!((&st["status"], &st["state"]), (&want, &json!("not_ready")));
    assert!(st["state_text"].as_str().unwrap().contains("no paper"));

    printer.with(|s| s.answers = None);
    let st = look(&svc, &printer.address, &asking()).await;
    let want = status("unknown", json!(["no_answer"]), "printer_answer");
    assert_eq!((&st["status"], &st["state"]), (&want, &json!("ready")));
    assert_eq!(printer.with(|s| (s.questions, s.got.len())), (9, 0));

    // Not asked, so nothing is known but that it is there.
    let st = look(&svc, &printer.address, &json!({"base": "80mm"})).await;
    assert_eq!(st["status"], status("unknown", json!([]), "none"));
    assert_eq!(st["state"], "ready");
    assert_eq!(printer.with(|s| s.questions), 9);
}

/// A box that puts a serial printer on the network: the late answer comes to the next connection. A
/// link that owes an answer is asked again only when it is quiet.
#[tokio::test]
async fn a_late_answer_is_not_taken_for_a_new_one() {
    let svc = Service::start("").await;
    let printer = Printer::new(None).await;
    let unknown = status("unknown", json!(["no_answer"]), "printer_answer");
    let st = look(&svc, &printer.address, &asking()).await;
    assert_eq!(st["status"], unknown);
    // It was offline then, and is well now.
    printer.with(|s| (s.answers, s.late) = (Some(WELL), Some(0x1A)));
    let st = look(&svc, &printer.address, &asking()).await;
    assert_eq!(st["status"], status("yes", json!([]), "printer_answer"));
    assert_eq!(printer.with(|s| s.questions), 5);

    printer.with(|s| s.answers = None);
    let st = look(&svc, &printer.address, &asking()).await;
    assert_eq!(st["status"], unknown);
    printer.with(|s| (s.answers, s.noisy) = (Some(WELL), true));
    let st = look(&svc, &printer.address, &asking()).await;
    assert_eq!(st["status"], unknown);
    let said = st["state_text"].as_str().unwrap();
    assert!(said.contains("did not become quiet"), "{said}");
}

#[tokio::test]
async fn a_printer_that_cannot_be_asked_is_not_guessed_at() {
    let gone = refusing_address();
    let dir = tempfile::tempdir().unwrap();
    let front = support::tcp("front", &gone, "");
    let svc = Service::start(&format!("allow_file_connection = true\n{front}")).await;
    for profile in [json!({"base": "80mm"}), asking()] {
        let st = look(&svc, &gone, &profile).await;
        assert_eq!(
            st["status"],
            status("no", json!(["not_connected"]), "port_signal")
        );
        assert_eq!(st["state"], "unreachable");
        for (dir, state) in [
            (dir.path().to_path_buf(), "ready"),
            (dir.path().join("none"), "unreachable"),
        ] {
            let st = look_at(&svc, json!({"kind": "file", "dir": dir}), &profile).await;
            assert_eq!(st["status"], status("unknown", json!([]), "none"), "{st}");
            assert_eq!(st["state"], state, "{st}");
        }
    }
    // A job into a folder is not asked about: it is printed.
    let mut body = job(&gone, &checking(), "x");
    body["printer"]["connection"] = json!({"kind": "file", "dir": dir.path()});
    let (code, a) = print(&svc, &body).await;
    assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
    // Version 1 says what it said.
    let (_, st) = svc.get("/v1/printers/front/status").await;
    assert_eq!(st["state"], "unreachable", "{st}");
    assert_eq!(st.get("status"), None, "{st}");
}

#[tokio::test]
async fn a_job_waits_for_a_printer_that_is_ready() {
    let svc = Service::start("").await;
    let printer = Printer::new(Some(NO_PAPER)).await;
    let checked = job(&printer.address, &checking(), "RECEIPT");
    for _ in 0..2 {
        let (code, a) = print(&svc, &checked).await;
        assert_eq!(
            (code, a["outcome"].as_str()),
            (503, Some("not_ready")),
            "{a}"
        );
        let want = status("no", json!(["offline", "paper_out"]), "printer_answer");
        assert_eq!(a["status"], want);
        assert!(a["reason_text"].as_str().unwrap().contains("no paper"));
        let none = ["reason_code", "duplicate", "job_id_reused"].map(|k| a.get(k));
        assert_eq!(none, [None; 3], "{a}");
    }
    let st = look(&svc, &printer.address, &checking()).await;
    let error = st["last_error"].as_str().unwrap();
    assert!(error.starts_with("not_ready: "), "{error}");
    assert_eq!(st.get("last_printed_at"), None, "{st}");
    assert_eq!(printer.with(|s| s.got.len()), 0);

    // There is paper now; and then it is a repeat.
    printer.with(|s| s.answers = Some(WELL));
    for duplicate in [Value::Null, json!(true)] {
        let (code, a) = print(&svc, &checked).await;
        assert_eq!((code, a["outcome"].as_str()), (200, Some("printed")), "{a}");
        assert_eq!((&a["duplicate"], a.get("status")), (&duplicate, None));
    }
    // One that does not say prints, and so does a job that does not ask.
    printer.with(|s| s.answers = None);
    let (_, a) = print(&svc, &job(&printer.address, &checking(), "SILENT")).await;
    assert_eq!(a["outcome"], "printed", "{a}");
    printer.with(|s| s.answers = Some(NO_PAPER));
    let (_, a) = print(&svc, &job(&printer.address, &asking(), "UNASKED")).await;
    assert_eq!(a["outcome"], "printed", "{a}");
    let jobs = printer.jobs(3).await;
    for (job, text) in jobs.iter().zip(["RECEIPT", "SILENT", "UNASKED"]) {
        assert!(job.starts_with(&[0x1B, 0x40]), "{job:02X?}");
        assert!(job.windows(text.len()).any(|w| w == text.as_bytes()));
    }
    assert_eq!(jobs.len(), 3);
}

#[tokio::test]
async fn a_checked_job_is_not_sent_to_a_printer_that_is_not_there() {
    let svc = Service::start("").await;
    let gone = refusing_address();
    for profile in [
        checking(),
        json!({"base": "80mm", "check_before_print": true}),
    ] {
        let (code, a) = print(&svc, &job(&gone, &profile, "x")).await;
        assert_eq!(
            (code, a["outcome"].as_str()),
            (503, Some("not_ready")),
            "{a}"
        );
        let want = status("no", json!(["not_connected"]), "port_signal");
        assert_eq!(a["status"], want);
    }
    let (code, a) = print(&svc, &job(&gone, &asking(), "x")).await;
    let failed = (502, Some("failed"), Some("device_connect"));
    let had = (code, a["outcome"].as_str(), a["reason_code"].as_str());
    assert_eq!(had, failed, "{a}");

    // One that is there, and only that is asked.
    let stub = StubPrinter::recording().await;
    let there = json!({"base": "80mm", "check_before_print": true});
    let (_, a) = print(&svc, &job(&stub.address(), &there, "x")).await;
    assert_eq!(a["outcome"], "printed", "{a}");
    assert_eq!(stub.wait_jobs(1, SOON).await[0][..2], [0x1B, 0x40]);
}

/// The printer sleeps with a part of a job in it: a question now would be in the middle of that.
#[tokio::test]
async fn a_printer_is_not_asked_while_it_gets_a_job() {
    let svc = Service::start("").await;
    let printer = Printer::new(Some(WELL)).await;
    printer.with(|s| s.asleep = true);
    let mut next = job(&printer.address, &asking(), "NEXT");
    next["mode"] = json!("queue");
    // More than the buffers on the way take.
    let big = json!({"schema_version": 2, "mode": "queue", "data": "eHh4".repeat(250_000),
        "connection": next["printer"]["connection"]});
    for (path, body) in [("/v2/raw", &big), ("/v2/print", &next)] {
        let (code, a) = svc.post_raw(path, &body.to_string()).await;
        assert_eq!((code, a["outcome"].as_str()), (200, Some("queued")), "{a}");
    }
    let st = look(&svc, &printer.address, &asking()).await;
    assert_eq!(st["status"], status("unknown", json!([]), "none"), "{st}");
    let said = st["state_text"].as_str().unwrap();
    assert!(said.contains("a job is being sent"), "{said}");
    printer.with(|s| s.asleep = false);
    assert_eq!(printer.jobs(2).await.len(), 2);
    assert_eq!(printer.with(|s| s.questions), 0);
    let st = look(&svc, &printer.address, &asking()).await;
    assert_eq!(st["status"]["ready"], "yes", "{st}");
}
