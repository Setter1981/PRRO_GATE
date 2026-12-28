//! The program as a Windows service — every part that does not need Windows: the command line,
//! what `install` checks, the time a stop may take, the log file. The service's life is in
//! `service_run.rs`.

use std::ffi::OsString;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::error::ErrorKind;
use clap::Parser;
use print_service::cli::{Cli, Command, Launch, ServiceCommand};
use print_service::config::{Flags, Platform};
use print_service::log::LogFile;
use print_service::{service, Settings};

const FILE_PRINTER: &str =
    "[[printer]]\nname = \"front\"\nmethod = \"file\"\ndir = \"out\"\nbase = \"58mm\"\n";

fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
    Cli::try_parse_from(std::iter::once(&"print-service").chain(args))
}

fn service_command(args: &[&str]) -> ServiceCommand {
    let cli = parse(&[&["service"], args].concat()).unwrap();
    assert_eq!(cli.config, None);
    match cli.command {
        Some(Command::Service { command }) => command,
        _ => panic!("no service command in {args:?}"),
    }
}

/// A service with this settings file and nothing else.
fn with(config: &Path) -> Launch {
    Launch {
        config: Some(config.to_path_buf()),
        ..Launch::default()
    }
}

// ── the command line ─────────────────────────────────────────────────────

#[test]
fn the_console_form_is_as_before() {
    let cli = parse(&["--config", "settings.toml"]).unwrap();
    assert_eq!(cli.config, Some(PathBuf::from("settings.toml")));
    assert_eq!(cli.command, None);
    let e = parse(&[]).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::MissingRequiredArgument);
    assert!(e.to_string().contains("--config"), "{e}");
}

#[test]
fn the_three_service_forms_and_their_default_name() {
    let launch = with(Path::new("s.toml"));
    let name = "PrroPrintService".to_string();
    assert_eq!(
        service_command(&["install", "--config", "s.toml"]),
        ServiceCommand::Install {
            launch: launch.clone(),
            name: name.clone(),
        }
    );
    assert_eq!(
        service_command(&["run", "--config", "s.toml"]),
        ServiceCommand::Run {
            launch: launch.clone(),
            name: name.clone(),
        }
    );
    // Nothing is required: no settings file, and every printer described in the request.
    assert_eq!(
        service_command(&["install"]),
        ServiceCommand::Install {
            launch: Launch::default(),
            name: name.clone(),
        }
    );
    assert_eq!(
        service_command(&["uninstall"]),
        ServiceCommand::Uninstall {
            name,
            wait_seconds: 90,
        }
    );
    let name = "Print.Till-2".to_string();
    assert_eq!(
        service_command(&["install", "--name", &name, "--config", "s.toml"]),
        ServiceCommand::Install {
            launch,
            name: name.clone(),
        }
    );
    assert_eq!(
        service_command(&["uninstall", "--name", &name, "--wait-seconds", "15"]),
        ServiceCommand::Uninstall {
            name,
            wait_seconds: 15,
        }
    );
}

#[test]
fn an_incomplete_or_wrong_service_command_is_refused() {
    let long = "x".repeat(65);
    let cases: [(&[&str], &str); 7] = [
        // An address that is none is refused, never taken for the usual one.
        (
            &["service", "install", "--listen", "localhost:9120"],
            "--listen",
        ),
        (&["service", "run", "--listen", "0.0.0.0"], "--listen"),
        (&["service", "start"], "start"),
        (&["service", "uninstall", "--name", "two words"], "letters"),
        (&["service", "uninstall", "--name", ""], ""),
        (&["service", "uninstall", "--name", &long], "1 to 64"),
        // The console's --config is not taken for the service's.
        (
            &["--config", "s.toml", "service", "uninstall"],
            "cannot be used",
        ),
    ];
    for (args, want) in cases {
        let e = parse(args).unwrap_err().to_string();
        assert!(e.contains(want), "{args:?}: want {want:?} in {e}");
    }
}

/// What `install` registers is what the service manager starts: the program's own command line
/// must read it back.
#[test]
fn the_launch_arguments_start_this_service_with_these_settings() {
    let config = Path::new(r"C:\Каса 1\print service\settings.toml");
    let whole = Launch {
        listen: Some("0.0.0.0:9121".parse().unwrap()),
        flags: Flags {
            allow_origin: vec!["https://a.example".into(), "http://192.0.2.7:8080".into()],
            no_raw: true,
        },
        ..with(config)
    };
    let sixth = Launch {
        listen: Some("[2001:db8::7]:9120".parse().unwrap()),
        ..Launch::default()
    };
    for launch in [with(config), whole, sixth, Launch::default()] {
        let args = service::launch_arguments(&launch, "Print-2");
        let cli = Cli::try_parse_from(std::iter::once(OsString::from("print-service")).chain(args));
        assert_eq!(
            cli.unwrap().command,
            Some(Command::Service {
                command: ServiceCommand::Run {
                    launch,
                    name: "Print-2".to_string(),
                }
            })
        );
    }
}

