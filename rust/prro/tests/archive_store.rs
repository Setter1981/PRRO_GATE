//! Archive slice S1 — the archive store and its one generic entrance.
//!
//! `prro admin archive-import` (dry run, real run, the same file again, a cut-off run that
//! resumes, the same document in another file), `archive-find`, `archive-export`, the
//! snapshot after an import and `restore-backup --archive`, the anchor against the adoption
//! record, every refusal with its stable code (nothing archived), a missing or unreadable
//! archive that never stops the gateway, and the structural pin that nothing the service runs
//! references the archive. Invented data only (`archive_common`).

mod archive_common;

use std::path::{Path, PathBuf};

use archive_common::*;
use prro::archive::cli::{doctor_line, export_command, find_command, import_command};
use prro::archive::import::{import, Anchor, ImportOptions, Outcome, Report};
use prro::archive::store::{self, Query, ReadOpen};
use prro_archive_contract::{Kind, Record, Status, Trailer};
use sqlx::SqlitePool;

struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    config: PathBuf,
    db: PathBuf,
    archive: PathBuf,
    backups: PathBuf,
}

fn env_with(extra: &str) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let db = root.join("gw.db");
    let backups = root.join("backups");
    let p = |p: &Path| p.display().to_string().replace('\\', "/");
    let toml = format!(
        r#"
app_name = "prro"
version  = "0.1.0"

[database]
db_path = "{db}"
secure_db_path = "{db}_secure"

[admin_ui]
enabled = false
listen  = "127.0.0.1:8445"

[backup]
dir = "{backups}"

{extra}
"#,
        db = p(&db),
        backups = p(&backups),
    );
    let config = root.join("gw.toml");
    std::fs::write(&config, toml).unwrap();
    Env {
        // The default place: beside the main database.
        archive: root.join("gw-archive.db"),
        _dir: dir,
        root,
        config,
        db,
        backups,
    }
}

fn env() -> Env {
    env_with("")
}

async fn main_pool(env: &Env) -> SqlitePool {
    prro::db::open_pool(&env.db).await.unwrap()
}

async fn run(env: &Env, main: &SqlitePool, file: &Path) -> Report {
    import(Some(main), &env.archive, file, &ImportOptions::new(false)).await
}

fn refused(report: &Report) -> &'static str {
    match &report.outcome {
        Outcome::Refused(r) => r.code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

async fn archive_pool(env: &Env) -> SqlitePool {
    match store::open_for_reading(&env.archive).await.unwrap() {
        ReadOpen::Open { pool, .. } => pool,
        ReadOpen::Absent => panic!("no archive at {}", env.archive.display()),
    }
}

async fn archived(env: &Env) -> i64 {
    let pool = archive_pool(env).await;
    let n = sqlx::query_scalar("SELECT COUNT(*) FROM archive_documents")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    n
}

async fn archive_events(main: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT event_type FROM audit_log WHERE entity_type = 'archive' ORDER BY audit_id",
    )
    .fetch_all(main)
    .await
    .unwrap()
}

/// A refused real run archived nothing: there is no archive at all, and it was audited.
async fn assert_refused_and_nothing_archived(env: &Env, main: &SqlitePool, report: &Report) {
    assert!(
        !env.archive.exists(),
        "a refused import must not even create the archive"
    );
    assert_eq!(
        archive_events(main).await,
        vec!["ARCHIVE_IMPORT_REFUSED".to_string()],
        "a refused real run is audited once ({:?})",
        report.outcome
    );
}

fn snapshots(env: &Env) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(&env.backups)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("archive-"))
                })
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

// ─── The entrance ────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn imports_finds_and_exports_the_history() {
    let env = env();
    let _main = main_pool(&env).await;
    let fixture = history();
    let file = fixture.write(&env.root, "history.prro-archive.gz");

    let out = import_command(&env.config, &file, false).await;
    assert_eq!(out.code, 0, "{:#?}", out.lines);
    let has = |prefix: &str| out.lines.iter().any(|l| l.starts_with(prefix));
    assert!(
        has("result: IMPORTED — run 1, 19 documents added"),
        "{:#?}",
        out.lines
    );
    assert!(
        has("anchor: not anchored (no adoption record here)"),
        "{:#?}",
        out.lines
    );
    assert!(has("chain: starts after 1111"), "{:#?}", out.lines);
    assert!(has("snapshot: "), "{:#?}", out.lines);
    // Counts and hashes only: no document content, no tax number.
    for line in &out.lines {
        assert!(
            !line.contains("Invented item") && !line.contains("1234567890"),
            "{line}"
        );
    }

    // Every document stored exactly as given, with the facts re-read from it.
    let pool = archive_pool(&env).await;
    assert_eq!(archived(&env).await, 19);
    type Stored = (
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        String,
        Option<String>,
        String,
        String,
    );
    for r in &fixture.records {
        let (signed, xml, answer, status, fiscal_id, kind, source): Stored = sqlx::query_as(
            "SELECT signed_bytes, xml_bytes, answer_bytes, status, fiscal_id, kind, \
             source_program FROM archive_documents WHERE content_sha256 = ?",
        )
        .bind(&hash_of(r)[..])
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(signed, Some(signed_of(r)));
        assert_eq!(xml, None, "only the signed original was given");
        assert_eq!(answer, answer_of(r));
        assert_eq!(status, r.status.as_str());
        assert_eq!(fiscal_id, r.fiscal_id);
        assert_eq!(kind, r.kind.as_str());
        assert_eq!(source, SOURCE_PROGRAM);
    }
    let (gaps, completed): (i64, Option<String>) =
        sqlx::query_as("SELECT gap_count, completed_at FROM archive_import_runs WHERE run_id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(gaps, 0);
    assert!(completed.is_some());
    pool.close().await;

    let main = main_pool(&env).await;
    assert_eq!(archive_events(&main).await, vec!["ARCHIVE_IMPORTED"]);
    let snaps = snapshots(&env);
    assert_eq!(snaps.len(), 1, "one snapshot after the import");
    assert_eq!(
        prro::archive::cli::check_restore_snapshot(&snaps[0]).await,
        Ok(1)
    );

    // Find: by fiscal number, by day, by kind.
    let sale = &fixture.records[1];
    let one = find_command(
        &env.config,
        REGISTER,
        Query::FiscalId(sale.fiscal_id.clone().unwrap()),
        None,
    )
    .await;
    assert_eq!(one.code, 0);
    assert_eq!(one.lines[1], "found 1 documents of register 8000000001");
    assert!(
        one.lines[2].contains(&sale.content_sha256),
        "{:?}",
        one.lines
    );
    let day2 = find_command(
        &env.config,
        REGISTER,
        Query::Days {
            from: "2026-11-03".into(),
            to: "2026-11-03".into(),
        },
        None,
    )
    .await;
    assert_eq!(day2.lines[1], "found 8 documents of register 8000000001");
    let zs = find_command(
        &env.config,
        REGISTER,
        Query::Days {
            from: "2026-11-02".into(),
            to: "2026-11-04".into(),
        },
        Some("z_report"),
    )
    .await;
    assert_eq!(zs.lines[1], "found 3 documents of register 8000000001");

    // Export day 1: the signed originals, their XML, the Z's answer.
    let out_dir = env.root.join("export");
    let day1 = Query::Days {
        from: "2026-11-02".into(),
        to: "2026-11-02".into(),
    };
    let exported = export_command(&env.config, REGISTER, day1.clone(), None, &out_dir).await;
    assert_eq!(exported.code, 0, "{:#?}", exported.lines);
    assert_eq!(
        exported.lines.last().map(String::as_str),
        Some("exported 6 documents: 13 files")
    );
    let files: Vec<PathBuf> = std::fs::read_dir(&out_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(
        files.len(),
        6 * 2 + 1,
        "6 documents (.p7s + .xml), one answer"
    );
    let z = &fixture.records[5];
    let find = |ext: &str| {
        files
            .iter()
            .find(|p| {
                let n = p.file_name().unwrap().to_string_lossy().into_owned();
                n.contains("_Z_REPORT_")
                    && n.ends_with(ext)
                    && (ext != ".p7s" || !n.ends_with(".answer.p7s"))
            })
            .unwrap_or_else(|| panic!("no Z {ext} in {files:?}"))
            .clone()
    };
    assert_eq!(std::fs::read(find(".p7s")).unwrap(), signed_of(z));
    assert_eq!(std::fs::read(find(".xml")).unwrap(), xml_of(z));
    assert_eq!(
        Some(std::fs::read(find(".answer.p7s")).unwrap()),
        answer_of(z)
    );

    // Again into the same place: refused before anything is written.
    let again = export_command(&env.config, REGISTER, day1, None, &out_dir).await;
    assert_eq!(again.code, 73, "{:#?}", again.lines);
    assert!(again.lines[0].starts_with("REFUSED EXPORT_TARGET_EXISTS"));
    assert_eq!(std::fs::read_dir(&out_dir).unwrap().count(), 13);
}

#[tokio::test]
async fn an_exported_file_is_named_by_register_time_kind_and_fiscal_number() {
    let env = env();
    main_pool(&env).await.close().await;
    let mut records = history().records;
    // A fiscal number with characters a file name keeps (letters, digits, `.`, `-`) and
    // characters it does not (`:`, `+`).
    records[1].fiscal_id = Some("TEST-1.2:3+x".into());
    let file = Fixture::of(records).write(&env.root, "history.gz");
    assert_eq!(import_command(&env.config, &file, false).await.code, 0);
    let out_dir = env.root.join("export");
    let one = Query::FiscalId("TEST-1.2:3+x".into());
    let exported = export_command(&env.config, REGISTER, one, None, &out_dir).await;
    assert_eq!(exported.code, 0, "{:#?}", exported.lines);
    let mut names: Vec<String> = std::fs::read_dir(&out_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "8000000001_20261102091000_SALE_TEST-1.2_3_x_d2.p7s".to_string(),
            "8000000001_20261102091000_SALE_TEST-1.2_3_x_d2.xml".to_string(),
        ]
    );
}

