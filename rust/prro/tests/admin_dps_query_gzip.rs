//! `prro admin dps-query --gzip` — the flag reaches the command client. The REAL binary, a
//! production register whose cashier is registered the way an operator registers one
//! (`add-fn`, then `add-operator` with the password on stdin) with the repository's loadable
//! test key (`prro_crypto/tests/fixtures/test_key40a0.pfx` + its `.cer`, see
//! `loadable_test_key.rs`), and a local server on 127.0.0.1 that records each request.
//!
//! A register in test mode is answered "not supported in demo mode" without any request
//! (`transports::dps_cmd::command_api_access`), so only a production register shows what goes
//! on the wire — and a production register needs a production-looking fiscal address. It is
//! [`FISCAL_ENDPOINT`], under `.invalid` (RFC 6761: never resolves); `dps-query` only builds
//! that channel lazily to load the cashier's key and never sends on it. The command itself
//! goes to the explicit `--url`: the local server. Nothing here reaches the tax service or a CA
//! (the key's certificate lies beside it, so `add-operator` fetches nothing).
//!
//! All names and numbers below are invented.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const TEST_KEY: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.pfx");
const TEST_CERT: &[u8] = include_bytes!("../../prro_crypto/tests/fixtures/test_key40a0.cer");
const PASSWORD: &str = "password";

const FN: &str = "4000000001";
/// The register's fiscal address: not a test address (a production register is refused on
/// one), and one that never resolves.
const FISCAL_ENDPOINT: &str = "https://fs.example.invalid:8443";

fn slashes(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

/// `prro <args>` with `stdin` fed to it (non-TTY: the password is one line).
fn prro(args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .env("RUST_LOG", "error")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the prro binary must start");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait for prro")
}

fn describe(out: &Output) -> String {
    format!(
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A gateway in `dir`: a production register and its cashier, registered through the binary.
fn stand(dir: &Path) -> PathBuf {
    let cfg = dir.join("prro.toml");
    std::fs::write(
        &cfg,
        format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
             secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n\n\
             [supervisor]\nenabled = true\n\n[supervisor.dps]\nendpoint = \"{FISCAL_ENDPOINT}\"\n",
            slashes(&dir.join("main.db")),
            slashes(&dir.join("secure.db")),
        ),
    )
    .unwrap();
    let cfg_s = cfg.to_str().unwrap();

    let out = prro(&["migrate", "--config", cfg_s], "");
    assert!(out.status.success(), "migrate: {}", describe(&out));
    let out = prro(
        &[
            "admin",
            "add-fn",
            "--config",
            cfg_s,
            "--fn",
            FN,
            "--tax-number",
            "12345678",
            "--fiscal-mode",
            "prod",
            "--org-name",
            "ТОВ Тест",
            "--point-name",
            "Магазин 1",
            "--org-address",
            "м. Київ",
        ],
        "",
    );
    assert!(out.status.success(), "add-fn: {}", describe(&out));

    let keys = dir.join("keys");
    std::fs::create_dir(&keys).unwrap();
    let key = keys.join("cashier.pfx");
    std::fs::write(&key, TEST_KEY).unwrap();
    std::fs::write(keys.join("cashier.cer"), TEST_CERT).unwrap();
    let out = prro(
        &[
            "admin",
            "add-operator",
            "--config",
            cfg_s,
            "--inn",
            "1111111111",
            "--name",
            "Cashier",
            "--key-path",
            key.to_str().unwrap(),
            "--fn",
            FN,
        ],
        &format!("{PASSWORD}\n"),
    );
    assert!(out.status.success(), "add-operator: {}", describe(&out));
    cfg
}

/// `prro admin dps-query … state` against `stub`, with `--gzip` when asked; the requests the
/// stub saw.
async fn ask_state(cfg: &Path, gzip: bool) -> Vec<Request> {
    let stub = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&stub)
        .await;
    let mut args: Vec<String> = [
        "admin",
        "dps-query",
        "--config",
        cfg.to_str().unwrap(),
        "--fn",
        FN,
        "--url",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.push(format!("{}/fs/cmd", stub.uri()));
    if gzip {
        args.push("--gzip".into());
    }
    args.push("state".into());

    let out = tokio::task::spawn_blocking(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        prro(&args, "")
    })
    .await
    .unwrap();

    assert!(out.status.success(), "dps-query: {}", describe(&out));
    let printed: Value = serde_json::from_slice(&out.stdout).expect("JSON on stdout");
    assert_eq!(printed["outcome"], "ok", "{}", describe(&out));
    stub.received_requests().await.expect("recording is on")
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request.headers.get(name).map(|v| v.to_str().unwrap())
}