#[test]
fn the_help_of_the_service_commands_says_what_each_does() {
    for (command, says) in [
        ("install", "Register the service"),
        ("run", "What the service"),
    ] {
        let help = parse(&["service", command, "--help"]).unwrap_err();
        assert_eq!(help.kind(), ErrorKind::DisplayHelp);
        assert!(help.to_string().starts_with(says), "{help}");
    }
}

#[cfg(not(windows))]
#[test]
fn the_service_commands_say_that_they_are_for_windows() {
    for args in [
        &["install", "--config", "s.toml"][..],
        &["uninstall"],
        &["run", "--config", "s.toml"],
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_print-service"))
            .arg("service")
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("only on Windows"), "{args:?}: {stderr}");
    }
}

// ── what `install` checks and tells ──────────────────────────────────────

#[test]
fn install_takes_good_settings_by_their_absolute_path_and_says_where_the_log_goes() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("settings.toml");

    std::fs::write(&config, FILE_PRINTER).unwrap();
    let i = service::installation(&with(&config)).unwrap();
    assert_eq!(i.launch, with(&config));
    assert_eq!(i.config(), config.display().to_string());
    assert_eq!(i.log, dir.path().join("logs").join("print-service.log"));
    let relative = service::installation(&with(Path::new("s.toml"))).unwrap_err();
    let here = std::env::current_dir().unwrap().join("s.toml");
    assert!(
        format!("{relative:#}").contains(&here.display().to_string()),
        "{relative:#}"
    );

    // A relative log_file starts from the settings' folder, an absolute one is itself.
    std::fs::write(&config, format!("log_file = \"p.log\"\n{FILE_PRINTER}")).unwrap();
    let i = service::installation(&with(&config)).unwrap();
    assert_eq!(i.log, dir.path().join("p.log"));
    let elsewhere = tempfile::tempdir().unwrap().path().join("p.log");
    let text = format!("log_file = '{}'\n{FILE_PRINTER}", elsewhere.display());
    std::fs::write(&config, text).unwrap();
    let i = service::installation(&with(&config)).unwrap();
    assert_eq!(i.log, elsewhere);
}

/// No settings file, or one with no printer in it: installed, for callers that describe the
/// printer in the request.
#[test]
fn install_needs_no_settings_file_and_no_printer() {
    let i = service::installation(&Launch::default()).unwrap();
    assert_eq!(i.launch, Launch::default());
    assert_eq!((i.config(), i.listen), ("none".into(), usual()));
    // The log is then beside the program.
    let program = std::env::current_exe().unwrap();
    let logs = program.parent().unwrap().join("logs");
    assert_eq!(i.log, logs.join("print-service.log"));

    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("settings.toml");
    std::fs::write(&config, "# no printer\n").unwrap();
    service::installation(&with(&config)).unwrap();
}

fn usual() -> SocketAddr {
    "127.0.0.1:9120".parse().unwrap()
}

#[test]
fn install_says_the_address_and_refuses_a_wrong_one() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("settings.toml");
    std::fs::write(&config, "listen = \"0.0.0.0:9200\"\n").unwrap();
    let of_the_file = service::installation(&with(&config)).unwrap();
    assert_eq!(of_the_file.listen, "0.0.0.0:9200".parse().unwrap());
    // The command line's beats the file's.
    let launch = Launch {
        listen: Some("192.0.2.7:9300".parse().unwrap()),
        ..with(&config)
    };
    let i = service::installation(&launch).unwrap();
    assert_eq!(Some(i.listen), launch.listen);
    assert_eq!(i.launch, launch);

    for listen in ["localhost:9120", "0.0.0.0", "9120", "", "0.0.0.0:91200"] {
        std::fs::write(&config, format!("listen = \"{listen}\"\n")).unwrap();
        let e = service::installation(&with(&config)).unwrap_err();
        let want = format!("listen = {listen:?} is not an IP address with a port");
        assert!(format!("{e:#}").contains(&want), "{e:#}");
    }
    let flags = Flags {
        allow_origin: vec!["till.example".into()],
        ..Flags::default()
    };
    let wrong = Launch {
        flags,
        ..Launch::default()
    };
    let e = service::installation(&wrong).unwrap_err();
    assert!(format!("{e:#}").contains("--allow-origin"), "{e:#}");
}

