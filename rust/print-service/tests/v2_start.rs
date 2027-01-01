//! Starting without a settings file (`serve`, `session`), listening beyond this computer, what
//! the log says of both — the program itself, run — and the settings of version 2.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use clap::Parser;
use print_contract::v2;
use print_service::cli::{self, Cli};
use print_service::config::Flags;
use print_service::{session, Settings};

const SOON: Duration = Duration::from_secs(20);

// ── the command line and the settings ────────────────────────────────────────

fn command(args: &[&str]) -> Result<cli::Command, String> {
    Cli::try_parse_from(std::iter::once(&"print-service").chain(args))
        .map(|cli| cli.command.unwrap())
        .map_err(|e| e.to_string())
}

#[test]
fn serve_takes_a_settings_file_an_address_both_or_nothing() {
    let serve = |config: Option<&str>, listen: Option<&str>| cli::Command::Serve {
        config: config.map(PathBuf::from),
        listen: listen.map(|l| l.parse().unwrap()),
        flags: Flags::default(),
    };
    for (args, want) in [
        (&["serve"][..], serve(None, None)),
        (
            &["serve", "--config", "s.toml"],
            serve(Some("s.toml"), None),
        ),
        (
            &["serve", "--listen", "0.0.0.0:9120"],
            serve(None, Some("0.0.0.0:9120")),
        ),
        (
            &["serve", "--listen", "[::1]:9120", "--config", "s.toml"],
            serve(Some("s.toml"), Some("[::1]:9120")),
        ),
    ] {
        assert_eq!(command(args), Ok(want), "{args:?}");
    }
    let e = command(&["serve", "--listen", "localhost:9120"]).unwrap_err();
    assert!(e.contains("--listen"), "{e}");
    let (a, b) = ("https://till.example", "http://192.0.2.7:8080");
    for no_raw in [false, true] {
        let mut args = vec!["serve", "--allow-origin", a, "--allow-origin", b];
        args.extend(no_raw.then_some("--no-raw"));
        assert_eq!(
            command(&args),
            Ok(cli::Command::Serve {
                config: None,
                listen: None,
                flags: Flags {
                    allow_origin: vec![a.into(), b.into()],
                    no_raw,
                },
            })
        );
    }
}

/// Raw jobs are taken unless the file or the flag says no.
#[test]
fn raw_jobs_are_left_out_by_the_file_or_the_flag() {
    for (text, no_raw, allowed) in [
        ("", false, true),
        ("", true, false),
        ("allow_raw = true", true, false),
        ("allow_raw = false", false, false),
    ] {
        let flags = Flags {
            no_raw,
            ..Flags::default()
        };
        let s = Settings::from_toml(text).unwrap().with_flags(&flags);
        assert_eq!(s.unwrap().allow_raw, allowed, "{text} {no_raw}");
    }
}