/// The JSON a signed body carries (its attached eContent).
fn signed_json(body: &[u8]) -> Value {
    let content = prro_crypto::cms::extract_econtent(body)
        .unwrap_or_else(|e| panic!("the body must be an attached CMS: {e:?}"));
    serde_json::from_slice(&content).expect("the signed content is JSON")
}

/// Read a gzip stream of stored deflate blocks (what the client writes), checking its CRC and
/// length — an independent reader of the format, not the client's own code.
fn gunzip_stored(gz: &[u8]) -> Vec<u8> {
    assert_eq!(
        &gz[..4],
        &[0x1f, 0x8b, 8, 0],
        "gzip header, deflate, no flags"
    );
    let mut at = 10;
    let mut out = Vec::new();
    loop {
        let head = gz[at];
        assert_eq!((head >> 1) & 3, 0, "a stored block");
        let len = u16::from_le_bytes([gz[at + 1], gz[at + 2]]);
        let nlen = u16::from_le_bytes([gz[at + 3], gz[at + 4]]);
        assert_eq!(len, !nlen);
        out.extend_from_slice(&gz[at + 5..at + 5 + usize::from(len)]);
        at += 5 + usize::from(len);
        if head & 1 == 1 {
            break;
        }
    }
    let crc = u32::from_le_bytes(gz[at..at + 4].try_into().unwrap());
    let size = u32::from_le_bytes(gz[at + 4..at + 8].try_into().unwrap());
    assert_eq!(at + 8, gz.len(), "nothing after the trailer");
    assert_eq!(size as usize, out.len());
    // CRC-32 bit by bit, written out here again on purpose.
    let mut c = 0xFFFF_FFFFu32;
    for b in &out {
        c ^= u32::from(*b);
        for _ in 0..8 {
            c = if c & 1 == 1 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    assert_eq!(crc, !c);
    out
}

fn carries(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_gzip_flag_compresses_the_signed_command_and_without_it_the_body_goes_plain() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = {
        let dir = dir.path().to_path_buf();
        tokio::task::spawn_blocking(move || stand(&dir))
            .await
            .unwrap()
    };
    let command = json!({"Command": "TransactionsRegistrarState", "NumFiscal": 4_000_000_001_u64});

    // --gzip: compressed, and says so.
    let seen = ask_state(&cfg, true).await;
    assert_eq!(seen.len(), 1, "one request per question");
    assert_eq!(seen[0].method.as_str(), "POST");
    assert_eq!(seen[0].url.path(), "/fs/cmd");
    assert_eq!(header(&seen[0], "content-encoding"), Some("gzip"));
    let body = gunzip_stored(&seen[0].body);
    assert_eq!(signed_json(&body), command);
    assert!(
        carries(&body, TEST_CERT),
        "signed by the registered cashier's key: its certificate travels in the signature"
    );

    // Without it: the same signed command, plain.
    let seen = ask_state(&cfg, false).await;
    assert_eq!(seen.len(), 1, "one request per question");
    assert_eq!(seen[0].url.path(), "/fs/cmd");
    assert_eq!(header(&seen[0], "content-encoding"), None);
    assert_eq!(signed_json(&seen[0].body), command);
    assert!(carries(&seen[0].body, TEST_CERT));
}
