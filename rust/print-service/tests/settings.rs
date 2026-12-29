//! The settings: defaults, the documented example, and every refusal at start.

use std::time::Duration;

use print_contract::{Base, Cut, Method, Qr};
use print_service::codepage::CodePage;
use print_service::config::{open_to_others, DriverSettings, Platform, Target, DEFAULT_PRINTER};
use print_service::Settings;

const ONE_PRINTER: &str = r#"
[[printer]]
name = "front"
method = "escpos_tcp"
address = "192.0.2.10:9100"
base = "58mm"
"#;

/// The Windows example of docs/operations/print-service.md, kept in step with it.
const WINDOWS_PRINTER: &str = r#"
[[printer]]
name = "front"
method = "windows_raw"
printer = "POS-80"
base = "80mm"
code_page = "cp1251"
"#;

fn refused(toml: &str) -> String {
    Settings::from_toml(toml).unwrap_err().0
}

/// The refusal a Windows build gives: what is refused there is refused for the entry itself,
/// not for the platform.
fn refused_on_windows(toml: &str) -> String {
    Settings::from_toml_on(toml, Platform::Windows)
        .unwrap_err()
        .0
}

#[test]
fn a_windows_raw_printer_is_named_by_its_windows_name_and_has_the_usual_capabilities() {
    let s = Settings::from_toml_on(WINDOWS_PRINTER, Platform::Windows).unwrap();
    let p = &s.printers[0];
    assert_eq!(p.method, Method::WindowsRaw);
    assert_eq!(p.target, Target::WindowsPrinter("POS-80".into()));
    // The same capabilities as a network printer of that base and code page: the bytes that
    // go through the Windows queue are the same bytes.
    let tcp = WINDOWS_PRINTER.replace(
        "method = \"windows_raw\"\nprinter = \"POS-80\"",
        "method = \"escpos_tcp\"\naddress = \"192.0.2.10:9100\"",
    );
    let tcp = Settings::from_toml(&tcp).unwrap();
    assert_eq!(p.caps, tcp.printers[0].caps);
    assert_eq!(
        (
            p.caps.chars_per_line,
            p.caps.code_page,
            p.caps.code_page_number
        ),
        (48, CodePage::Cp1251, 46)
    );
}

#[test]
fn windows_raw_works_only_on_windows() {
    let t = Settings::from_toml_on(WINDOWS_PRINTER, Platform::Other("linux"))
        .unwrap_err()
        .0;
    assert!(t.contains("printer #1 (\"front\")"), "{t}");
    assert!(
        t.contains("method \"windows_raw\" works only on Windows (this build is for linux)"),
        "{t}"
    );
}

/// This build, at start: a build for another platform refuses `windows_raw`.
#[cfg(not(windows))]
#[test]
fn this_build_refuses_windows_raw_at_start() {
    let t = refused(WINDOWS_PRINTER);
    assert!(t.contains("printer #1 (\"front\")"), "{t}");
    let want = format!(
        "works only on Windows (this build is for {})",
        std::env::consts::OS
    );
    assert!(t.contains(&want), "{t}");
}

/// This build, at start: the Windows build takes `windows_raw`.
#[cfg(windows)]
#[test]
fn this_build_accepts_windows_raw_at_start() {
    let s = Settings::from_toml(WINDOWS_PRINTER).unwrap();
    assert_eq!(
        s.printers[0].target,
        Target::WindowsPrinter("POS-80".into())
    );
}

#[test]
fn the_printer_address_and_dir_keys_belong_to_their_methods() {
    let t = refused_on_windows(&format!("{WINDOWS_PRINTER}address = \"192.0.2.10:9100\"\n"));
    assert!(t.contains("printer #1 (\"front\")"), "{t}");
    assert!(
        t.contains("address is for method \"escpos_tcp\", not \"windows_raw\""),
        "{t}"
    );
    let t = refused_on_windows(&format!("{WINDOWS_PRINTER}dir = \"/var/out\"\n"));
    assert!(
        t.contains("dir is for method \"file\", not \"windows_raw\""),
        "{t}"
    );
    let t = refused_on_windows(&format!("{ONE_PRINTER}printer = \"POS-80\"\n"));
    assert!(t.contains("printer #1 (\"front\")"), "{t}");
    assert!(
        t.contains(
            "printer is for method \"windows_raw\" or \"windows_driver\", not \"escpos_tcp\""
        ),
        "{t}"
    );
    let file = "[[printer]]\nname = \"a\"\nmethod = \"file\"\ndir = \"/var/out\"\nbase = \"58mm\"\nprinter = \"POS-80\"\n";
    let t = refused_on_windows(file);
    assert!(t.contains("printer #1 (\"a\")"), "{t}");
    assert!(
        t.contains("printer is for method \"windows_raw\" or \"windows_driver\", not \"file\""),
        "{t}"
    );
}

