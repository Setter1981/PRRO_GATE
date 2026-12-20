//! What the gateway and the mirror report, as the collector keeps and shows it: a problem's
//! class from the newest gateway that raised it; the documents a register ended in a day, and
//! its documents not in a final state.

mod common;

use std::borrow::Cow;

use axum::http::StatusCode;
use common::*;
use prro_telemetry_contract as c;

/// A collector database at schema `n` (the first `n` migrations), with `rows` written into it,
/// then opened by this collector (the rest applied in place).
async fn upgraded_from(n: usize, rows: &[String]) -> (tempfile::TempDir, sqlx::SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("collector.sqlite");
    {
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = sqlx::SqlitePool::connect_with(opts).await.unwrap();
        let mut old = sqlx::migrate!("./migrations");
        old.migrations = Cow::Owned(old.migrations[..n].to_vec());
        old.run(&pool).await.unwrap();
        for sql in [
            "INSERT INTO enrollment_keys (id, key_sha256, key_prefix, label, created_at) \
             VALUES (1, 'k', 'pek_', 'shop', '2026-12-10T08:00:00Z')"
                .to_string(),
            format!(
                "INSERT INTO installations (install_id, secret_sha256, enrollment_key_id, \
                 first_seen_at, last_seen_at, last_report_at, last_report_seq, current_version) \
                 VALUES ('{ID}', 's', 1, '2026-12-10T08:00:00Z', '2026-12-17T08:00:00Z', \
                 '2026-12-17T08:00:00Z', 40, '0.2.1')"
            ),
        ]
        .iter()
        .chain(rows)
        {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        pool.close().await;
    }
    let pool = prro_collector::state::open_db(&path).await.unwrap();
    (dir, pool)
}

fn doc(register_ordinal: Option<u32>, state: &str, count: u64) -> c::DocCount {
    c::DocCount {
        register_ordinal,
        doc_type: "SELL".into(),
        state: state.into(),
        count,
    }
}

const ID: &str = "0123456789abcdef0123456789abcdef";
const ID2: &str = "fedcba9876543210fedcba9876543210";
const FP: &str = "00c0ffee00c0ffee";

async fn class_of(h: &H, fp: &str) -> String {
    sqlx::query_scalar("SELECT class FROM problems WHERE fingerprint = ?")
        .bind(fp)
        .fetch_one(&h.st.pool)
        .await
        .unwrap()
}

/// A newer gateway may class the same fingerprint otherwise (a warning found to be the
/// surroundings', not ours): its class is taken; a report of an older gateway on another PC
/// does not take it back, not even twice in a row.
#[tokio::test]
async fn a_problem_takes_the_class_of_the_newest_gateway_that_raised_it() {
    let h = harness("").await;
    let send = |id: &'static str, seq: u64, version: &'static str, class: &'static str| {
        let mut r = report(id, seq, version);
        r.problems = vec![c::Problem {
            class: class.into(),
            ..problem(FP, version, seq)
        }];
        r
    };
    for (r, want) in [
        (send(ID, 1, "0.2.1", "OUR_DEFECT"), "OUR_DEFECT"),
        (send(ID2, 1, "0.2.2", "ENVIRONMENT"), "ENVIRONMENT"),
        (send(ID, 2, "0.2.1", "OUR_DEFECT"), "ENVIRONMENT"),
        (send(ID, 3, "0.2.1", "OUR_DEFECT"), "ENVIRONMENT"),
        (send(ID2, 2, "0.2.3", "TAX_SERVICE"), "TAX_SERVICE"),
    ] {
        assert_eq!(h.report(&r).await.status, StatusCode::OK);
        assert_eq!(
            class_of(&h, FP).await,
            want,
            "after {} {}",
            r.gateway.version,
            r.seq
        );
    }
}

async fn day_rows(h: &H, id: &str) -> Vec<(String, String, i64)> {
    sqlx::query_as(
        "SELECT register_key, state, count FROM daily_docs WHERE install_id = ? \
         ORDER BY register_key, state",
    )
    .bind(id)
    .fetch_all(&h.st.pool)
    .await
    .unwrap()
}

