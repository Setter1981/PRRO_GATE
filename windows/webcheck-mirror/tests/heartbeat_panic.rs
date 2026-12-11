//! A panic is written into the heartbeat — kind `panic`, with where it happened — before the
//! thread (in the mirror: the process) dies. A file of its own: the panic hook is process-wide.

use prro_webcheck_mirror::heartbeat::Heartbeat;

#[test]
fn a_panic_is_recorded_with_its_location_and_message() {
    let dir = tempfile::tempdir().unwrap();
    let heartbeat = Heartbeat::new(dir.path()).unwrap();
    heartbeat.install_panic_hook();

    let line = line!() + 2;
    let died = std::thread::spawn(|| {
        panic!("the translator met something it never saw");
    })
    .join();

    assert!(died.is_err());
    let file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(heartbeat.path()).unwrap()).unwrap();
    let errors = file["last_errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{file}");
    assert_eq!(errors[0]["kind"], "panic");
    let text = errors[0]["text"].as_str().unwrap();
    assert!(
        text.contains(&format!("heartbeat_panic.rs:{line}:")),
        "{text}"
    );
    assert!(
        text.ends_with(": the translator met something it never saw"),
        "{text}"
    );
    // A panic is not a clean stop.
    assert_eq!(file["counters"]["stopped"], 0);
}
