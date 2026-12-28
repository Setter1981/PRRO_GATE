//! A Windows service installed with no settings file: it runs, listens where its command line
//! says, and its log is beside the program.
//!
//! One test only: a process has one log, and the first start opens it.

use std::net::{TcpListener, TcpStream};

use print_service::cli::Launch;
use print_service::service;

#[test]
fn a_service_without_a_settings_file_runs_and_logs_beside_the_program() {
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    let launch = Launch {
        listen: Some(address),
        ..Launch::default()
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let code = service::serve(
        "PrintTest",
        &launch,
        |_| {
            TcpStream::connect(address).expect("it listens when it is reported as running");
            stop.send(()).unwrap();
        },
        async {
            let _ = stopped.await;
        },
    );
    assert_eq!(code, 0);
    let log = service::installation(&launch).unwrap().log;
    assert!(log.starts_with(std::env::current_exe().unwrap().parent().unwrap()));
    // The file may have an earlier run's lines: this run's are the last.
    let said = std::fs::read_to_string(log).unwrap();
    let mine = said.rfind("service starting").unwrap();
    let mine = &said[mine..];
    assert!(mine.contains("config=none"), "{mine}");
    assert!(mine.contains(&format!("listen={address}")), "{mine}");
    assert!(
        mine.contains("only printers described in the request"),
        "{mine}"
    );
    assert!(!mine.contains("ERROR"), "{mine}");
}
