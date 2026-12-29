//! Where a service that does not start says why, when its settings name a `log_file`.
//!
//! One test only: a process has one log, and the first start opens it.

use print_service::cli::Launch;
use print_service::service::{self, EXIT_FAILED};

#[test]
fn a_refused_start_is_said_in_the_log_file_the_settings_name() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("settings.toml");
    let named = dir.path().join("mine").join("print.log");
    let usual = dir.path().join("logs").join("print-service.log");
    let launch = Launch {
        config: Some(config.clone()),
        ..Launch::default()
    };
    let start = || {
        service::serve(
            "PrintTest",
            &launch,
            |_| panic!("a failed start was reported as running"),
            std::future::pending(),
        )
    };

    // Refused settings: the reason is where the person will look for the log.
    std::fs::write(
        &config,
        "log_file = \"mine/print.log\"\nlisten = \"localhost:0\"\n",
    )
    .unwrap();
    assert_eq!(start(), EXIT_FAILED);
    let said = std::fs::read_to_string(&named).unwrap();
    assert!(said.contains("not an IP address"), "{said}");
    assert!(!usual.exists());

    // A log file that cannot be opened (a folder) refuses the start; the usual place is used.
    let text = "log_file = \"mine\"\nlisten = \"127.0.0.1:0\"\nallow_inline_printer = true\n";
    std::fs::write(&config, text).unwrap();
    assert_eq!(start(), EXIT_FAILED);
    assert!(usual.is_file());
    let said = std::fs::read_to_string(&named).unwrap();
    assert!(said.contains("cannot write the log file"), "{said}");
}
