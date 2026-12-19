//! `prro-updater probe scheduler` on a real Windows: the BUILT program proves this PC's job
//! scheduler and removes its job. It registers a real job of the system's scheduler (the
//! system account, for a few seconds), so it runs only where that is wanted:
//!
//! - in CI (`CI` set; GitHub's Windows runners are administrators): always — and it FAILS when
//!   the result is not PROVEN, an unelevated runner included: it never passes in CI without
//!   having proven anything;
//! - elsewhere only with `PRRO_UPDATER_PROBE_TEST=1`; then, from a prompt that is not elevated
//!   (the job is not created), it is skipped with the reason printed.
//!
//! The state folder is NOT pointed into a temporary folder: the probe's job runs as the system
//! account with the SYSTEM's own environment, not this test's, so its mark goes to the
//! platform's state folder (`%ProgramData%\Prro\updater\probe` as the system account sees it)
//! — a `ProgramData` set for the child would only make the probe look where the mark never
//! comes. Afterwards: the job is gone (`schtasks /Query` fails) and no file of this run is left
//! in that folder.
#![cfg(windows)]

use std::path::PathBuf;
use std::process::Command;

const PROGRAM: &str = env!("CARGO_BIN_EXE_prro-updater");
const PREFIX: &str = "PrroUpdaterProbe-";

fn system32(tool: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    PathBuf::from(root).join("System32").join(tool)
}

#[test]
fn the_probe_proves_this_pcs_scheduler_and_removes_its_job() {
    let in_ci = std::env::var_os("CI").is_some();
    let asked = std::env::var_os("PRRO_UPDATER_PROBE_TEST").is_some_and(|v| v == "1");
    if !in_ci && !asked {
        eprintln!(
            "skipped: this test registers a real job of the system's scheduler; it runs in CI, \
             or with PRRO_UPDATER_PROBE_TEST=1 from an administrator's prompt"
        );
        return;
    }
    let out = Command::new(PROGRAM)
        .args(["probe", "scheduler", "--wait-seconds", "60"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let job = stdout
        .lines()
        .find_map(|l| l.strip_prefix("job="))
        .unwrap_or_else(|| panic!("no job line:\n{stdout}{stderr}"))
        .to_string();
    assert!(
        job.starts_with(PREFIX) && job.len() == PREFIX.len() + 8,
        "{job}"
    );
    if !stdout.lines().any(|l| l == "result=PROVEN") {
        let not_created = stdout.lines().any(|l| l.starts_with("created=no"));
        if !in_ci && not_created {
            eprintln!(
                "skipped: the job was not created — is this prompt an administrator's \
                 (elevated)?\n{stdout}{stderr}"
            );
            return;
        }
        panic!(
            "the scheduler is not proven on this PC (exit {:?}):\n{stdout}{stderr}",
            out.status.code()
        );
    }
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    // The job is gone.
    let query = Command::new(system32("schtasks.exe"))
        .args(["/Query", "/TN", &job])
        .output()
        .unwrap();
    assert_ne!(
        query.status.code(),
        Some(0),
        "the job {job} is still there:\n{stdout}"
    );
    // No file of this run is left in the probe folder.
    let program_data = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
    let probe_dir = PathBuf::from(program_data)
        .join("Prro")
        .join("updater")
        .join("probe");
    let short = &job[PREFIX.len()..];
    if let Ok(entries) = std::fs::read_dir(&probe_dir) {
        for entry in entries {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(&format!("mark-{short}")) && !name.starts_with(&job),
                "{name} is left in {}",
                probe_dir.display()
            );
        }
    }
}
