//! The settings: defaults, the documented example, and every refusal at start.

use std::time::Duration;

use print_contract::{Base, Cut, Method, Qr};
use print_service::codepage::CodePage;
use print_service::config::Target;
use print_service::Settings;

const ONE_PRINTER: &str = r#"
[[printer]]
name = "front"
method = "escpos_tcp"
address = "192.0.2.10:9100"
base = "58mm"
"#;

fn refused(toml: &str) -> String {
    Settings::from_toml(toml).unwrap_err().0
}

#[test]
fn the_defaults() {
    let s = Settings::from_toml(ONE_PRINTER).unwrap();
    assert_eq!(s.listen.to_string(), "127.0.0.1:9120");
    assert_eq!(s.max_wait, Duration::from_millis(10_000));
    assert_eq!(s.queue_len, 50);
    assert_eq!(s.write_timeout, Duration::from_secs(5));
    assert_eq!(s.stop_grace, Duration::from_secs(5));
    assert!(!s.allow_inline_printer);
    assert_eq!(s.log_level, tracing::Level::INFO);
    let p = &s.printers[0];
    assert_eq!(p.name, "front");
    assert_eq!(p.method, Method::EscposTcp);
    assert_eq!(p.target, Target::Tcp("192.0.2.10:9100".into()));
    assert_eq!(p.caps.chars_per_line, 32);
    assert_eq!(p.caps.code_page, CodePage::Cp866);
    assert_eq!(p.caps.code_page_number, 17);
    assert_eq!(p.caps.cut, Cut::None);
    assert_eq!(p.caps.qr, Qr::Native);
    assert!(!p.caps.drawer);
}

/// The example of docs/operations/print-service.md, kept in step with it.
const DOC_EXAMPLE: &str = r#"
listen = "127.0.0.1:9120"
max_wait_ms = 10000
queue_len = 50
write_timeout_ms = 5000
stop_grace_ms = 5000
allow_inline_printer = false
log_level = "info"

[[printer]]
name = "front"
method = "escpos_tcp"
address = "192.0.2.10:9100"
base = "80mm"
code_page = "cp1251"
code_page_number = 46
cut = "partial"
drawer = true

[[printer]]
name = "kitchen"
method = "escpos_tcp"
address = "192.0.2.11:9100"
base = "58mm"
code_page = "cp1125"
qr = "none"

[[printer]]
name = "archive"
method = "file"
dir = "/var/lib/print-service/out"
base = "80mm"
"#;

#[test]
fn the_documented_example_is_accepted() {
    let s = Settings::from_toml(DOC_EXAMPLE).unwrap();
    assert_eq!(s.printers.len(), 3);
    let front = &s.printers[0].caps;
    assert_eq!(front.base, Base::Mm80);
    assert_eq!((front.chars_per_line, front.code_page_number), (48, 46));
    assert!(front.drawer);
    let kitchen = &s.printers[1].caps;
    assert_eq!(
        (kitchen.code_page, kitchen.code_page_number),
        (CodePage::Cp1125, 44)
    );
    assert_eq!(kitchen.qr, Qr::None);
    assert_eq!(
        s.printers[2].target,
        Target::Dir("/var/lib/print-service/out".into())
    );
}

#[test]
fn a_listen_address_off_this_computer_is_refused() {
    for listen in ["0.0.0.0:9120", "192.0.2.1:9120", "[::]:9120"] {
        let t = refused(&format!("listen = \"{listen}\"\n{ONE_PRINTER}"));
        assert!(t.contains("not a loopback address"), "{listen}: {t}");
    }
    let t = refused(&format!("listen = \"localhost:9120\"\n{ONE_PRINTER}"));
    assert!(t.contains("not an IP address"), "{t}");
    assert!(Settings::from_toml(&format!("listen = \"[::1]:9120\"\n{ONE_PRINTER}")).is_ok());
}

#[test]
fn two_printers_with_one_name_are_refused_naming_the_entry() {
    let toml = format!(
        "{ONE_PRINTER}\n{}\n{}",
        ONE_PRINTER.replace("front", "back"),
        ONE_PRINTER.replace("\"front\"", "\"Front\"")
    );
    let t = refused(&toml);
    assert!(t.contains("printer #3 (\"Front\")"), "{t}");
    assert!(t.contains("two printers named"), "{t}");
    assert!(t.contains("#1 and #3"), "{t}");
}

#[test]
fn an_unknown_method_is_refused_naming_the_entry() {
    let t = refused(&ONE_PRINTER.replace("escpos_tcp", "usb"));
    assert!(t.contains("printer #1 (\"front\")"), "{t}");
    assert!(t.contains("unknown method \"usb\""), "{t}");
}

#[test]
fn the_windows_method_is_not_in_this_version() {
    let t = refused(&ONE_PRINTER.replace("escpos_tcp", "windows"));
    assert!(t.contains("printer #1 (\"front\")"), "{t}");
    assert!(t.contains("not in this version"), "{t}");
}

#[test]
fn unknown_keys_are_refused_naming_the_entry() {
    let t = refused(&ONE_PRINTER.replace("base", "paper"));
    assert!(t.contains("printer #1 (\"front\")"), "{t}");
    assert!(t.contains("paper"), "{t}");
    let t = refused(&format!("max_wait = 5\n{ONE_PRINTER}"));
    assert!(t.contains("max_wait"), "{t}");
}

#[test]
fn incomplete_or_bad_entries_are_refused() {
    let cases = [
        (
            ONE_PRINTER.replace("address = \"192.0.2.10:9100\"\n", ""),
            "needs address",
        ),
        (
            ONE_PRINTER.replace("192.0.2.10:9100", "192.0.2.10"),
            "not host:port",
        ),
        (
            ONE_PRINTER.replace("method = \"escpos_tcp\"", "method = \"file\""),
            "address is for method",
        ),
        (
            ONE_PRINTER.replace("base = \"58mm\"", "base = \"58mm\"\ncode_page = \"cp437\""),
            "unknown code_page",
        ),
        (
            ONE_PRINTER.replace("base = \"58mm\"", "base = \"57mm\""),
            "57mm",
        ),
        (ONE_PRINTER.replace("\"front\"", "\"front desk\""), "name"),
        (format!("queue_len = 0\n{ONE_PRINTER}"), "queue_len"),
        (format!("max_wait_ms = 0\n{ONE_PRINTER}"), "max_wait_ms"),
        (
            "log_level = \"loud\"\n".to_string() + ONE_PRINTER,
            "log_level",
        ),
        (String::new(), "nothing to print to"),
    ];
    for (toml, want) in cases {
        let t = refused(&toml);
        assert!(t.contains(want), "want {want:?} in {t:?}");
    }
    let file_without_dir = "[[printer]]\nname = \"a\"\nmethod = \"file\"\nbase = \"58mm\"\n";
    assert!(refused(file_without_dir).contains("needs dir"));
    // No printers is fine when requests may describe them.
    assert!(Settings::from_toml("allow_inline_printer = true\n").is_ok());
}

#[test]
fn the_program_refuses_to_start_with_such_settings() {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    // Port 0: should the refusal ever be lost, the program binds a free port, not a known one.
    std::fs::write(&path, format!("listen = \"0.0.0.0:0\"\n{ONE_PRINTER}")).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_print-service"))
        .arg("--config")
        .arg(&path)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A bounded wait: a program that starts after all is stopped, and the test fails.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the program started with a listen address off this computer");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(stderr.contains("not a loopback address"), "{stderr}");
}
