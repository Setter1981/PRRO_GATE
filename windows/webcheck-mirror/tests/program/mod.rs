//! The built program started by a test and left running. It ends with the test, passed or
//! panicked, and takes nothing of the test's surroundings with it: a program that outlived its
//! test once kept the locks of the build queue it had inherited.

use std::ffi::OsStr;
use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Receiver;

const BIN: &str = env!("CARGO_BIN_EXE_prro-webcheck-mirror");

/// Killed and waited for when dropped.
pub struct Running(pub Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The program with its stdout piped and its stderr thrown away.
pub fn spawn<S: AsRef<OsStr>>(args: &[S]) -> Running {
    // The shell closes the descriptors it was left and BECOMES the program (`exec`): the
    // process killed at the end is the program itself. One digit is all a plain `sh` takes.
    #[cfg(unix)]
    let mut command = {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "exec 3>&- 4>&- 5>&- 6>&- 7>&- 8>&- 9>&-; exec \"$0\" \"$@\"",
            BIN,
        ]);
        command
    };
    #[cfg(not(unix))]
    let mut command = Command::new(BIN);
    let child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    Running(child)
}

/// The same, and its stdout's lines as they come.
pub fn start<S: AsRef<OsStr>>(args: &[S]) -> (Running, Receiver<String>) {
    let mut program = spawn(args);
    let stdout = program.0.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            let _ = tx.send(line);
        }
    });
    (program, rx)
}
