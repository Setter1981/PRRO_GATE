//! The program from outside: `init` twice, `run` refusing bad settings before anything starts
//! (no name is resolved, nothing listens), `trust-file add/remove` on temporary files, and the
//! service commands' refusals off Windows. No network.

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
        (
            vec!["run", "--dir", ready, "--listen-web", "0.0.0.0:443"],
            vec![],
            "--listen-web 0.0.0.0:443: must be a loopback address",
        ),
        (
            vec![
                "run",
                "--dir",
                ready,
                "--trust-file",
                "x.pem",
                "--trust-file",
                "y.pem",
            ],
            vec![],
            "--trust-file is given twice",
        ),
        (vec!["frobnicate"], vec![], "usage:"),
        (vec![], vec![], "usage:"),
        (
            vec!["trust-file", "replace"],
            vec![],
            "expected add | remove",
        ),
        (
            vec!["trust-file", "add", "--dir", ready],
            vec![],
            "--file FILE is required",
        ),
        (
            vec!["service"],
            vec![],
            "service needs install | uninstall | run",
        ),
        (
            vec!["service", "start"],
            vec![],
            "expected install | uninstall | run",
        ),
        (
            vec!["service", "uninstall", "--dir", ready],
            vec![],
            "takes no arguments",
        ),
        (
            vec!["service", "run", "--dir", ready],
            vec![],
            "service run needs --log FILE",
        ),
        (
            vec![
                "service",
                "install",
                "--dir",
                ready,
                "--log",
                "elsewhere.log",
            ],
            vec![],
            "must be in a folder of its own inside --dir",
        ),
    ];
    #[cfg(not(windows))]
    let cases = {
        let mut cases = cases;
        cases.push((
            vec!["run", "--dir", ready, "--manage-hosts"],
            vec![],
            "--manage-hosts: Windows only",
        ));
        cases.push((
            vec!["service", "install", "--dir", ready],
            vec![],
            "Windows services exist only on Windows",
        ));
        cases.push((
            vec!["service", "uninstall"],
            vec![],
            "Windows services exist only on Windows",
        ));
        cases
    };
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

/// F1: a start that fails (here: its port is taken) takes the bridge's CA back out of the trust
/// file it was given — what an earlier run that died left there.
#[test]
fn a_failed_start_takes_the_ca_back_out() {
    let bridge_dir = TempDir::new("failed-start-bridge");
    let other_dir = TempDir::new("failed-start-other");
    for dir in [&bridge_dir, &other_dir] {
        let init = bridge(&["init", "--dir", dir.text()], &[]);
        assert_eq!(init.status.code(), Some(0), "{}", stderr(&init));
    }
    let bundle = other_dir.path().join("roots.pem");
    let original = std::fs::read(other_dir.path().join("bridge-ca.pem")).unwrap();
    std::fs::write(&bundle, &original).unwrap();
    let file = bundle.to_str().unwrap();
    // An earlier run put the CA in and died.
    let added = bridge(
        &[
            "trust-file",
            "add",
            "--dir",
            bridge_dir.text(),
            "--file",
            file,
        ],
        &[],
    );
    assert_eq!(added.status.code(), Some(0), "{}", stderr(&added));
    assert_ne!(std::fs::read(&bundle).unwrap(), original);
    // Its port is taken: this start fails.
    let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = holder.local_addr().unwrap().to_string();
    let run = bridge(
        &[
            "run",
            "--dir",
            bridge_dir.text(),
            "--listen",
            &taken,
            "--trust-file",
            file,
        ],
        &[],
    );
    assert_eq!(run.status.code(), Some(2), "{}", stderr(&run));
    let said = stderr(&run);
    assert!(said.contains("the start failed ("), "{said}");
    assert!(said.contains("the bridge's CA taken out"), "{said}");
    assert_eq!(std::fs::read(&bundle).unwrap(), original);
    drop(holder);
}

/// `trust-file add` / `remove` by hand on another program's bundle: added once (an untouched
/// copy kept), taken out again byte-identical; a missing file is not created.
#[test]
fn trust_file_add_and_remove_by_hand() {
    let bridge_dir = TempDir::new("trust-bridge");
    let other_dir = TempDir::new("trust-other");
    for dir in [&bridge_dir, &other_dir] {
        let init = bridge(&["init", "--dir", dir.text()], &[]);
        assert_eq!(init.status.code(), Some(0), "{}", stderr(&init));
    }
    // Some other program's bundle: one root of its own (another CA), CRLF, no final newline.
    let bundle = other_dir.path().join("roots.pem");
    let other_root = std::fs::read_to_string(other_dir.path().join("bridge-ca.pem")).unwrap();
    let original = other_root
        .trim_end()
        .replace("\r\n", "\n")
        .replace('\n', "\r\n");
    std::fs::write(&bundle, &original).unwrap();
    let file = bundle.to_str().unwrap();
    let dir = bridge_dir.text();

    let added = bridge(&["trust-file", "add", "--dir", dir, "--file", file], &[]);
    assert_eq!(added.status.code(), Some(0), "{}", stderr(&added));
    assert!(
        stdout(&added).contains(": the bridge's CA added (the untouched copy "),
        "{}",
        stdout(&added)
    );
    let with_ca = std::fs::read(&bundle).unwrap();
    assert!(with_ca.starts_with(original.as_bytes()));
    assert!(!with_ca.ends_with(b"\n"), "the final-newline state changed");

    let again = bridge(&["trust-file", "add", "--dir", dir, "--file", file], &[]);
    assert_eq!(again.status.code(), Some(0));
    assert!(
        stdout(&again).contains("already in it"),
        "{}",
        stdout(&again)
    );
    assert_eq!(std::fs::read(&bundle).unwrap(), with_ca);

    let removed = bridge(&["trust-file", "remove", "--dir", dir, "--file", file], &[]);
    assert_eq!(removed.status.code(), Some(0), "{}", stderr(&removed));
    assert!(
        stdout(&removed).contains("taken out; byte-identical to the untouched copy"),
        "{}",
        stdout(&removed)
    );
    assert_eq!(std::fs::read(&bundle).unwrap(), original.as_bytes());

    let missing = other_dir.path().join("absent.pem");
    let refused = bridge(
        &[
            "trust-file",
            "add",
            "--dir",
            dir,
            "--file",
            missing.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        stdout(&refused).contains("does not exist: not created"),
        "{}",
        stdout(&refused)
    );
    assert!(!missing.exists());
}
