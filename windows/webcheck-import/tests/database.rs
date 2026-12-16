//! What is read of WebCheck: ONE file, `<WebCheck>\DB\<register>.db`, read-only and immutable,
//! ONE statement — and the refusals before the gateway is ever called.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use common::*;
use prro_webcheck_import::database::{database_path, immutable_uri, OPERATORS_QUERY};

fn mtime(p: &Path) -> SystemTime {
    std::fs::metadata(p).unwrap().modified().unwrap()
}

// Used by the access-time test, which is unix-only: on Windows these two are compiled but not
// called.
#[cfg_attr(not(unix), allow(dead_code))]
fn atime(p: &Path) -> SystemTime {
    std::fs::metadata(p).unwrap().accessed().unwrap()
}

/// Set a file's access time far into the past (2001), its content and mtime untouched.
#[cfg_attr(not(unix), allow(dead_code))]
fn age(p: &Path) -> SystemTime {
    let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    std::fs::File::open(p)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_accessed(t))
        .unwrap();
    assert_eq!(atime(p), t);
    t
}

fn database(pc: &Pc, register: &str) -> PathBuf {
    database_path(&pc.webcheck(), register)
}

#[test]
fn the_one_statement_reads_four_columns_of_operators_only() {
    assert_eq!(
        OPERATORS_QUERY,
        "SELECT OPERATORNAME, KEYPATH, KEYPASS, INN FROM OPERATORS"
    );
}

#[test]
fn the_webcheck_database_is_left_byte_for_byte_as_it_was_with_nothing_beside_it() {
    let pc = Pc::new();
    pc.two_cashiers();
    let db = database(&pc, WC);
    let bytes = std::fs::read(&db).unwrap();
    let modified = mtime(&db);
    let folder = file_names(&pc.webcheck().join("DB"));
    assert_eq!(folder, vec![format!("{WC}.db")]);

    let r = run_with(&pc.request(WC), &mut FakeGateway::default());

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert_eq!(std::fs::read(&db).unwrap(), bytes);
    assert_eq!(mtime(&db), modified);
    // No -journal, -wal or -shm appeared beside it.
    assert_eq!(file_names(&pc.webcheck().join("DB")), folder);
    assert_eq!(file_names(&pc.webcheck()), vec!["DB"]);
}

/// WebCheck may be running, even in the middle of a write: the import reads past its lock
/// (immutable — no locking at all) and does not wait for it.
#[test]
fn webcheck_holding_its_database_locked_does_not_stop_the_import() {
    let pc = Pc::new();
    pc.two_cashiers();
    // WebCheck, as it were, writing: an EXCLUSIVE lock on its database.
    let webcheck = rusqlite::Connection::open(database(&pc, WC)).unwrap();
    webcheck.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let started = std::time::Instant::now();

    let r = run_with(&pc.request(WC), &mut FakeGateway::default());

    let took = started.elapsed();
    webcheck.execute_batch("ROLLBACK").unwrap();
    drop(webcheck);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    r.line("imported 2, already on the gateway 0, skipped 0, left out 0");
    assert!(
        took < Duration::from_secs(4),
        "the import waited for WebCheck's lock: {took:?}"
    );
}

/// Proof by the file's access time: the filesystem records a read (the control: the database
/// imported from is read, its access time moves), and the other register's database — and the
/// register's own test-mode database `<register>_TS.db` — are not read (their access times stay).
/// Unix only, on a filesystem that records reads (ext4 `relatime` does; a tmpfs mounted
/// `noatime` does not — the control says so): Windows does not keep access times reliably.
#[cfg(unix)]
#[test]
fn importing_one_register_leaves_the_other_databases_unopened() {
    let pc = Pc::new();
    pc.two_cashiers();
    write_register(
        &pc.webcheck(),
        WC_OTHER,
        &[Row::new(OLENA_NAME, &pc.key("olena.jks"), OLENA_PW, OLENA)],
    );
    let test_mode = write_database(
        &pc.webcheck(),
        &format!("{WC}_TS.db"),
        &[Row::new(OLENA_NAME, &pc.key("olena.jks"), OLENA_PW, OLENA)],
    );
    let other = database(&pc, WC_OTHER);
    let other_bytes = std::fs::read(&other).unwrap();
    let other_modified = mtime(&other);
    let aged = age(&other);
    let aged_test_mode = age(&test_mode);
    let control = age(&database(&pc, WC));
    let mut gateway = FakeGateway::default();

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(
        atime(&database(&pc, WC)) > control,
        "control: reading a database moves its access time on this filesystem: {:?}",
        atime(&database(&pc, WC))
    );
    assert_eq!(
        atime(&other),
        aged,
        "the other register's database was opened"
    );
    assert_eq!(
        atime(&test_mode),
        aged_test_mode,
        "the test-mode database was opened"
    );
    assert_eq!(mtime(&other), other_modified);
    assert_eq!(std::fs::read(&other).unwrap(), other_bytes);
    assert_eq!(gateway.asked(), vec![IVAN, PETRO], "only this register's");
}

