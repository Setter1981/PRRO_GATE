//! What an installation is like, as its newest report says: the gateway's updates (on or off, only
//! by the button, what waits, how the last installation ended), each register's settings and the
//! number of its cashiers — kept as sent, shown in the overview's row and on the installation's
//! page; from a gateway that does not send them, "—", never "off".

mod common;

use common::*;
use prro_telemetry_contract as c;

const NEW: &str = "11111111111111111111111111111111";
const OLD: &str = "22222222222222222222222222222222";
const SECRET_OLD: &str = "22222222222222222222222222222222aa";

fn reg(ordinal: u32, fiscal: &str, worked: bool) -> c::Register {
    c::Register {
        shift_ever_opened: Some(worked),
        ..register(ordinal, fiscal, "ONLINE")
    }
}

/// A gateway that says everything: three registers, one never worked and without a cashier; its
/// mirror compared three shifts, one of them different.
fn full(seq: u64) -> c::Report {
    let mut r = report(NEW, seq, "0.2.2");
    r.updates = Some(c::Updates {
        enabled: true,
        channel: Some("demo".into()),
        only_by_button: Some(true),
        waiting: Some(c::UpdateWaiting {
            version: "0.3.0".into(),
            since: Some("2026-12-13T09:00:00Z".into()),
        }),
        last_install: Some(c::UpdateInstall {
            version: "0.2.2".into(),
            at: "2026-12-12T03:10:00Z".into(),
            outcome: "confirmed".into(),
        }),
        ..c::Updates::default()
    });
    r.registers = vec![
        c::Register {
            settings: Some(c::RegisterSettings {
                excise_allowed: Some(true),
                excise_whole_units_only: Some(false),
                cash_between_shifts: Some("CARRY".into()),
                offline_limits_lifted: Some(false),
                auto_code_request: Some(true),
            }),
            cashiers: Some(2),
            ..reg(1, "4000000001", true)
        },
        c::Register {
            settings: Some(c::RegisterSettings {
                excise_allowed: Some(false),
                excise_whole_units_only: Some(true),
                cash_between_shifts: Some("RESET".into()),
                offline_limits_lifted: Some(true),
                auto_code_request: Some(false),
            }),
            cashiers: Some(1),
            ..reg(2, "4000000002", true)
        },
        // One setting could not be read there; nobody can work on it.
        c::Register {
            settings: Some(c::RegisterSettings {
                cash_between_shifts: Some("<SOMEDAY>".into()),
                ..c::RegisterSettings::default()
            }),
            cashiers: Some(0),
            ..reg(3, "4000000003", false)
        },
    ];
    r.companions[0].counters = [
        ("shifts_equal", 2),
        ("shifts_differ", 1),
        ("shifts_not_compared", 0),
    ]
    .map(|(k, v)| (k.to_string(), v))
    .into();
    r
}

/// The cells of the row that holds `what`, in the part of the page under `heading`.
fn row(page: &str, heading: &str, what: &str) -> Vec<String> {
    let from = page
        .find(&format!("<h2>{heading}</h2>"))
        .unwrap_or_else(|| panic!("no {heading}: {page}"));
    let part = &page[from + 4..];
    let part = &part[..part.find("<h2>").unwrap_or(part.len())];
    let row = part
        .split("<tr>")
        .find(|r| r.contains(what))
        .unwrap_or_else(|| panic!("no {what}: {part}"));
    row.split("<td>")
        .skip(1)
        .map(|cell| cell[..cell.find("</td>").unwrap()].to_string())
        .collect()
}

/// The last five cells of an installation's row of the overview: the updates, what waits, the last
/// installation, registers, shifts.
async fn overview(h: &H, cookie: &str, id: &str) -> Vec<String> {
    let page = h.get("/", Some(cookie)).await.body;
    let row = row(&page, "ПК", &format!("/install/{id}"));
    assert_eq!(row.len(), 12);
    row[7..].to_vec()
}