#[test]
fn the_allowed_origins_are_checked_at_the_start() {
    let none = Settings::default().allowed_origins;
    assert_eq!((none.count(), none.any()), (0, false));
    let read = |list: &str| Settings::from_toml(&format!("allowed_origins = {list}"));
    let s = read(r#"["https://Till.example", "https://till.example:443", "http://a:81"]"#).unwrap();
    assert_eq!(s.allowed_origins.count(), 2);
    // The flag adds to the file's.
    let more = ["http://a:82".to_string()];
    let both = s.clone().with_origins(&more).unwrap().allowed_origins;
    assert_eq!(both.count(), 3);
    assert!(both.allow("http://a:81") && both.allow("http://a:82"));
    let any = read(r#"["*"]"#).unwrap().allowed_origins;
    assert_eq!((any.count(), any.any()), (1, true));

    for (list, named) in [
        (
            r#"["https://till.example", "till.example"]"#,
            "\"till.example\"",
        ),
        (
            r#"["https://till.example/app"]"#,
            "\"https://till.example/app\"",
        ),
        (r#"["https://*.example"]"#, "\"https://*.example\""),
        (r#"["null"]"#, "\"null\""),
        (r#"["*", "https://till.example"]"#, "https://till.example"),
        (r#""https://till.example""#, "allowed_origins"),
    ] {
        let e = read(list).unwrap_err().0;
        assert!(e.contains("allowed_origins"), "{list}: {e}");
        assert!(e.contains(named), "{list}: {e}");
    }
    for wrong in ["till.example", "*"] {
        let e = s.clone().with_origins(&[wrong.into()]).unwrap_err().0;
        assert!(e.contains("--allow-origin") && e.contains(wrong), "{e}");
    }
}

#[test]
fn the_settings_of_described_printers_have_defaults_and_bounds() {
    let s = Settings::default();
    assert_eq!(s.idle_printer, Duration::from_secs(600));
    assert_eq!(s.max_described_printers, 64);
    assert!(!s.allow_file_connection && !s.allow_inline_printer);
    assert!(s.allow_described_printer);
    assert!(!s.allow_local_described_printers);
    assert_eq!(s.max_queued_bytes, 64 * 1024 * 1024);
    // What the log says when no printer is named, by what a request may describe.
    for (inline, described, want) in [
        (false, true, "described in the request (version 2) can"),
        (true, true, "described in the request can"),
        (true, false, "described in the request (version 1) can"),
        (false, false, "nothing can be printed"),
    ] {
        let text =
            format!("allow_inline_printer = {inline}\nallow_described_printer = {described}\n");
        let said = Settings::from_toml(&text).unwrap().no_named_printer();
        assert!(said.as_ref().unwrap().contains(want), "{text}: {said:?}");
    }
    assert_eq!(
        (s.listen.to_string(), s.session),
        ("127.0.0.1:9120".into(), None)
    );
    assert!(s.printers.is_empty());

    let s = Settings::from_toml(
        "idle_printer_secs = 10\nmax_described_printers = 1024\nallow_file_connection = true\n",
    )
    .unwrap();
    assert_eq!(
        (
            s.idle_printer,
            s.max_described_printers,
            s.allow_file_connection
        ),
        (Duration::from_secs(10), 1024, true)
    );
    for text in ["idle_printer_secs = 86400", "max_described_printers = 1"] {
        assert!(Settings::from_toml(text).is_ok(), "{text}");
    }
    for text in [
        "idle_printer_secs = 9",
        "idle_printer_secs = 86401",
        "max_described_printers = 0",
        "max_described_printers = 1025",
        "max_queued_bytes = 1048575",
        "max_queued_bytes = 1073741825",
    ] {
        let e = Settings::from_toml(text).unwrap_err().0;
        assert!(e.contains(text), "{text}: {e}");
    }
}

// ── the program itself ───────────────────────────────────────────────────────

/// The running program and the lines of its log.
struct Program {
    child: Child,
    lines: mpsc::Receiver<String>,
    log: Vec<String>,
}

impl Program {
    fn start(args: &[&str]) -> Program {
        let mut child = Command::new(env!("CARGO_BIN_EXE_print-service"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let said = BufReader::new(child.stderr.take().unwrap());
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            said.lines()
                .map_while(Result::ok)
                .try_for_each(|l| tx.send(l))
        });
        Program {
            child,
            lines,
            log: Vec::new(),
        }
    }

    /// The next line of the log with `part` in it.
    fn says(&mut self, part: &str) -> String {
        let until = Instant::now() + SOON;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let Ok(line) = self.lines.recv_timeout(left) else {
                panic!("not said: {part:?}; the log: {:#?}", self.log)
            };
            self.log.push(line.clone());
            if line.contains(part) {
                break line;
            }
        }
    }

    /// The port it listens on, once it does.
    fn port(&mut self) -> u16 {
        let line = self.says("print-service serving");
        let after = line.split("listen=").nth(1).unwrap();
        let address = after.split_whitespace().next().unwrap();
        address.parse::<SocketAddr>().unwrap().port()
    }

    /// Everything it said up to the end of a request that was answered after the start.
    fn all_of_the_start(&mut self, port: u16) -> &[String] {
        about(port);
        // The lines of the start are written before the first request is answered.
        std::thread::sleep(Duration::from_millis(100));
        self.log.extend(self.lines.try_iter());
        &self.log
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `GET /v2/about` of the program on this port.
fn about(port: u16) -> v2::About {
    let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.set_read_timeout(Some(SOON)).unwrap();
    c.write_all(b"GET /v2/about HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    c.read_to_string(&mut answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{answer}");
    serde_json::from_str(body).unwrap()
}

/// What this build prints through by itself.
fn connections() -> Vec<&'static str> {
    if cfg!(windows) {
        vec!["tcp", "windows_raw", "windows_driver", "serial", "usb"]
    } else {
        vec!["tcp", "serial", "usb"]
    }
}

const NO_NAMED: &str = "only printers described in the request (version 2) can be printed to";
const OPEN: &str = "any program that can reach this port can print";
const ANY_PAGE: &str = "any web page that a person here opens can print";

#[test]
fn without_a_settings_file_the_program_serves_and_says_what_it_is() {
    let mut p = Program::start(&["serve", "--listen", "127.0.0.1:0"]);
    let port = p.port();
    let a = about(port);
    assert_eq!(a.schema_version, 2);
    assert_eq!(a.schemas, [1, 2]);
    assert_eq!(a.connections, connections());
    assert_eq!(a.platform, std::env::consts::OS);
    assert_eq!(a.service_version, env!("CARGO_PKG_VERSION"));
    #[rustfmt::skip]
    let mut features = vec![
        "serial", "unencodable", "qr_picture", "barcode", "condensed", "beep", "density", "preview",
        "text_scale", "underline", "inverse", "table", "image", "logo", "raw",
        "status", "usb", "print_area", "label", "drawn_text",
    ];
    if cfg!(windows) {
        features.push("windows_queue");
    }
    assert_eq!(a.features, features);
    assert_eq!(a.ignored_settings, [""; 0]);
    // The version and the commit (`unknown` when built from no checkout).
    let build = a.build.unwrap();
    let commit = build.strip_prefix(concat!(env!("CARGO_PKG_VERSION"), "+"));
    let commit = commit.unwrap_or_else(|| panic!("{build}"));
    let commit = commit.strip_suffix(".dirty").unwrap_or(commit);
    let hash = commit.len() == 8 && commit.bytes().all(|b| b.is_ascii_hexdigit());
    assert!(hash || commit == "unknown", "{build}");
    let target = a.target.unwrap();
    assert!(target.contains(std::env::consts::OS), "{target}");
    assert!(target.contains('-'), "{target}");
    // `--version` says the same, the gateway's way: name, build, platform.
    let said = Command::new(env!("CARGO_BIN_EXE_print-service"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(said.status.success());
    assert_eq!(
        String::from_utf8(said.stdout).unwrap().trim_end(),
        format!("print-service {build} ({target})")
    );
    assert_eq!((a.session, a.listen), (None, format!("127.0.0.1:{port}")));

    // One line, for a person who forgot to fill in a settings file; no warning on loopback.
    let log = p.all_of_the_start(port);
    let said: Vec<&String> = log.iter().filter(|l| l.contains(NO_NAMED)).collect();
    assert_eq!(said.len(), 1, "{log:#?}");
    assert!(said[0].contains("INFO"), "{said:?}");
    assert!(!log.iter().any(|l| l.contains(OPEN)), "{log:#?}");
}

#[test]
fn any_web_page_is_warned_about_once_and_a_wrong_origin_ends_the_start() {
    for (origin, warnings) in [("*", 1), ("https://till.example", 0)] {
        let local = ["serve", "--listen", "127.0.0.1:0", "--allow-origin", origin];
        let mut p = Program::start(&local);
        let port = p.port();
        assert_eq!(about(port).browser_origins, 1);
        let log = p.all_of_the_start(port);
        let said: Vec<&String> = log.iter().filter(|l| l.contains(ANY_PAGE)).collect();
        assert_eq!(said.len(), warnings, "{log:#?}");
        assert!(said.iter().all(|l| l.contains("WARN")), "{said:?}");
    }
    let mut p = Program::start(&["serve", "--allow-origin", "https://till.example/"]);
    p.says("\"https://till.example/\" is not an origin");
    assert!(!p.child.wait().unwrap().success());
}

#[test]
fn an_address_beyond_this_computer_is_warned_about_once() {
    let mut p = Program::start(&["serve", "--listen", "0.0.0.0:0"]);
    let port = p.port();
    assert_eq!(about(port).listen, format!("0.0.0.0:{port}"));
    let log = p.all_of_the_start(port);
    let said: Vec<&String> = log.iter().filter(|l| l.contains(OPEN)).collect();
    assert_eq!(said.len(), 1, "{log:#?}");
    assert!(said[0].contains("WARN"), "{said:?}");
    assert!(said[0].contains(&format!("0.0.0.0:{port}")), "{said:?}");
}

#[test]
fn the_flag_beats_the_files_address_and_the_files_printers_stay() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("settings.toml");
    // The file's own address is taken: a program that used it would not start.
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let text = format!(
        "listen = \"{}\"\nallow_file_connection = true\n[[printer]]\nname = \"front\"\nmethod = \"escpos_tcp\"\naddress = \"192.0.2.10:9100\"\nbase = \"58mm\"\n",
        taken.local_addr().unwrap()
    );
    std::fs::write(&config, text).unwrap();
    let config = config.to_str().unwrap();
    let mut p = Program::start(&["serve", "--config", config, "--listen", "127.0.0.1:0"]);
    let port = p.port();
    let mut want = connections();
    want.push("file");
    assert_eq!(about(port).connections, want);
    let log = p.all_of_the_start(port);
    assert!(!log.iter().any(|l| l.contains(NO_NAMED)), "{log:#?}");
}

/// The older version after an update was taken back: the newer one's keys are in the file.
#[test]
fn keys_the_program_does_not_know_are_warned_about_once_each() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("settings.toml");
    let text = "tray = true\n[[printer]]\nname = \"front\"\nmethod = \"escpos_tcp\"\naddress = \"192.0.2.10:9100\"\nbase = \"58mm\"\ncolour = \"red\"\n";
    std::fs::write(&config, text).unwrap();
    let config = config.to_str().unwrap();
    let mut p = Program::start(&["serve", "--config", config, "--listen", "127.0.0.1:0"]);
    let port = p.port();
    let want = ["tray", "printer #1 (\"front\"): colour"];
    assert_eq!(about(port).ignored_settings, want);
    let log = p.all_of_the_start(port);
    for key in ["tray", "colour"] {
        let said: Vec<&String> = log.iter().filter(|l| l.contains(key)).collect();
        assert_eq!(said.len(), 1, "{log:#?}");
        assert!(said[0].contains("WARN"), "{said:?}");
    }
}

/// A session's service without a settings file: its own port, its log in the person's folder.
#[test]
fn a_session_without_a_settings_file_serves_on_its_port() {
    let dir = tempfile::tempdir().unwrap();
    let number = session::id().unwrap();
    let log = || {
        let logs: &Path = &dir.path().join("print-service").join("logs");
        std::fs::read_to_string(logs.join(format!("print-service.{number}.log")))
            .unwrap_or_default()
    };
    // A session is told its port and cannot ask for any free one, so between the look for a free
    // port and the program's bind another program may take it. Then ours ends and says so, and
    // another port is tried; that OUR program listens is read in its log, not from the port.
    let attempt = |_| {
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let before = log().len();
        let base = (port - u16::try_from(number).unwrap()).to_string();
        let child = Command::new(env!("CARGO_BIN_EXE_print-service"))
            .args(["session", "--base-port", &base])
            .env("LOCALAPPDATA", dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut program = Program {
            child,
            lines: mpsc::channel().1,
            log: Vec::new(),
        };
        let until = Instant::now() + SOON;
        loop {
            let ended = program.child.try_wait().unwrap().is_some();
            let said = log()[before..].to_string();
            if ended {
                let taken = format!("cannot listen on 127.0.0.1:{port}");
                assert!(said.contains(&taken), "it ended: {said}");
                return None;
            }
            if said.contains("print-service serving") {
                return Some((port, program));
            }
            assert!(Instant::now() < until, "it does not listen: {said}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let (port, _program) = (0..10).find_map(attempt).expect("ten ports, all taken");
    let a = about(port);
    assert_eq!(
        (a.session, a.listen),
        (Some(number), format!("127.0.0.1:{port}"))
    );
    let log = log();
    assert!(log.contains("config=none"), "{log}");
    assert!(log.contains(NO_NAMED), "{log}");
}
