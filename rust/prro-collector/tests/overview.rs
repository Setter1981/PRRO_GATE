//! The overview's blocks with their figures (status strip, PCs, today and yesterday, the
//! comparison, registers needing attention, problems needing action), reports that stalled
//! while the pulses went on, green that must be earned, names, rows that are no longer current,
//! a fiscal number on two installations, and the midnight snapshot's age check.

mod common;

use std::collections::BTreeMap;

use axum::http::StatusCode;
use common::*;
use prro_collector::silence::tick;
use prro_collector::util::ts;
use prro_telemetry_contract as c;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SECRET_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

async fn pulse_now(h: &H, id: &str, secret: &str, event: Option<c::PulseEvent>) {
    let mut p = pulse(id, 1, event);
    p.sent_at = ts(h.now());
    let r = h
        .post_raw(
            c::PULSE_PATH,
            serde_json::to_vec(&p).unwrap(),
            false,
            Some(secret),
            Some(&h.key),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

/// A report made now (its period ends now) with nothing but its registers, unless the test
/// adds more.
fn report_now(h: &H, id: &str, seq: u64) -> c::Report {
    let mut r = report(id, seq, "0.1.0");
    let now = ts(h.now());
    r.sent_at = now.clone();
    r.period.to = now;
    r.counters = c::Counters::default();
    r.problems = vec![];
    r.log_errors = vec![];
    r.companions = vec![];
    r
}

async fn send(h: &H, r: &c::Report, secret: &str) {
    let resp = h.report_json(&serde_json::to_vec(r).unwrap(), secret).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
}

fn companion(component: &str, state: &str, counters: &[(&str, u64)]) -> c::Companion {
    c::Companion {
        component: component.into(),
        version: Some("0.1.0+aaaabbbb".into()),
        pid: Some(77),
        started_at: Some("2026-12-14T06:00:00Z".into()),
        updated_at: Some("2026-12-14T08:00:00Z".into()),
        stale: state == "stale",
        state: state.into(),
        host: BTreeMap::new(),
        rss_bytes: None,
        counters: counters.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        last_errors: vec![],
        counters_since: None,
    }
}

fn reg(ordinal: u32, fiscal: &str, shift: &str, worked: bool) -> c::Register {
    c::Register {
        shift_state: shift.into(),
        shift_ever_opened: Some(worked),
        free_offline_codes: if worked { 100 } else { 0 },
        ..register(ordinal, fiscal, "ONLINE")
    }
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

async fn overview(h: &H) -> String {
    let (cookie, _) = h.login().await;
    h.get("/", Some(&cookie)).await.body
}

/// Two PCs, as the owner sees them at 10:10 Kyiv on Monday the 14th. A («Кава-ПК»): on air, a
/// day of documents and codes (and yesterday's), its mirror diverged once, its recorder threw
/// once, a register holding a document, two registers never used, a new problem, a new log
/// warning, a crash. B (no label, host name «KASA-7»): silent since 08:00 Kyiv, its recorder
/// stale with the cashier's program closed, a register with A's fiscal number.
async fn seed(h: &H) {
    // Yesterday at 12:00 Kyiv: A sold 7.
    h.clock.set(t("2026-12-13T10:00:00Z"));
    let mut r = report_now(h, A, 1);
    r.registers = vec![reg(1, "4000000001", "CLOSED", true)];
    r.counters.documents = vec![c::DocCount {
        register_ordinal: None,
        doc_type: "SELL".into(),
        state: "ACK".into(),
        count: 7,
    }];
    send(h, &r, SECRET).await;
    // B at 08:00 Kyiv, then silent.
    h.clock.set(t("2026-12-14T06:00:00Z"));
    pulse_now(h, B, SECRET_B, Some(c::PulseEvent::Start)).await;
    let mut r = report_now(h, B, 1);
    r.consent_level = 2;
    r.host.hostname = Some("KASA-7".into());
    r.registers = vec![reg(1, "4000000001", "CLOSED", true)];
    r.companions = vec![companion(
        "webcheck-tee",
        "stale",
        &[("calls_forwarded", 3)],
    )];
    send(h, &r, SECRET_B).await;
    // A at 10:00 Kyiv.
    h.clock.set(t("2026-12-14T08:00:00Z"));
    pulse_now(h, A, SECRET, Some(c::PulseEvent::Start)).await;
    let mut r = report_now(h, A, 2);
    let mut held = reg(2, "4000000002", "OPENED", true);
    held.held_documents = 1;
    held.shift_opened_at = Some("2026-12-14T06:00:00Z".into());
    held.shift_open_s = Some(7200);
    r.registers = vec![
        reg(1, "4000000001", "CLOSED", true),
        held,
        reg(3, "4000000003", "CLOSED", false),
        reg(4, "4000000004", "CLOSED", false),
    ];
    let doc = |s: &str, n: u64| c::DocCount {
        register_ordinal: None,
        doc_type: "SELL".into(),
        state: s.into(),
        count: n,
    };
    r.counters.documents = vec![
        doc("ACK", 140),
        doc("REJECTED", 1),
        doc("OFFLINE_LOCAL_ACK", 2),
    ];
    r.counters.refusals = vec![c::CodeCount {
        register_ordinal: Some(1),
        code: "VALIDATION".into(),
        count: 2,
    }];
    r.counters.tax_service_errors = vec![c::CodeCount {
        register_ordinal: Some(1),
        code: "-5".into(),
        count: 1,
    }];
    r.companions = vec![
        companion(
            "webcheck-mirror",
            "alive",
            &[
                ("match", 30),
                ("diverged", 1),
                ("diverged.SUMS_DIFFER", 1),
                ("not_mirrored", 2),
                ("not_mirrored.NO_GOODS", 2),
                ("shifts_equal", 1),
                ("shifts_differ", 0),
                ("shifts_not_compared", 0),
                ("reconcile_failed", 2),
                ("spool_lines_pending", 3),
            ],
        ),
        companion(
            "webcheck-tee",
            "alive",
            &[("calls_forwarded", 50), ("webcheck_threw", 1)],
        ),
    ];
    r.problems = vec![
        problem("a1b2c3d4e5f60718", "0.1.0", 1),
        c::Problem {
            fingerprint: "ffff000000000001".into(),
            class: "OUR_DEFECT".into(),
            source: "LOG".into(),
            kind: "LOG_WARN".into(),
            code: "src/transports/dps/channel.rs:210".into(),
            register_ordinal: None,
            count: 5,
            first_seen_at: "2026-12-14T07:45:00Z".into(),
            last_seen_at: "2026-12-14T07:45:00Z".into(),
            gateway_version: "0.1.0".into(),
            document: None,
        },
    ];
    r.log_errors = report(A, 1, "0.1.0").log_errors;
    r.crashes = vec![crash("src/a.rs:1", "0.1.0", "2026-12-14T07:30:00Z")];
    send(h, &r, SECRET).await;
    prro_collector::store::set_label(&h.st.pool, A, Some("Кава-ПК"))
        .await
        .unwrap();
    h.clock.set(t("2026-12-14T08:10:00Z"));
}

#[tokio::test]
async fn the_overview_shows_every_block_with_its_figures() {
    let h = harness("").await;
    seed(&h).await;
    let page = overview(&h).await;
    let pending = h
        .count("SELECT COUNT(*) FROM alerts_log WHERE status = 'pending'")
        .await;
    assert!(pending > 0);

    // 1. The strip: on air 1, silent 1, stopped 0, never pulsed 0, stalled 0, undelivered.
    assert!(
        page.contains(&format!(
            "<tr><td>1</td><td><span class=\"b r\">1</span></td><td>0</td><td>0</td><td>0</td>\
             <td><a href=\"/alerts\"><span class=\"b y\">{pending}</span></a> (очікують \
             {pending}, прострочено за 7 днів 0)</td></tr>"
        )),
        "{page}"
    );
    assert!(page.contains("Telegram не налаштовано"));

    // 2. The PCs: names, ages, companions, health (A red: its mirror diverged today).
    let pcs = section(&page, "ПК");
    let a_link =
        format!("<a href=\"/install/{A}\">Кава-ПК</a><br><span class=\"m\">aaaaaaaa</span>");
    let b_link =
        format!("<a href=\"/install/{B}\">KASA-7</a><br><span class=\"m\">bbbbbbbb</span>");
    for needle in [
        a_link.as_str(),
        b_link.as_str(),
        "<span class=\"b g\">на зв'язку</span> 10 хв тому",
        "<span class=\"b r\">мовчить</span> 2 год 10 хв тому",
        "webcheck-mirror: <span class=\"b g\">працює</span> · 0.1.0+aaaabbbb · 10 хв тому",
        "webcheck-tee: <span class=\"b n\">програму каси закрито</span>",
        "<span class=\"b r\">погано</span> каси: yellow; розбіжність з еталоном сьогодні: \
         розбіжностей 1",
        // The gateway's own reading (350 ms ahead of the tax service).
        "поспішає на 0 с (за податковою)",
    ] {
        assert!(pcs.contains(needle), "{needle:?} in {pcs}");
    }

    // 3. Today and yesterday.
    let day = section(&page, "Сьогодні й учора");
    for needle in [
        "<tr><td>Кава-ПК</td><td>сьогодні, 14.12.2026</td><td>SELL 141 (з них REJECTED 1)</td>\
         <td><span class=\"b y\">2</span> (OFFLINE_LOCAL_ACK 2)</td><td>VALIDATION 2 (каса №1)\
         </td><td>-5 1 (каса №1)</td></tr>",
        "<tr><td>Кава-ПК</td><td>учора, 13.12.2026</td><td>SELL 7</td><td>0</td><td>—</td>\
         <td>—</td></tr>",
        "<tr><td>KASA-7</td><td>сьогодні, 14.12.2026</td><td>—</td><td>0</td><td>—</td><td>—\
         </td></tr>",
    ] {
        assert!(day.contains(needle), "{needle:?} in {day}");
    }

    // 4. The comparison.
    let cmp = section(&page, "Порівняння з еталонною програмою");
    assert!(
        cmp.contains(
            "<tr><td>Кава-ПК</td><td>сьогодні, 14.12.2026</td><td>30</td>\
             <td><span class=\"b r\">1</span> [SUMS_DIFFER 1]</td><td>2 [NO_GOODS 2]</td>\
             <td>1 / 0 / 0</td><td>50</td><td>webcheck-mirror: spool_lines_pending \
             <span class=\"b y\">3</span><br>webcheck-mirror: reconcile_failed \
             <span class=\"b y\">2</span><br>webcheck-tee: webcheck_threw \
             <span class=\"b y\">1</span></td></tr>"
        ),
        "{cmp}"
    );
    assert!(
        cmp.contains(
            "<tr><td>KASA-7</td><td>сьогодні, 14.12.2026</td><td>—</td><td>—</td>\
             <td>—</td><td>—</td><td>3</td><td>—</td></tr>"
        ),
        "{cmp}"
    );

    // 5. The registers needing attention.
    let regs = section(&page, "Каси, що потребують уваги");
    for needle in [
        "<td>Кава-ПК</td><td>каса 4000000002</td><td>production</td>\
         <td><span class=\"b y\">увага</span> утримано документів: 1</td>\
         <td>OPENED (з 14.12.2026 08:00, 2 год на час звіту)</td><td>100</td><td>1.0 із 168</td>\
         <td>1</td><td>200</td><td>10 хв тому</td>",
        "<p>Ще без зауважень: 2 каси.</p>",
        "У списках, жодного разу не працювали (не враховуються): 2 каси — ПК Кава-ПК: 2.",
        "<p class=\"err\">ФН 4000000001 звітують кілька установок: Кава-ПК, KASA-7.</p>",
    ] {
        assert!(regs.contains(needle), "{needle:?} in {regs}");
    }
    assert!(!regs.contains("4000000003") && !regs.contains("4000000004"));

    // 6. The problems: the new one with the PC and register; the log warning one line; the
    // crash of the last 24 hours.
    let probs = section(&page, "Проблеми, що потребують дій");
    for needle in [
        "<a href=\"/problem/a1b2c3d4e5f60718\">a1b2c3d4e5f60718</a></td>\
         <td>TAX_SERVICE DPS/REJECT/-5</td><td>new</td><td>Кава-ПК (каса №1)</td><td>1</td>",
        "Попередження журналу (без окремих сповіщень): відбитків 1, разів за 30 днів 5",
        "<tr><td>Кава-ПК</td><td>src/a.rs:1</td><td>0.1.0</td>\
         <td><span class=\"b r\">аварійне</span></td>",
    ] {
        assert!(probs.contains(needle), "{needle:?} in {probs}");
    }
    assert!(!probs.contains("ffff000000000001</a>"));

    // The blocks come in their order.
    let at = |h2: &str| page.find(&format!("<h2>{h2}</h2>")).unwrap();
    assert!(
        at("ПК") < at("Сьогодні й учора")
            && at("Сьогодні й учора") < at("Порівняння з еталонною програмою")
            && at("Порівняння з еталонною програмою") < at("Каси, що потребують уваги")
            && at("Каси, що потребують уваги") < at("Проблеми, що потребують дій")
    );
}

/// The list of problems names the PCs; the installation's log table puts the gateway's
/// since-its-start count beside its since-its-start first time, and the problem journal's total
/// apart, each labelled; a new log warning raises no alert of its own and goes into the
/// morning report.
#[tokio::test]
async fn problems_name_their_pcs_and_a_new_log_warning_is_only_in_the_morning_report() {
    let h = harness("").await;
    seed(&h).await;
    let (cookie, _) = h.login().await;
    let list = h.get("/problems", Some(&cookie)).await.body;
    assert!(
        list.contains(&format!("<td><a href=\"/install/{A}\">Кава-ПК</a></td>")),
        "{list}"
    );
    let inst = h.get(&format!("/install/{A}"), Some(&cookie)).await.body;
    let logs = section(&inst, "Помилки журналу");
    for needle in [
        "<th>Разів від запуску шлюзу</th><th>Вперше від запуску шлюзу</th><th>Востаннє</th>\
         <th>Разів усього (журнал проблем)</th>",
        "<td>src/transports/dps/channel.rs:210</td><td>prro::transports::dps</td><td>3</td>\
         <td>14.12.2026 09:45</td><td>14.12.2026 09:45</td><td>5</td>",
    ] {
        assert!(logs.contains(needle), "{needle:?} in {logs}");
    }
    let keys: Vec<String> = h.alerts().await.into_iter().map(|(_, k)| k).collect();
    assert!(keys.contains(&"new:a1b2c3d4e5f60718".to_string()));
    assert!(
        !keys.iter().any(|k| k.contains("ffff000000000001")),
        "no alert of its own: {keys:?}"
    );
    let mut conn = h.st.pool.acquire().await.unwrap();
    let morning = prro_collector::reports::morning(&mut conn, &h.st, h.now())
        .await
        .unwrap()
        .join("\n");
    assert!(
        morning.contains(
            "Нові попередження журналу (без окремих сповіщень): 1\n  · \
             src/transports/dps/channel.rs:210 (ffff000000000001) — ПК Кава-ПК"
        ),
        "{morning}"
    );
    assert!(morning.contains("нових проблем 1,"), "{morning}");
    drop(conn);
    // The gateway restarted: its new run counts the call site from its own start. The page
    // shows that run's count beside that run's first time — not beside the old first time.
    h.clock.set(t("2026-12-14T10:00:00Z"));
    let mut r = report_now(&h, A, 3);
    r.registers = vec![reg(1, "4000000001", "CLOSED", true)];
    r.log_errors = vec![c::LogError {
        first_at: "2026-12-14T09:30:00Z".into(),
        last_at: "2026-12-14T09:40:00Z".into(),
        count: 1,
        ..report(A, 1, "0.1.0").log_errors[0].clone()
    }];
    send(&h, &r, SECRET).await;
    let inst = h.get(&format!("/install/{A}"), Some(&cookie)).await.body;
    let logs = section(&inst, "Помилки журналу");
    assert!(
        logs.contains(
            "<td>prro::transports::dps</td><td>1</td><td>14.12.2026 11:30</td>\
             <td>14.12.2026 11:40</td><td>5</td>"
        ),
        "{logs}"
    );
}

/// Pulses keep coming, reports do not: past the limit (2 h by default) the PC is yellow
/// "reports stalled", its health is "as of" its last report, one alert says so; a report
/// again ends it with one line. Neither repeats.
#[tokio::test]
async fn reports_that_stop_while_pulses_go_on_are_yellow_alerted_once_and_end_in_one_line() {
    let h = harness("").await;
    h.clock.set(t("2026-12-14T08:00:00Z"));
    pulse_now(&h, A, SECRET, Some(c::PulseEvent::Start)).await;
    send(&h, &report_now(&h, A, 1), SECRET).await;
    for minutes in [20, 40, 60, 80, 100, 120] {
        h.clock
            .set(t("2026-12-14T08:00:00Z") + chrono::Duration::minutes(minutes));
        pulse_now(&h, A, SECRET, None).await;
        tick(&h.st).await.unwrap();
    }
    assert_eq!(h.alerts_of("reports_stalled").await, 0, "2 h: not yet");
    h.clock.set(t("2026-12-14T10:01:00Z"));
    pulse_now(&h, A, SECRET, None).await;
    tick(&h.st).await.unwrap();
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("reports_stalled").await, 1);
    let page = overview(&h).await;
    assert!(
        page.contains(
            "<tr><td>1</td><td>0</td><td>0</td><td>0</td><td><span class=\"b y\">1</span></td>"
        ),
        "{page}"
    );
    let pcs = section(&page, "ПК");
    for needle in [
        "2 год 1 хв тому <span class=\"b y\">звіти не надходять</span>",
        "станом на 14.12.2026 10:00: <span class=\"b y\">увага</span> звіти не надходять",
    ] {
        assert!(pcs.contains(needle), "{needle:?} in {pcs}");
    }
    let text: String =
        sqlx::query_scalar("SELECT text FROM alerts_log WHERE kind = 'reports_stalled'")
            .fetch_one(&h.st.pool)
            .await
            .unwrap();
    assert_eq!(
        text,
        "[звіти не надходять] aaaaaaaa: пульс є, а останній звіт 14.12 10:00 (2 год 1 хв тому)"
    );
    h.clock.set(t("2026-12-14T10:40:00Z"));
    pulse_now(&h, A, SECRET, None).await;
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("reports_stalled").await, 1, "once");
    send(&h, &report_now(&h, A, 2), SECRET).await;
    tick(&h.st).await.unwrap();
    tick(&h.st).await.unwrap();
    assert_eq!(h.alerts_of("reports_resumed").await, 1);
    assert_eq!(h.alerts_of("reports_stalled").await, 1);
    assert_eq!(
        h.count("SELECT COUNT(*) FROM installations WHERE reports_stalled_since IS NOT NULL")
            .await,
        0
    );
    let page = overview(&h).await;
    assert!(
        !section(&page, "ПК").contains("звіти не надходять"),
        "{page}"
    );
}

/// At midnight a state older than the limit is not known: a PC on air whose last report is
/// 4 hours old is recorded as unknown; a gateway stopped normally right after a report keeps
/// it (nothing changes while it is down).
#[tokio::test]
async fn at_midnight_a_state_older_than_the_limit_is_unknown_and_a_normal_stop_keeps_its_report() {
    let h = harness("").await;
    h.clock.set(t("2026-12-14T18:00:00Z")); // 20:00 Kyiv
    pulse_now(&h, A, SECRET, Some(c::PulseEvent::Start)).await;
    let mut r = report_now(&h, A, 1);
    r.registers = vec![reg(1, "4000000001", "OPENED", true)];
    send(&h, &r, SECRET).await;
    h.clock.set(t("2026-12-14T19:00:00Z")); // 21:00 Kyiv
    pulse_now(&h, B, SECRET_B, Some(c::PulseEvent::Start)).await;
    let mut r = report_now(&h, B, 1);
    r.registers = vec![reg(1, "4000000009", "OPENED", true)];
    send(&h, &r, SECRET_B).await;
    pulse_now(&h, B, SECRET_B, Some(c::PulseEvent::Stopping)).await;
    h.clock.set(t("2026-12-14T21:55:00Z"));
    pulse_now(&h, A, SECRET, None).await;
    h.clock.set(t("2026-12-14T22:00:30Z")); // 00:00:30 Kyiv
    tick(&h.st).await.unwrap();
    let rows: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT install_id, fiscal_number, known FROM midnight_shifts ORDER BY install_id",
    )
    .fetch_all(&h.st.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            (A.to_string(), "4000000001".to_string(), false),
            (B.to_string(), "4000000009".to_string(), true),
        ]
    );
}