async fn page(h: &H, cookie: &str, id: &str) -> String {
    h.get(&format!("/install/{id}"), Some(cookie)).await.body
}

/// A register's cells of the page's table of settings, after its name.
fn settings(page: &str, fiscal: &str) -> Vec<String> {
    row(page, "Налаштування кас", fiscal)[1..].to_vec()
}

async fn send_old(h: &H) {
    let mut r = report(OLD, 1, "0.2.1");
    r.registers = vec![reg(1, "4000000009", true)];
    r.companions = vec![];
    let sent = h
        .report_json(&serde_json::to_vec(&r).unwrap(), SECRET_OLD)
        .await;
    assert_eq!(sent.status, 200, "{}", sent.body);
}

#[tokio::test]
async fn the_overviews_row_says_what_the_installation_is_like() {
    let h = harness("").await;
    let mut r = full(1);
    assert_eq!(h.report(&r).await.status, 200);
    send_old(&h).await;
    let (cookie, _) = h.login().await;
    assert_eq!(
        overview(&h, &cookie, NEW).await,
        [
            "увімкнені<br>канал demo<br>лише за кнопкою",
            "0.3.0 (з 13.12.2026 11:00)",
            "0.2.2: встановлено, працює, 12.12.2026 05:10",
            "2 / 3",
            "сьогодні 2 / <span class=\"b r\">1</span>",
        ]
    );
    // A gateway from before says nothing of its updates: that is not "off".
    assert_eq!(
        overview(&h, &cookie, OLD).await,
        ["—", "—", "—", "1 / 1", "—"]
    );

    // Off, installed by itself, nothing waits; an outcome this collector has no words for goes as
    // it came, escaped.
    r.seq = 2;
    let u = r.updates.as_mut().unwrap();
    u.enabled = false;
    u.only_by_button = Some(false);
    u.waiting = None;
    for (outcome, words) in [
        ("rolled_back", "не запрацювала, повернуто попередню"),
        ("not_installed", "не встановлено"),
        ("<new>", "&lt;new&gt;"),
    ] {
        r.updates
            .as_mut()
            .unwrap()
            .last_install
            .as_mut()
            .unwrap()
            .outcome = outcome.into();
        assert_eq!(h.report(&r).await.status, 200);
        r.seq += 1;
        assert_eq!(
            overview(&h, &cookie, NEW).await[..3],
            [
                "<span class=\"b n\">вимкнені</span><br>канал demo".to_string(),
                "—".to_string(),
                format!("0.2.2: {words}, 12.12.2026 05:10"),
            ]
        );
    }

    // A register gone from the newest, later report is not counted.
    h.clock.set(t("2026-12-14T09:00:00Z"));
    r.registers.pop();
    r.registers.pop();
    assert_eq!(h.report(&r).await.status, 200);
    assert_eq!(overview(&h, &cookie, NEW).await[3], "1 / 1");
    // One that only ever pulsed has no registers to count.
    let known = pulse("33333333333333333333333333333333", 1, None);
    assert_eq!(h.pulse(&known).await.status, 200);
    assert_eq!(overview(&h, &cookie, &known.install_id).await[3], "—");
}