/// The words of a dry run: the file, its format and its source program as shown — no control
/// characters — and at most fifty gaps listed.
#[tokio::test]
async fn a_report_shows_the_file_its_format_and_the_first_fifty_gaps() {
    let env = env();
    let mut fixture = history();
    fixture.header.source_program = "invented\u{1b}[31m program 3.1".into();
    let file = fixture.write(&env.root, "shown.gz");
    let out = import_command(&env.config, &file, true).await;
    assert_eq!(out.code, 0, "{:#?}", out.lines);
    let bytes = std::fs::read(&file).unwrap();
    assert_eq!(
        out.lines[..2],
        [
            format!(
                "file: shown.gz ({} bytes, sha256 {})",
                bytes.len(),
                prro_archive_contract::sha256_hex(&bytes)
            ),
            "format: prro-archive/1 written by prro-archive-fixtures 1; source program: \
             invented[31m program 3.1"
                .to_string()
        ]
    );

    // A sale every second dropped: each kept one names a document the file lacks.
    let gaps_listed = |gaps: usize| {
        let mut b = ChainBuilder::new(REGISTER, Some(BEFORE_THE_FILE));
        b.shift_open("2026-11-02T08:00:00");
        for i in 0..(2 * gaps) as u32 {
            let at = format!("2026-11-02T{:02}:{:02}:00", 9 + i / 60, i % 60);
            b.doc(Kind::Sale, &at, 100);
        }
        let kept: Vec<Record> = b.records.into_iter().step_by(2).collect();
        let file = Fixture::of(kept).write(&env.root, &format!("gaps-{gaps}.gz"));
        let config = env.config.clone();
        async move {
            let out = import_command(&config, &file, true).await;
            assert_eq!(out.code, 0, "{:#?}", out.lines);
            let gap_lines = out
                .lines
                .iter()
                .filter(|l| l.starts_with("  gap at line "))
                .count();
            let more: Vec<String> = out
                .lines
                .iter()
                .filter(|l| l.starts_with("  … "))
                .cloned()
                .collect();
            (gap_lines, more)
        }
    };
    assert_eq!(gaps_listed(50).await, (50, vec![]));
    assert_eq!(
        gaps_listed(51).await,
        (50, vec!["  … 1 more gaps".to_string()])
    );
}

#[tokio::test]
async fn every_outcome_has_its_exit_code() {
    let env = env();
    // A file that cannot be read.
    let out = import_command(&env.config, &env.root.join("absent.gz"), true).await;
    assert_eq!(out.code, 66, "{:#?}", out.lines);
    assert!(
        out.lines
            .last()
            .unwrap()
            .starts_with("result: REFUSED FILE_UNREADABLE"),
        "{:#?}",
        out.lines
    );
    // An import cut off: run it again to resume.
    main_pool(&env).await.close().await;
    let file = history().write(&env.root, "history.gz");
    let mut cut = ImportOptions::new(false);
    cut.batch_size = 5;
    cut.stop_after_batches = Some(1);
    let out = prro::archive::cli::import_command_with(&env.config, &file, cut).await;
    assert_eq!(out.code, 75, "{:#?}", out.lines);
    assert_eq!(
        out.lines.last().map(String::as_str),
        Some(
            "result: INTERRUPTED — run 1 stopped after 5 documents; run the import again to \
             resume"
        )
    );
}

#[tokio::test]
async fn a_dry_run_reports_everything_and_writes_nothing() {
    let env = env();
    let file = history().write(&env.root, "history.gz");

    // On a gateway that never started: not even the main database is created.
    let out = import_command(&env.config, &file, true).await;
    assert_eq!(out.code, 0, "{:#?}", out.lines);
    assert_eq!(
        out.lines.last().unwrap(),
        "result: WOULD IMPORT (dry run: nothing was written)"
    );
    assert!(out
        .lines
        .iter()
        .any(|l| l.ends_with("holds 0 of these already (skipped), would add 19")));
    assert!(!env.archive.exists());
    assert!(!env.db.exists());
    assert!(!env.backups.exists());

    // A real run needs the gateway's main database (it never creates or migrates it).
    let out = import_command(&env.config, &file, false).await;
    assert_eq!(out.code, 74, "{:#?}", out.lines);
    assert!(
        out.lines[0].starts_with("REFUSED MAIN_DATABASE"),
        "{:#?}",
        out.lines
    );
    assert!(!env.archive.exists());
    assert!(!env.db.exists());

    // With a main database: still nothing written, not even an audit row.
    let main = main_pool(&env).await;
    let out = import_command(&env.config, &file, true).await;
    assert_eq!(out.code, 0);
    assert!(!env.archive.exists());
    assert!(archive_events(&main).await.is_empty());

    // A dry run says what a refused real run would.
    let mut records = history().records;
    records.swap(1, 2);
    let bad = Fixture::of(records).write(&env.root, "swapped.gz");
    let out = import_command(&env.config, &bad, true).await;
    assert_eq!(out.code, 64);
    assert!(
        out.lines
            .last()
            .unwrap()
            .starts_with("result: REFUSED OUT_OF_ORDER at line 3"),
        "{:#?}",
        out.lines
    );
    assert!(!env.archive.exists());
    assert!(archive_events(&main).await.is_empty());
}