/// Green is earned: a register that never opened a shift is not green and not counted — the
/// overview has one collapsed line for those; a register that has worked without a key end
/// date is yellow «немає даних».
#[tokio::test]
async fn a_never_used_register_is_not_green_and_a_worked_one_without_data_is_yellow() {
    let h = harness("").await;
    let mut r = report_now(&h, A, 1);
    let mut no_key = reg(1, "4000000001", "CLOSED", true);
    no_key.key_expires_in_days = None;
    r.registers = vec![
        no_key,
        reg(2, "4000000002", "CLOSED", false),
        reg(3, "4000000003", "CLOSED", false),
        reg(4, "4000000004", "CLOSED", false),
    ];
    send(&h, &r, SECRET).await;
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT health, health_reasons FROM registers ORDER BY ordinal")
            .fetch_all(&h.st.pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [
            (
                "yellow".to_string(),
                "немає даних: строк дії ключа".to_string()
            ),
            ("unused".to_string(), String::new()),
            ("unused".to_string(), String::new()),
            ("unused".to_string(), String::new()),
        ]
    );
    let page = overview(&h).await;
    let regs = section(&page, "Каси, що потребують уваги");
    assert!(
        regs.contains("<span class=\"b y\">увага</span> немає даних: строк дії ключа")
            && regs.contains(
                "У списках, жодного разу не працювали (не враховуються): 3 каси — ПК aaaaaaaa: 3."
            )
            && !regs.contains("Ще без зауважень"),
        "{regs}"
    );
}

