//! The morning and evening reports (from a seeded database), their once-per-day keys across a
//! restart, the split past one Telegram message, the midnight snapshot of open shifts (its
//! time zone, once per night, a silent PC as unknown), the chain → business → shop grouping,
//! and the operator's names (`set-label`, `set-chain`).

mod common;

use std::collections::BTreeMap;

use axum::http::StatusCode;
use common::*;
use prro_collector::reports;
use prro_collector::silence::tick;
use prro_collector::store::{set_chain, set_label};
use prro_telemetry_contract as c;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccc";
const SECRET_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SECRET_C: &str = "cccccccccccccccccccccccccccccccccccc";

async fn post_pulse(h: &H, p: &c::Pulse, secret: &str) {
    let r = h
        .post_raw(
            c::PULSE_PATH,
            serde_json::to_vec(p).unwrap(),
            false,
            Some(secret),
            Some(&h.key),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

async fn post_report(h: &H, r: &c::Report, secret: &str) {
    let resp = h.report_json(&serde_json::to_vec(r).unwrap(), secret).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
}

fn pulse_of(id: &str, seq: u64, event: Option<c::PulseEvent>, now: &str) -> c::Pulse {
    let mut p = pulse(id, seq, event);
    p.sent_at = now.into();
    p.build = Some("0.1.0+16706dfe".into());
    p.target = Some("x86_64-pc-windows-msvc".into());
    p
}

fn shop_register(ordinal: u32, fiscal: &str, shift: &str) -> c::Register {
    c::Register {
        shift_state: shift.into(),
        shift_ever_opened: Some(true),
        tax_number: Some("12345678".into()),
        org_name: Some("ТОВ Ромашка".into()),
        point_name: Some("Кава на розі".into()),
        address: Some("01001, Україна, м. Київ, вул. Тиха, 1".into()),
        ..register(ordinal, fiscal, "ONLINE")
    }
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

fn tee(pid: u32, started: &str, forwarded: u64) -> c::Companion {
    c::Companion {
        component: "webcheck-tee".into(),
        counters: BTreeMap::from([("calls_forwarded".to_string(), forwarded)]),
        ..mirror(pid, started, &[])
    }
}

async fn texts(h: &H) -> (Vec<String>, Vec<String>) {
    let mut conn = h.st.pool.acquire().await.unwrap();
    let m = reports::morning(&mut conn, &h.st, h.now()).await.unwrap();
    let e = reports::evening(&mut conn, &h.st, h.now()).await.unwrap();
    (m, e)
}

/// Three PCs: A (named, its registers in a chain's business, an open shift, a held document,
/// its mirror restarted inside the day, its recorder running since yesterday), B (a gateway of
/// before the registers' names: its register stays under the PC), C (enrolled, nothing more).
async fn seed(h: &H) {
    set_chain(&h.st.pool, "12345678", Some("Кавова мережа"), h.now())
        .await
        .unwrap();
    // Yesterday: A's recorder already counted 100 calls.
    h.clock.set(t("2026-12-13T16:00:00Z"));
    let mut r = report(A, 1, "0.1.0");
    r.period.to = "2026-12-13T16:00:00Z".into();
    r.counters = c::Counters::default();
    r.registers = vec![shop_register(1, "4000000001", "CLOSED")];
    r.companions = vec![tee(77, "2026-12-13T06:00:00Z", 100)];
    post_report(h, &r, SECRET).await;
    // Today.
    h.clock.set(t("2026-12-14T06:00:00Z"));
    post_pulse(
        h,
        &pulse_of(A, 1, Some(c::PulseEvent::Start), "2026-12-14T06:00:00Z"),
        SECRET,
    )
    .await;
    let mut r = report(A, 2, "0.1.0");
    r.gateway.build = Some("0.1.0+16706dfe".into());
    r.gateway.target = Some("x86_64-pc-windows-msvc".into());
    let mut open = shop_register(1, "4000000001", "OPENED");
    open.shift_opened_at = Some("2026-12-14T06:01:00Z".into());
    open.shift_open_s = Some(60);
    let mut held = shop_register(2, "4000000002", "CLOSED");
    held.held_documents = 1;
    let quiet = shop_register(3, "4000000003", "CLOSED");
    r.registers = vec![open.clone(), held.clone(), quiet.clone()];
    r.companions = vec![
        mirror(
            100,
            "2026-12-14T06:00:00Z",
            &[
                ("match", 10),
                ("diverged", 1),
                ("diverged.AMOUNT", 1),
                ("not_mirrored", 2),
                ("not_mirrored.NO_GOODS", 2),
            ],
        ),
        tee(77, "2026-12-13T06:00:00Z", 120),
    ];
    post_report(h, &r, SECRET).await;
    // The mirror restarted at 12:00 (a new pid): its counters start from zero.
    h.clock.set(t("2026-12-14T12:00:00Z"));
    post_pulse(
        h,
        &pulse_of(A, 1, Some(c::PulseEvent::Start), "2026-12-14T12:00:00Z"),
        SECRET,
    )
    .await;
    let mut r = report(A, 3, "0.1.0");
    r.gateway.build = Some("0.1.0+16706dfe".into());
    r.gateway.target = Some("x86_64-pc-windows-msvc".into());
    r.counters = c::Counters::default();
    open.shift_open_s = Some(6 * 3600 - 60);
    r.registers = vec![open.clone(), held.clone(), quiet.clone()];
    r.companions = vec![
        mirror(
            100,
            "2026-12-14T06:00:00Z",
            &[
                ("match", 30),
                ("diverged", 2),
                ("diverged.AMOUNT", 1),
                ("diverged.VAT", 1),
                ("not_mirrored", 2),
                ("not_mirrored.NO_GOODS", 2),
            ],
        ),
        tee(77, "2026-12-13T06:00:00Z", 145),
    ];
    post_report(h, &r, SECRET).await;
    let mut r = report(A, 4, "0.1.0");
    r.gateway.build = Some("0.1.0+16706dfe".into());
    r.gateway.target = Some("x86_64-pc-windows-msvc".into());
    r.counters = c::Counters::default();
    r.registers = vec![open, held, quiet];
    r.companions = vec![
        mirror(
            200,
            "2026-12-14T12:00:00Z",
            &[
                ("match", 5),
                ("diverged", 0),
                ("not_mirrored", 1),
                ("not_mirrored.X", 1),
            ],
        ),
        // The recorder runs on: a report names every companion there is.
        tee(77, "2026-12-13T06:00:00Z", 145),
    ];
    post_report(h, &r, SECRET).await;
    set_label(&h.st.pool, A, Some("Кава-ПК")).await.unwrap();
    // B: an older gateway — no names, no tax number.
    let mut p = pulse(B, 1, None);
    p.sent_at = "2026-12-14T12:00:00Z".into();
    post_pulse(h, &p, SECRET_B).await;
    let mut r = report(B, 1, "0.1.0");
    r.counters = c::Counters::default();
    r.companions = vec![];
    r.registers = vec![register(1, "4000000009", "ONLINE")];
    post_report(h, &r, SECRET_B).await;
    // C: one pulse, nothing else.
    let mut p = pulse(C, 1, None);
    p.sent_at = "2026-12-14T12:00:00Z".into();
    post_pulse(h, &p, SECRET_C).await;
}

#[tokio::test]
async fn the_two_reports_from_a_seeded_database() {
    let h = harness("").await;
    seed(&h).await;
    // Both reports as of 14:10 Kyiv.
    h.clock.set(t("2026-12-14T12:10:00Z"));
    let (morning, evening) = texts(&h).await;
    println!(
        "=== MORNING ===\n{}\n=== EVENING ===\n{}",
        morning.join("\n---\n"),
        evening.join("\n---\n")
    );
    assert_eq!(morning.len(), 1);
    let m = &morning[0];
    for needle in [
        "PRRO: ранкове зведення 14.12.2026 14:10",
        "▪ ПК Кава-ПК — 0.1.0+16706dfe, x86_64-pc-windows-msvc · Windows 10 Pro 22H2 (19045.5247), x86_64",
        "кас: 3 (зупинено 0, з утриманими документами 1, з документом без фіналу понад 10 хв 0)",
        "супутні: webcheck-mirror — працює, 0.1.0+aaaabbbb; webcheck-tee — працює, 0.1.0+aaaabbbb",
        "■ Мережа «Кавова мережа»",
        "▪ ТОВ Ромашка (12345678)",
        "◦ Кава на розі, м. Київ, вул. Тиха, 1",
        "  · каса 4000000002: утримано документів: 1",
        "  ще 2 каси без зауважень",
        "▪ ПК bbbbbbbb (каси без податкового номера — шлюз старої версії)",
        "◦ точка без назви: 1 каса без зауважень",
        "▪ ПК cccccccc — 0.1.0 · ОС невідома",
        "О 00:00: знімка змін немає",
        "За добу (з 13.12 14:10): нових проблем 1, падінь 0; ПК мовчать: 0 з 3",
        "Потребує уваги: ПК Кава-ПК, нові проблеми чи падіння.",
    ] {
        assert!(m.contains(needle), "{needle:?} in\n{m}");
    }
    assert_eq!(evening.len(), 1);
    let e = &evening[0];
    for needle in [
        // The shops' day so far (Kyiv), not the UTC one.
        "PRRO: вечірнє зведення за 14.12.2026, сьогодні до 14:10",
        "▪ ПК Кава-ПК\n  документи: 147 — RETURN 3 (ACK 3); SALE 143 (ACK 140, OFFLINE_LOCAL_ACK 2, REJECTED 1); SERVICE_IN 1 (ACK 1)",
        "⚠ не у фінальному стані на час звітів дня: OFFLINE_LOCAL_ACK 2",
        "податкова: онлайн-продажів 140, до 1 с 97%, понад 1 с 3% (понад 5 с 0%)",
        "запусків служби 2, з них після нештатної зупинки 1",
        // The mirror: 30 + 5 matched (the restart counted from zero), 2 diverged, 3 not
        // mirrored; the recorder since yesterday's 100: 45.
        "webcheck-mirror: віддзеркалено 37: збіглося 35, розбіжностей 2 [AMOUNT 1, VAT 1]; не віддзеркалено 3 [NO_GOODS 2, X 1]",
        "webcheck-tee: передано викликів 45",
        "▪ ПК cccccccc: за день даних немає",
        "Відкриті зміни зараз",
        "  · каса 4000000001: OPENED, з 14.12 08:01 (5 год 59 хв на час звіту 14.12 14:00)",
    ] {
        assert!(e.contains(needle), "{needle:?} in\n{e}");
    }
    // Counts and names only: no amounts, no cashier.
    assert!(!m.contains("2500") && !e.contains("Хліб"));
}

#[tokio::test]
async fn each_report_is_recorded_once_a_day_from_its_hour_also_across_a_restart() {
    let h = harness("").await;
    post_pulse(&h, &pulse(A, 1, None), SECRET).await;
    let count = |kind: &'static str| {
        let h = &h;
        async move {
            h.count(&format!(
                "SELECT COUNT(*) FROM alerts_log WHERE kind = '{kind}'"
            ))
            .await
        }
    };
    h.clock.set(t("2026-12-14T06:59:00Z")); // 08:59 Kyiv
    tick(&h.st).await.unwrap();
    assert_eq!(count("digest").await, 0, "before 09:00");
    h.clock.set(t("2026-12-14T07:00:00Z"));
    tick(&h.st).await.unwrap();
    tick(&h.st).await.unwrap();
    assert_eq!(count("digest").await, 1);
    // A restart: a new state over the same database.
    let again = prro_collector::state::build(
        h.st.cfg.clone(),
        h.st.pool.clone(),
        h.st.db_path.clone(),
        h.clock.clone(),
        prro_collector::state::DiskProbe::Fixed(h.free.clone()),
    );
    tick(&again).await.unwrap();
    assert_eq!(count("digest").await, 1, "still once after a restart");
    h.clock.set(t("2026-12-14T18:59:00Z"));
    tick(&again).await.unwrap();
    assert_eq!(count("evening_report").await, 0, "before 21:00");
    h.clock.set(t("2026-12-14T19:00:00Z"));
    tick(&again).await.unwrap();
    tick(&h.st).await.unwrap();
    assert_eq!(count("evening_report").await, 1);
    let keys: Vec<(String, String)> = h.alerts().await;
    assert!(keys.contains(&("digest".into(), "digest:2026-12-14".into())));
    assert!(keys.contains(&("evening_report".into(), "evening:2026-12-14".into())));
    // The next day: each again.
    h.clock.set(t("2026-12-15T19:30:00Z"));
    tick(&h.st).await.unwrap();
    assert_eq!(
        (count("digest").await, count("evening_report").await),
        (2, 2)
    );
}

#[tokio::test]
async fn the_former_digest_of_the_day_counts_as_that_mornings_report_and_each_can_be_off() {
    let h = harness("[alerts]\nevening_report = false").await;
    post_pulse(&h, &pulse(A, 1, None), SECRET).await;
    // Sent by the collector before the upgrade, this morning.
    sqlx::query(
        "INSERT INTO alerts_log (created_at, kind, dedup_key, text, status, next_attempt_at) \
         VALUES ('2026-12-14T07:00:00Z', 'digest', 'digest:2026-12-14', 'PRRO: зведення за добу', \
         'sent', '2026-12-14T07:00:00Z')",
    )
    .execute(&h.st.pool)
    .await
    .unwrap();
    h.clock.set(t("2026-12-14T20:00:00Z"));
    tick(&h.st).await.unwrap();
    assert_eq!(h.count("SELECT COUNT(*) FROM alerts_log").await, 1);
    let h2 = harness("[alerts]\nmorning_report = false\nevening_report_hour = 20").await;
    h2.clock.set(t("2026-12-14T18:00:00Z"));
    tick(&h2.st).await.unwrap();
    assert_eq!(
        h2.alerts().await,
        [(
            "evening_report".to_string(),
            "evening:2026-12-14".to_string()
        )]
    );
}

/// Forty PCs make a morning report longer than one message: it is split between PCs, every
/// part under the limit and numbered, keyed `digest:<date>`, `…:2`, …; Telegram gets each part
/// as a message of its own, whole, and the pending alerts grouped in another — also inside
/// quiet hours.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_report_goes_in_parts_each_its_own_message_also_in_quiet_hours() {
    let tg = telegram_stub(0).await;
    let h = harness(&format!(
        "[telegram]\nbot_token = \"T\"\nchat_id = \"-1\"\napi_base = \"{}\"\nmax_messages_per_hour = 100\n\
         [alerts]\nevening_report_hour = 23\nmorning_report = false",
        tg.base
    ))
    .await;
    for i in 1..=40u32 {
        let id = format!("{i:032x}");
        let secret = format!("{i:036x}");
        post_pulse(&h, &pulse(&id, 1, None), &secret).await;
        let mut r = report(&id, 1, "0.1.0");
        r.problems = vec![];
        r.companions = vec![];
        post_report(&h, &r, &secret).await;
        set_label(
            &h.st.pool,
            &id,
            Some(&format!("Магазин номер {i} на довгій вулиці міста")),
        )
        .await
        .unwrap();
    }
    // A pending alert.
    let mut r = report(&format!("{:032x}", 1), 2, "0.1.0");
    r.problems = vec![problem("a1b2c3d4e5f60718", "0.1.0", 1)];
    post_report(&h, &r, &format!("{:036x}", 1)).await;
    // 23:00 Kyiv: inside the installations' quiet hours (22:00–07:00).
    h.clock.set(t("2026-12-14T21:00:00Z"));
    tick(&h.st).await.unwrap();
    let parts: Vec<(String, String)> = sqlx::query_as(
        "SELECT dedup_key, text FROM alerts_log WHERE kind = 'evening_report' ORDER BY id",
    )
    .fetch_all(&h.st.pool)
    .await
    .unwrap();
    assert!(parts.len() > 1, "{}", parts.len());
    let n = parts.len();
    for (k, (key, text)) in parts.iter().enumerate() {
        let want = if k == 0 {
            "evening:2026-12-14".to_string()
        } else {
            format!("evening:2026-12-14:{}", k + 1)
        };
        assert_eq!(key, &want);
        assert!(text.chars().count() <= reports::PART_CHARS);
        assert!(text.contains(&format!("({}/{n})", k + 1)), "{text}");
    }
    prro_collector::alerts::flush(&h.st).await.unwrap();
    let sent = tg.texts.lock().unwrap().clone();
    assert_eq!(sent.len(), n + 1, "the alert, then every part on its own");
    assert!(sent[0].contains("Нова проблема"));
    for (k, (_, text)) in parts.iter().enumerate() {
        assert_eq!(&sent[k + 1], text, "part {} whole", k + 1);
    }
    for i in 1..=40 {
        let label = format!("Магазин номер {i} на довгій вулиці міста");
        assert_eq!(
            sent.iter()
                .filter(|s| s.contains(&format!("▪ ПК {label}\n")))
                .count(),
            1,
            "{label}: in exactly one part"
        );
    }
    assert_eq!(
        h.count("SELECT COUNT(*) FROM alerts_log WHERE status != 'sent'")
            .await,
        0
    );
}

async fn midnight_rows(h: &H) -> Vec<(String, String, i64, String, bool)> {
    sqlx::query_as(
        "SELECT night, install_id, ordinal, state, known FROM midnight_shifts \
         ORDER BY night, install_id, ordinal",
    )
    .fetch_all(&h.st.pool)
    .await
    .unwrap()
}

/// The night's snapshot at 00:00 in the collector's zone (Kyiv, not UTC): a register open
/// across midnight is listed, one its last report closed at 23:59 is not, a silent PC's
/// register is unknown — never closed; once per night, also across a restart at 00:00.
#[tokio::test]
async fn at_midnight_the_open_shifts_are_recorded_once_and_a_silent_pc_is_unknown() {
    let h = harness("").await;
    // 23:30 Kyiv: A works with two shifts open; B goes silent with one open.
    h.clock.set(t("2026-12-14T20:00:00Z"));
    post_pulse(&h, &pulse(B, 1, None), SECRET_B).await;
    let mut r = report(B, 1, "0.1.0");
    r.registers = vec![register(1, "4000000009", "ONLINE")];
    post_report(&h, &r, SECRET_B).await;
    h.clock.set(t("2026-12-14T21:30:00Z"));
    let mut across = shop_register(1, "4000000001", "OPENED");
    across.shift_opened_at = Some("2026-12-14T06:01:00Z".into());
    across.shift_open_s = Some(15 * 3600 + 29 * 60);
    let mut r = report(A, 1, "0.1.0");
    r.registers = vec![across.clone(), shop_register(2, "4000000002", "OPENED")];
    post_report(&h, &r, SECRET).await;
    // 23:59 Kyiv: the last report before midnight has register 2 closed.
    h.clock.set(t("2026-12-14T21:59:00Z"));
    post_pulse(&h, &pulse(A, 1, None), SECRET).await;
    let mut r = report(A, 2, "0.1.0");
    r.registers = vec![across.clone(), shop_register(2, "4000000002", "CLOSED")];
    post_report(&h, &r, SECRET).await;
    tick(&h.st).await.unwrap();
    assert!(midnight_rows(&h).await.is_empty(), "23:59 Kyiv: not yet");
    // 00:00:30 Kyiv = 22:00:30 UTC.
    h.clock.set(t("2026-12-14T22:00:30Z"));
    tick(&h.st).await.unwrap();
    let want = vec![
        (
            "2026-12-15".to_string(),
            A.to_string(),
            1,
            "OPENED".to_string(),
            true,
        ),
        (
            "2026-12-15".to_string(),
            B.to_string(),
            1,
            "OPENED".to_string(),
            false,
        ),
    ];
    assert_eq!(midnight_rows(&h).await, want);
    // A restart at 00:01, and a report that closes register 1 and opens register 2 after
    // midnight: the night stays as taken (not taken again, register 2 not added).
    let again = prro_collector::state::build(
        h.st.cfg.clone(),
        h.st.pool.clone(),
        h.st.db_path.clone(),
        h.clock.clone(),
        prro_collector::state::DiskProbe::Fixed(h.free.clone()),
    );
    h.clock.set(t("2026-12-14T22:01:00Z"));
    let mut r = report(A, 3, "0.1.0");
    r.registers = vec![
        shop_register(1, "4000000001", "CLOSED"),
        shop_register(2, "4000000002", "OPENED"),
    ];
    post_report(&h, &r, SECRET).await;
    tick(&again).await.unwrap();
    assert_eq!(midnight_rows(&h).await, want);
    // UTC midnight (02:00 Kyiv) is no midnight here.
    h.clock.set(t("2026-12-15T00:00:30Z"));
    tick(&again).await.unwrap();
    assert_eq!(h.count("SELECT COUNT(*) FROM midnight_snapshots").await, 1);
    // The morning report names them; register 1 is closed now.
    h.clock.set(t("2026-12-15T07:00:00Z"));
    let mut conn = h.st.pool.acquire().await.unwrap();
    let m = reports::morning(&mut conn, &h.st, h.now())
        .await
        .unwrap()
        .join("\n");
    drop(conn);
    println!("=== MORNING AFTER MIDNIGHT ===\n{m}");
    for needle in [
        "О 00:00 була відкрита зміна (стан за останнім звітом перед знімком о 15.12 00:00):",
        "▪ ТОВ Ромашка (12345678)",
        "  · каса 4000000001: OPENED, відкрита 14.12 08:01 (на час звіту 15 год 29 хв); зараз закрита",
        "О 00:00 невідомо — ПК мовчав або його звіти застаріли:",
        "  · каса 4000000009: останній звіт 14.12 22:00: OPENED",
        "зміни, відкриті опівночі",
    ] {
        assert!(m.contains(needle), "{needle:?} in\n{m}");
    }
    assert!(
        !m.contains("4000000002: OPENED"),
        "closed by its last report"
    );
    // The installation page keeps the history.
    let (cookie, _) = h.login().await;
    let page = h.get(&format!("/install/{A}"), Some(&cookie)).await.body;
    assert!(page.contains("Зміни, відкриті о 00:00") && page.contains("2026-12-15"));
    assert!(page.contains("Кава на розі, м. Київ, вул. Тиха, 1 · каса 4000000001"));

    // The next night everything is closed and B speaks again.
    h.clock.set(t("2026-12-15T21:50:00Z"));
    post_pulse(&h, &pulse(A, 1, None), SECRET).await;
    let mut r = report(A, 4, "0.1.0");
    r.registers = vec![
        shop_register(1, "4000000001", "CLOSED"),
        shop_register(2, "4000000002", "CLOSED"),
    ];
    post_report(&h, &r, SECRET).await;
    post_pulse(&h, &pulse(B, 2, None), SECRET_B).await;
    let mut r = report(B, 2, "0.1.0");
    let mut closed = register(1, "4000000009", "ONLINE");
    closed.shift_state = "CLOSED".into();
    r.registers = vec![closed];
    post_report(&h, &r, SECRET_B).await;
    h.clock.set(t("2026-12-15T22:00:10Z"));
    tick(&h.st).await.unwrap();
    h.clock.set(t("2026-12-16T07:00:00Z"));
    let mut conn = h.st.pool.acquire().await.unwrap();
    let m = reports::morning(&mut conn, &h.st, h.now())
        .await
        .unwrap()
        .join("\n");
    assert!(m.contains("О 00:00 усі зміни були закриті."), "{m}");
}

#[tokio::test]
async fn labels_and_chains_are_set_and_cleared_and_a_deleted_installation_leaves_the_chain() {
    let h = harness("").await;
    post_pulse(&h, &pulse(A, 1, None), SECRET).await;
    let mut r = report(A, 1, "0.1.0");
    r.registers = vec![shop_register(1, "4000000001", "CLOSED")];
    post_report(&h, &r, SECRET).await;
    assert!(set_label(&h.st.pool, A, Some("  Кава-ПК ")).await.unwrap());
    assert!(!set_label(&h.st.pool, "no-such", Some("x")).await.unwrap());
    assert!(
        set_chain(&h.st.pool, "12345678", Some("Кавова мережа"), h.now())
            .await
            .unwrap()
    );
    assert!(
        !set_chain(&h.st.pool, "12 34", Some("x"), h.now())
            .await
            .unwrap(),
        "not a tax number"
    );
    let dump = prro_collector::export::export(&h.st.pool, None, false)
        .await
        .unwrap();
    assert_eq!(dump["installations"][0]["label"], "Кава-ПК");
    assert_eq!(dump["chains"][0]["name"], "Кавова мережа");
    assert_eq!(dump["registers"][0]["tax_number"], "12345678");
    assert_eq!(dump["registers"][0]["org_name"], "ТОВ Ромашка");
    assert_eq!(dump["registers"][0]["point_name"], "Кава на розі");
    let (cookie, _) = h.login().await;
    for q in [
        "12345678",
        "%D0%A0%D0%BE%D0%BC%D0%B0%D1%88%D0%BA%D0%B0",
        "4000000001",
        "%D0%9A%D0%B0%D0%B2%D0%BE%D0%B2%D0%B0",
    ] {
        let page = h.get(&format!("/search?q={q}"), Some(&cookie)).await.body;
        assert!(page.contains(&format!("/install/{A}")), "search {q}");
    }
    let inst = h.get(&format!("/install/{A}"), Some(&cookie)).await.body;
    assert!(inst.contains("Кавова мережа / ТОВ Ромашка (12345678)"));
    assert!(set_label(&h.st.pool, A, None).await.unwrap());
    assert!(set_chain(&h.st.pool, "12345678", None, h.now())
        .await
        .unwrap());
    assert!(
        !set_chain(&h.st.pool, "12345678", None, h.now())
            .await
            .unwrap(),
        "nothing to clear"
    );
    assert!(
        set_chain(&h.st.pool, "12345678", Some("Кавова мережа"), h.now())
            .await
            .unwrap()
    );
    // Deleting the installation removes its registers (numbers and names) — not the chain.
    assert!(prro_collector::store::delete_installation(&h.st.pool, A)
        .await
        .unwrap());
    assert_eq!(
        h.count("SELECT COUNT(*) FROM registers WHERE tax_number = '12345678' OR fiscal_number = '4000000001'").await,
        0
    );
    assert_eq!(h.count("SELECT COUNT(*) FROM chains").await, 1);
}