/// A gateway that names the register: its documents are kept per register (by the register's
/// key, its fiscal number) and the register's own day shows them, its not-final figure beside;
/// the PC's day sums its registers' rows — and an older gateway's rows stay the PC's own.
#[tokio::test]
async fn documents_by_register_are_kept_per_register_and_summed_for_the_pc() {
    let h = harness("").await;
    let mut r = report(ID, 1, "0.2.2");
    r.counters.documents = vec![
        doc(Some(1), "ACK", 5),
        doc(Some(2), "ACK", 2),
        doc(Some(2), "REJECTED", 1),
    ];
    r.registers[1].not_final_documents = Some(3);
    assert_eq!(h.report(&r).await.status, StatusCode::OK);
    let mut old = report(ID2, 1, "0.2.1");
    old.counters.documents = vec![doc(None, "ACK", 4)];
    assert_eq!(h.report(&old).await.status, StatusCode::OK);

    let s = |k: &str, st: &str, n: i64| (k.to_string(), st.to_string(), n);
    assert_eq!(
        day_rows(&h, ID).await,
        [
            s("4000162280", "ACK", 5),
            s("4000162281", "ACK", 2),
            s("4000162281", "REJECTED", 1)
        ]
    );
    assert_eq!(day_rows(&h, ID2).await, [s("", "ACK", 4)], "the PC's own");
    let mut conn = h.st.pool.acquire().await.unwrap();
    let pc = prro_collector::reports::day_docs(&mut conn, ID, "2026-12-14")
        .await
        .unwrap();
    assert_eq!(
        pc,
        [
            ("SELL".to_string(), "ACK".to_string(), 7),
            ("SELL".to_string(), "REJECTED".to_string(), 1)
        ],
        "the PC's day: its registers summed"
    );
    drop(conn);

    let (cookie, _) = h.login().await;
    let page = h.get(&format!("/install/{ID}"), Some(&cookie)).await.body;
    let day = page
        .split("<h2>Каси за день</h2>")
        .nth(1)
        .expect("the registers' day block");
    assert!(day.contains("SELL 5<"), "{day}");
    assert!(day.contains("SELL 3 (з них REJECTED 1)"), "{day}");
    assert!(
        page.contains("<span class=\"b y\">3</span>"),
        "the register's documents not in a final state"
    );
}

/// A collector database of schema 8 (`main` before this change) is upgraded in place: its day
/// rows stay, as the PC's own (no register); its registers get no not-final figure until the
/// next report; a register's row stored beside them is summed with them for the PC's day.
#[tokio::test]
async fn a_database_of_schema_8_keeps_its_day_rows_as_the_pcs_own() {
    let (_dir, pool) = upgraded_from(
        8,
        &[
            format!(
                "INSERT INTO daily_docs (install_id, day, doc_type, state, count) VALUES \
                 ('{ID}', '2026-12-14', 'SELL', 'ACK', 9), \
                 ('{ID}', '2026-12-14', 'SELL', 'OFFLINE_LOCAL_ACK', 2)"
            ),
            format!(
                "INSERT INTO registers (install_id, register_key, ordinal, fiscal_number, mode, \
                 node_mode, shift_state, free_offline_codes, offline_seconds_this_month, \
                 held_documents, updated_at) VALUES ('{ID}', '4000162280', 1, '4000162280', \
                 'test', 'ONLINE', 'OPENED', 5, 0, 0, '2026-12-14T07:00:00Z')"
            ),
        ],
    )
    .await;
    let rows: Vec<(String, String, String, i64)> =
        sqlx::query_as("SELECT register_key, day, state, count FROM daily_docs ORDER BY state")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [
            (
                String::new(),
                "2026-12-14".to_string(),
                "ACK".to_string(),
                9
            ),
            (
                String::new(),
                "2026-12-14".to_string(),
                "OFFLINE_LOCAL_ACK".to_string(),
                2
            )
        ]
    );
    let not_final: Option<i64> = sqlx::query_scalar("SELECT not_final_documents FROM registers")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(not_final, None);
    let mut conn = pool.acquire().await.unwrap();
    sqlx::query(&format!(
        "INSERT INTO daily_docs (install_id, day, register_key, doc_type, state, count) \
         VALUES ('{ID}', '2026-12-14', '4000162280', 'SELL', 'ACK', 1)"
    ))
    .execute(&mut *conn)
    .await
    .unwrap();
    let pc = prro_collector::reports::day_docs(&mut conn, ID, "2026-12-14")
        .await
        .unwrap();
    assert_eq!(pc[0], ("SELL".to_string(), "ACK".to_string(), 10));
}