#[test]
fn a_windows_raw_printer_needs_a_windows_name_that_is_not_empty() {
    let t = refused_on_windows(&WINDOWS_PRINTER.replace("printer = \"POS-80\"\n", ""));
    assert!(t.contains("printer #1 (\"front\")"), "{t}");
    assert!(t.contains("needs printer = "), "{t}");
    for empty in ["", "   "] {
        let t = refused_on_windows(&WINDOWS_PRINTER.replace("\"POS-80\"", &format!("\"{empty}\"")));
        assert!(t.contains("printer #1 (\"front\")"), "{empty:?}: {t}");
        assert!(t.contains("is empty"), "{empty:?}: {t}");
    }
    // A NUL would cut the name short on its way to Windows.
    let t = refused_on_windows(&WINDOWS_PRINTER.replace("\"POS-80\"", "\"POS\\u0000-80\""));
    assert!(t.contains("printer #1 (\"front\")"), "{t}");
    assert!(t.contains("control character"), "{t}");
}

/// `printer = "@default"`: for the two Windows methods, spelled exactly so, and not for a
/// Windows service.
#[test]
fn the_default_printer_is_for_the_windows_methods_and_not_for_a_service() {
    let raw = WINDOWS_PRINTER.replace("POS-80", "@default");
    let s = Settings::from_toml_on(&raw, Platform::Windows).unwrap();
    assert_eq!(
        s.printers[0].target,
        Target::WindowsPrinter(DEFAULT_PRINTER.into())
    );
    let t = s.for_a_service().unwrap_err().0;
    assert!(
        t.starts_with("printer #1 (\"front\"): printer = \"@default\""),
        "{t}"
    );
    let driver = DRIVER_PRINTER.replace("Receipt printer", "@default");
    let s = Settings::from_toml_on(&driver, Platform::Windows).unwrap();
    let Target::WindowsDriver(d) = &s.printers[0].target else {
        panic!("{:?}", s.printers[0].target)
    };
    assert_eq!(d.printer, "@default");
    let t = s.for_a_service().unwrap_err().0;
    assert!(
        t.starts_with("printer #1 (\"front\"): printer = \"@default\""),
        "{t}"
    );

    // Printers the settings name are a service's, unchanged.
    for toml in [WINDOWS_PRINTER, DRIVER_PRINTER, ONE_PRINTER] {
        let s = Settings::from_toml_on(toml, Platform::Windows).unwrap();
        assert!(!s.windows_service);
        let of_a_service = Settings {
            windows_service: true,
            ..s.clone()
        };
        assert_eq!(s.for_a_service(), Ok(of_a_service));
    }

    // Not for the other methods, whatever the key.
    let t = refused_on_windows(&format!("{ONE_PRINTER}printer = \"@default\"\n"));
    assert!(t.contains("printer is for method"), "{t}");
    let t = refused_on_windows(&ONE_PRINTER.replace("192.0.2.10:9100", "@default"));
    assert!(t.contains("not host:port"), "{t}");
    // Another spelling is not looked for as a printer's name.
    for other in ["@Default", " @default", "@DEFAULT "] {
        let t = refused_on_windows(&WINDOWS_PRINTER.replace("POS-80", other));
        assert!(t.contains("printer #1 (\"front\")"), "{other:?}: {t}");
        assert!(t.contains("written exactly \"@default\""), "{other:?}: {t}");
    }
    let t = Settings::from_toml_on(&raw, Platform::Other("linux"))
        .unwrap_err()
        .0;
    assert!(t.contains("works only on Windows"), "{t}");
}