// ── refusals: the gateway is never called ──────────────────────────────────────────────────

#[test]
fn a_register_number_that_is_not_digits_is_refused() {
    let pc = Pc::new();
    pc.two_cashiers();
    let mut gateway = FakeGateway::default();
    for bad in [format!("{WC}_TS"), format!("../DB/{WC}"), String::new()] {
        let r = run_with(&pc.request(&bad), &mut gateway);
        assert_eq!(r.code, 64, "{bad:?}: {}{}", r.out, r.err);
        assert!(
            r.err
                .contains("--webcheck-fn must be the register's number in WebCheck, digits only"),
            "{}",
            r.err
        );
        assert!(r.out.is_empty());
    }
    assert!(gateway.calls.is_empty());
}

#[test]
fn a_missing_database_is_refused_by_its_register_without_listing_the_folder() {
    let pc = Pc::new();
    // Another register's database is there; the one asked for is not.
    write_register(
        &pc.webcheck(),
        WC_OTHER,
        &[Row::new(OLENA_NAME, &pc.key("olena.jks"), OLENA_PW, OLENA)],
    );
    let mut gateway = FakeGateway::default();

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 66, "{}{}", r.out, r.err);
    assert!(
        r.err.contains(&format!(
            "WebCheck has no database of register {WC} in {} (no {WC}.db there",
            pc.webcheck().join("DB").display()
        )),
        "{}",
        r.err
    );
    // The trap of 2026-12-15, named — without looking whether that file is there.
    assert!(
        r.err.contains(&format!(
            "A register in TEST mode in WebCheck keeps its working data in {WC}_TS.db, which \
             this tool does not read"
        )),
        "{}",
        r.err
    );
    assert!(
        !r.err.contains(WC_OTHER),
        "no other register is named: {}",
        r.err
    );
    assert!(r.out.is_empty());
    assert!(gateway.calls.is_empty());
}

#[test]
fn a_database_without_webchecks_operators_table_is_refused() {
    let pc = Pc::new();
    write_foreign_database(&pc.webcheck(), WC);
    let mut gateway = FakeGateway::default();

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 65, "{}{}", r.out, r.err);
    assert!(
        r.err.contains(&format!(
            "the WebCheck database of register {WC} has no OPERATORS table"
        )),
        "{}",
        r.err
    );
    assert!(gateway.calls.is_empty());
}

#[test]
fn a_file_that_is_no_database_is_refused_as_unreadable() {
    let pc = Pc::new();
    std::fs::create_dir_all(pc.webcheck().join("DB")).unwrap();
    std::fs::write(database(&pc, WC), vec![0x5Au8; 4096]).unwrap();
    let mut gateway = FakeGateway::default();

    let r = run_with(&pc.request(WC), &mut gateway);

    assert_eq!(r.code, 65, "{}{}", r.out, r.err);
    assert!(
        r.err.contains(&format!(
            "the WebCheck database of register {WC} could not be read ("
        )),
        "{}",
        r.err
    );
    assert!(gateway.calls.is_empty());
}

#[test]
fn the_database_is_opened_by_a_read_only_immutable_uri() {
    assert_eq!(
        immutable_uri(Path::new("/var/x y/Мої/3000123456.db")).as_deref(),
        Some("file:///var/x%20y/%D0%9C%D0%BE%D1%97/3000123456.db?mode=ro&immutable=1")
    );
    assert_eq!(
        immutable_uri(Path::new("C:\\Users\\Каса\\WebCheck\\DB\\3000123456.db")).as_deref(),
        Some(
            "file:///C:/Users/%D0%9A%D0%B0%D1%81%D0%B0/WebCheck/DB/3000123456.db?mode=ro&immutable=1"
        )
    );
    // `?` and `#` and `%` of a folder name cannot end the path early.
    assert_eq!(
        immutable_uri(Path::new("/a?b#c%d/x.db")).as_deref(),
        Some("file:///a%3Fb%23c%25d/x.db?mode=ro&immutable=1")
    );
}

#[test]
fn a_folder_with_spaces_and_cyrillic_is_read() {
    let pc = Pc::new();
    let webcheck = pc.dir.path().join("Мої документи").join("WebCheck");
    write_register(
        &webcheck,
        WC,
        &[Row::new(IVAN_NAME, &pc.key("ivan.jks"), IVAN_PW, IVAN)],
    );
    let mut req = pc.request(WC);
    req.webcheck_dir = webcheck;

    let r = run_with(&req, &mut FakeGateway::default());

    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    r.line("imported 1, already on the gateway 0, skipped 0, left out 0");
}
