//! The REAL `prro serve` with a config that cannot be parsed, or that is not there: it stops
//! with a non-zero exit code and says `boot failed: …` — the words support and the Windows
//! smoke test (`scripts/windows/gateway-smoke.ps1`, "the log says the boot failed") read for a
//! service that would not start.
//!
//! The self-update slice moved the serve loop into `update::serve`; the config is now read
//! there, before the boot proper, and for one push the message lost its `boot failed` prefix
//! (CI: windows-smoke RED on PR #486).

use std::process::Command;

fn serve(config: &std::path::Path) -> (Option<i32>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(["serve", "--config"])
        .arg(config)
        .output()
        .expect("prro runs");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_config_that_cannot_be_parsed_is_a_failed_boot_in_so_many_words() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("prro.toml");
    std::fs::write(&config, "this is not a config\n").unwrap();
    let (code, stderr) = serve(&config);
    assert!(
        matches!(code, Some(c) if c != 0),
        "exit code {code:?}; stderr: {stderr}"
    );
    assert!(stderr.contains("boot failed"), "{stderr}");
    assert!(stderr.contains("config"), "{stderr}");
}

#[test]
fn a_config_that_is_not_there_is_a_failed_boot_in_so_many_words() {
    let dir = tempfile::tempdir().unwrap();
    let (code, stderr) = serve(&dir.path().join("no-such.toml"));
    assert!(
        matches!(code, Some(c) if c != 0),
        "exit code {code:?}; stderr: {stderr}"
    );
    assert!(stderr.contains("boot failed"), "{stderr}");
}