#[tokio::test]
async fn the_installations_page_says_the_same_in_full_and_of_each_register() {
    let h = harness("").await;
    let r = full(1);
    assert_eq!(h.report(&r).await.status, 200);
    let (cookie, _) = h.login().await;
    let shown = page(&h, &cookie, NEW).await;
    assert!(
        shown.contains(
            "<p id=\"updates-installed\">Оновлення: увімкнені; встановлюються: лише за кнопкою \
             на ПК; чекає на встановлення: 0.3.0 (з 13.12.2026 11:00); останнє встановлення: \
             0.2.2: встановлено, працює, 12.12.2026 05:10</p>"
        ),
        "{shown}"
    );
    assert_eq!(
        settings(&shown, "4000000001"),
        [
            "2",
            "дозволено",
            "ні",
            "переходить до наступної",
            "діє",
            "так"
        ]
    );
    assert_eq!(
        settings(&shown, "4000000002"),
        ["1", "не дозволено", "так", "обнуляється", "знято", "ні"]
    );
    assert_eq!(
        settings(&shown, "4000000003"),
        [
            "<span class=\"b y\">немає касира</span>",
            "—",
            "—",
            "&lt;SOMEDAY&gt;",
            "—",
            "—"
        ]
    );

    // Kept as sent.
    let kept: Vec<(Option<String>, Option<i64>)> =
        sqlx::query_as("SELECT settings_json, cashiers FROM registers ORDER BY ordinal")
            .fetch_all(&h.st.pool)
            .await
            .unwrap();
    for (sent, (settings, cashiers)) in r.registers.iter().zip(kept) {
        assert_eq!(
            sent.settings,
            serde_json::from_str(&settings.unwrap()).unwrap()
        );
        assert_eq!(sent.cashiers.map(i64::from), cashiers);
    }
}

/// Reports sent one after another arrive within one second: the one of the higher number is the
/// newest, and what it does not name was not in it — also when the collector's clock went back.
#[tokio::test]
async fn of_two_reports_in_one_moment_the_later_number_says_what_there_is() {
    let h = harness("").await;
    let (cookie, _) = h.login().await;
    let shown = || async {
        let page = h.get("/", Some(&cookie)).await.body;
        let row = row(&page, "ПК", &format!("/install/{NEW}"));
        (
            row[10].clone(),
            row[4].starts_with("webcheck-mirror: <span class=\"b n\">не в останньому звіті"),
        )
    };
    let one = |seq| {
        let mut r = full(seq);
        r.registers.truncate(1);
        r.companions.clear();
        r
    };
    let (all, only_one) = (("2 / 3".to_string(), false), ("1 / 1".to_string(), true));
    assert_eq!(h.report(&full(1)).await.status, 200);
    assert_eq!(shown().await, all);
    assert_eq!(h.report(&one(3)).await.status, 200);
    assert_eq!(shown().await, only_one);
    // The late one between them changes nothing.
    assert_eq!(h.report(&full(2)).await.status, 200);
    assert_eq!(shown().await, only_one);
    // Named again, they are there again.
    assert_eq!(h.report(&full(4)).await.status, 200);
    assert_eq!(shown().await, all);

    h.clock.set(t("2026-12-14T07:58:00Z"));
    assert_eq!(h.report(&one(5)).await.status, 200);
    assert_eq!(shown().await, only_one);
}

/// An older gateway — or this one gone back to an older version — says none of it: "—" everywhere,
/// and nothing of the newer report stays; a register no longer reported does not keep its settings
/// on the page.
#[tokio::test]
async fn an_old_gateways_page_says_nothing_rather_than_off() {
    let h = harness("").await;
    let dashes = vec!["—".to_string(); 6];
    send_old(&h).await;
    let (cookie, _) = h.login().await;
    let shown = page(&h, &cookie, OLD).await;
    assert!(
        shown.contains("<p id=\"updates-installed\">Оновлення: —</p>"),
        "{shown}"
    );
    assert_eq!(settings(&shown, "4000000009"), dashes);

    assert_eq!(h.report(&full(1)).await.status, 200);
    h.clock.set(t("2026-12-14T09:00:00Z"));
    let mut back = report(NEW, 2, "0.2.1");
    back.registers = vec![reg(1, "4000000001", true)];
    assert_eq!(h.report(&back).await.status, 200);
    let shown = page(&h, &cookie, NEW).await;
    assert_eq!(settings(&shown, "4000000001"), dashes, "sent no more");
    assert_eq!(settings(&shown, "4000000002"), dashes, "reported no more");
    assert_eq!(settings(&shown, "4000000003"), dashes);
    assert_eq!(overview(&h, &cookie, NEW).await[..3], ["—", "—", "—"]);
}
