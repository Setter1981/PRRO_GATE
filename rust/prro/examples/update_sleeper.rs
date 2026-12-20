//! A program that only sleeps — test tooling for the Windows update smoke
//! (`scripts/windows/update-smoke.ps1`): signed as a release, its pre-flight HANGS, and the
//! installing gateway must kill it after `preflight_timeout_secs` and change nothing. Not a
//! gateway, never shipped; whatever arguments it is given, it sleeps an hour.

fn main() {
    std::thread::sleep(std::time::Duration::from_secs(3600));
}
