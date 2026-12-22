//! The registers' offline sessions, as the collector keeps and shows them: one row per session,
//! completed by each report and never emptied by one; the page says how long each stage took and
//! "—" for what is not known; the export carries the table; old rows age out.

mod common;

use axum::http::StatusCode;
use common::*;
use prro_telemetry_contract as c;

const ID: &str = "0123456789abcdef0123456789abcdef";
const SESSION: &str = "0190a1b2c3d4e5f60718293a4b5c6d7e";

fn some(s: &str) -> Option<String> {
    Some(s.to_string())
}

/// The session as a report made while the link is still down says it.
fn open() -> c::OfflineSessionTiming {
    c::OfflineSessionTiming {
        register_ordinal: 1,
        session: SESSION.into(),
        state: "OPEN".into(),
        opened_at: some("2026-12-14T07:50:00Z"),
        link_lost_at: some("2026-12-14T07:50:00Z"),
        went_offline_by: some("auto"),
        last_failed_probe_at: some("2026-12-14T07:52:30Z"),
        probes_failed: Some(5),
        documents: vec![c::SessionDocCount {
            doc_type: "SELL".into(),
            state: "OFFLINE_LOCAL_ACK".into(),
            count: 2,
        }],
        ..Default::default()
    }
}

/// The same session after the drain, by a report that does not carry when the link was lost nor
/// its failed probes.
fn closed() -> c::OfflineSessionTiming {
    c::OfflineSessionTiming {
        state: "CLOSED".into(),
        ended_at: some("2026-12-14T07:54:05Z"),
        ended_as: some("CLOSED"),
        link_lost_at: None,
        went_offline_by: None,
        last_failed_probe_at: None,
        probes_failed: None,
        link_detected_at: some("2026-12-14T07:53:12Z"),
        returned_by: some("probe"),
        drain_started_at: some("2026-12-14T07:53:20Z"),
        drain_finished_at: some("2026-12-14T07:53:54Z"),
        node_online_at: some("2026-12-14T07:54:05Z"),
        documents: vec![c::SessionDocCount {
            doc_type: "SELL".into(),
            state: "ACK".into(),
            count: 2,
        }],
        drain_interrupts: 1,
        drain_passes_partial: 3,
        held: true,
        ..open()
    }
}

fn with(
    seq: u64,
    sent_at: &str,
    period_to: &str,
    sessions: Vec<c::OfflineSessionTiming>,
) -> c::Report {
    let mut r = report(ID, seq, "0.2.2");
    r.sent_at = sent_at.into();
    r.period.to = period_to.into();
    r.offline_sessions = sessions;
    r
}

async fn send(h: &H, r: &c::Report) {
    let resp = h.report(r).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
}

/// The only row of the table.
async fn row(h: &H) -> serde_json::Value {
    let all = prro_collector::export::export(&h.st.pool, None, false)
        .await
        .unwrap();
    let rows = all["offline_sessions"]
        .as_array()
        .expect("the export carries the offline sessions");
    assert_eq!(rows.len(), 1, "one row per session: {rows:?}");
    rows[0].clone()
}

async fn block(h: &H) -> String {
    let (cookie, _) = h.login().await;
    let page = h.get(&format!("/install/{ID}"), Some(&cookie)).await.body;
    page.split("<h2>Офлайн-сесії</h2>")
        .nth(1)
        .expect("the offline sessions' block")
        .split("<h2>")
        .next()
        .unwrap()
        .to_string()
}

fn cells(block: &str) -> Vec<Vec<String>> {
    block
        .split("<tr>")
        .skip(2)
        .map(|r| {
            r.split("<td>")
                .skip(1)
                .map(|c| c.split("</td>").next().unwrap().to_string())
                .collect()
        })
        .collect()
}

/// Two reports of one session: the second completes the first — one row, with what only the
/// first knew kept and what the second says taken. The page shows how long each stage took.
#[tokio::test]
async fn the_second_report_completes_the_sessions_row_and_erases_nothing() {
    let h = harness("").await;
    let (t1, t2) = ("2026-12-14T07:53:00Z", "2026-12-14T07:54:10Z");
    send(&h, &with(1, t1, t1, vec![open()])).await;
    let r = row(&h).await;
    assert_eq!(r["state"], "OPEN");
    assert!(r["ended_at"].is_null(), "not known is NULL: {r}");
    assert_eq!(
        cells(&block(&h).await),
        [[
            "каса 4000162280",
            "14.12.2026 09:50",
            "триває",
            "14.12.2026 09:50",
            "—",
            "—",
            "—",
            "SELL 2 (з них OFFLINE_LOCAL_ACK 2)",
            "0 / 0",
            "ні",
            "ще офлайн",
        ]]
    );

    send(&h, &with(2, t2, t2, vec![closed()])).await;
    let r = row(&h).await;
    for (col, want) in [
        ("register_key", "4000162280"),
        ("session", SESSION),
        ("state", "CLOSED"),
        ("opened_at", "2026-12-14T07:50:00Z"),
        ("link_lost_at", "2026-12-14T07:50:00Z"),
        ("went_offline_by", "auto"),
        ("last_failed_probe_at", "2026-12-14T07:52:30Z"),
        ("link_detected_at", "2026-12-14T07:53:12Z"),
        ("returned_by", "probe"),
        ("drain_started_at", "2026-12-14T07:53:20Z"),
        ("drain_finished_at", "2026-12-14T07:53:54Z"),
        ("node_online_at", "2026-12-14T07:54:05Z"),
        ("ended_at", "2026-12-14T07:54:05Z"),
        ("ended_as", "CLOSED"),
        (
            "documents_json",
            r#"[{"doc_type":"SELL","state":"ACK","count":2}]"#,
        ),
        ("reported_at", t2),
    ] {
        assert_eq!(r[col], want, "{col} after the second report: {r}");
    }
    for (col, want) in [
        ("probes_failed", 5),
        ("drain_interrupts", 1),
        ("drain_passes_partial", 3),
        ("held", 1),
    ] {
        assert_eq!(r[col], want, "{col} after the second report: {r}");
    }
    assert!(r["operator_go_online_at"].is_null());
    assert_eq!(
        cells(&block(&h).await),
        [[
            "каса 4000162280",
            "14.12.2026 09:50",
            "4 хв 5 с",
            "14.12.2026 09:50",
            "14.12.2026 09:53",
            "3 хв 12 с",
            "42 с",
            "SELL 2",
            "1 / 3",
            "так",
            "усі документи передано",
        ]]
    );
}

