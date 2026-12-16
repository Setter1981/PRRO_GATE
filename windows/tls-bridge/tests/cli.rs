//! The program from outside: `init` twice, and `run` refusing bad settings before anything
//! starts (no name is resolved, nothing listens). No network.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const FILES: [&str; 4] = [
    "bridge-ca.pem",
    "bridge-ca.key",
    "bridge-server.pem",
    "bridge-server.key",
];

fn bridge(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tls-bridge"));
    command
        .args(args)
        .env_remove("SSL_CERT_FILE")
        .env_remove("SSL_CERT_DIR");
    for (name, value) in env {
        command.env(name, value);
    }
    command.output().expect("run tls-bridge")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("tls-bridge-cli-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn text(&self) -> &str {
        self.0.to_str().unwrap()
    }

    fn read_all(&self) -> Vec<Vec<u8>> {
        FILES
            .iter()
            .map(|name| std::fs::read(self.0.join(name)).unwrap())
            .collect()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn init_twice_refuses_the_second_time_and_leaves_the_keys_alone() {
    let dir = TempDir::new("init-twice");
    let first = bridge(&["init", "--dir", dir.text()], &[]);
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    let said = stdout(&first);
    assert!(said.contains("bridge-ca.pem"), "{said}");
    assert!(
        said.contains("the ONLY file the client program needs"),
        "{said}"
    );
    assert!(
        said.contains("NOTHING was installed into the Windows certificate store"),
        "{said}"
    );
    let mut listed: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    listed.sort();
    let mut expected = FILES.map(str::to_owned).to_vec();
    expected.sort();
    assert_eq!(listed, expected);
    let before = dir.read_all();

    let second = bridge(&["init", "--dir", dir.text()], &[]);
    assert_eq!(second.status.code(), Some(2), "{}", stdout(&second));
    assert!(
        stderr(&second).contains("already exists"),
        "{}",
        stderr(&second)
    );
    assert!(stdout(&second).is_empty(), "{}", stdout(&second));
    assert_eq!(dir.read_all(), before, "the refused init changed a file");
}

/// Arguments, extra environment, what stderr must say.
type Case<'a> = (Vec<&'a str>, Vec<(&'a str, &'a str)>, &'a str);

#[test]
fn run_refuses_bad_settings_before_anything_starts() {
    let ready = TempDir::new("run-ready");
    let init = bridge(&["init", "--dir", ready.text()], &[]);
    assert_eq!(init.status.code(), Some(0), "{}", stderr(&init));
    let empty = TempDir::new("run-empty");
    std::fs::create_dir_all(empty.path()).unwrap();
    let ready = ready.text();
    let cases: Vec<Case> = vec![
        (vec!["run"], vec![], "--dir FOLDER is required"),
        (
            vec!["run", "--dir", ready, "--listen", "0.0.0.0:9443"],
            vec![],
            "must be a loopback address",
        ),
        (
            vec!["run", "--dir", ready, "--listen", "192.168.1.10:9443"],
            vec![],
            "must be a loopback address",
        ),
        (
            vec!["run", "--dir", ready, "--listen", "localhost:9443"],
            vec![],
            "expected IP:PORT",
        ),
        (
            vec!["run", "--dir", empty.text()],
            vec![],
            "run `tls-bridge init --dir",
        ),
        // No way to name another upstream: there is no such flag, and no environment variable.
        (
            vec!["run", "--dir", ready, "--upstream", "prro.tax.gov.ua:443"],
            vec![],
            "unexpected argument --upstream",
        ),
        (
            vec!["run", "--dir", ready, "--allow-loopback-upstream"],
            vec![],
            "unexpected argument --allow-loopback-upstream",
        ),
        (
            vec!["run", "--dir", ready],
            vec![("SSL_CERT_FILE", "roots.pem")],
            "SSL_CERT_FILE is set",
        ),
        (
            vec!["run", "--dir", ready],
            vec![("SSL_CERT_DIR", "roots")],
            "SSL_CERT_DIR is set",
        ),
        (
            vec!["init", "--dir", ready, "--listen", "127.0.0.1:9443"],
            vec![],
            "unexpected argument --listen",
        ),
        (vec!["frobnicate"], vec![], "usage:"),
        (vec![], vec![], "usage:"),
    ];
    for (args, env, expected) in cases {
        let output = bridge(&args, &env);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains(expected),
            "{args:?}: {expected:?} not in {}",
            stderr(&output)
        );
        assert!(
            output.stdout.is_empty(),
            "{args:?} started something: {}",
            stdout(&output)
        );
    }
}
