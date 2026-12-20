//! The shops' day (Kyiv) and the comparison with the reference program: a document belongs to
//! the local day it was counted on (23:30 and 00:30, winter and summer); the mirror's work of a
//! day is summed over its runs (a run first seen after it finished counts in full; a run across
//! midnight gives each day its own work); a mismatch makes the PC red and is alerted once per
//! day and counter; the evening counts today so far, the morning the closed previous day.

mod common;

use std::collections::BTreeMap;

use axum::http::StatusCode;
use common::*;
use prro_collector::reports;
use prro_collector::util::ts;
use prro_telemetry_contract as c;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// A report made now (its period ends now) with nothing but what the test adds.
fn report_now(h: &H, seq: u64) -> c::Report {
    let mut r = report(A, seq, "0.1.0");
    let now = ts(h.now());
    r.sent_at = now.clone();
    r.period.to = now;
    r.counters = c::Counters::default();
    r.problems = vec![];
    r.log_errors = vec![];
    r.companions = vec![];
    r
}

fn mirror(pid: u32, started: &str, counters: &[(&str, u64)]) -> c::Companion {
    c::Companion {
        component: "webcheck-mirror".into(),
        version: Some("0.1.0+aaaabbbb".into()),
        pid: Some(pid),
        started_at: Some(started.into()),
        updated_at: Some(started.into()),
        stale: false,
        state: "alive".into(),
        host: BTreeMap::new(),
        rss_bytes: None,
        counters: counters.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        last_errors: vec![],
        counters_since: None,
    }
}

async fn send(h: &H, r: &c::Report) {
    let resp = h.report(r).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
}

/// The companions' work on `day`, summed (the one implementation the pages and texts use).
async fn day_of(h: &H, day: &str) -> BTreeMap<String, u64> {
    let mut conn = h.st.pool.acquire().await.unwrap();
    let mut out = BTreeMap::new();
    for d in reports::companion_day(&mut conn, A, day).await.unwrap() {
        for (k, v) in d.counts {
            *out.entry(k).or_default() += v;
        }
    }
    out
}

/// The part of a page under `<h2>{heading}</h2>`, up to the next `<h2>`.
fn section<'a>(page: &'a str, heading: &str) -> &'a str {
    let start = page
        .find(&format!("<h2>{heading}</h2>"))
        .unwrap_or_else(|| panic!("no {heading} in {page}"));
    let rest = &page[start..];
    match rest[4..].find("<h2>") {
        Some(end) => &rest[..end + 4],
        None => rest,
    }
}

/// A mirror process that began yesterday evening and is first seen this morning — already
/// over (the next report has another process): what it counted is all this day's work (its
/// counters started at zero), not nothing. The day adds every run up, the same on the
/// overview and in the evening text.
#[tokio::test]
async fn a_run_first_seen_after_it_finished_counts_in_full_and_the_days_runs_add_up() {
    let h = harness("").await;
    h.clock.set(t("2026-12-14T07:00:00Z")); // 09:00 Kyiv
    let mut r = report_now(&h, 1);
    r.companions = vec![mirror(
        100,
        "2026-12-13T19:30:00Z", // 21:30 Kyiv yesterday
        &[
            ("match", 30),
            ("diverged", 0),
            ("not_mirrored", 2),
            ("not_mirrored.NO_GOODS", 2),
        ],
    )];
    send(&h, &r).await;
    h.clock.set(t("2026-12-14T09:00:00Z"));
    let mut r = report_now(&h, 2);
    r.companions = vec![mirror(
        200,
        "2026-12-14T08:00:00Z",
        &[("match", 4), ("diverged", 0), ("not_mirrored", 0)],
    )];
    send(&h, &r).await;
    h.clock.set(t("2026-12-14T12:00:00Z"));
    let mut r = report_now(&h, 3);
    r.companions = vec![mirror(
        200,
        "2026-12-14T08:00:00Z",
        &[
            ("match", 10),
            ("diverged", 0),
            ("not_mirrored", 1),
            ("not_mirrored.X", 1),
        ],
    )];
    send(&h, &r).await;

    let day = day_of(&h, "2026-12-14").await;
    assert_eq!((day["match"], day["not_mirrored"]), (40, 3), "{day:?}");
    let (cookie, _) = h.login().await;
    let page = h.get("/", Some(&cookie)).await.body;
    let block = section(&page, "Порівняння з еталонною програмою");
    assert!(
        block.contains(
            "<td>aaaaaaaa</td><td>сьогодні, 14.12.2026</td><td>40</td><td>0</td>\
             <td>3 [NO_GOODS 2, X 1]</td>"
        ),
        "{block}"
    );
    let mut conn = h.st.pool.acquire().await.unwrap();
    let evening = reports::evening(&mut conn, &h.st, h.now())
        .await
        .unwrap()
        .join("\n");
    assert!(
        evening.contains(
            "webcheck-mirror: віддзеркалено 40: збіглося 40, розбіжностей 0; не віддзеркалено 3 \
             [NO_GOODS 2, X 1]"
        ),
        "{evening}"
    );
}

