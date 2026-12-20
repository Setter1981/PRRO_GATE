//! Steps 5–6: pages (login lock-out, CSRF, escaping, sub-path) and Telegram alerts (each kind
//! once, grouped, rate-limited, retried, never blocking ingestion).

mod common;

use std::time::Instant;

use axum::http::StatusCode;
use chrono::Duration;
use common::*;
use prro_collector::silence::tick;
use prro_telemetry_contract as c;
use std::sync::atomic::Ordering;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SECRET_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const TOKEN: &str = "123456:SECRET-BOT-TOKEN";

fn tg_config(base: &str, extra: &str) -> String {
    format!(
        "[telegram]\nbot_token = \"{TOKEN}\"\nchat_id = \"-1001\"\napi_base = \"{base}\"\ntimeout_seconds = 2\n{extra}"
    )
}

#[tokio::test]
async fn pages_need_a_login_and_lock_out_after_repeated_failures() {
    let h = harness("[ui]\nlockout_failures = 5\nlockout_minutes = 15\ncookie_secure = true").await;
    let r = h.get("/", None).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.headers["location"], "/login");
    assert_eq!(h.get("/problems", None).await.status, StatusCode::SEE_OTHER);
    assert_eq!(
        h.get("/install/x", Some("prro_collector_session=forged"))
            .await
            .status,
        StatusCode::SEE_OTHER
    );
    for _ in 0..4 {
        assert_eq!(
            h.post_form("/login", "password=wrong", None).await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        h.post_form("/login", "password=wrong", None).await.status,
        StatusCode::UNAUTHORIZED
    );
    // Locked: even the right password is refused.
    let right = format!("password={}", PASSWORD.replace(' ', "+"));
    assert_eq!(
        h.post_form("/login", &right, None).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Another address is not locked by this one.
    *h.ip.lock().unwrap() = [10, 0, 0, 9];
    let ok = h.post_form("/login", &right, None).await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER);
    let cookie = ok.headers["set-cookie"].to_str().unwrap();
    assert!(
        cookie.contains("HttpOnly")
            && cookie.contains("SameSite=Strict")
            && cookie.contains("Secure")
    );
    *h.ip.lock().unwrap() = [10, 0, 0, 1];
    h.clock.advance(Duration::minutes(16));
    assert_eq!(
        h.post_form("/login", &right, None).await.status,
        StatusCode::SEE_OTHER
    );
}