#[tokio::test]
async fn the_same_file_again_changes_nothing() {
    let env = env();
    let main = main_pool(&env).await;
    let file = history().write(&env.root, "history.gz");
    let first = run(&env, &main, &file).await;
    assert!(
        matches!(first.outcome, Outcome::Imported { added: 19, .. }),
        "{:?}",
        first.outcome
    );
    let again = run(&env, &main, &file).await;
    assert!(
        matches!(again.outcome, Outcome::AlreadyImported { run_id: 1, .. }),
        "{:?}",
        again.outcome
    );
    assert_eq!(archived(&env).await, 19);
    let pool = archive_pool(&env).await;
    let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM archive_import_runs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(runs, 1);
    assert_eq!(
        archive_events(&main).await,
        vec!["ARCHIVE_IMPORTED", "ARCHIVE_IMPORT_ALREADY_DONE"]
    );
    // The archive is append-only.
    let update = sqlx::query("UPDATE archive_documents SET status = 'VOIDED'")
        .execute(&pool)
        .await;
    assert!(update.is_err(), "archived documents cannot be changed");
    let delete = sqlx::query("DELETE FROM archive_documents")
        .execute(&pool)
        .await;
    assert!(delete.is_err(), "archived documents cannot be deleted");
}

#[tokio::test]
async fn a_cut_off_import_resumes() {
    let env = env();
    let main = main_pool(&env).await;
    let file = history().write(&env.root, "history.gz");
    let mut cut = ImportOptions::new(false);
    cut.batch_size = 5;
    cut.stop_after_batches = Some(2);
    let first = import(Some(&main), &env.archive, &file, &cut).await;
    assert_eq!(
        first.outcome,
        Outcome::Interrupted {
            run_id: 1,
            added: 10
        }
    );
    assert_eq!(archived(&env).await, 10);
    let cfg =
        prro::config::AppConfig::from_toml(&std::fs::read_to_string(&env.config).unwrap()).unwrap();
    assert!(
        doctor_line(&cfg).await.contains("1 import(s) cut off"),
        "{}",
        doctor_line(&cfg).await
    );

    let resumed = run(&env, &main, &file).await;
    assert_eq!(
        resumed.outcome,
        Outcome::Imported {
            run_id: 1,
            added: 9,
            resumed: true
        }
    );
    assert_eq!(archived(&env).await, 19);
    let pool = archive_pool(&env).await;
    let (runs, added, already, completed): (i64, i64, i64, Option<String>) = sqlx::query_as(
        "SELECT COUNT(*), MAX(added_count), MAX(already_count), MAX(completed_at) \
         FROM archive_import_runs",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((runs, added, already), (1, 19, 0));
    assert!(completed.is_some());
}

#[tokio::test]
async fn the_same_document_in_another_file_is_skipped() {
    let env = env();
    let main = main_pool(&env).await;
    let all = history().records;
    let part = Fixture::of(all[..10].to_vec()).write(&env.root, "part.gz");
    assert!(matches!(
        run(&env, &main, &part).await.outcome,
        Outcome::Imported { added: 10, .. }
    ));
    let whole = history().write(&env.root, "whole.gz");
    let report = run(&env, &main, &whole).await;
    assert!(
        matches!(
            report.outcome,
            Outcome::Imported {
                run_id: 2,
                added: 9,
                ..
            }
        ),
        "{:?}",
        report.outcome
    );
    let plan = report.plan.as_ref().unwrap();
    assert_eq!((plan.already, plan.to_add), (10, 9));
    assert!(
        prro::archive::cli::report_lines(&report, false)
            .iter()
            .any(|l| l.ends_with("holds 10 of these already (skipped), adds 9")),
        "{:#?}",
        prro::archive::cli::report_lines(&report, false)
    );
    assert_eq!(archived(&env).await, 19);
    let pool = archive_pool(&env).await;
    let already: i64 =
        sqlx::query_scalar("SELECT already_count FROM archive_import_runs WHERE run_id = 2")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        already, 10,
        "the run records the documents another run archived"
    );
}

// ─── Refusals: each a stable code, nothing archived ──────────────────────────────────────

#[tokio::test]
async fn a_flipped_byte_in_a_document_is_refused() {
    let env = env();
    let main = main_pool(&env).await;
    let mut records = history().records;
    records[1] = with_flipped_byte(&records[1], b"Invented item");
    let file = Fixture::of(records).write(&env.root, "flipped.gz");
    let report = run(&env, &main, &file).await;
    assert_eq!(refused(&report), "CONTENT_HASH_MISMATCH");
    assert_refused_and_nothing_archived(&env, &main, &report).await;
}

#[tokio::test]
async fn two_records_swapped_are_refused() {
    let env = env();
    let main = main_pool(&env).await;
    let mut records = history().records;
    records.swap(1, 2);
    let file = Fixture::of(records).write(&env.root, "swapped.gz");
    let report = run(&env, &main, &file).await;
    assert_eq!(refused(&report), "OUT_OF_ORDER");
    assert_refused_and_nothing_archived(&env, &main, &report).await;
}

#[tokio::test]
async fn a_dropped_record_is_imported_with_its_gap_flagged() {
    let env = env();
    let main = main_pool(&env).await;
    let mut records = history().records;
    let dropped = records.remove(7);
    let file = Fixture::of(records).write(&env.root, "gap.gz");
    let report = run(&env, &main, &file).await;
    assert!(
        matches!(report.outcome, Outcome::Imported { added: 18, .. }),
        "{:?}",
        report.outcome
    );
    let plan = report.plan.as_ref().unwrap();
    assert_eq!(plan.chain.gaps.len(), 1, "the gap is counted");
    let lines = prro::archive::cli::report_lines(&report, false);
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("  gap at line 9: MISSING — names ")
                && l.contains(&dropped.content_sha256)),
        "the gap is shown: {lines:#?}"
    );
    let pool = archive_pool(&env).await;
    let gaps: Vec<(i64, String, Vec<u8>)> =
        sqlx::query_as("SELECT file_line, kind, names_sha256 FROM archive_gaps")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        gaps,
        vec![(9, "MISSING".to_string(), hash_of(&dropped).to_vec())]
    );
    let count: i64 = sqlx::query_scalar("SELECT gap_count FROM archive_import_runs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1, "the gap is stored with the run");
}

#[tokio::test]
async fn a_document_of_another_register_is_refused() {
    let env = env();
    let main = main_pool(&env).await;
    let mut records = history().records;
    let mut foreign = sale_of(
        OTHER_REGISTER,
        Some(hash_of(&records[1])),
        "2026-11-02T10:20:00",
    );
    foreign.register_fn = REGISTER.into();
    foreign.fiscal_id = Some("TEST-9001".into());
    records[2] = foreign;
    let file = Fixture::of(records).write(&env.root, "foreign.gz");
    let report = run(&env, &main, &file).await;
    assert_eq!(refused(&report), "WRONG_REGISTER");
    assert_refused_and_nothing_archived(&env, &main, &report).await;
}

#[tokio::test]
async fn signed_content_that_is_not_the_xml_is_refused() {
    let env = env();
    let main = main_pool(&env).await;
    let mut records = history().records;
    let other_xml = xml_of(&records[2]);
    records[1].content.xml_b64 = Some(prro_archive_contract::b64_encode(&other_xml));
    let file = Fixture::of(records).write(&env.root, "mismatch.gz");
    let report = run(&env, &main, &file).await;
    assert_eq!(refused(&report), "SIGNED_CONTENT_MISMATCH");
    assert_refused_and_nothing_archived(&env, &main, &report).await;
}

