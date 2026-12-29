//! The program in a person's Windows session (`print-service session`): the command line, the
//! port, the log's name and place — and the program itself, run with its own port and log (on a
//! system without Windows sessions this is session 0).

use std::ffi::OsString;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use clap::Parser;
use print_service::cli::{self, Cli};
use print_service::config::Flags;
use print_service::session;

fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
    Cli::try_parse_from(std::iter::once(&"print-service").chain(args))
}

#[test]
fn the_session_form_takes_the_settings_and_a_base_port() {
    let cli = parse(&["session", "--config", "s.toml", "--base-port", "9200"]).unwrap();
    assert_eq!(cli.config, None);
    assert_eq!(
        cli.command,
        Some(cli::Command::Session {
            config: Some(PathBuf::from("s.toml")),
            base_port: 9200,
            flags: Flags::default(),
        })
    );
    // Without a settings file: the defaults, and the printer is described in the request.
    assert_eq!(
        parse(&["session", "--base-port", "9200"]).unwrap().command,
        Some(cli::Command::Session {
            config: None,
            base_port: 9200,
            flags: Flags::default(),
        })
    );
    let page = ["--allow-origin", "https://till.example"];
    let flags = [page[0], page[1], "--no-raw"];
    let args = [&["session", "--base-port", "9200"][..], &flags].concat();
    assert_eq!(
        parse(&args).unwrap().command,
        Some(cli::Command::Session {
            config: None,
            base_port: 9200,
            flags: Flags {
                allow_origin: vec![page[1].into()],
                no_raw: true,
            },
        })
    );
    let cases: [(&[&str], &str); 5] = [
        (&["session", "--config", "s.toml"], "--base-port"),
        (
            &["session", "--config", "s.toml", "--base-port", "0"],
            "1..=65535",
        ),
        (
            &["session", "--config", "s.toml", "--base-port", "65536"],
            "1..=65535",
        ),
        (
            &["session", "--config", "s.toml", "--base-port", "http"],
            "invalid",
        ),
        // The console's --config is not taken for the session's.
        (
            &["--config", "s.toml", "session", "--base-port", "9200"],
            "cannot be used",
        ),
    ];
    for (args, want) in cases {
        let e = parse(args).unwrap_err().to_string();
        assert!(e.contains(want), "{args:?}: want {want:?} in {e}");
    }
}

#[test]
fn the_port_is_the_base_port_and_the_sessions_number() {
    for (base, number, port) in [
        (9200, 0, 9200),
        (9200, 1, 9201),
        (9200, 57, 9257),
        (65535, 0, 65535),
        (1, 65534, 65535),
    ] {
        assert_eq!(session::port(base, number), Ok(port), "{base} + {number}");
    }
    for (base, number) in [
        (65535, 1),
        (9200, 60_000),
        (9200, 65_536),
        (9200, u32::MAX),
        (0, 0),
    ] {
        let e = session::port(base, number).unwrap_err();
        let said = format!("base port {base} and Windows session {number} give no port");
        assert!(e.contains(&said), "{e}");
    }
}

#[test]
fn every_session_has_a_log_file_of_its_own() {
    for (name, want) in [
        ("print-service.log", "print-service.7.log"),
        ("p", "p.7"),
        ("till.print.log", "till.print.7.log"),
    ] {
        assert_eq!(session::log_name(Path::new(name), 7), Path::new(want));
    }
    let home = Path::new("/etc/print");
    let config = home.join("settings.toml");
    let own = Path::new("/home/till/logs");
    let log = |log_file: Option<&str>| session::log_path(&config, log_file.map(Path::new), own, 12);
    // A relative log_file starts from the settings' folder, an absolute one is itself.
    assert_eq!(log(Some("logs/p.log")), home.join("logs/p.12.log"));
    assert_eq!(log(Some("/var/p.log")), Path::new("/var/p.12.log"));
    // None in the settings: the person's own folder, never beside the settings.
    assert_eq!(log(None), own.join("print-service.12.log"));

    let folder = |v: Option<&str>| session::own_folder(v.map(OsString::from));
    assert_eq!(
        folder(Some("/home/till/data")),
        Path::new("/home/till/data")
            .join("print-service")
            .join("logs")
    );
    let temporary = std::env::temp_dir().join("print-service").join("logs");
    assert_eq!(folder(None), temporary);
    assert_eq!(folder(Some("")), temporary);
}

