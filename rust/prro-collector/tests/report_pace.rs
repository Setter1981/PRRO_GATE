//! More frequent reports for a while: asked of one installation or of all by the command or on
//! the page, told to it with every answer (a report's, a repeated one's, a pulse's) with the
//! seconds left, ended by itself, taken back; and what the page shows of it.

mod common;

use chrono::Duration;
use common::*;
use prro_collector::pace;
use prro_telemetry_contract as c;

const ID: &str = "0123456789abcdef0123456789abcdef";
const OTHER: &str = "11111111111111111111111111111111";
const OTHER_SECRET: &str = "fedcba9876543210fedcba9876543210";

fn wish(r: &Resp) -> Option<c::ReportFaster> {
    assert_eq!(r.status, 200, "{}", r.body);
    serde_json::from_str::<c::Advice>(&r.body)
        .unwrap()
        .report_faster
}

fn faster(every_s: u32, for_s: u32) -> Option<c::ReportFaster> {
    Some(c::ReportFaster { every_s, for_s })
}

/// Another installation's report.
async fn other(h: &H, seq: u64) -> Resp {
    let r = serde_json::to_vec(&report(OTHER, seq, "0.2.2")).unwrap();
    h.report_json(&r, OTHER_SECRET).await
}

async fn page(h: &H, cookie: &str) -> String {
    h.get(&format!("/install/{ID}"), Some(cookie)).await.body
}

#[tokio::test]
async fn the_wish_goes_with_every_answer_the_seconds_running_down_until_it_ends() {
    let h = harness("").await;
    let first = h.report(&report(ID, 1, "0.2.2")).await;
    assert_eq!(wish(&first), None);
    assert!(
        !first.body.contains("report_faster"),
        "nothing asked: the answer an older collector gives: {}",
        first.body
    );
    assert_eq!(
        pace::set(&h.st.pool, Some(ID), 30, 7_200, h.now())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        wish(&h.report(&report(ID, 2, "0.2.2")).await),
        faster(30, 7_200)
    );
    h.clock.advance(Duration::seconds(1_800));
    assert_eq!(
        wish(&h.pulse(&pulse(ID, 1, None)).await),
        faster(30, 5_400),
        "a pulse's answer carries it too"
    );
    assert_eq!(
        wish(&h.report(&report(ID, 2, "0.2.2")).await),
        faster(30, 5_400),
        "and a repeated report's"
    );
    assert_eq!(
        wish(&other(&h, 1).await),
        None,
        "asked of the other PC only"
    );
    h.clock.advance(Duration::seconds(5_399));
    assert_eq!(wish(&h.pulse(&pulse(ID, 2, None)).await), faster(30, 1));
    for _ in 0..2 {
        h.clock.advance(Duration::seconds(1));
        let r = h.report(&report(ID, 3, "0.2.2")).await;
        assert_eq!(wish(&r), None, "ended: told no more");
        assert!(!r.body.contains("report_faster"), "{}", r.body);
    }
}

#[tokio::test]
async fn asked_of_all_replaced_and_taken_back() {
    let h = harness("").await;
    h.report(&report(ID, 1, "0.2.2")).await;
    other(&h, 1).await;
    let p = &h.st.pool;
    assert_eq!(pace::set(p, None, 60, 600, h.now()).await.unwrap(), 2);
    assert_eq!(wish(&other(&h, 2).await), faster(60, 600));
    // A later wish replaces the earlier one, of that installation only.
    assert_eq!(pace::set(p, Some(ID), 30, 1_200, h.now()).await.unwrap(), 1);
    assert_eq!(
        wish(&h.report(&report(ID, 2, "0.2.2")).await),
        faster(30, 1_200)
    );
    assert_eq!(wish(&other(&h, 3).await), faster(60, 600));
    assert_eq!(pace::clear(p, Some(ID)).await.unwrap(), 1);
    assert_eq!(wish(&h.report(&report(ID, 3, "0.2.2")).await), None);
    assert_eq!(wish(&other(&h, 4).await), faster(60, 600));
    assert_eq!(pace::clear(p, None).await.unwrap(), 1);
    assert_eq!(wish(&other(&h, 5).await), None);
    // An id not known: nothing asked, and the caller hears it.
    assert_eq!(
        pace::set(p, Some("no-such"), 30, 600, h.now())
            .await
            .unwrap(),
        0
    );
    assert_eq!(h.count("SELECT COUNT(*) FROM report_pace").await, 0);
}

