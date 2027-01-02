//! Source gate: the gateway opens a listening port of its own in ONE function
//! (`runtime::ingress::fronts::open_port`), and `SO_REUSEADDR` is never set there on Windows — where
//! it lets another program listen on the same port and be given the calls of a cash-register program
//! (or the admin's PIN). The behaviour itself shows on Windows only; the text is checked everywhere.

use std::path::{Path, PathBuf};

const THE_ONE_FILE: &str = "runtime/ingress/fronts.rs";
const THE_ONE_CALL: &str = "set_reuseaddr(cfg!(not(windows)))";

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read src dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn a_port_is_never_shared_on_windows() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rs_files(&src, &mut files);
    assert!(files.len() > 100, "the walk is broken: {}", files.len());
    let mut calls = Vec::new();
    let mut elsewhere = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).expect("read source");
        let name = file.strip_prefix(&src).unwrap().display().to_string();
        let name = name.replace('\\', "/");
        for line in text.lines().map(str::trim_start) {
            if line.starts_with("//") {
                continue;
            }
            if line.contains("reuseaddr") || line.contains("reuse_address") {
                calls.push((name.clone(), line.to_string()));
            }
            if line.contains("TcpSocket::new") && name != THE_ONE_FILE {
                elsewhere.push(format!("{name}: {line}"));
            }
        }
    }
    assert_eq!(calls.len(), 1, "one place decides it: {calls:?}");
    let (file, call) = &calls[0];
    assert_eq!(file, THE_ONE_FILE);
    assert!(call.contains(THE_ONE_CALL), "shared on Windows: {call}");
    assert!(
        elsewhere.is_empty(),
        "a socket made outside `open_port`: {elsewhere:?}"
    );
}
