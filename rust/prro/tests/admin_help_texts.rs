//! `prro admin --help`: each command with its own description.
//!
//! Rehearsal 2026-12-15: the list showed `restore-backup` as "Point an operator at the place its
//! key file now lives … Put the databases back from snapshots …" — the two descriptions glued
//! together — and `set-operator-key-path` with none: the doc comment of `set-operator-key-path`
//! sat on `restore-backup` in the command enum. The help is read from the compiled binary, as an
//! operator reads it.

use std::process::Command;

/// The help printed for `args`.
fn help(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .output()
        .expect("the prro binary must start");
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The description beside `name` in a list of commands (its first line; empty when it has none).
fn listed(list: &str, name: &str) -> String {
    list.lines()
        .find_map(|line| {
            let rest = line.trim_start().strip_prefix(name)?;
            (rest.is_empty() || rest.starts_with(' ')).then(|| rest.trim().to_string())
        })
        .unwrap_or_else(|| panic!("no {name} in the list:\n{list}"))
}

const RESTORE: &str = "Put the databases back from snapshots";
const KEY_PATH: &str = "Point an operator at the place its key file now lives";

#[test]
fn restore_backup_and_set_operator_key_path_each_carry_their_own_description() {
    let list = help(&["admin", "--help"]);
    let restore = listed(&list, "restore-backup");
    assert!(restore.starts_with(RESTORE), "restore-backup: {restore:?}");
    let key_path = listed(&list, "set-operator-key-path");
    assert!(
        key_path.starts_with(KEY_PATH),
        "set-operator-key-path: {key_path:?}"
    );

    // Each command's own help: its text, and not the other's.
    let restore = help(&["admin", "restore-backup", "--help"]);
    assert!(restore.contains(RESTORE), "{restore}");
    assert!(!restore.contains("Point an operator"), "{restore}");
    let key_path = help(&["admin", "set-operator-key-path", "--help"]);
    assert!(key_path.contains(KEY_PATH), "{key_path}");
    assert!(!key_path.contains("Put the databases back"), "{key_path}");
}

const EXCISE_SALE: &str = "A register's \"sale of excisable goods is allowed\" setting";

/// Operator decision 2026-12-16: `set-excise-sale` is listed with its own description, and its
/// own help says when to turn it on and what `--allowed` takes (read with the help's line
/// wrapping undone).
#[test]
fn set_excise_sale_carries_its_own_description() {
    let list = help(&["admin", "--help"]);
    let listed_text = listed(&list, "set-excise-sale");
    assert!(
        listed_text.starts_with("A register's \"sale of excisable goods"),
        "set-excise-sale: {listed_text:?}"
    );
    let own = help(&["admin", "set-excise-sale", "--help"])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(own.contains(EXCISE_SALE), "{own}");
    assert!(own.contains("wine without added spirit"), "{own}");
    assert!(own.contains("--allowed <ALLOWED>"), "{own}");
    assert!(own.contains("--whole-bottles <WHOLE_BOTTLES>"), "{own}");
    assert!(own.contains("poured by the portion"), "{own}");

    // Neither setting given: a usage error before anything is opened.
    let out = Command::new(env!("CARGO_BIN_EXE_prro"))
        .args([
            "admin",
            "set-excise-sale",
            "--config",
            "/nonexistent/prro.toml",
            "--fn",
            "4000000001",
        ])
        .output()
        .expect("the prro binary must start");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--allowed") && stderr.contains("--whole-bottles"),
        "{stderr}"
    );
    assert!(own.contains("`yes` or `no`"), "{own}");
    assert!(!own.contains("cash in the drawer"), "{own}");
}