#[tokio::test]
async fn every_post_needs_the_sessions_csrf_token() {
    let h = harness("").await;
    h.report(&report(A, 1, "0.1.0")).await;
    let (cookie, csrf) = h.login().await;
    let fp = "/problem/a1b2c3d4e5f60718";
    let r = h
        .post_form(fp, "status=known&fixed_in=&note=x", Some(&cookie))
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = h
        .post_form(
            fp,
            "csrf=deadbeef&status=known&fixed_in=&note=x",
            Some(&cookie),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = h
        .post_form(
            fp,
            &format!("csrf={csrf}&status=fixed&fixed_in=0.2.0&note=done"),
            Some(&cookie),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let (status, fixed): (String, String) =
        sqlx::query_as("SELECT status, fixed_in_version FROM problems")
            .fetch_one(&h.st.pool)
            .await
            .unwrap();
    assert_eq!((status.as_str(), fixed.as_str()), ("fixed", "0.2.0"));
    let r = h
        .post_form(
            &format!("/install/{A}"),
            "label=Shop&time_zone=Europe/Kyiv&quiet_from=22:00&quiet_to=07:00",
            Some(&cookie),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = h
        .post_form(
            &format!("/install/{A}"),
            &format!(
                "csrf={csrf}&label=Shop+1&time_zone=Europe/Kyiv&quiet_from=21:00&quiet_to=08:00"
            ),
            Some(&cookie),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(h.get("/", Some(&cookie)).await.body.contains("Shop 1"));
    // Without a session a POST goes to the login page; logout needs the token too.
    assert_eq!(
        h.post_form(fp, &format!("csrf={csrf}&status=new"), None)
            .await
            .status,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        h.post_form("/logout", "", Some(&cookie)).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.post_form("/logout", &format!("csrf={csrf}"), Some(&cookie))
            .await
            .status,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        h.get("/", Some(&cookie)).await.status,
        StatusCode::SEE_OTHER,
        "logged out"
    );
}

fn poison(v: &mut serde_json::Value, n: &mut u32) {
    use serde_json::Value;
    match v {
        Value::String(s) => {
            *n += 1;
            *s = format!("<script>alert({n})</script>\"'&");
        }
        Value::Array(a) => a.iter_mut().for_each(|x| poison(x, n)),
        Value::Object(m) => {
            let old = std::mem::take(m);
            for (k, mut val) in old {
                poison(&mut val, n);
                *n += 1;
                m.insert(format!("<script>k{n}</script>{k}"), val);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn script_planted_in_every_text_field_is_escaped_on_every_page() {
    let h = harness("").await;
    let mut r = report(A, 1, "0.1.0");
    r.consent_level = 2;
    r.host.hostname = Some("pc".into());
    r.crashes = vec![crash("src/a.rs:1", "0.1.0", "2026-12-14T07:00:00Z")];
    r.crashes[0].message = Some("boom".into());
    r.log_errors[0].last_message = Some("msg".into());
    r.user_reports = vec![c::UserReport {
        at: "2026-12-14T07:00:00Z".into(),
        register_ordinal: Some(1),
        text: Some("Не друкує".into()),
    }];
    r.companions[0].last_errors = vec![c::CompanionError {
        at: "t".into(),
        kind: "k".into(),
        text: Some("e".into()),
    }];
    r.cases = Some(vec![case("a1b2c3d4e5f60718")]);
    let mut v = serde_json::to_value(&r).unwrap();
    let mut n = 0;
    // Every string value (and every key of the free-form maps) — but the envelope's own keys
    // must stay, so poison the values of each section.
    for section in [
        "gateway",
        "host",
        "process",
        "registers",
        "counters",
        "problems",
        "crashes",
        "log_errors",
        "companions",
        "user_reports",
        "cases",
        "pc_clock",
        "period",
    ] {
        let s = &mut v[section];
        poison_values(s, &mut n);
    }
    v["sent_at"] = serde_json::Value::String("<script>sent</script>".into());
    // The case belongs to the (poisoned) problem, so the problem page shows it.
    v["cases"][0]["problem_fingerprint"] = v["problems"][0]["fingerprint"].clone();
    // The free-form maps' keys too.
    poison(&mut v["companions"][0]["counters"], &mut n);
    poison(&mut v["companions"][0]["host"], &mut n);
    let resp = h
        .report_json(&serde_json::to_vec(&v).unwrap(), SECRET)
        .await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    // The fingerprint itself is poisoned: find it.
    let fp: String = sqlx::query_scalar("SELECT fingerprint FROM problems")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert!(fp.contains("<script>"));
    assert_eq!(h.count("SELECT COUNT(*) FROM cases").await, 1);
    let (cookie, csrf) = h.login().await;
    // The label is ours but typed by a person: poison it too.
    h.post_form(
        &format!("/install/{A}"),
        &format!("csrf={csrf}&label=%3Cscript%3Elabel%3C%2Fscript%3E&time_zone=Europe/Kyiv&quiet_from=22:00&quiet_to=07:00"),
        Some(&cookie),
    )
    .await;
    let enc: String = fp
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    let mut escaped_seen = 0;
    for path in [
        "/".to_string(),
        format!("/install/{A}"),
        "/problems".into(),
        format!("/problem/{enc}"),
        "/crashes".into(),
        "/versions".into(),
        "/alerts".into(),
        "/search?q=%3Cscript%3E".into(),
        format!("/search?q={A}"),
    ] {
        let page = h.get(&path, Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{path}");
        assert!(
            !page.body.to_lowercase().contains("<script"),
            "unescaped on {path}"
        );
        escaped_seen += page.body.matches("&lt;script&gt;").count();
        assert!(page.headers["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("default-src 'none'"));
    }
    assert!(
        escaped_seen > 50,
        "the planted values are shown, escaped ({escaped_seen})"
    );
}

fn poison_values(v: &mut serde_json::Value, n: &mut u32) {
    use serde_json::Value;
    match v {
        Value::String(s) => {
            *n += 1;
            *s = format!("<script>alert({n})</script>\"'&");
        }
        Value::Array(a) => a.iter_mut().for_each(|x| poison_values(x, n)),
        Value::Object(m) => m.values_mut().for_each(|x| poison_values(x, n)),
        _ => {}
    }
}

#[tokio::test]
async fn a_sub_path_behind_the_web_server() {
    let h = harness("base_path = \"/collector\"").await;
    assert_eq!(h.pulse(&pulse(A, 1, None)).await.status, StatusCode::OK);
    let r = h.get("/", None).await;
    assert_eq!(r.headers["location"], "/collector/login");
    let (cookie, _) = h.login().await;
    let page = h.get("/", Some(&cookie)).await.body;
    assert!(page.contains(&format!("href=\"/collector/install/{A}\"")));
}

/// Every alert kind, raised twice: Telegram gets each once, grouped into one message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telegram_receives_each_alert_kind_once() {
    let tg = telegram_stub(0).await;
    let h = harness(&tg_config(
        &tg.base,
        "[alerts]\nstopped_register_minutes = 15",
    ))
    .await;
    // did not come up (B): a week of 09:00 starts, stopped normally yesterday.
    h.clock.set(t("2026-12-13T17:00:00Z"));
    let p = |seq, ev| {
        let mut p = pulse(B, seq, ev);
        p.install_id = B.into();
        p
    };
    let r = h
        .post_raw(
            c::PULSE_PATH,
            serde_json::to_vec(&p(1, Some(c::PulseEvent::Stopping))).unwrap(),
            false,
            Some(SECRET_B),
            Some(&h.key),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    for d in 1..=7 {
        let day = (chrono::NaiveDate::from_ymd_opt(2026, 12, 14).unwrap() - Duration::days(d))
            .to_string();
        sqlx::query(
            "INSERT OR REPLACE INTO pulse_hours (install_id, day, bitmap) VALUES (?, ?, ?)",
        )
        .bind(B)
        .bind(day)
        .bind(1i64 << 9)
        .execute(&h.st.pool)
        .await
        .unwrap();
    }
    h.clock.set(t(MONDAY_10_KYIV));
    for round in 0..2u64 {
        // new problem + crash + health red (a stopped register) + silent.
        let mut r = report(
            A,
            1 + round * 10,
            if round == 0 { "0.1.9" } else { "0.2.0" },
        );
        r.problems = vec![problem(
            "a1b2c3d4e5f60718",
            &r.gateway.version.clone(),
            1 + round,
        )];
        r.crashes = vec![crash("src/a.rs:1", "0.1.9", "2026-12-14T07:00:00Z")];
        r.registers[0] = register(1, "4000162280", "BLOCKED");
        assert_eq!(h.report(&r).await.status, StatusCode::OK);
        if round == 0 {
            prro_collector::store::set_problem_status(
                &h.st.pool,
                "a1b2c3d4e5f60718",
                "fixed",
                Some("0.2.0"),
                None,
            )
            .await
            .unwrap();
            h.pulse(&pulse(A, 1, None)).await;
        }
        // regression on round 1 (seen on 0.2.0 after "fixed in 0.2.0").
        h.clock.advance(Duration::minutes(16)); // the register stopped > 15 min; A silent > 30 after round 1
        h.free.store(5 * GIB + 1, Ordering::SeqCst); // the collector's own disk close to its guard
        tick(&h.st).await.unwrap();
        h.clock.advance(Duration::minutes(16));
        tick(&h.st).await.unwrap();
        prro_collector::alerts::flush(&h.st).await.unwrap();
    }
    let texts = tg.texts.lock().unwrap().clone();
    let all = texts.join("\n---\n");
    for marker in [
        "Нова проблема",
        "Регресія",
        "src/a.rs:1",
        "стан червоний",
        "[мовчить]",
        "[не запустилася]",
        "[каса зупинена]",
        "вільно на диску",
        "ранкове зведення",
    ] {
        assert_eq!(all.matches(marker).count(), 1, "{marker} in:\n{all}");
    }
    let kinds: Vec<String> = h.alerts().await.into_iter().map(|(k, _)| k).collect();
    for k in [
        "new_problem",
        "regression",
        "crash",
        "health_red",
        "silent",
        "did_not_come_up",
        "register_stopped",
        "quota",
        "digest",
    ] {
        assert_eq!(
            kinds.iter().filter(|x| *x == k).count(),
            1,
            "{k}: {kinds:?}"
        );
    }
    assert!(texts.len() <= 3, "grouped: {} messages", texts.len());
    // The token is in the address only (the stub saw it), never in a text.
    assert!(tg
        .paths
        .lock()
        .unwrap()
        .iter()
        .all(|p| p == &format!("bot{TOKEN}")));
    assert!(!all.contains("SECRET-BOT-TOKEN"));
    assert_eq!(
        h.count("SELECT COUNT(*) FROM alerts_log WHERE status != 'sent'")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telegram_is_rate_limited_and_retried_with_backoff() {
    let tg = telegram_stub(1).await;
    let h = harness(&tg_config(&tg.base, "max_messages_per_hour = 1")).await;
    h.report(&report(A, 1, "0.1.0")).await; // a new problem
    assert_eq!(
        prro_collector::alerts::flush(&h.st).await.unwrap(),
        0,
        "the stub fails once"
    );
    let (attempts, err): (i64, String) =
        sqlx::query_as("SELECT attempts, last_error FROM alerts_log")
            .fetch_one(&h.st.pool)
            .await
            .unwrap();
    assert_eq!((attempts, err.as_str()), (1, "status 500"));
    assert!(!err.contains(TOKEN));
    assert_eq!(
        prro_collector::alerts::flush(&h.st).await.unwrap(),
        0,
        "backing off"
    );
    assert_eq!(
        tg.paths.lock().unwrap().len(),
        1,
        "no call while backing off"
    );
    h.clock.advance(Duration::seconds(31));
    assert_eq!(prro_collector::alerts::flush(&h.st).await.unwrap(), 1);
    // The hourly budget (1) is spent: a new alert waits.
    let mut r = report(A, 2, "0.1.0");
    r.problems = vec![problem("0000000000000002", "0.1.0", 1)];
    h.report(&r).await;
    assert_eq!(prro_collector::alerts::flush(&h.st).await.unwrap(), 0);
    h.clock.advance(Duration::minutes(61));
    assert_eq!(prro_collector::alerts::flush(&h.st).await.unwrap(), 1);
    assert_eq!(tg.texts.lock().unwrap().len(), 2);
}

/// Without Telegram an alert is not given up: it waits. When a token appears, the alerts
/// younger than a day are sent and the older ones are marked expired and counted in ONE line —
/// no flood; every one, with its delivery state, is on the page «Сповіщення».
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn alerts_wait_while_telegram_is_off_then_the_young_are_sent_and_the_old_expire_in_one_line()
{
    let h = harness("").await; // no token
    h.clock.set(t("2026-12-13T02:00:00Z"));
    let mut r = report(A, 1, "0.1.0");
    r.problems = (0..50u64)
        .map(|i| c::Problem {
            code: format!("OLD-{i}"),
            ..problem(&format!("{i:016x}"), "0.1.0", 1)
        })
        .collect();
    assert_eq!(h.report(&r).await.status, StatusCode::OK);
    assert_eq!(prro_collector::alerts::flush(&h.st).await.unwrap(), 0);
    h.clock.set(t("2026-12-14T07:00:00Z"));
    let mut r = report(A, 2, "0.1.0");
    r.problems = vec![c::Problem {
        code: "YOUNG".into(),
        ..problem("00000000000young", "0.1.0", 1)
    }];
    assert_eq!(h.report(&r).await.status, StatusCode::OK);
    assert_eq!(prro_collector::alerts::flush(&h.st).await.unwrap(), 0);
    assert_eq!(
        h.count("SELECT COUNT(*) FROM alerts_log WHERE status = 'pending'")
            .await,
        51,
        "they wait"
    );
    let (cookie, _) = h.login().await;
    let page = h.get("/", Some(&cookie)).await.body;
    assert!(
        page.contains(
            "<a href=\"/alerts\"><span class=\"b y\">51</span></a> (очікують 51, прострочено за 7 \
             днів 0)"
        ),
        "{page}"
    );

    // A token appears (the collector restarted with it), at 10:00 Kyiv on the 14th.
    h.clock.set(t("2026-12-14T08:00:00Z"));
    let tg = telegram_stub(0).await;
    let mut cfg = prro_collector::config::Config::parse(&tg_config(&tg.base, "")).unwrap();
    cfg.database = h.st.cfg.database.clone();
    let on = prro_collector::state::build(
        cfg,
        h.st.pool.clone(),
        h.st.db_path.clone(),
        h.clock.clone(),
        prro_collector::state::DiskProbe::Fixed(h.free.clone()),
    );
    assert_eq!(
        prro_collector::alerts::flush(&on).await.unwrap(),
        2,
        "the young alert and the one line"
    );
    let sent = tg.texts.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "one message: {sent:?}");
    assert!(sent[0].contains("DPS/REJECT/YOUNG"), "{}", sent[0]);
    assert!(
        sent[0].contains("Не доставлено сповіщень: 50 — Telegram був вимкнений або недоступний"),
        "{}",
        sent[0]
    );
    assert!(!sent[0].contains("OLD-"), "an old one sent: {}", sent[0]);
    assert_eq!(
        h.count("SELECT COUNT(*) FROM alerts_log WHERE status = 'expired'")
            .await,
        50
    );
    assert_eq!(
        h.count("SELECT COUNT(*) FROM alerts_log WHERE status = 'pending'")
            .await,
        0
    );
    assert_eq!(prro_collector::alerts::flush(&on).await.unwrap(), 0);
    assert_eq!(tg.texts.lock().unwrap().len(), 1, "nothing more");
    // Each on the page, with its delivery state.
    let alerts = h.get("/alerts", Some(&cookie)).await.body;
    assert_eq!(
        alerts
            .matches("<span class=\"b r\">не доставлено (прострочено)</span>")
            .count(),
        50
    );
    assert_eq!(
        alerts
            .matches("<span class=\"b g\">надіслано</span> 14.12.2026 10:00")
            .count(),
        2
    );
    assert!(alerts.contains("DPS/REJECT/OLD-49"));
    let page = h.get("/", Some(&cookie)).await.body;
    assert!(
        page.contains(
            "<a href=\"/alerts\"><span class=\"b y\">50</span></a> (очікують 0, прострочено за 7 \
             днів 50)"
        ),
        "{page}"
    );
}

/// The page «Сповіщення» keeps the morning and evening reports as they were (or would have
/// been) sent.
#[tokio::test]
async fn the_alerts_page_keeps_the_morning_and_evening_texts() {
    let h = harness("").await;
    h.report(&report(A, 1, "0.1.0")).await;
    h.clock.set(t("2026-12-14T19:00:00Z")); // 21:00 Kyiv: both are due
    tick(&h.st).await.unwrap();
    let (cookie, _) = h.login().await;
    let page = h.get("/alerts", Some(&cookie)).await.body;
    let reports = page
        .split("<h2>Ранкові та вечірні зведення</h2>")
        .nth(1)
        .unwrap();
    for needle in [
        "· ранкове · <span class=\"b y\">очікує</span></h3><pre>PRRO: ранкове зведення 14.12.2026 21:00",
        "· вечірнє · <span class=\"b y\">очікує</span></h3><pre>PRRO: вечірнє зведення за 14.12.2026, сьогодні до 21:00",
    ] {
        assert!(reports.contains(needle), "{needle:?} in {reports}");
    }
    let log = page
        .split("<h2>Журнал сповіщень</h2>")
        .nth(1)
        .unwrap()
        .split("<h2>")
        .next()
        .unwrap();
    assert!(
        log.contains("new_problem") && !log.contains("PRRO: ранкове"),
        "{log}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sending_never_blocks_ingestion() {
    // A "Telegram" that accepts and never answers.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await {
            held.push(s);
        }
    });
    let h = std::sync::Arc::new(harness(&tg_config(&format!("http://{addr}"), "")).await);
    h.report(&report(A, 1, "0.1.0")).await;
    let st = h.st.clone();
    let flushing = tokio::spawn(async move { prro_collector::alerts::flush(&st).await });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let started = Instant::now();
    assert_eq!(
        h.report(&report(A, 2, "0.1.0")).await.status,
        StatusCode::OK
    );
    assert_eq!(h.pulse(&pulse(A, 1, None)).await.status, StatusCode::OK);
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(flushing.await.unwrap().unwrap(), 0, "timed out, will retry");
    let err: String = sqlx::query_scalar("SELECT last_error FROM alerts_log LIMIT 1")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert!(
        err.starts_with("transport") && !err.contains(TOKEN),
        "{err}"
    );
}
