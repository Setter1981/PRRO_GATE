//! The service's life between "starting" and "stopped", as the Windows service manager drives it
//! (`service::serve`): a start that fails ends at once with an error and says why in the log, and
//! is never reported as running; a good one serves until the stop.
//!
//! One test only: a process has one log, and the first start opens it.

use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use print_service::cli::Launch;
use print_service::config::Platform;
use print_service::service::{self, EXIT_FAILED};

#[test]
fn a_start_that_fails_says_why_in_the_log_and_a_good_one_serves_until_the_stop() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("settings.toml");
    let log_file = dir.path().join("logs").join("print-service.log");
    let log = || std::fs::read_to_string(&log_file).unwrap_or_default();
    let mut launch = Launch {
        config: Some(config.clone()),
        ..Launch::default()
    };
    let fails_with = |launch: &Launch, want: &str| {
        let before = log().len();
        // As a Windows build checks the settings, on every platform.
        let code = service::serve_on(
            Platform::Windows,
            "PrintTest",
            launch,
            |_| panic!("a failed start was reported as running"),
            std::future::pending(),
        );
        assert_eq!(code, EXIT_FAILED);
        let said = log()[before..].to_string();
        assert!(said.contains("the service did not start"), "{said}");
        assert!(said.contains(want), "want {want:?} in {said}");
    };
    let only_the_file = launch.clone();
    let fails = |want: &str| fails_with(&only_the_file, want);

    // The settings file it was given is not there.
    fails("cannot read settings");

    // A Windows printer without its name: never "the default printer".
    let unnamed = "[[printer]]\nname = \"front\"\nmethod = \"windows_raw\"\nbase = \"80mm\"\n";
    std::fs::write(&config, unnamed).unwrap();
    fails("printer #1 (\"front\"): method \"windows_raw\" needs printer = ");

    // The default printer: a person's, and a service has none.
    let default = unnamed.replace("base", "printer = \"@default\"\nbase");
    std::fs::write(&config, default).unwrap();
    fails("printer #1 (\"front\"): printer = \"@default\" is the default printer of a person's");

    // An address that is none: refused, never the usual one instead.
    std::fs::write(&config, "listen = \"localhost:9120\"\n").unwrap();
    fails("listen = \"localhost:9120\" is not an IP address with a port");

    // An address that is not this computer's (192.0.2.0/24 is for examples).
    std::fs::write(&config, "listen = \"192.0.2.7:9120\"\n").unwrap();
    fails("cannot listen on 192.0.2.7:9120");

    // The address is taken: the file's, then the command line's over it.
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = taken.local_addr().unwrap();
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let of_the_line = other.local_addr().unwrap();
    // No printer in the file: the service starts without one.
    let good = format!("listen = \"{address}\"\nmax_wait_ms = 2000\nstop_grace_ms = 1000\n");
    std::fs::write(&config, good).unwrap();
    fails(&format!("cannot listen on {address}"));
    launch.listen = Some(of_the_line);
    fails_with(&launch, &format!("cannot listen on {of_the_line}"));

    // The same with the command line's address free; the file's is still taken.
    drop(other);
    let address = of_the_line;
    let before = log().len();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let mut told = None;
    let code = service::serve(
        "PrintTest",
        &launch,
        |stop_wait| {
            // Reported as running only when it listens.
            TcpStream::connect(address).expect("it listens when it is reported as running");
            told = Some(stop_wait);
            stop.send(()).unwrap();
        },
        async {
            let _ = stopped.await;
        },
    );
    assert_eq!(code, 0);
    assert!(told.unwrap() >= Duration::from_secs(3), "{told:?}");
    assert!(TcpStream::connect(address).is_err(), "it still listens");
    let said = log()[before..].to_string();
    assert!(said.contains("print-service serving"), "{said}");
    assert!(said.contains(&format!("listen={address}")), "{said}");
    drop(taken);
    assert!(said.contains("stopped"), "{said}");
    assert!(!said.contains("ERROR"), "{said}");
}