/// A PC is named by its label, else by its host name, else by the id's first 8 characters —
/// on the pages and in the alerts; never by the bare id alone.
#[tokio::test]
async fn a_pc_without_a_label_is_named_by_its_host_name_else_by_the_ids_first_8_characters() {
    let h = harness("").await;
    let mut r = report_now(&h, A, 1);
    r.consent_level = 2;
    r.host.hostname = Some("KASA-7".into());
    r.problems = vec![problem("a1b2c3d4e5f60718", "0.1.0", 1)];
    send(&h, &r, SECRET).await;
    send(&h, &report_now(&h, B, 1), SECRET_B).await;
    let page = overview(&h).await;
    assert!(page.contains(&format!("<a href=\"/install/{A}\">KASA-7</a>")));
    assert!(page.contains(&format!("<a href=\"/install/{B}\">bbbbbbbb</a>")));
    for id in [A, B] {
        assert!(!page.contains(&format!(">{id}<")), "the bare id as a name");
    }
    let text: String = sqlx::query_scalar("SELECT text FROM alerts_log WHERE kind = 'new_problem'")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert!(
        text.ends_with("— KASA-7 (aaaaaaaa), версія 0.1.0"),
        "{text}"
    );
    let (cookie, _) = h.login().await;
    let inst = h.get(&format!("/install/{A}"), Some(&cookie)).await.body;
    assert!(inst.contains("<h1>ПК KASA-7</h1>"), "{inst}");
    let problem_page = h.get("/problem/a1b2c3d4e5f60718", Some(&cookie)).await.body;
    assert!(problem_page.contains(&format!("<a href=\"/install/{A}\">KASA-7</a>")));
    // A label, once set, wins.
    prro_collector::store::set_label(&h.st.pool, A, Some("Кава-ПК"))
        .await
        .unwrap();
    assert!(overview(&h)
        .await
        .contains(&format!("<a href=\"/install/{A}\">Кава-ПК</a>")));
}