#[tokio::test]
async fn one_fiscal_number_on_two_documents_in_a_file_is_refused() {
    let env = env();
    let main = main_pool(&env).await;
    let mut records = history().records;
    records[2].fiscal_id = records[1].fiscal_id.clone();
    let id = records[1].fiscal_id.clone().unwrap();
    let file = Fixture::of(records).write(&env.root, "dup.gz");
    let report = run(&env, &main, &file).await;
    assert_eq!(refused(&report), "DUPLICATE_FISCAL_ID_IN_FILE");
    // The fiscal number is shown, as given (printable, bounded).
    match &report.outcome {
        Outcome::Refused(r) => assert_eq!(
            r.detail,
            format!("fiscal number {id} names two different documents (lines 3 and 4)")
        ),
        other => panic!("{other:?}"),
    }
    assert_refused_and_nothing_archived(&env, &main, &report).await;
}

#[tokio::test]
async fn an_archived_fiscal_number_on_another_document_is_refused() {
    let env = env();
    let main = main_pool(&env).await;
    let history = history();
    let file = history.write(&env.root, "history.gz");
    assert!(matches!(
        run(&env, &main, &file).await.outcome,
        Outcome::Imported { .. }
    ));
    // Another document that claims a fiscal number the archive holds for a different one.
    let mut b = ChainBuilder::new(REGISTER, None);
    b.shift_open("2026-11-05T08:00:00");
    let mut late = b.records;
    late[0].fiscal_id = history.records[1].fiscal_id.clone();
    let second = Fixture::of(late).write(&env.root, "late.gz");
    let report = run(&env, &main, &second).await;
    assert_eq!(refused(&report), "FISCAL_ID_CONFLICT");
    assert_eq!(archived(&env).await, 19, "nothing more archived");
}

#[tokio::test]
async fn a_truncated_file_is_refused() {
    let env = env();
    let main = main_pool(&env).await;
    let gz = history().gz();
    let path = env.root.join("cut.gz");
    std::fs::write(&path, &gz[..gz.len() * 2 / 3]).unwrap();
    let report = run(&env, &main, &path).await;
    assert_eq!(refused(&report), "TRUNCATED");
    assert_refused_and_nothing_archived(&env, &main, &report).await;
}

#[tokio::test]
async fn a_bad_trailer_is_refused() {
    let env = env();
    let main = main_pool(&env).await;
    let fixture = history();
    let jsonl = raw_jsonl(
        &fixture.header,
        &fixture.records,
        Some(Trailer {
            record_count: fixture.records.len() as u64,
            lines_sha256: "ab".repeat(32),
        }),
    );
    let path = env.root.join("trailer.gz");
    std::fs::write(&path, gzip(&jsonl)).unwrap();
    let report = run(&env, &main, &path).await;
    assert_eq!(refused(&report), "TRAILER_MISMATCH");
    assert_refused_and_nothing_archived(&env, &main, &report).await;
}

#[tokio::test]
async fn an_unknown_schema_version_is_refused() {
    let env = env();
    let main = main_pool(&env).await;
    let fixture = history();
    let mut header = fixture.header.clone();
    header.schema_version = "prro-archive/2".into();
    let path = env.root.join("v2.gz");
    std::fs::write(&path, gzip(&raw_jsonl(&header, &fixture.records, None))).unwrap();
    let report = run(&env, &main, &path).await;
    assert_eq!(refused(&report), "UNKNOWN_SCHEMA_VERSION");
    assert_refused_and_nothing_archived(&env, &main, &report).await;
}

#[tokio::test]
async fn an_undelivered_offline_document_refuses_the_whole_file() {
    let env = env();
    let main = main_pool(&env).await;
    let mut records = history().records;
    assert!(records[9].issued_offline);
    records[9].status = Status::Undelivered;
    let file = Fixture::of(records).write(&env.root, "undelivered.gz");
    let report = run(&env, &main, &file).await;
    assert_eq!(refused(&report), "UNDELIVERED_RECORD");
    assert_refused_and_nothing_archived(&env, &main, &report).await;
}

#[tokio::test]
async fn a_claim_that_contradicts_its_document_is_refused() {
    let env = env();
    let main = main_pool(&env).await;
    let mut records = history().records;
    records[1].kind = Kind::Return;
    let file = Fixture::of(records).write(&env.root, "claim.gz");
    let report = run(&env, &main, &file).await;
    assert_eq!(refused(&report), "CLAIM_MISMATCH");
    assert_refused_and_nothing_archived(&env, &main, &report).await;
}

/// The last line of a dry run of `records` through the command, and its exit code.
async fn dry_run_result(env: &Env, records: Vec<Record>, name: &str) -> (i32, String) {
    let file = Fixture::of(records).write(&env.root, name);
    let out = import_command(&env.config, &file, true).await;
    (out.code, out.lines.last().cloned().unwrap_or_default())
}

#[tokio::test]
async fn every_claim_the_document_contradicts_is_refused_with_both_values() {
    let env = env();

    // A local number the document's <DAT DI> contradicts.
    let mut records = history().records;
    records[1].local_number = Some(99);
    assert_eq!(
        dry_run_result(&env, records, "local.gz").await,
        (
            64,
            "result: REFUSED CLAIM_MISMATCH at line 3: local_number: the record says 99, the \
             document says 1 — nothing was archived"
                .to_string()
        )
    );

    // A Z number the document's <Z NO> contradicts.
    let mut records = history().records;
    records[5].z_number = Some(7);
    assert_eq!(
        dry_run_result(&env, records, "z.gz").await,
        (
            64,
            "result: REFUSED CLAIM_MISMATCH at line 7: z_number: the record says 7, the \
             document says 1 — nothing was archived"
                .to_string()
        )
    );

    // A record that names nothing before it, while its document's <MAC> names its
    // predecessor.
    let mut records = history().records;
    let before = records[0].content_sha256.clone();
    records[1].previous_hash = None;
    assert_eq!(
        dry_run_result(&env, records, "previous.gz").await,
        (
            64,
            format!(
                "result: REFUSED PREVIOUS_HASH_MISMATCH at line 3: the record says none, the \
                 document's <MAC> names {before} — nothing was archived"
            )
        )
    );
    assert!(!env.archive.exists());
}

/// A sale in the state's format WITHOUT a local number (`<DAT DI>`) and without a total
/// (`<E SM>`), XML only, issued online at `at`.
fn sale_without_number_or_total(at: &str, ts: &str) -> Record {
    let xml = format!(
        r#"<RQ V="1"><DAT FN="{REGISTER}" TN="1" V="1" ZN="0"><C T="0"><P N="1" SM="100"></P></C><TS>{ts}</TS></DAT><MAC></MAC></RQ>"#
    );
    Record {
        register_fn: REGISTER.into(),
        kind: Kind::Sale,
        status: Status::Issued,
        issued_at: at.into(),
        fiscal_id: Some("TEST-7001".into()),
        issued_offline: false,
        offline_code: None,
        local_number: Some(5),
        z_number: None,
        total_kop: Some(100),
        content: prro_archive_contract::Content {
            signed_b64: None,
            xml_b64: Some(prro_archive_contract::b64_encode(xml.as_bytes())),
        },
        content_sha256: prro_archive_contract::sha256_hex(xml.as_bytes()),
        previous_hash: None,
        server_answer: Some(prro_archive_contract::ServerAnswer {
            kind: prro_archive_contract::AnswerKind::FiscalNumberOnly,
            data_b64: None,
        }),
        shift_ref: None,
        offline_session_ref: None,
        source_record_id: None,
        extras: None,
    }
}

