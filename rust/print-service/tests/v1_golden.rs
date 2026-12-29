//! Version 1 answers and prints, byte for byte, what it did before version 2 was there: a set of
//! requests, and in `v1_golden.txt` the status, the content type and the text of each answer, and
//! the bytes the printer got.
//!
//! The golden file is not this version's word about itself: this very file was put on the last
//! commit without version 2 (`94bde4f90`), which has everything it uses, and run there. A golden
//! file that is not there is written, and the test fails; to make it anew, do the same: delete it
//! on such a commit, run the test, take the file.

mod support;

use std::fmt::Write;
use std::path::Path;
use std::time::Duration;

use support::{file, refusing_address, tcp, Service, StubPrinter};

const PRINT: &str = "/v1/print";

/// Method, path, body. `{front}` is a network printer's address, `{dead}` one where nothing
/// listens.
#[rustfmt::skip]
const REQUESTS: &[(&str, &str, &str)] = &[
    // What is printed.
    // This printer's page has no "і".
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","job_id":"a-1","items":[{"kind":"text","text":"Дякуємо за покупку","align":"center","bold":true,"size":"double"},{"kind":"text","text":"рядок, що не вміщується в один рядок паперу 58 мм\nдругий рядок","align":"right"},{"kind":"text","text":"","size":"double_height"},{"kind":"rule"},{"kind":"rule","ch":"="},{"kind":"rule","ch":"*"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"wide","mode":"wait","job_id":"a-9","items":[{"kind":"text","text":"Дякуємо за покупку","align":"center","bold":true,"size":"double"},{"kind":"text","text":"рядок, що не вміщується в один рядок паперу 80 мм\nдругий рядок","align":"right"},{"kind":"text","text":"","size":"double_height"},{"kind":"rule","ch":"="}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"narrow","mode":"wait","wait_ms":5000,"job_id":"a-2","items":[{"kind":"pair","left":"Молоко 2,5% 900 г","right":"42.50 А"},{"kind":"pair","left":"Довга назва товару, для якої не досить одного рядка","right":"1234.00 Б","bold":true},{"kind":"pair","left":"","right":"0.01"},{"kind":"pair","left":"СУМА","right":""},{"kind":"pair","left":"ліве","right":"праве, що довше за весь рядок паперу"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","job_id":"a-3","items":[{"kind":"qr","data":"https://example.com/check?id=1&sm=12.50"},{"kind":"qr","data":"чек","size":8},{"kind":"feed","lines":3},{"kind":"cut"},{"kind":"drawer"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"wide","mode":"wait","job_id":"a-4","items":[{"kind":"text","text":"Ґанок «Їжак» – № 7","size":"double_width"},{"kind":"pair","left":"ґудзик","right":"7.00"},{"kind":"rule"},{"kind":"qr","data":"12345"},{"kind":"drawer"},{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"narrow","mode":"wait","job_id":"a-5","items":[{"kind":"text","text":"слово ідуже-предуже-довге-слово кінець"},{"kind":"pair","left":"ґанок","right":"1.00"},{"kind":"feed","lines":0},{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"folder","mode":"wait","job_id":"a-6","items":[{"kind":"text","text":"у файл"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":{"method":"escpos_tcp","address":"{front}","base":"80mm"},"mode":"wait","job_id":"a-7","items":[{"kind":"text","text":"described"},{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":{"method":"escpos_tcp","address":"{front}","base":"58mm","chars_per_line":20,"code_page":"cp1251","code_page_number":6,"cut":"full","qr":"native","drawer":true},"mode":"wait","job_id":"a-8","items":[{"kind":"pair","left":"ґ","right":"є"},{"kind":"rule"},{"kind":"drawer"},{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"queue","items":[{"kind":"text","text":"queued"}]}"#),
    // Given again.
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","job_id":"a-1","items":[{"kind":"text","text":"another text"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"queue","job_id":"a-3","items":[{"kind":"cut"}]}"#),
    ("POST", "/v1/printers/front/test", ""),
    ("POST", "/v1/printers/Wide/test?wait_ms=5000", ""),
    ("POST", "/v1/printers/narrow/test", ""),
    // The device fails.
    ("POST", PRINT, r#"{"schema_version":1,"printer":"dead","mode":"wait","job_id":"b-1","items":[{"kind":"text","text":"x"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"dead","mode":"wait","job_id":"b-1","items":[{"kind":"text","text":"x"}]}"#),
    ("POST", "/v1/printers/dead/test", ""),
    // Looks and lists.
    ("GET", "/v1/printers/front/status", ""),
    ("GET", "/v1/printers/DEAD/status?wait_ms=5000", ""),
    ("GET", "/v1/printers/folder/status", ""),
    ("GET", "/v1/printers", ""),
    ("GET", "/v1/system/printers", ""),
    // Refusals.
    ("POST", PRINT, ""),
    ("POST", PRINT, "not JSON"),
    ("POST", PRINT, "[1]"),
    ("POST", PRINT, r#"{"printer":"front"}"#),
    ("POST", PRINT, r#"{"schema_version":2,"printer":"front","job_id":"c-1"}"#),
    ("POST", PRINT, r#"{"schema_version":"1"}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait"}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","items":[]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","items":[{"text":"x"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","items":[{"kind":"cut"},{"kind":"barcode","data":"1"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","items":[{"kind":"text"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","items":[{"kind":"text","text":5}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","items":[{"kind":"text","text":"x","colour":"red"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","items":[{"kind":"text","text":"x","align":"middle"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","items":[{"kind":"cut","after":1}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","items":[{"kind":"feed","lines":256}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","items":[{"kind":"rule","ch":"ab"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","items":[{"kind":"qr","data":""}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","items":[{"kind":"qr","data":"1","size":17}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","items":[{"kind":"pair","left":"a\nb","right":""}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","job_id":"c-2","items":[{"kind":"text","text":"ok"},{"kind":"text","text":"ґанок"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","items":[{"kind":"text","text":"\u001b@"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"narrow","mode":"wait","items":[{"kind":"qr","data":"1"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"later","items":[{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","items":[{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","copies":2,"items":[{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","wait_ms":-1,"items":[{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"front","mode":"wait","job_id":"","items":[{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":7,"mode":"wait","items":[{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":"bar","mode":"wait","items":[{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":{"method":"escpos_tcp","base":"80mm"},"mode":"wait","items":[{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":{"method":"escpos_tcp","address":"nowhere","base":"80mm"},"mode":"wait","items":[{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":{"method":"file","address":"a:1","base":"80mm"},"mode":"wait","items":[{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":{"method":"escpos_tcp","address":"a:1","base":"80mm","code_page":"cp437"},"mode":"wait","items":[{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":{"method":"escpos_tcp","address":"a:1","base":"80mm","chars_per_line":8},"mode":"wait","items":[{"kind":"cut"}]}"#),
    ("POST", PRINT, r#"{"schema_version":1,"printer":{"method":"escpos_tcp","address":"a:1","base":"80mm","colour":1},"mode":"wait","items":[{"kind":"cut"}]}"#),
    ("GET", "/v1/printers/bar/status", ""),
    ("GET", "/v1/printers/front/status?wait_ms=x", ""),
    ("GET", "/v1/system/printers?zz=1", ""),
    ("POST", "/v1/printers/bar/test", ""),
    ("GET", PRINT, ""),
    ("GET", "/v1/nothing", ""),
];

/// `text` with what follows each `key` up to the next quote replaced.
fn masked(text: &str, key: &str, mask: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(key) {
        let (before, after) = rest.split_at(at + key.len());
        out += before;
        out += mask;
        rest = after.find('"').map_or("", |end| &after[end..]);
    }
    out + rest
}

/// How many jobs an answer says went to a printer, the network one or the folder.
fn jobs_of(request: &str, answer: &str) -> usize {
    let went = ["\"outcome\":\"printed\"", "\"outcome\":\"queued\""];
    let one = went.iter().any(|w| answer.contains(w)) && !answer.contains("\"duplicate\":true");
    usize::from(one && !request.contains("\"folder\""))
}

#[tokio::test(flavor = "multi_thread")]
async fn version_1_answers_and_prints_what_it_always_did() {
    let stub = StubPrinter::recording().await;
    let dead = refusing_address();
    // The system's own words for a refused connection; the stored story has those of Linux.
    let refused = std::net::TcpStream::connect(&*dead)
        .unwrap_err()
        .to_string();
    let dir = tempfile::tempdir().unwrap();
    let settings = [
        "allow_inline_printer = true\n".to_string(),
        tcp("front", &stub.address(), ""),
        tcp(
            "wide",
            &stub.address(),
            "base = \"80mm\"\ncode_page = \"cp1251\"\ndrawer = true",
        ),
        tcp(
            "narrow",
            &stub.address(),
            "chars_per_line = 16\ncode_page = \"cp1125\"\nqr = \"none\"",
        ),
        file("folder", dir.path(), ""),
        tcp("dead", &dead, ""),
    ];
    let service = Service::start(&settings.concat()).await;
    let client = reqwest::Client::new();
    let mut story = String::new();
    let mut printed = 0;
    for (method, path, body) in REQUESTS {
        writeln!(story, "> {method} {path} {body}").unwrap();
        let sent = body.replace("{front}", &stub.address());
        let url = format!("{}{path}", service.base);
        let request = match *method {
            "GET" => client.get(url),
            _ => client.post(url).body(sent),
        };
        let answer = request.send().await.unwrap();
        let status = answer.status().as_u16();
        let kind = answer.headers().get("content-type");
        let kind = kind.map_or("-", |k| k.to_str().unwrap()).to_string();
        let text = answer.text().await.unwrap();
        let jobs = jobs_of(body, &text);
        let mut text = text
            .replace(&stub.address(), "{front}")
            .replace(&*dead, "{dead}")
            .replace(&refused, "Connection refused (os error 111)");
        for key in ["\"last_error_at\":\"", "\"last_printed_at\":\""] {
            text = masked(&text, key, "{time}");
        }
        // Windows has printers of its own to name; the stored story is of a system that has none.
        if cfg!(windows) && *path == "/v1/system/printers" {
            let begins = r#"{"schema_version":1,"supported":true,"printers":["#;
            assert!(text.starts_with(begins), "{text}");
            text = r#"{"schema_version":1,"supported":false,"printers":[]}"#.to_string();
        }
        if !body.contains("job_id") {
            text = masked(&text, "\"job_id\":\"", "{made}");
        }
        writeln!(story, "< {status} {kind} {text}").unwrap();
        // One after another, so the last one recorded is this one's.
        let all = stub
            .wait_jobs(printed + jobs, Duration::from_secs(10))
            .await;
        // A look connects and sends nothing.
        printed = all.len();
        if jobs > 0 {
            let hex: Vec<String> = all[printed - 1]
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect();
            writeln!(story, "= {}", hex.join(" ")).unwrap();
        }
    }
    let mut files = std::fs::read_dir(dir.path()).unwrap();
    let written = std::fs::read(files.next().unwrap().unwrap().path()).unwrap();
    writeln!(story, "folder: {written:02X?}").unwrap();
    service.stop().await;

    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/v1_golden.txt");
    if !golden.exists() {
        std::fs::write(&golden, &story).unwrap();
        panic!("there was no {}: it is written now", golden.display());
    }
    let golden = std::fs::read_to_string(golden).unwrap();
    for (was, is) in golden.lines().zip(story.lines()) {
        assert_eq!(is, was);
    }
    assert_eq!(story.lines().count(), golden.lines().count());
}