#[test]
fn install_refuses_settings_the_service_would_refuse() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("settings.toml");
    let e = service::installation(&with(&config)).unwrap_err();
    assert!(format!("{e:#}").contains("cannot read settings"), "{e:#}");
    // A Windows method without the printer's name: never "the default printer".
    for method in ["windows_raw", "windows_driver"] {
        let entry =
            format!("[[printer]]\nname = \"front\"\nmethod = \"{method}\"\nbase = \"80mm\"\n");
        std::fs::write(&config, entry).unwrap();
        let e = service::installation(&with(&config)).unwrap_err();
        let want = format!("method \"{method}\" needs printer = ");
        assert!(format!("{e:#}").contains(&want), "{e:#}");
    }
}

/// `@default` is a person's own printer; a service has no person.
#[test]
fn install_refuses_the_default_printer_naming_the_entry() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("settings.toml");
    for method in ["windows_raw", "windows_driver"] {
        let till = format!(
            "{FILE_PRINTER}[[printer]]\nname = \"till\"\nmethod = \"{method}\"\nprinter = \"POS-80\"\nbase = \"80mm\"\n"
        );
        std::fs::write(&config, &till).unwrap();
        service::installation_on(&with(&config), Platform::Windows).unwrap();
        std::fs::write(&config, till.replace("POS-80", "@default")).unwrap();
        let e = service::installation_on(&with(&config), Platform::Windows).unwrap_err();
        let e = format!("{e:#}");
        assert!(
            e.contains("printer #2 (\"till\"): printer = \"@default\" is the default printer of"),
            "{e}"
        );
        assert!(e.contains("print-service session"), "{e}");
    }
}

#[test]
fn a_stop_may_take_the_grace_and_the_longest_wait_and_more() {
    let text = format!("max_wait_ms = 20000\nstop_grace_ms = 7000\n{FILE_PRINTER}");
    let settings = Settings::from_toml(&text).unwrap();
    let wait = service::stop_wait(&settings);
    assert!(wait > Duration::from_secs(28), "{wait:?}");
    assert!(wait < Duration::from_secs(60), "{wait:?}");
}

// ── the log file ─────────────────────────────────────────────────────────

#[test]
fn a_full_log_is_moved_aside_whole_lines_only_and_two_files_are_the_most() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("logs").join("p.log");
    let read = |name: &str| std::fs::read_to_string(dir.path().join("logs").join(name)).unwrap();
    // Twelve bytes: two of these lines and not a third.
    let mut log = LogFile::with_max(path.clone(), 12).unwrap();
    for line in ["one--\n", "two--\n"] {
        log.write_all(line.as_bytes()).unwrap();
    }
    assert_eq!(read("p.log"), "one--\ntwo--\n");
    log.write_all(b"three\n").unwrap();
    assert_eq!(
        (read("p.log.1"), read("p.log")),
        ("one--\ntwo--\n".into(), "three\n".into())
    );

    // Opened again (a restart): what is there counts.
    drop(log);
    let mut log = LogFile::with_max(path, 12).unwrap();
    log.write_all(b"four-\n").unwrap();
    log.write_all(b"five-\n").unwrap();
    assert_eq!(
        (read("p.log.1"), read("p.log")),
        ("three\nfour-\n".into(), "five-\n".into())
    );
    // A line longer than a file: kept whole in one of its own.
    log.write_all(b"a line of its own\n").unwrap();
    assert_eq!(read("p.log"), "a line of its own\n");
    assert_eq!(
        std::fs::read_dir(dir.path().join("logs")).unwrap().count(),
        2
    );
}

#[test]
fn a_full_log_that_cannot_be_moved_is_written_on() {
    let dir = tempfile::tempdir().unwrap();
    // A folder with something in it sits where the full file would go.
    std::fs::create_dir_all(dir.path().join("p.log.1").join("x")).unwrap();
    let path = dir.path().join("p.log");
    let mut log = LogFile::with_max(path.clone(), 4).unwrap();
    for line in ["one\n", "two\n", "three\n"] {
        log.write_all(line.as_bytes()).unwrap();
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), "one\ntwo\nthree\n");
}

/// In a console too: `log_file` takes the log from the console into the file.
#[test]
fn a_console_program_with_a_log_file_logs_there() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("settings.toml");
    let log = dir.path().join("p.log");
    // The address is taken, so the program ends by itself; its refusal stays on the console.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let text = format!(
        "listen = \"{}\"\nlog_file = '{}'\n{FILE_PRINTER}",
        taken.local_addr().unwrap(),
        log.display()
    );
    std::fs::write(&config, text).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_print-service"))
        .arg("--config")
        .arg(&config)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cannot listen on 127.0.0.1:"), "{stderr}");
    assert!(log.is_file());

    // A log that cannot be written is said at once.
    std::fs::write(
        &config,
        format!("log_file = '{}'\n{FILE_PRINTER}", dir.path().display()),
    )
    .unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_print-service"))
        .arg("--config")
        .arg(&config)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cannot write the log file"), "{stderr}");
}