#[tokio::test]
async fn claims_the_document_cannot_confirm_are_counted() {
    let env = env();
    let sale = sale_without_number_or_total("2026-11-05T10:00:00", "20261105100000");
    let file = Fixture::of(vec![sale]).write(&env.root, "unconfirmed.gz");
    let out = import_command(&env.config, &file, true).await;
    assert_eq!(out.code, 0, "{:#?}", out.lines);
    assert!(
        out.lines.iter().any(|l| l
            == "checks: trailer, content hashes, signed content = XML, every claim against its \
                document: OK (2 claims the documents could not confirm, not stored)"),
        "the local number and the total are counted as unconfirmed: {:#?}",
        out.lines
    );
}

#[tokio::test]
async fn a_dry_run_counts_every_kind_and_status() {
    let env = env();
    let file = history().write(&env.root, "history.gz");
    let out = import_command(&env.config, &file, true).await;
    assert_eq!(out.code, 0, "{:#?}", out.lines);
    for expected in [
        "records: 19 (SALE 8, RETURN 2, SERVICE 1, SHIFT_OPEN 3, Z_REPORT 3, OFFLINE_BEGIN 1, \
         OFFLINE_END 1); issued 18, voided 1, issued offline 4",
        "checks: trailer, content hashes, signed content = XML, every claim against its \
         document: OK (0 claims the documents could not confirm, not stored)",
    ] {
        assert!(
            out.lines.iter().any(|l| l == expected),
            "missing {expected:?} in {:#?}",
            out.lines
        );
    }
}

#[tokio::test]
async fn a_link_to_a_voided_record_is_flagged_as_such() {
    let env = env();
    let mut records = history().records;
    records.truncate(17);
    let voided = records[16].clone();
    assert_eq!(voided.status, Status::Voided);
    // A sale whose <MAC> names the voided record, not the issued one before it.
    let mut b = ChainBuilder::new(REGISTER, Some(hash_of(&voided)));
    b.doc(Kind::Sale, "2026-11-04T10:00:00", 800);
    let mut sale = b.records.remove(0);
    sale.fiscal_id = Some("TEST-7002".into());
    records.push(sale);
    let after = records[15].content_sha256.clone();
    let file = Fixture::of(records).write(&env.root, "voided-link.gz");
    let out = import_command(&env.config, &file, true).await;
    assert_eq!(out.code, 0, "{:#?}", out.lines);
    let expected = format!(
        "  gap at line 19: VOIDED_LINK — names {} (after {after})",
        voided.content_sha256
    );
    assert!(
        out.lines.iter().any(|l| *l == expected),
        "missing {expected:?} in {:#?}",
        out.lines
    );
}

#[tokio::test]
async fn a_file_changed_between_the_passes_gets_nothing_unchecked_archived() {
    let first = env();
    let main = main_pool(&first).await;
    let file = history().write(&first.root, "history.gz");

    // Between the passes the file is replaced: the same documents, one record now claiming
    // another fiscal number — a claim pass 1 never saw.
    let mut records = history().records;
    records[1].fiscal_id = Some("TEST-9999".into());
    let replaced = Fixture::of(records).gz();
    let target = file.clone();
    let mut opts = ImportOptions::new(false);
    opts.before_pass_two = Some(std::sync::Arc::new(move || {
        std::fs::write(&target, &replaced).unwrap()
    }));
    let report = import(Some(&main), &first.archive, &file, &opts).await;
    match &report.outcome {
        Outcome::Refused(r) => {
            assert_eq!((r.code, r.line), ("FILE_CHANGED", Some(3)), "{r}")
        }
        other => panic!("expected FILE_CHANGED, got {other:?}"),
    }
    assert_eq!(
        archived(&first).await,
        0,
        "no record of the changed file is archived"
    );

    // Only the header changed: every record is the one checked, the file is not.
    let second = env();
    let main = main_pool(&second).await;
    let file = history().write(&second.root, "history.gz");
    let mut fixture = history();
    fixture.header.producer.version = "2".into();
    let replaced = fixture.gz();
    let target = file.clone();
    let mut opts = ImportOptions::new(false);
    opts.before_pass_two = Some(std::sync::Arc::new(move || {
        std::fs::write(&target, &replaced).unwrap()
    }));
    let report = import(Some(&main), &second.archive, &file, &opts).await;
    match &report.outcome {
        Outcome::Refused(r) => assert_eq!((r.code, r.line), ("FILE_CHANGED", None), "{r}"),
        other => panic!("expected FILE_CHANGED, got {other:?}"),
    }
}

async fn adopt(main: &SqlitePool, seed: [u8; 32]) {
    sqlx::query(
        "INSERT INTO chain_seed_transitions (fiscal_number, lnd_at_write, new_seed, source) \
         VALUES (?, 1, ?, ?)",
    )
    .bind(REGISTER)
    .bind(&seed[..])
    .bind(prro::db::repositories::chain_seed_transitions::SOURCE_ADOPTED)
    .execute(main)
    .await
    .unwrap();
}

#[tokio::test]
async fn the_tip_must_be_where_the_adoption_began() {
    let env = env();
    let main = main_pool(&env).await;
    let fixture = history();
    let file = fixture.write(&env.root, "history.gz");

    // Adopted from some other document: the file does not end where the adoption began.
    adopt(&main, [0x42; 32]).await;
    let report = run(&env, &main, &file).await;
    assert_eq!(refused(&report), "ANCHOR_MISMATCH");
    assert_refused_and_nothing_archived(&env, &main, &report).await;

    // Adopted again, from the file's newest document: anchored.
    adopt(&main, hash_of(fixture.records.last().unwrap())).await;
    let report = run(&env, &main, &file).await;
    assert!(
        matches!(report.outcome, Outcome::Imported { .. }),
        "{:?}",
        report.outcome
    );
    assert!(matches!(
        report.plan.unwrap().anchor,
        Anchor::Adoption { .. }
    ));
}