/// A report that comes late — made before the one the row was last taken from — does not take
/// the row back: it only fills in what is not known.
#[tokio::test]
async fn a_late_report_only_fills_in_what_is_not_known() {
    let h = harness("").await;
    let (t1, t3) = ("2026-12-14T07:53:00Z", "2026-12-14T07:54:10Z");
    send(&h, &with(3, t3, t3, vec![closed()])).await;
    let mut late = open();
    late.opened_at = some("2026-12-14T07:00:00Z");
    send(&h, &with(1, t1, t1, vec![late])).await;
    let r = row(&h).await;
    assert_eq!(r["state"], "CLOSED", "{r}");
    assert_eq!(r["reported_at"], t3);
    assert_eq!(r["opened_at"], "2026-12-14T07:50:00Z", "known: kept");
    assert_eq!(
        r["documents_json"],
        r#"[{"doc_type":"SELL","state":"ACK","count":2}]"#
    );
    assert_eq!(r["went_offline_by"], "auto", "not known: filled in");
    assert_eq!(r["probes_failed"], 5);
    assert_eq!(r["held"], 1);
}

/// Each register's sessions, newest first; one an operator returned says so, and what it does not
/// know is a dash; two registers' sessions are apart; a report without the field (an older
/// gateway) adds and removes nothing.
#[tokio::test]
async fn the_page_lists_each_registers_sessions_newest_first() {
    let h = harness("").await;
    let at = "2026-12-14T07:58:00Z";
    let by_operator = c::OfflineSessionTiming {
        session: "02".repeat(16),
        opened_at: some("2026-12-14T07:56:00Z"),
        link_detected_at: None,
        returned_by: some("operator"),
        operator_go_online_at: some("2026-12-14T07:57:00Z"),
        ended_at: None,
        ended_as: None,
        state: "DRAINING".into(),
        drain_finished_at: None,
        ..closed()
    };
    let other_register = c::OfflineSessionTiming {
        register_ordinal: 2,
        session: "03".repeat(16),
        state: "ABORTED".into(),
        ended_as: some("ABORTED"),
        ended_at: some("2026-12-14T07:51:00Z"),
        ..open()
    };
    send(
        &h,
        &with(1, at, at, vec![closed(), by_operator, other_register]),
    )
    .await;
    let block_1 = block(&h).await;
    let rows = cells(&block_1);
    let short: Vec<[&str; 5]> = rows
        .iter()
        .map(|r| {
            [
                r[0].as_str(),
                r[1].as_str(),
                r[4].as_str(),
                r[5].as_str(),
                r[10].as_str(),
            ]
        })
        .collect();
    assert_eq!(
        short,
        [
            [
                "каса 4000162280",
                "14.12.2026 09:56",
                "повернув оператор 14.12.2026 09:57",
                "—",
                "передаються документи"
            ],
            [
                "каса 4000162280",
                "14.12.2026 09:50",
                "14.12.2026 09:53",
                "—",
                "усі документи передано"
            ],
            [
                "каса 4000162281",
                "14.12.2026 09:50",
                "—",
                "—",
                "скасовано"
            ],
        ]
    );
    send(
        &h,
        &with(2, "2026-12-14T07:59:00Z", "2026-12-14T07:59:00Z", vec![]),
    )
    .await;
    assert_eq!(
        block(&h).await,
        block_1,
        "no sessions sent: nothing changes"
    );
}

/// A session's row is kept for `[retention] events_days` after the last report that named it.
#[tokio::test]
async fn a_sessions_row_ages_out_with_the_events() {
    let h = harness("[retention]\nevents_days = 30\n").await;
    let at = "2026-12-14T07:58:00Z";
    send(&h, &with(1, at, at, vec![closed()])).await;
    h.clock.set(t("2027-01-12T08:00:00Z"));
    prro_collector::retention::run(&h.st).await.unwrap();
    assert_eq!(h.count("SELECT COUNT(*) FROM offline_sessions").await, 1);
    h.clock.set(t("2027-01-14T08:00:00Z"));
    prro_collector::retention::run(&h.st).await.unwrap();
    assert_eq!(h.count("SELECT COUNT(*) FROM offline_sessions").await, 0);
}

#[test]
fn a_stage_is_told_in_seconds_under_an_hour() {
    use prro_collector::reports::stage_words;
    for (secs, want) in [
        (0, "0 с"),
        (59, "59 с"),
        (60, "1 хв"),
        (192, "3 хв 12 с"),
        (3_599, "59 хв 59 с"),
        (3_600, "1 год"),
        (4_500, "1 год 15 хв"),
    ] {
        assert_eq!(stage_words(secs), want, "{secs}");
    }
}