/// One process running across midnight: what it did by its last report before 00:00 Kyiv is
/// the 14th's, the rest the 15th's — 00:30 Kyiv is the 15th though it is still the 14th in UTC.
#[tokio::test]
async fn a_run_across_midnight_gives_each_shops_day_its_own_work() {
    let h = harness("").await;
    let started = "2026-12-14T18:00:00Z";
    for (seq, at, matched) in [
        (1, "2026-12-14T21:30:00Z", 10), // 23:30 Kyiv
        (2, "2026-12-14T22:30:00Z", 15), // 00:30 Kyiv, the 15th
        (3, "2026-12-15T08:00:00Z", 25),
    ] {
        h.clock.set(t(at));
        let mut r = report_now(&h, seq);
        r.companions = vec![mirror(300, started, &[("match", matched), ("diverged", 0)])];
        send(&h, &r).await;
    }
    assert_eq!(day_of(&h, "2026-12-14").await["match"], 10);
    assert_eq!(day_of(&h, "2026-12-15").await["match"], 15);
}

async fn mismatch_alerts(h: &H) -> Vec<String> {
    h.alerts()
        .await
        .into_iter()
        .filter(|(k, _)| k == "mismatch")
        .map(|(_, key)| key)
        .collect()
}

/// A result of the gateway that differs from the reference program's (`diverged`,
/// `shifts_differ`) makes the PC red and raises ONE alert per (installation, day, counter):
/// more of the same that day raise nothing; the next day it is news again.
#[tokio::test]
async fn a_mismatch_makes_the_pc_red_and_is_alerted_once_per_day_and_counter() {
    let h = harness("").await;
    let started = "2026-12-14T06:00:00Z";
    let round = |seq: u64, at: &str, counters: &[(&str, u64)]| {
        h.clock.set(t(at));
        let mut r = report_now(&h, seq);
        r.companions = vec![mirror(400, started, counters)];
        r
    };
    let r = round(
        1,
        "2026-12-14T08:00:00Z",
        &[("match", 5), ("diverged", 0), ("shifts_differ", 0)],
    );
    send(&h, &r).await;
    assert!(mismatch_alerts(&h).await.is_empty());
    let r = round(
        2,
        "2026-12-14T09:00:00Z",
        &[
            ("match", 6),
            ("diverged", 1),
            ("diverged.SUMS_DIFFER", 1),
            ("shifts_differ", 0),
        ],
    );
    send(&h, &r).await;
    assert_eq!(
        mismatch_alerts(&h).await,
        [format!("mismatch:{A}:2026-12-14:diverged")]
    );
    let text: String = sqlx::query_scalar("SELECT text FROM alerts_log WHERE kind = 'mismatch'")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert_eq!(
        text,
        "[розбіжність] aaaaaaaa, 14.12.2026: розбіжностей 1 (webcheck-mirror) — результат \
         шлюзу не збігся з еталонною програмою"
    );
    for (seq, at, diverged, differ) in [
        (3, "2026-12-14T10:00:00Z", 3, 0),
        (4, "2026-12-14T11:00:00Z", 3, 1),
        (5, "2026-12-14T12:00:00Z", 3, 1),
    ] {
        let r = round(
            seq,
            at,
            &[
                ("match", 7),
                ("diverged", diverged),
                ("shifts_differ", differ),
            ],
        );
        send(&h, &r).await;
    }
    assert_eq!(
        mismatch_alerts(&h).await,
        [
            format!("mismatch:{A}:2026-12-14:diverged"),
            format!("mismatch:{A}:2026-12-14:shifts_differ"),
        ],
        "once per day and counter"
    );
    let (cookie, _) = h.login().await;
    let page = h.get("/", Some(&cookie)).await.body;
    let pcs = section(&page, "ПК");
    assert!(
        pcs.contains(
            "<span class=\"b r\">погано</span> розбіжність з еталоном сьогодні: розбіжностей 3; \
             розбіжність з еталоном сьогодні: змін із різними підсумками (Z) 1"
        ),
        "{pcs}"
    );
    let cmp = section(&page, "Порівняння з еталонною програмою");
    assert!(
        cmp.contains("<td><span class=\"b r\">3</span></td>")
            && cmp.contains("<td>0 / <span class=\"b r\">1</span> / 0</td>"),
        "{cmp}"
    );
    // The next day: a new divergence is news again; the shifts did not differ again.
    let r = round(
        6,
        "2026-12-15T08:00:00Z",
        &[("match", 9), ("diverged", 4), ("shifts_differ", 1)],
    );
    send(&h, &r).await;
    assert_eq!(
        mismatch_alerts(&h).await,
        [
            format!("mismatch:{A}:2026-12-14:diverged"),
            format!("mismatch:{A}:2026-12-14:shifts_differ"),
            format!("mismatch:{A}:2026-12-15:diverged"),
        ]
    );
    // Still red the next morning: yesterday's mismatch is on the page (a new session: the
    // first one has expired).
    let (cookie, _) = h.login().await;
    let page = h.get("/", Some(&cookie)).await.body;
    assert!(
        section(&page, "ПК").contains("розбіжність з еталоном учора: розбіжностей 3"),
        "{page}"
    );
}