// ─── Backups ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn restore_backup_puts_an_archive_snapshot_back() {
    let env = env();
    main_pool(&env).await.close().await;
    let all = history().records;
    let part = Fixture::of(all[..10].to_vec()).write(&env.root, "part.gz");
    let first = import_command(&env.config, &part, false).await;
    assert_eq!(first.code, 0, "{:#?}", first.lines);
    let snapshot_line = first
        .lines
        .iter()
        .find(|l| l.starts_with("snapshot: "))
        .unwrap();
    let snapshot = PathBuf::from(
        snapshot_line
            .trim_start_matches("snapshot: ")
            .split(" (")
            .next()
            .unwrap(),
    );
    let whole = history().write(&env.root, "whole.gz");
    assert_eq!(import_command(&env.config, &whole, false).await.code, 0);
    assert_eq!(archived(&env).await, 19);
    assert_eq!(
        snapshots(&env).len(),
        2,
        "one snapshot per import, two kept"
    );

    // The hourly backups' pruning never touches the archive's snapshots.
    prro::db::backup::prune(&env.backups, "main", 0, 0).unwrap();
    assert_eq!(snapshots(&env).len(), 2);

    let out = prro::archive::cli::restore_command(&env.config, &snapshot).await;
    assert_eq!(out.code, 0, "{:#?}", out.lines);
    assert_eq!(
        archived(&env).await,
        10,
        "the archive is as the snapshot had it"
    );
    let kept: Vec<PathBuf> = std::fs::read_dir(&env.root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.to_string_lossy()
                .contains("gw-archive.db.before-restore-")
        })
        .collect();
    assert!(
        !kept.is_empty(),
        "the replaced archive is set aside, never deleted"
    );
    let main = main_pool(&env).await;
    let restored: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'ADMIN_ARCHIVE_RESTORED'",
    )
    .fetch_one(&main)
    .await
    .unwrap();
    assert_eq!(restored, 1);

    // A main-database snapshot is not an archive.
    let main_snapshot = prro::db::backup::snapshot(&main, &env.db, &env.backups, "main")
        .await
        .unwrap();
    assert!(
        prro::archive::cli::check_restore_snapshot(&main_snapshot.path)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn keep_snapshots_bounds_the_archive_snapshots() {
    let env = env_with("[archive]\nkeep_snapshots = 1\n");
    main_pool(&env).await.close().await;
    let all = history().records;
    let part = Fixture::of(all[..10].to_vec()).write(&env.root, "part.gz");
    assert_eq!(import_command(&env.config, &part, false).await.code, 0);
    let whole = history().write(&env.root, "whole.gz");
    assert_eq!(import_command(&env.config, &whole, false).await.code, 0);
    assert_eq!(snapshots(&env).len(), 1);
}

#[tokio::test]
async fn a_snapshot_is_taken_again_only_when_the_archive_changed() {
    let env = env();
    main_pool(&env).await.close().await;
    let file = history().write(&env.root, "history.gz");
    let first = import_command(&env.config, &file, false).await;
    assert_eq!(first.code, 0, "{:#?}", first.lines);
    assert_eq!(snapshots(&env).len(), 1);
    // The run's times are written as UTC seconds — the form the snapshot pass compares.
    let pool = archive_pool(&env).await;
    let (started, completed): (String, String) =
        sqlx::query_as("SELECT started_at, completed_at FROM archive_import_runs WHERE run_id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    pool.close().await;
    for t in [&started, &completed] {
        assert!(
            chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%SZ").is_ok(),
            "{t:?} is not a UTC time in seconds"
        );
    }

    // The same file again: the archive did not change since its snapshot.
    let again = import_command(&env.config, &file, false).await;
    assert_eq!(again.code, 0, "{:#?}", again.lines);
    assert_eq!(
        again.lines.last().map(String::as_str),
        Some("snapshot: the newest archive snapshot is up to date"),
        "{:#?}",
        again.lines
    );
    assert_eq!(snapshots(&env).len(), 1, "no second snapshot");
}

/// The snapshot after an import failed: the same import again takes it, since the newest
/// snapshot is older than the archive's last change — and an old snapshot is never deleted
/// for its age.
#[tokio::test]
async fn a_snapshot_that_failed_is_taken_by_the_same_import_again() {
    let env = env();
    main_pool(&env).await.close().await;
    // The backup directory cannot be made: a file stands where it should be.
    std::fs::write(&env.backups, b"not a directory").unwrap();
    let file = history().write(&env.root, "history.gz");
    let first = import_command(&env.config, &file, false).await;
    assert_eq!(first.code, 74, "{:#?}", first.lines);
    assert!(
        first
            .lines
            .last()
            .unwrap()
            .starts_with("WARNING: the import stands, but the archive's snapshot failed: "),
        "{:#?}",
        first.lines
    );
    assert_eq!(archived(&env).await, 19);

    // The directory is back, holding a snapshot from years ago.
    std::fs::remove_file(&env.backups).unwrap();
    std::fs::create_dir_all(&env.backups).unwrap();
    let old = env.backups.join("archive-20200101-000000-0123abcd.db");
    std::fs::write(&old, b"a snapshot from years ago").unwrap();
    let again = import_command(&env.config, &file, false).await;
    assert_eq!(again.code, 0, "{:#?}", again.lines);
    let last = again.lines.last().unwrap();
    assert!(
        last.starts_with("snapshot: ") && last.ends_with(" bytes, verified)"),
        "a snapshot is taken, nothing pruned: {:#?}",
        again.lines
    );
    assert!(old.exists(), "an archive snapshot never expires by age");
    assert_eq!(snapshots(&env).len(), 2);
}

#[tokio::test]
async fn the_doctor_line_counts_documents_registers_and_cut_off_runs() {
    let env = env();
    let main = main_pool(&env).await;
    let cfg =
        prro::config::AppConfig::from_toml(&std::fs::read_to_string(&env.config).unwrap()).unwrap();
    let file = history().write(&env.root, "history.gz");
    let mut cut = ImportOptions::new(false);
    cut.batch_size = 5;
    cut.stop_after_batches = Some(2);
    import(Some(&main), &env.archive, &file, &cut).await;
    let path = env.archive.display();
    assert_eq!(
        doctor_line(&cfg).await,
        format!(
            "[OK]  archive: {path}: 10 documents of 1 register(s), schema 1; 1 import(s) cut \
             off — run the same import again to resume"
        )
    );
    run(&env, &main, &file).await;
    assert_eq!(
        doctor_line(&cfg).await,
        format!("[OK]  archive: {path}: 19 documents of 1 register(s), schema 1")
    );
}

#[tokio::test]
async fn an_archive_in_a_directory_not_yet_made_is_created_there() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("archives").join("register").join("a.db");
    let env = env_with(&format!(
        "[archive]\npath = \"{}\"\n",
        nested.display().to_string().replace('\\', "/")
    ));
    let main = main_pool(&env).await;
    let file = history().write(&env.root, "history.gz");
    let out = import_command(&env.config, &file, false).await;
    assert_eq!(out.code, 0, "{:#?}", out.lines);
    assert!(nested.exists(), "the archive is where it is configured");

    // The import itself makes the directory (the command's lock beside the archive made it
    // above, before the import ran).
    let elsewhere = dir.path().join("other").join("place").join("b.db");
    let report = import(Some(&main), &elsewhere, &file, &ImportOptions::new(false)).await;
    assert!(
        matches!(report.outcome, Outcome::Imported { added: 19, .. }),
        "{:?}",
        report.outcome
    );
    assert!(elsewhere.exists());
}

#[tokio::test]
async fn an_archive_of_a_newer_schema_is_refused() {
    let env = env();
    main_pool(&env).await.close().await;
    let file = history().write(&env.root, "history.gz");
    assert_eq!(import_command(&env.config, &file, false).await.code, 0);
    // The archive as a newer prro left it.
    let pool = sqlx::SqlitePool::connect(&format!("sqlite:{}", env.archive.display()))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, \
         execution_time) VALUES (2, 'from a newer prro', 1, X'00', 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let found = find_command(
        &env.config,
        REGISTER,
        Query::FiscalId("TEST-1002".into()),
        None,
    )
    .await;
    assert_eq!(found.code, 74, "{:#?}", found.lines);
    assert!(
        found.lines[0].contains("it is of schema 2, this program knows 1 — use a newer prro"),
        "{:#?}",
        found.lines
    );
    let other = Fixture::of(history().records[..5].to_vec()).write(&env.root, "part.gz");
    let out = import_command(&env.config, &other, true).await;
    assert_eq!(out.code, 74, "{:#?}", out.lines);
    assert!(
        out.lines
            .last()
            .unwrap()
            .starts_with("result: REFUSED ARCHIVE_UNREADABLE: the archive "),
        "{:#?}",
        out.lines
    );
}

// ─── The gateway is never stopped by the archive ─────────────────────────────────────────

#[tokio::test]
async fn an_unreadable_archive_never_stops_the_gateway() {
    let dir = tempfile::tempdir().unwrap();
    let garbage = dir.path().join("broken-archive.db");
    std::fs::write(&garbage, b"this is not a database at all").unwrap();
    let env = env_with(&format!(
        "[archive]\npath = \"{}\"\n",
        garbage.display().to_string().replace('\\', "/")
    ));
    let cfg =
        prro::config::AppConfig::from_toml(&std::fs::read_to_string(&env.config).unwrap()).unwrap();

    let app = prro::App::boot(cfg.clone())
        .await
        .expect("the gateway starts with an unreadable archive");
    assert_eq!(
        std::fs::read(&garbage).unwrap(),
        b"this is not a database at all",
        "the service does not touch the archive"
    );

    // Only the archive commands fail.
    let found = find_command(
        &env.config,
        REGISTER,
        Query::FiscalId("TEST-1002".into()),
        None,
    )
    .await;
    assert_eq!(found.code, 74, "{:#?}", found.lines);
    assert!(found.lines[0].contains("ARCHIVE_UNREADABLE"));
    assert!(doctor_line(&cfg).await.starts_with("[WARN] archive:"));
    let file = history().write(&env.root, "history.gz");
    let report = import(Some(app.db()), &garbage, &file, &ImportOptions::new(false)).await;
    assert_eq!(refused(&report), "ARCHIVE_UNREADABLE");
    assert_eq!(
        std::fs::read(&garbage).unwrap(),
        b"this is not a database at all"
    );
}

#[tokio::test]
async fn a_missing_archive_is_reported_not_an_error() {
    let env = env();
    let cfg =
        prro::config::AppConfig::from_toml(&std::fs::read_to_string(&env.config).unwrap()).unwrap();
    assert!(doctor_line(&cfg)
        .await
        .starts_with("[--]  archive: none yet"));
    let found = find_command(
        &env.config,
        REGISTER,
        Query::FiscalId("TEST-1002".into()),
        None,
    )
    .await;
    assert_eq!(found.code, 0);
    assert_eq!(found.lines[1], "found 0 documents of register 8000000001");
    assert!(!env.archive.exists(), "reading never creates the archive");
}

// ─── An import never stands in an emergency's way ────────────────────────────────────────

/// A long import holds only the archive's own lock. Half-way through one — held after its
/// first batch — the database's process lock is free, so with the service stopped an
/// emergency operator action (it boots the gateway, which takes that lock) runs, and the
/// service itself could start; a second import of the same archive is refused until the first
/// ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_operator_action_runs_while_an_import_is_mid_way() {
    let env = env();
    let main = main_pool(&env).await;
    sqlx::query(
        "INSERT INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
         VALUES (?, '12345678', 'test')",
    )
    .bind(REGISTER)
    .execute(&main)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, next_lnd) \
         VALUES (?, 'STOP_MODE', 'CLOSED', 1)",
    )
    .bind(REGISTER)
    .execute(&main)
    .await
    .unwrap();
    let file = history().write(&env.root, "history.gz");

    let (mid_tx, mid_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let go_rx = std::sync::Mutex::new(go_rx);
    let mut opts = ImportOptions::new(false);
    opts.batch_size = 5;
    opts.after_batch = Some(std::sync::Arc::new(move |batches: usize| {
        if batches == 1 {
            mid_tx.send(()).unwrap();
            go_rx.lock().unwrap().recv().unwrap();
        }
    }));
    let config = env.config.clone();
    let importing =
        tokio::spawn(
            async move { prro::archive::cli::import_command_with(&config, &file, opts).await },
        );
    tokio::task::spawn_blocking(move || mid_rx.recv())
        .await
        .unwrap()
        .expect("the import wrote its first batch");
    assert_eq!(archived(&env).await, 5, "the import is half-way");

    // The database's process lock is free: the service could start.
    drop(prro::runtime::singleton::acquire(&env.db).expect("the process lock is free"));
    // The emergency operator action runs (service stopped: it boots the gateway itself).
    let report = prro::operator_actions::run_command(
        &env.config,
        prro::operator_actions::ActionRequest::ResetStopMode {
            fiscal_number: REGISTER.into(),
            reason: "the cause is fixed".into(),
        },
        None,
    )
    .await;
    assert_eq!(report.exit_code, 0, "{report:?}");
    let mode: String = sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(REGISTER)
        .fetch_one(&main)
        .await
        .unwrap();
    assert_eq!(mode, "ONLINE");
    // A second import of the same archive waits for the first.
    let second = import_command(&env.config, &history().write(&env.root, "again.gz"), false).await;
    assert_eq!(second.code, 75, "{:#?}", second.lines);

    go_tx.send(()).unwrap();
    let out = importing.await.unwrap();
    assert_eq!(out.code, 0, "{:#?}", out.lines);
    assert_eq!(archived(&env).await, 19);
    assert_eq!(archive_events(&main).await, vec!["ARCHIVE_IMPORTED"]);
}