// ── the program itself ───────────────────────────────────────────────────────

/// A folder with settings, and the program run with them as a session's, the person's own data
/// folder in it.
struct Till {
    dir: tempfile::TempDir,
    /// A port nothing listened on a moment ago: what the session's run is to listen on.
    port: u16,
    child: Option<Child>,
}

impl Till {
    fn new(settings: &str) -> Till {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.toml"), settings).unwrap();
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        Till {
            dir,
            port: free.local_addr().unwrap().port(),
            child: None,
        }
    }

    fn command(&self, base_port: u16) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_print-service"));
        c.args(["session", "--base-port", &base_port.to_string(), "--config"])
            .arg(self.dir.path().join("settings.toml"))
            .env("LOCALAPPDATA", self.dir.path().join("own"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c
    }

    fn base_port(&self) -> u16 {
        self.port - u16::try_from(session::id().unwrap()).unwrap()
    }

    fn start(&mut self) {
        self.child = Some(self.command(self.base_port()).spawn().unwrap());
        let until = Instant::now() + Duration::from_secs(20);
        while TcpStream::connect(("127.0.0.1", self.port)).is_err() {
            assert!(Instant::now() < until, "it does not listen: {}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Run to the end the program is expected to come to by itself.
    fn fails(&mut self) {
        self.child = Some(self.command(self.base_port()).spawn().unwrap());
        let until = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < until, "it runs: {}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(!status.success());
    }

    fn own_log_file(&self) -> PathBuf {
        let name = format!("print-service.{}.log", session::id().unwrap());
        let own = self.dir.path().join("own");
        own.join("print-service").join("logs").join(name)
    }

    /// The log in the person's own folder.
    fn log(&self) -> String {
        std::fs::read_to_string(self.own_log_file()).unwrap_or_default()
    }
}

impl Drop for Till {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

const FILE_PRINTER: &str =
    "[[printer]]\nname = \"front\"\nmethod = \"file\"\ndir = \"out\"\nbase = \"58mm\"\n";

#[test]
fn a_session_listens_on_its_own_port_and_not_on_the_settings_and_logs_in_the_persons_folder() {
    // The settings' own address is taken: a program that used it would not start.
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = taken.local_addr().unwrap();
    let mut till = Till::new(&format!("listen = \"{listen}\"\n{FILE_PRINTER}"));
    till.start();
    let log = till.log();
    assert!(log.contains("the settings' listen is not used"), "{log}");
    assert!(
        log.contains(&format!("listen=127.0.0.1:{}", till.port)),
        "{log}"
    );
    assert!(!till.dir.path().join("logs").exists());

    // Told to stop, it stops as in a console.
    #[cfg(unix)]
    {
        let mut child = till.child.take().unwrap();
        let told = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(told.success());
        assert!(child.wait().unwrap().success());
        assert!(till.log().contains("stopped"), "{}", till.log());
    }
}

#[test]
fn a_session_that_cannot_start_says_why_in_its_log_and_ends() {
    // The port is taken.
    let mut till = Till::new(FILE_PRINTER);
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    till.port = taken.local_addr().unwrap().port();
    till.fails();
    let want = format!("cannot listen on 127.0.0.1:{}", till.port);
    assert!(till.log().contains(&want), "{}", till.log());
    drop(taken);

    // The settings are refused: said in the log they name, with the session's number.
    let mut till = Till::new("log_file = \"p.log\"\nqueue_len = 0\n");
    till.fails();
    let name = format!("p.{}.log", session::id().unwrap());
    let log = std::fs::read_to_string(till.dir.path().join(name)).unwrap();
    assert!(
        log.contains("the settings are refused: queue_len = 0"),
        "{log}"
    );
    assert_eq!(till.log(), "");
}

/// A log file this person cannot write does not keep the printer from them.
#[test]
fn a_session_whose_log_file_cannot_be_written_logs_in_the_persons_folder_and_runs() {
    let mut till = Till::new(&format!("log_file = \"p.log\"\n{FILE_PRINTER}"));
    // A folder sits where the file would be.
    let name = format!("p.{}.log", session::id().unwrap());
    std::fs::create_dir(till.dir.path().join(&name)).unwrap();
    till.start();
    let log = till.log();
    assert!(log.contains("cannot write the log file"), "{log}");
    assert!(log.contains(&name), "{log}");
}