/// A register removed from a gateway keeps its own row (by fiscal number — the ordinals after it
/// shift) and is shown "not in the last report", not with its old state; so is a companion no
/// longer reported. Neither is taken as open at midnight or open now.
#[tokio::test]
async fn rows_missing_from_the_newest_report_are_shown_so_and_keep_their_own_history() {
    let h = harness("").await;
    h.clock.set(t("2026-12-14T08:00:00Z"));
    pulse_now(&h, A, SECRET, Some(c::PulseEvent::Start)).await;
    let mut r = report_now(&h, A, 1);
    let mut third = reg(3, "4000000003", "CLOSED", true);
    third.held_documents = 1;
    r.registers = vec![
        reg(1, "4000000001", "CLOSED", true),
        reg(2, "4000000002", "OPENED", true),
        third.clone(),
    ];
    r.companions = vec![
        companion("webcheck-mirror", "alive", &[("match", 1)]),
        companion("webcheck-tee", "alive", &[("calls_forwarded", 1)]),
    ];
    send(&h, &r, SECRET).await;
    // 4000000002 removed at 11:00 Kyiv: 4000000003 is the second now; the recorder is gone.
    h.clock.set(t("2026-12-14T09:00:00Z"));
    pulse_now(&h, A, SECRET, None).await;
    let mut r = report_now(&h, A, 2);
    third.ordinal = 2;
    r.registers = vec![reg(1, "4000000001", "CLOSED", true), third];
    r.companions = vec![companion("webcheck-mirror", "alive", &[("match", 2)])];
    send(&h, &r, SECRET).await;
    let rows: Vec<(String, i64, String, i64)> = sqlx::query_as(
        "SELECT fiscal_number, ordinal, shift_state, held_documents FROM registers \
         ORDER BY fiscal_number",
    )
    .fetch_all(&h.st.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            ("4000000001".to_string(), 1, "CLOSED".to_string(), 0),
            ("4000000002".to_string(), 2, "OPENED".to_string(), 0),
            ("4000000003".to_string(), 2, "CLOSED".to_string(), 1),
        ]
    );
    let page = overview(&h).await;
    let regs = section(&page, "Каси, що потребують уваги");
    assert!(
        regs.contains(
            "<td>aaaaaaaa</td><td>каса 4000000002</td><td>—</td><td><span class=\"b n\">не в \
             останньому звіті</span> (востаннє 14.12.2026 10:00)</td><td>—</td>"
        ),
        "{regs}"
    );
    assert!(
        regs.contains("<td>каса 4000000003</td>")
            && regs.contains("утримано документів: 1")
            && !regs.contains("OPENED"),
        "{regs}"
    );
    assert!(
        section(&page, "ПК").contains(
            "webcheck-tee: <span class=\"b n\">не в останньому звіті</span> (востаннє \
             14.12.2026 10:00)"
        ),
        "{page}"
    );
    let (cookie, _) = h.login().await;
    let inst = h.get(&format!("/install/{A}"), Some(&cookie)).await.body;
    assert!(
        inst.contains(
            "<span class=\"b n\">не в останньому звіті</span> (востаннє 14.12.2026 10:00)"
        ),
        "{inst}"
    );
    let mut conn = h.st.pool.acquire().await.unwrap();
    let evening = prro_collector::reports::evening(&mut conn, &h.st, h.now())
        .await
        .unwrap()
        .join("\n");
    assert!(evening.contains("Відкритих змін зараз немає."), "{evening}");
    drop(conn);
    h.clock.set(t("2026-12-14T21:59:00Z"));
    pulse_now(&h, A, SECRET, None).await;
    let mut r = report_now(&h, A, 3);
    r.registers = vec![reg(1, "4000000001", "CLOSED", true)];
    send(&h, &r, SECRET).await;
    h.clock.set(t("2026-12-14T22:00:30Z"));
    tick(&h.st).await.unwrap();
    assert_eq!(h.count("SELECT COUNT(*) FROM midnight_shifts").await, 0);
}