// ─── A large file, for a timing by hand ──────────────────────────────────────────────────

/// Writes a large invented exchange file and a gateway beside it, for timing the import with
/// the release binary: `PRRO_ARCHIVE_BENCH_DIR=<dir> PRRO_ARCHIVE_BENCH_DOCS=<n>` (default
/// 300 000), then `prro admin archive-import --config <dir>/gw.toml --file
/// <dir>/bench.prro-archive.gz [--dry-run]`. Not part of the suite.
#[tokio::test]
#[ignore = "generates a large file for a timing by hand"]
async fn generate_a_large_exchange_file() {
    let Ok(dir) = std::env::var("PRRO_ARCHIVE_BENCH_DIR") else {
        println!("TRACE set PRRO_ARCHIVE_BENCH_DIR");
        return;
    };
    let docs: usize = std::env::var("PRRO_ARCHIVE_BENCH_DOCS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(300_000);
    let dir = PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let started = std::time::Instant::now();

    // Pass 1, unsigned: the header's counts, period and tip.
    let mut counts = std::collections::BTreeMap::<String, u64>::new();
    let (mut first, mut last, mut tip) = (String::new(), String::new(), String::new());
    let n = long_history(docs, false, |r| {
        *counts.entry(r.kind.as_str().to_string()).or_default() += 1;
        if first.is_empty() {
            first = r.issued_at[..10].to_string();
        }
        last = r.issued_at[..10].to_string();
        tip = r.content_sha256.clone();
    });
    let mut header = header_for(REGISTER, &[]);
    header.counts = counts;
    header.period.from = first;
    header.period.to = last;
    header.anchor_content_sha256 = Some(tip);
    println!("TRACE pass 1: {n} documents in {:?}", started.elapsed());

    // Pass 2, signed, through the format's writer.
    let path = dir.join("bench.prro-archive.gz");
    let out = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    let mut writer = prro_archive_contract::Writer::new(out, header).unwrap();
    long_history(docs, true, |r| writer.record(&r).unwrap());
    writer.finish().unwrap();
    let bytes = std::fs::metadata(&path).unwrap().len();
    println!(
        "TRACE wrote {n} signed documents, {bytes} bytes, in {:?}",
        started.elapsed()
    );

    // A gateway beside it.
    let p = |p: &Path| p.display().to_string().replace('\\', "/");
    std::fs::write(
        dir.join("gw.toml"),
        format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\n\
             listen = \"127.0.0.1:8445\"\n\n[backup]\ndir = \"{backups}\"\n",
            db = p(&dir.join("gw.db")),
            backups = p(&dir.join("backups")),
        ),
    )
    .unwrap();
    prro::db::open_pool(&dir.join("gw.db"))
        .await
        .unwrap()
        .close()
        .await;
}

// ─── The command line ────────────────────────────────────────────────────────────────────