#[tokio::test]
async fn the_page_says_what_was_asked_until_when_and_what_the_pc_does() {
    let h = harness("").await;
    h.report(&report(ID, 1, "0.2.2")).await;
    let (cookie, csrf) = h.login().await;
    let shown = page(&h, &cookie).await;
    assert!(!shown.contains("id=\"pace\""), "nothing asked");
    assert!(
        shown.contains("За останнім звітом: шлюз не повідомляє (старша версія)"),
        "a gateway from before"
    );

    // By the form: one signed in, with the page's token.
    let path = format!("/install/{ID}/pace");
    let form = format!("csrf={csrf}&every=30&for=2h&act=set");
    for (cookie, form) in [
        (None, form.as_str()),
        (Some(&cookie), "csrf=no&every=30&for=2h&act=set"),
    ] {
        let r = h.post_form(&path, form, cookie.map(|c| c.as_str())).await;
        assert!(r.status == 303 || r.status == 403, "{}", r.status);
        assert_eq!(h.count("SELECT COUNT(*) FROM report_pace").await, 0);
    }
    for bad in ["every=29&for=2h", "every=30&for=25h", "every=30&for="] {
        let r = h
            .post_form(
                &path,
                &format!("csrf={csrf}&{bad}&act=set"),
                Some(&cookie),
            )
            .await;
        assert_eq!(r.status, 400, "{bad}");
    }
    assert_eq!(h.post_form(&path, &form, Some(&cookie)).await.status, 303);
    let line = "<p id=\"pace\">Частіші звіти: кожні 30 с, до 12:00</p>";
    let shown = page(&h, &cookie).await;
    assert!(shown.contains(line), "10:00 in Kyiv and two hours: {shown}");

    // What the PC says of itself.
    let mut r = report(ID, 2, "0.2.2");
    r.pace = Some(c::ReportPace {
        every_s: 30,
        left_s: Some(7_170),
    });
    assert_eq!(wish(&h.report(&r).await), faster(30, 7_200));
    let shown = page(&h, &cookie).await;
    assert!(
        shown.contains("За останнім звітом: кожні 30 с, ще 1 год 59 хв"),
        "{shown}"
    );

    // Ended by itself: said as ended, not as asked.
    h.clock.advance(Duration::hours(2));
    let shown = page(&h, &cookie).await;
    assert!(
        shown.contains("Частіші звіти: закінчились, 12:00</p>") && !shown.contains(line),
        "{shown}"
    );
    r.seq = 3;
    r.period.to = "2026-12-14T10:00:00Z".into();
    r.pace = Some(c::ReportPace {
        every_s: 900,
        left_s: None,
    });
    h.report(&r).await;
    assert!(page(&h, &cookie)
        .await
        .contains("За останнім звітом: кожні 15 хв (власний інтервал шлюзу)"));

    // Over midnight: the date is said. Cancelled by the form: no line.
    let form = format!("csrf={csrf}&every=60&for=24h&act=set");
    assert_eq!(h.post_form(&path, &form, Some(&cookie)).await.status, 303);
    assert!(page(&h, &cookie)
        .await
        .contains("Частіші звіти: кожні 60 с, до 15.12 12:00"));
    let form = format!("csrf={csrf}&act=clear");
    assert_eq!(h.post_form(&path, &form, Some(&cookie)).await.status, 303);
    assert!(!page(&h, &cookie).await.contains("id=\"pace\""));
    assert_eq!(wish(&h.pulse(&pulse(ID, 1, None)).await), None);
}

/// The commands, run as the developer runs them beside a serving collector.
#[tokio::test]
async fn the_commands_ask_one_or_all_and_take_it_back() {
    let h = harness("").await;
    h.report(&report(ID, 1, "0.2.2")).await;
    other(&h, 1).await;
    let config = h.dir.path().join("collector.toml");
    std::fs::write(
        &config,
        format!("database = {:?}\n", h.st.cfg.database.display().to_string()),
    )
    .unwrap();
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_prro-collector"))
            .arg(args[0])
            .arg("--config")
            .arg(&config)
            .args(&args[1..])
            .output()
            .unwrap();
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    };
    let asked = "SELECT COUNT(*) FROM report_pace WHERE every_s = 45";
    let set = ["--every", "45", "--for", "30m"];

    let one = run(&[&["set-pace", "--install-id", ID][..], &set].concat());
    assert_eq!(one, (true, "ok, installations: 1\n".into()));
    assert_eq!(h.count(asked).await, 1);
    let all = run(&[&["set-pace", "--all"][..], &set].concat());
    assert_eq!(all, (true, "ok, installations: 2\n".into()));
    let row: (String, String) = sqlx::query_as("SELECT set_at, until FROM report_pace LIMIT 1")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert_eq!(t(&row.1) - t(&row.0), Duration::minutes(30));

    // Refused: neither or both of the targets, an unknown id, an interval or a time out of
    // bounds.
    for args in [
        [&["set-pace"][..], &set].concat(),
        [&["set-pace", "--all", "--install-id", ID][..], &set].concat(),
        [&["set-pace", "--install-id", "01234567"][..], &set].concat(),
        vec!["set-pace", "--all", "--every", "5", "--for", "30m"],
        vec!["set-pace", "--all", "--every", "45", "--for", "2d"],
        vec!["set-pace", "--all", "--every", "45"],
        vec!["clear-pace"],
    ] {
        let (ok, said) = run(&args);
        assert!(!ok, "{args:?}: {said}");
    }
    assert_eq!(h.count(asked).await, 2, "and nothing changed");

    let one = run(&["clear-pace", "--install-id", ID]);
    assert_eq!(one, (true, "ok, installations: 1\n".into()));
    let all = run(&["clear-pace", "--all"]);
    assert_eq!(all, (true, "ok, installations: 1\n".into()));
    assert_eq!(h.count("SELECT COUNT(*) FROM report_pace").await, 0);
    assert!(!run(&["clear-pace", "--all"]).0, "nothing to take back");
}

/// Deleting an installation takes the wish with it.
#[tokio::test]
async fn a_deleted_installation_leaves_no_wish() {
    let h = harness("").await;
    h.report(&report(ID, 1, "0.2.2")).await;
    pace::set(&h.st.pool, Some(ID), 30, 600, h.now())
        .await
        .unwrap();
    assert!(prro_collector::store::delete_installation(&h.st.pool, ID)
        .await
        .unwrap());
    assert_eq!(h.count("SELECT COUNT(*) FROM report_pace").await, 0);
}