/// A register's offline codes are kept per register and day, summed over the day's reports,
/// and the register's day shows them; a report without them (an older gateway) changes nothing.
#[tokio::test]
async fn offline_codes_are_kept_per_register_and_day_and_shown_in_its_block() {
    let h = harness("").await;
    let codes = |o: u32, received: u64, deduped: u64, spent: u64| c::OfflineCodes {
        register_ordinal: o,
        received,
        deduped,
        spent,
    };
    let mut r = report(ID, 1, "0.2.2");
    r.counters.offline_codes = vec![codes(1, 2000, 0, 3), codes(2, 0, 0, 1)];
    assert_eq!(h.report(&r).await.status, StatusCode::OK);
    let mut r = report(ID, 2, "0.2.2");
    r.counters.offline_codes = vec![codes(1, 0, 10, 2)];
    assert_eq!(h.report(&r).await.status, StatusCode::OK);
    assert_eq!(
        h.report(&report(ID, 3, "0.2.1")).await.status,
        StatusCode::OK
    );
    let rows: Vec<(String, String, i64, i64, i64)> = sqlx::query_as(
        "SELECT register_key, day, received, deduped, spent FROM daily_offline_codes \
         ORDER BY register_key",
    )
    .fetch_all(&h.st.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            ("4000162280".into(), "2026-12-14".into(), 2000, 10, 5),
            ("4000162281".into(), "2026-12-14".into(), 0, 0, 1)
        ]
    );
    let (cookie, _) = h.login().await;
    let page = h.get(&format!("/install/{ID}"), Some(&cookie)).await.body;
    let day = page.split("<h2>Каси за день</h2>").nth(1).unwrap();
    assert!(
        day.contains("отримано 2000 (ще 10 повторно, вже були), витрачено 5"),
        "{day}"
    );
    assert!(day.contains("отримано 0, витрачено 1"), "{day}");
}

/// Schema 8 → 10: the offline codes' table is there, empty, and the rows kept before stay.
#[tokio::test]
async fn a_database_of_schema_8_gets_an_empty_offline_codes_table() {
    let (_dir, pool) = upgraded_from(
        8,
        &[format!(
            "INSERT INTO daily_codes (install_id, day, kind, register_ordinal, code, count) \
             VALUES ('{ID}', '2026-12-14', 'refusal', 1, 'NO_OPEN_SHIFT', 2)"
        )],
    )
    .await;
    let count = |sql: &'static str| sqlx::query_scalar::<_, i64>(sql).fetch_one(&pool);
    assert_eq!(
        count("SELECT COUNT(*) FROM daily_offline_codes")
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        count("SELECT SUM(count) FROM daily_codes").await.unwrap(),
        2
    );
}

/// The collector's WARN lines, each as `message field=value …` (a layer of this thread only).
#[derive(Clone, Default)]
struct Lines(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Lines {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        struct V(String);
        impl tracing::field::Visit for V {
            fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                self.0.push_str(&format!(" {}={v:?}", f.name()));
            }
        }
        if *event.metadata().level() == tracing::Level::WARN {
            let mut v = V(String::new());
            event.record(&mut v);
            self.0.lock().unwrap().push(v.0);
        }
    }
}

/// The collector says in its log why it refused a report, with the report's number and the
/// install id's first 8 characters — also for a body that is JSON but not a report it reads
/// (the reader's own words say where), and for a wrong secret.
#[tokio::test]
async fn a_refused_report_is_logged_with_its_reason_number_and_installation() {
    use tracing_subscriber::layer::SubscriberExt;
    let lines = Lines::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(lines.clone()));
    let h = harness("").await;
    assert_eq!(
        h.report(&report(ID, 1, "0.2.2")).await.status,
        StatusCode::OK
    );
    let mut v = serde_json::to_value(report(ID, 7, "0.2.2")).unwrap();
    v["registers"][0]["ordinal"] = serde_json::json!("one");
    let resp = h
        .report_json(&serde_json::to_vec(&v).unwrap(), SECRET)
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    let resp = h
        .report_json(
            &serde_json::to_vec(&report(ID, 8, "0.2.2")).unwrap(),
            "wrong",
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNAUTHORIZED);
    let got = lines.0.lock().unwrap().clone();
    let refused: Vec<&String> = got
        .iter()
        .filter(|l| l.contains("report refused"))
        .collect();
    assert_eq!(refused.len(), 2, "{got:?}");
    for (line, (status, why, seq)) in refused
        .iter()
        .zip([(400, "bad json", 7), (401, "unauthorized", 8)])
    {
        for part in [
            format!("status={status}"),
            format!("why=\"{why}\""),
            format!("seq={seq}"),
            "install=\"01234567\"".to_string(),
        ] {
            assert!(line.contains(&part), "{part} in {line}");
        }
    }
    assert!(refused[0].contains("invalid type"), "{}", refused[0]);
}

/// A PC whose gateway has set reports aside shows how many on its row; one with none shows
/// nothing.
#[tokio::test]
async fn reports_set_aside_by_the_gateway_are_shown_on_its_row() {
    let h = harness("").await;
    let mut r = report(ID, 1, "0.2.2");
    r.process.telemetry_set_aside = 2;
    assert_eq!(h.report(&r).await.status, StatusCode::OK);
    assert_eq!(
        h.report(&report(ID2, 1, "0.2.1")).await.status,
        StatusCode::OK
    );
    let (cookie, _) = h.login().await;
    let page = h.get("/", Some(&cookie)).await.body;
    assert_eq!(page.matches("відкладено звітів").count(), 1, "{page}");
    assert!(page.contains("відкладено звітів: 2"));
}