fn prro(args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .env("RUST_LOG", "error")
        .output()
        .expect("the prro binary starts")
}

#[test]
fn the_commands_through_the_binary() {
    let env = env();
    let config = env.config.to_str().unwrap();
    let file = history().write(&env.root, "history.gz");
    let mut records = history().records;
    records.swap(1, 2);
    let bad = Fixture::of(records).write(&env.root, "swapped.gz");

    let dry = prro(&[
        "admin",
        "archive-import",
        "--config",
        config,
        "--file",
        file.to_str().unwrap(),
        "--dry-run",
    ]);
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(String::from_utf8_lossy(&dry.stdout).contains("WOULD IMPORT"));

    // A real import needs the gateway's database; `migrate` makes it.
    let migrate = prro(&["migrate", "--config", config]);
    assert!(
        migrate.status.success(),
        "{}",
        String::from_utf8_lossy(&migrate.stderr)
    );

    let refused = prro(&[
        "admin",
        "archive-import",
        "--config",
        config,
        "--file",
        bad.to_str().unwrap(),
    ]);
    assert_eq!(refused.status.code(), Some(64));
    assert!(String::from_utf8_lossy(&refused.stdout).contains("REFUSED OUT_OF_ORDER"));

    let real = prro(&[
        "admin",
        "archive-import",
        "--config",
        config,
        "--file",
        file.to_str().unwrap(),
    ]);
    assert!(
        real.status.success(),
        "{}",
        String::from_utf8_lossy(&real.stdout)
    );

    let find = prro(&[
        "admin",
        "archive-find",
        "--config",
        config,
        "--fn",
        REGISTER,
        "--from",
        "2026-11-04",
        "--kind",
        "SALE",
    ]);
    assert!(find.status.success());
    let stdout = String::from_utf8_lossy(&find.stdout);
    assert!(stdout.contains("found 3 documents"), "{stdout}");
    assert_eq!(stdout.matches(" VOIDED ").count(), 1, "{stdout}");

    // By fiscal number.
    let id = history().records[1].fiscal_id.clone().unwrap();
    let by_id = prro(&[
        "admin",
        "archive-find",
        "--config",
        config,
        "--fn",
        REGISTER,
        "--fiscal-id",
        &id,
    ]);
    assert!(by_id.status.success());
    let stdout = String::from_utf8_lossy(&by_id.stdout);
    assert!(stdout.contains("found 1 documents"), "{stdout}");

    // Neither a fiscal number nor a day: refused by the command line.
    let neither = prro(&[
        "admin",
        "archive-find",
        "--config",
        config,
        "--fn",
        REGISTER,
    ]);
    assert!(!neither.status.success());
    // Days the wrong way round: refused.
    let backwards = prro(&[
        "admin",
        "archive-find",
        "--config",
        config,
        "--fn",
        REGISTER,
        "--from",
        "2026-11-04",
        "--to",
        "2026-11-02",
    ]);
    assert_eq!(backwards.status.code(), Some(64));
    assert!(String::from_utf8_lossy(&backwards.stderr).contains("--from is after --to"));

    // restore-backup takes an archive snapshot alone (no --main needed) …
    let snapshot = snapshots(&env).pop().expect("the import's snapshot");
    let restore = prro(&[
        "admin",
        "restore-backup",
        "--config",
        config,
        "--archive",
        snapshot.to_str().unwrap(),
    ]);
    assert!(
        restore.status.success(),
        "{}",
        String::from_utf8_lossy(&restore.stderr)
    );
    assert!(String::from_utf8_lossy(&restore.stdout).contains("ADMIN_ARCHIVE_RESTORED OK"));
    // … refuses a snapshot that is not an archive before touching anything …
    let not_archive = env.root.join("not-an-archive.db");
    std::fs::write(&not_archive, b"junk").unwrap();
    let bad = prro(&[
        "admin",
        "restore-backup",
        "--config",
        config,
        "--archive",
        not_archive.to_str().unwrap(),
    ]);
    assert_eq!(bad.status.code(), Some(65));
    // … and still needs one of --main / --archive.
    let nothing = prro(&["admin", "restore-backup", "--config", config]);
    assert!(!nothing.status.success());
}

// ─── Structural: nothing the service runs references the archive ─────────────────────────

mod isolation {
    use std::path::{Path, PathBuf};

    use syn::visit::Visit;

    /// The modules that must never open or read the archive: the write path, recovery and
    /// reconciliation (the boot tip guard, NC-03, the Z counter), the offline drain, the
    /// ingress (the status route), the ledger oracle — and the service's start and its loops,
    /// so a missing or unreadable archive can never stop the gateway from serving.
    const GUARDED: &[&str] = &[
        "services/write_path",
        "services/reconciliation",
        "services/offline_sync",
        "runtime/ingress",
        "db/invariant_scan.rs",
        "app.rs",
        "runtime/supervisor.rs",
    ];

    struct Refs {
        found: Vec<String>,
    }

    impl<'ast> Visit<'ast> for Refs {
        // Doc comments and cfg attributes are not references.
        fn visit_attribute(&mut self, _: &'ast syn::Attribute) {}

        fn visit_ident(&mut self, ident: &'ast syn::Ident) {
            let name = ident.to_string();
            if name.to_ascii_lowercase().contains("archive") {
                self.found.push(format!("identifier `{name}`"));
            }
        }

        fn visit_lit_str(&mut self, lit: &'ast syn::LitStr) {
            if lit.value().to_ascii_lowercase().contains("archive") {
                self.found.push(format!("string {:?}", lit.value()));
            }
        }

        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            let tokens = mac.tokens.to_string();
            if tokens.to_ascii_lowercase().contains("archive") {
                self.found
                    .push("a macro mentioning the archive".to_string());
            }
            syn::visit::visit_macro(self, mac);
        }
    }

    fn references(source: &str) -> Vec<String> {
        let file = syn::parse_file(source).expect("the source parses");
        let mut refs = Refs { found: Vec::new() };
        refs.visit_file(&file);
        refs.found
    }

    fn rust_files(path: &Path, out: &mut Vec<PathBuf>) {
        if path.is_file() {
            out.push(path.to_path_buf());
            return;
        }
        for entry in std::fs::read_dir(path).unwrap() {
            let p = entry.unwrap().path();
            if p.is_dir() {
                rust_files(&p, out);
            } else if p.extension().is_some_and(|e| e == "rs") {
                out.push(p);
            }
        }
    }

    #[test]
    fn the_scanner_sees_a_reference() {
        assert!(!references("use crate::archive::store;").is_empty());
        assert!(!references("fn f(c: &Cfg) { let _ = &c.archive; }").is_empty());
        assert!(
            !references(r#"fn f() { let _ = sqlx::query("ATTACH 'x-archive.db'"); }"#).is_empty()
        );
        assert!(references("/// the archive is elsewhere\nfn f() {}").is_empty());
    }

    #[test]
    fn nothing_the_service_runs_references_the_archive() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        for guarded in GUARDED {
            rust_files(&src.join(guarded), &mut files);
        }
        assert!(
            files.len() > 40,
            "the scan must cover the modules ({} files)",
            files.len()
        );
        let mut violations = Vec::new();
        for file in &files {
            let text = std::fs::read_to_string(file).unwrap();
            for found in references(&text) {
                violations.push(format!("{}: {found}", file.display()));
            }
        }
        assert!(
            violations.is_empty(),
            "the write path, recovery, reconciliation, the offline drain, the ingress, the \
             ledger oracle and the service's start must never reference the archive — found: \
             {violations:#?}"
        );
    }
}