/// A document is counted on the shops' day: 23:30 Kyiv is that day, 00:30 Kyiv the next —
/// in winter (UTC+2) and in summer (UTC+3), whatever the UTC date says.
#[tokio::test]
async fn a_document_belongs_to_the_shops_day_at_23_30_and_00_30_in_winter_and_in_summer() {
    let h = harness("").await;
    for (seq, at, want) in [
        (1, "2026-12-14T21:30:00Z", "2026-12-14"),
        (2, "2026-12-14T22:30:00Z", "2026-12-15"),
        (3, "2026-07-14T20:30:00Z", "2026-07-14"),
        (4, "2026-07-14T21:30:00Z", "2026-07-15"),
    ] {
        h.clock.set(t(at));
        let mut r = report_now(&h, seq);
        let doc_type = format!("SELL_{seq}");
        r.counters.documents = vec![c::DocCount {
            register_ordinal: None,
            doc_type: doc_type.clone(),
            state: "ACK".into(),
            count: 1,
        }];
        r.counters.refusals = vec![c::CodeCount {
            register_ordinal: Some(1),
            code: doc_type.clone(),
            count: 1,
        }];
        send(&h, &r).await;
        let days: Vec<String> = sqlx::query_scalar(
            "SELECT day FROM daily_docs WHERE doc_type = ? \
             UNION ALL SELECT day FROM daily_codes WHERE code = ?",
        )
        .bind(&doc_type)
        .bind(&doc_type)
        .fetch_all(&h.st.pool)
        .await
        .unwrap();
        assert_eq!(days, [want, want], "{at}");
    }
}

/// The evening report counts today so far (until its hour) and says so; the morning one
/// reports the CLOSED previous day — both on the shops' days.
#[tokio::test]
async fn the_evening_counts_today_so_far_and_the_morning_the_closed_previous_day() {
    let h = harness("").await;
    for (seq, at, n) in [
        (1, "2026-12-14T21:30:00Z", 3), // 23:30 Kyiv, the 14th
        (2, "2026-12-14T22:30:00Z", 5), // 00:30 Kyiv, the 15th
    ] {
        h.clock.set(t(at));
        let mut r = report_now(&h, seq);
        r.counters.documents = vec![c::DocCount {
            register_ordinal: None,
            doc_type: "SELL".into(),
            state: "ACK".into(),
            count: n,
        }];
        r.counters.refusals = vec![c::CodeCount {
            register_ordinal: Some(2),
            code: "VALIDATION".into(),
            count: n,
        }];
        send(&h, &r).await;
    }
    h.clock.set(t("2026-12-15T19:00:00Z")); // 21:00 Kyiv
    let mut conn = h.st.pool.acquire().await.unwrap();
    let evening = reports::evening(&mut conn, &h.st, h.now())
        .await
        .unwrap()
        .join("\n");
    for needle in [
        "PRRO: вечірнє зведення за 15.12.2026, сьогодні до 21:00",
        "▪ ПК aaaaaaaa\n  документи: 5 — SELL 5 (ACK 5)\n  відмови: VALIDATION 5 (каса №2)",
        "Разом: ПК 1, документів 5;",
    ] {
        assert!(evening.contains(needle), "{needle:?} in\n{evening}");
    }
    h.clock.set(t("2026-12-15T07:00:00Z")); // 09:00 Kyiv
    let morning = reports::morning(&mut conn, &h.st, h.now())
        .await
        .unwrap()
        .join("\n");
    assert!(
        morning.contains(
            "  за 14.12.2026:\n    документи: 3 — SELL 3 (ACK 3)\n    відмови: VALIDATION 3 \
             (каса №2)"
        ),
        "{morning}"
    );
    assert!(!morning.contains("SELL 5"), "{morning}");
}