#[test]
fn the_defaults() {
    let s = Settings::from_toml(ONE_PRINTER).unwrap();
    assert_eq!(s.listen.to_string(), "127.0.0.1:9120");
    assert_eq!(s.max_wait, Duration::from_millis(10_000));
    assert_eq!(s.queue_len, 50);
    assert_eq!(s.write_timeout, Duration::from_secs(5));
    assert_eq!(s.font_write_timeout, Duration::from_secs(120));
    assert_eq!(s.label_time, Duration::from_millis(1500));
    let none = Settings::from_toml("label_time_ms = 0").unwrap();
    assert_eq!(none.label_time, Duration::ZERO);
    assert_eq!(s.stop_grace, Duration::from_secs(5));
    assert!(!s.allow_inline_printer);
    assert_eq!(s.log_level, tracing::Level::INFO);
    assert_eq!(s.log_file, None);
    assert_eq!(s.fonts_dir, None);
    let own = Settings::from_toml("fonts_dir = \"/srv/fonts\"").unwrap();
    assert_eq!(own.fonts_dir, Some("/srv/fonts".into()));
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
font_write_timeout_ms = 120000
label_time_ms = 1500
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

/// The starter settings of the site kit, as the kit ships them and as a person fills them in.
#[test]
fn the_kits_starter_settings_ask_for_a_printer_and_every_example_in_them_is_accepted() {
    let starter = include_str!("../../../windows/setup/print-service.toml");
    // windows/setup/build.sh writes the byte-order mark and CRLF; Notepad may keep them.
    let shipped = |text: &str| format!("\u{feff}{}", text.replace('\n', "\r\n"));
    // Not filled in, they start a service without a printer by name, and its log says so.
    let s = Settings::from_toml_on(&shipped(starter), Platform::Windows).unwrap();
    let t = s.no_named_printer().unwrap();
    assert!(t.contains("no [[printer]] in the settings"), "{t}");

    // An example is lines `#key = value`; what is only said is `# words`.
    let filled: String = starter
        .lines()
        .map(|line| match line.strip_prefix('#') {
            Some(setting) if setting.starts_with(|c: char| c != ' ' && c != '#') => setting,
            _ => line,
        })
        .map(|line| format!("{line}\n"))
        .collect();
    let s = Settings::from_toml_on(&shipped(&filled), Platform::Windows).unwrap();
    let methods: Vec<Method> = s.printers.iter().map(|p| p.method).collect();
    assert_eq!(
        methods,
        [
            Method::EscposTcp,
            Method::WindowsRaw,
            Method::WindowsDriver,
            Method::WindowsDriver,
            Method::File
        ]
    );
    // The second windows_driver example is a session's printer.
    let default: Vec<bool> = s
        .printers
        .iter()
        .map(|p| matches!(&p.target, Target::WindowsDriver(d) if d.printer == DEFAULT_PRINTER))
        .collect();
    assert_eq!(default, [false, false, false, true, false]);
    assert_eq!(s.listen.to_string(), "127.0.0.1:9120");
    assert!(s.allowed_origins.allow("https://till.example.com"));
    // The other address, for a caller on another computer: a line that is only said.
    let elsewhere = starter
        .replace("listen = \"127.0.0.1:9120\"", "")
        .replace("#   listen", "listen");
    let wide = Settings::from_toml_on(&shipped(&elsewhere), Platform::Windows).unwrap();
    assert_eq!(wide.listen.to_string(), "0.0.0.0:9120");
    // Ukrainian text prints (a windows_driver printer has no code page).
    for p in s
        .printers
        .iter()
        .filter(|p| p.method != Method::WindowsDriver)
    {
        for letter in "іІґҐєЄїЇ".chars() {
            assert!(
                p.caps.code_page.encode(letter).is_some(),
                "{}: {letter}",
                p.name
            );
        }
    }
}

#[test]
fn a_log_file_is_taken_as_given_and_an_empty_one_is_refused() {
    let s = Settings::from_toml(&format!("log_file = \"logs/p.log\"\n{ONE_PRINTER}")).unwrap();
    assert_eq!(s.log_file, Some("logs/p.log".into()));
    let t = refused(&format!("log_file = \"\"\n{ONE_PRINTER}"));
    assert!(t.contains("log_file is empty"), "{t}");
    let t = refused(&format!("fonts_dir = \"\"\n{ONE_PRINTER}"));
    assert!(t.contains("fonts_dir is empty: give a folder's path"), "{t}");
}

#[test]
fn a_listen_address_off_this_computer_is_refused() {
    for listen in ["0.0.0.0:9120", "192.0.2.1:9120", "[::]:9120"] {
        // Taken since version 2 of the contract, with a warning in the log.
        let s = Settings::from_toml(&format!("listen = \"{listen}\"\n{ONE_PRINTER}")).unwrap();
        assert_eq!(s.listen.to_string(), listen);
        assert!(open_to_others(s.listen).is_some(), "{listen}");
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
    // The first version's unreleased plain "windows" is no method: there are two ways to print on
    // Windows, and two names (windows_raw, windows_driver).
    let t = refused(&ONE_PRINTER.replace("escpos_tcp", "windows"));
    assert!(t.contains("printer #1 (\"front\")"), "{t}");
    assert!(t.contains("unknown method \"windows\""), "{t}");
    assert!(t.contains("windows_raw, windows_driver"), "{t}");
    let t = refused_on_windows(&ONE_PRINTER.replace("escpos_tcp", "windows"));
    assert!(t.contains("unknown method \"windows\""), "{t}");
}

/// The windows_driver example of docs/operations/print-service.md, kept in step with it.
const DRIVER_PRINTER: &str = r#"
[[printer]]
name = "front"
method = "windows_driver"
printer = "Receipt printer"
base = "80mm"
font = "Consolas"
margin_left_mm = 2.5
"#;

#[test]
fn a_windows_driver_printer_is_named_by_its_windows_name_with_its_font_and_margins() {
    let s = Settings::from_toml_on(DRIVER_PRINTER, Platform::Windows).unwrap();
    let p = &s.printers[0];
    assert_eq!(p.method, Method::WindowsDriver);
    assert_eq!(
        p.target,
        Target::WindowsDriver(DriverSettings {
            printer: "Receipt printer".into(),
            font: Some("Consolas".into()),
            margin_left: 25,
            margin_right: 0,
        })
    );
    // The base's width; QR always (the service draws it); cut and drawer are the driver's.
    assert_eq!(p.caps.chars_per_line, 48);
    assert_eq!(p.caps.qr, Qr::Native);
    assert_eq!(p.caps.cut, Cut::None);
    assert!(!p.caps.drawer);

    // The fewest settings: no font (the usual faces), no margins; a chars_per_line of its own.
    let few = "[[printer]]\nname = \"a\"\nmethod = \"windows_driver\"\nprinter = \"P\"\nbase = \"58mm\"\nchars_per_line = 30\nmargin_right_mm = 3\n";
    let s = Settings::from_toml_on(few, Platform::Windows).unwrap();
    let p = &s.printers[0];
    assert_eq!(
        p.target,
        Target::WindowsDriver(DriverSettings {
            printer: "P".into(),
            font: None,
            margin_left: 0,
            margin_right: 30,
        })
    );
    assert_eq!(p.caps.chars_per_line, 30);
}

#[test]
fn windows_driver_works_only_on_windows() {
    let t = Settings::from_toml_on(DRIVER_PRINTER, Platform::Other("linux"))
        .unwrap_err()
        .0;
    assert!(t.contains("printer #1 (\"front\")"), "{t}");
    assert!(
        t.contains("method \"windows_driver\" works only on Windows (this build is for linux)"),
        "{t}"
    );
}

/// This build, at start: a build for another platform refuses `windows_driver`.
#[cfg(not(windows))]
#[test]
fn this_build_refuses_windows_driver_at_start() {
    let t = refused(DRIVER_PRINTER);
    assert!(t.contains("printer #1 (\"front\")"), "{t}");
    assert!(
        t.contains("\"windows_driver\" works only on Windows"),
        "{t}"
    );
}

/// This build, at start: the Windows build takes `windows_driver`.
#[cfg(windows)]
#[test]
fn this_build_accepts_windows_driver_at_start() {
    let s = Settings::from_toml(DRIVER_PRINTER).unwrap();
    assert_eq!(s.printers[0].method, Method::WindowsDriver);
}

#[test]
fn the_keys_of_the_other_methods_are_refused_for_windows_driver_and_its_own_for_them() {
    const ESCPOS: &str = "\"escpos_tcp\", \"file\" or \"windows_raw\"";
    for (key, value, owners) in [
        ("address", "\"192.0.2.10:9100\"", "\"escpos_tcp\""),
        ("dir", "\"/var/out\"", "\"file\""),
        ("code_page", "\"cp1251\"", ESCPOS),
        ("code_page_number", "46", ESCPOS),
        ("cut", "\"partial\"", ESCPOS),
        ("qr", "\"native\"", ESCPOS),
        ("drawer", "true", ESCPOS),
    ] {
        let t = refused_on_windows(&format!("{DRIVER_PRINTER}{key} = {value}\n"));
        assert!(t.contains("printer #1 (\"front\")"), "{key}: {t}");
        let want = format!("{key} is for method {owners}, not \"windows_driver\"");
        assert!(t.contains(&want), "{key}: want {want:?} in {t:?}");
        assert!(t.contains("by its own settings"), "{key}: {t}");
    }
    for (key, value) in [
        ("font", "\"Consolas\""),
        ("margin_left_mm", "1"),
        ("margin_right_mm", "1.5"),
    ] {
        let t = refused_on_windows(&format!("{WINDOWS_PRINTER}{key} = {value}\n"));
        let want = format!("{key} is for method \"windows_driver\", not \"windows_raw\"");
        assert!(t.contains(&want), "{key}: want {want:?} in {t:?}");
        let t = refused(&format!("{ONE_PRINTER}{key} = {value}\n"));
        let want = format!("{key} is for method \"windows_driver\", not \"escpos_tcp\"");
        assert!(t.contains(&want), "{key}: want {want:?} in {t:?}");
    }
}

#[test]
fn a_windows_driver_printers_name_font_and_margins_are_checked() {
    let driver = |extra: &str| {
        format!(
            "[[printer]]\nname = \"front\"\nmethod = \"windows_driver\"\nbase = \"80mm\"\n{extra}"
        )
    };
    let t = refused_on_windows(&driver(""));
    assert!(t.contains("needs printer = "), "{t}");
    let t = refused_on_windows(&driver("printer = \" \"\n"));
    assert!(t.contains("is empty"), "{t}");
    let t = refused_on_windows(&driver("printer = \"P\\u0007\"\n"));
    assert!(t.contains("control character"), "{t}");
    let long = "x".repeat(32);
    for (font, want) in [
        ("", "is empty"),
        ("  ", "is empty"),
        ("Cons\\u0000olas", "control character"),
        (long.as_str(), "longer than 31"),
    ] {
        let t = refused_on_windows(&driver(&format!("printer = \"P\"\nfont = \"{font}\"\n")));
        assert!(t.contains("printer #1 (\"front\")"), "{font:?}: {t}");
        assert!(t.contains(want), "{font:?}: want {want:?} in {t}");
    }
    // 31 characters is Windows' most: taken.
    let ok = driver(&format!("printer = \"P\"\nfont = \"{}\"\n", "x".repeat(31)));
    assert!(Settings::from_toml_on(&ok, Platform::Windows).is_ok());
    for (key, value) in [
        ("margin_left_mm", "10.5"),
        ("margin_right_mm", "-1"),
        ("margin_left_mm", "nan"),
        ("margin_right_mm", "inf"),
    ] {
        let t = refused_on_windows(&driver(&format!("printer = \"P\"\n{key} = {value}\n")));
        assert!(t.contains("printer #1 (\"front\")"), "{key} = {value}: {t}");
        assert!(t.contains(&format!("{key} = ")), "{key} = {value}: {t}");
        assert!(t.contains("outside 0..=10"), "{key} = {value}: {t}");
    }
    for (value, tenths) in [("0", 0u16), ("10", 100), ("2.5", 25), ("0.04", 0)] {
        let s = Settings::from_toml_on(
            &driver(&format!("printer = \"P\"\nmargin_left_mm = {value}\n")),
            Platform::Windows,
        )
        .unwrap();
        let Target::WindowsDriver(d) = &s.printers[0].target else {
            panic!("{:?}", s.printers[0].target)
        };
        assert_eq!(d.margin_left, tenths, "{value}");
    }
    // The characters per line are held to the same range as every printer's.
    let t = refused_on_windows(&driver("printer = \"P\"\nchars_per_line = 8\n"));
    assert!(t.contains("chars_per_line 8"), "{t}");
}

#[test]
fn unknown_keys_are_refused_naming_the_entry() {
    // Refused is what the key written wrong leaves out; the text names the wrong one too.
    let t = refused(&ONE_PRINTER.replace("base", "paper"));
    assert!(t.contains("printer #1 (\"front\")"), "{t}");
    assert!(
        t.contains("base") && t.contains("not known here: paper"),
        "{t}"
    );
}

/// A file written for a newer version does not stop this one; a key it knows is held to its rules.
#[test]
fn a_key_this_version_does_not_know_is_passed_over_and_named() {
    let text = format!("max_wait = 5\n{ONE_PRINTER}colour = \"red\"\nbeep = {{ times = 2 }}\n");
    let s = Settings::from_toml(&format!("{text}\n[later]\nlog_level = 5\n")).unwrap();
    assert_eq!(
        s.ignored,
        [
            "later",
            "max_wait",
            "printer #1 (\"front\"): beep",
            "printer #1 (\"front\"): colour",
        ]
    );
    let known = Settings::from_toml(ONE_PRINTER).unwrap();
    assert_eq!((&s.printers, s.max_wait), (&known.printers, known.max_wait));
    assert!(known.ignored.is_empty());
    let t = refused(&format!("max_wait = 5\nmax_wait_ms = 0\n{ONE_PRINTER}"));
    assert!(t.contains("max_wait_ms"), "{t}");
}

/// A letter less, more, another one, two the other way round: the default of the key that was meant
/// would stay in force and nobody would know.
#[test]
fn a_key_with_one_letter_wrong_does_not_start_and_names_the_right_one() {
    for (wrong, meant) in [
        ("allow_descibed_printer", "allow_described_printer"),
        ("allow_described_printers", "allow_described_printer"),
        ("max_wait_mz", "max_wait_ms"),
        ("lsiten", "listen"),
        ("isten", "listen"),
    ] {
        let t = refused(&format!("{wrong} = false\n{ONE_PRINTER}"));
        assert_eq!(t, format!("settings: {wrong}: did you mean {meant}?"));
    }
    let t = refused(&format!("{ONE_PRINTER}drawr = false\n"));
    assert_eq!(t, "printer #1 (\"front\"): drawr: did you mean drawer?");
    // Two letters away, and two swapped that are not neighbours: another key.
    for other in ["lisen2", "lnstei"] {
        let s = Settings::from_toml(&format!("{other} = 1\n{ONE_PRINTER}")).unwrap();
        assert_eq!(s.ignored, [other]);
    }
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
    ];
    for (toml, want) in cases {
        let t = refused(&toml);
        assert!(t.contains(want), "want {want:?} in {t:?}");
    }
    let file_without_dir = "[[printer]]\nname = \"a\"\nmethod = \"file\"\nbase = \"58mm\"\n";
    assert!(refused(file_without_dir).contains("needs dir"));
    // No printers is fine: requests may describe them (version 2 needs no switch for that).
    assert!(Settings::from_toml("").is_ok());
    assert!(Settings::from_toml("allow_inline_printer = true\n").is_ok());
}

#[test]
fn the_program_refuses_to_start_with_such_settings() {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    // Port 0: should the refusal ever be lost, the program binds a free port, not a known one.
    std::fs::write(&path, format!("listen = \"localhost:0\"\n{ONE_PRINTER}")).unwrap();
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
            panic!("the program started with a listen address that is not one");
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
    assert!(stderr.contains("not an IP address"), "{stderr}");
}
