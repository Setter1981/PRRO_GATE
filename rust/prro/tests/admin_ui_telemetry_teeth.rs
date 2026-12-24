//! Teeth for the admin page's "Надсилання розробнику" switch and "Повідомити про проблему":
//! what is stored, what is refused, the session and CSRF checks, and when the reporter is
//! woken. Nothing is sent anywhere: the collector address is a closed local port and the
//! reporter loop is not running.

use std::sync::Arc;
use std::time::Duration as StdDuration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use prro::telemetry::{consent, TelemetryHandle};
use sqlx::SqlitePool;
use tower::ServiceExt;

const FN: &str = "4000000001";
const HOST: &str = "127.0.0.1:18090";

struct Stand {
    _dir: tempfile::TempDir,
    main: SqlitePool,
    router: axum::Router,
    wake: Arc<tokio::sync::Notify>,
    /// The reporter's queue folder, when telemetry is part of the admin state.
    queue_dir: Option<std::path::PathBuf>,
}

async fn stand() -> Stand {
    stand_with(Some("http://127.0.0.1:9"), true).await
}

/// `url`: the `[telemetry] url` of the config (`None` — no collector address);
/// `telemetry`: whether the admin state carries the telemetry handle at all.
async fn stand_with(url: Option<&str>, telemetry: bool) -> Stand {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("main.db");
    let sdb = dir.path().join("secure.db");
    let main = prro::db::open_pool(&db).await.unwrap();
    let secure = prro::db::open_secure_pool(&sdb).await.unwrap();
    let url_line = url.map(|u| format!("url = \"{u}\"\n")).unwrap_or_default();
    let cfg = prro::config::AppConfig::from_toml(&format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
         secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n\n\
         [telemetry]\n{url_line}enrollment_key = \"ENROLL-KEY-5\"\n",
        db.display().to_string().replace('\\', "/"),
        sdb.display().to_string().replace('\\', "/")
    ))
    .unwrap();
    let wake = Arc::new(tokio::sync::Notify::new());
    let handle = TelemetryHandle::new(&cfg, wake.clone(), chrono::Utc::now());
    let queue_dir = telemetry.then(|| handle.queue_dir.clone());
    let state = prro::admin_ui::AdminUiState::with_clock(
        main.clone(),
        secure.clone(),
        None,
        HOST.parse().unwrap(),
        Arc::new(prro::services::time_budget::SystemClock),
        10,
    );
    let state = if telemetry {
        state.with_telemetry(handle)
    } else {
        state
    };
    Stand {
        _dir: dir,
        main,
        router: prro::admin_ui::router(state),
        wake,
        queue_dir,
    }
}

async fn woken(n: &tokio::sync::Notify) -> bool {
    tokio::time::timeout(StdDuration::from_millis(100), n.notified())
        .await
        .is_ok()
}

async fn body_of(r: axum::response::Response) -> String {
    let b = axum::body::to_bytes(r.into_body(), 1 << 24).await.unwrap();
    String::from_utf8(b.to_vec()).unwrap()
}

fn get(path: &str, cookie: &str) -> Request<Body> {
    Request::get(path)
        .header("host", HOST)
        .header("cookie", cookie)
        .body(Body::empty())
        .unwrap()
}

fn post(path: &str, cookie: &str, form: &str) -> Request<Body> {
    Request::post(path)
        .header("host", HOST)
        .header("origin", format!("http://{HOST}"))
        .header("cookie", cookie)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.to_string()))
        .unwrap()
}

fn location(r: &axum::response::Response) -> &str {
    r.headers()
        .get("location")
        .map(|v| v.to_str().unwrap())
        .unwrap_or("")
}

/// Sign in with the factory PIN: (session cookie, csrf token).
async fn sign_in(router: &axum::Router) -> (String, String) {
    let page = router
        .clone()
        .oneshot(
            Request::get("/login")
                .header("host", HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let token = page
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .find(|c| c.starts_with("prro_login_csrf="))
        .unwrap()
        .trim_start_matches("prro_login_csrf=")
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let r = router
        .clone()
        .oneshot(post(
            "/login",
            &format!("prro_login_csrf={token}"),
            &format!("csrf={token}&pin=2101"),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    let session = r
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_string())
        .find(|c| !c.starts_with("prro_login_csrf="))
        .unwrap();
    let page = body_of(
        router
            .clone()
            .oneshot(get("/problemy", &session))
            .await
            .unwrap(),
    )
    .await;
    let csrf = page
        .split("name=\"csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string();
    (session, csrf)
}

#[tokio::test]
async fn the_switch_wakes_the_reporter_only_when_it_turns_sending_on() {
    let s = stand().await;
    let (session, csrf) = sign_in(&s.router).await;
    let set = |form: String| {
        let router = s.router.clone();
        let session = session.clone();
        async move {
            router
                .oneshot(post("/shliuz/telemetriia", &session, &form))
                .await
                .unwrap()
        }
    };

    let r = set(format!("csrf={csrf}&level1=1")).await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    assert_eq!(consent::level(&s.main).await.unwrap(), 1);
    assert!(
        woken(&s.wake).await,
        "on: the reporter is woken to send soon"
    );

    let r = set(format!("csrf={csrf}")).await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    assert_eq!(consent::level(&s.main).await.unwrap(), 0);
    assert!(!woken(&s.wake).await, "off: nothing to send, nobody woken");

    let r = set(format!("csrf={csrf}&level1=1&level2=1")).await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    assert_eq!(consent::level(&s.main).await.unwrap(), 2);
    assert!(woken(&s.wake).await, "on again: woken");
}

async fn kept(pool: &SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT fiscal_number, text FROM user_reports ORDER BY rowid")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn journal_reports(pool: &SqlitePool) -> Vec<prro::problems::store::ProblemRow> {
    prro::problems::store::list(pool, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.kind == prro::problems::KIND_USER_REPORT)
        .collect()
}

#[tokio::test]
async fn a_report_is_kept_only_from_a_signed_in_page_and_names_only_a_register_number() {
    let s = stand().await;
    let (session, csrf) = sign_in(&s.router).await;
    let report = |cookie: String, form: String| {
        let router = s.router.clone();
        async move {
            router
                .oneshot(post("/problemy/povidomyty", &cookie, &form))
                .await
                .unwrap()
        }
    };
    let form = |kasa: &str| format!("csrf={csrf}&text=printer+stopped&kasa={kasa}");

    // No session: to the sign-in page, nothing kept.
    let r = report("x=y".into(), form(FN)).await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&r), "/login");
    // A forged form: refused, nothing kept.
    let r = report(
        session.clone(),
        format!("csrf=forged&text=printer+stopped&kasa={FN}"),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert!(kept(&s.main).await.is_empty());
    assert!(journal_reports(&s.main).await.is_empty());

    // Signed in: kept, in the journal under the register, back to the journal page.
    let r = report(session.clone(), form(FN)).await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&r), "/problemy");
    assert_eq!(
        kept(&s.main).await,
        vec![(FN.to_string(), "printer stopped".to_string())]
    );
    let rows = journal_reports(&s.main).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].fiscal_number.as_str(), rows[0].source.as_str()),
        (FN, "USER")
    );
    assert_eq!(
        rows[0].class(),
        prro::problems::ProblemClass::OperatorAction
    );

    // Not a register's number (ten letters, five digits): kept for the gateway as a whole.
    report(session.clone(), form("ABCDEFGHIJ")).await;
    report(session.clone(), form("12345")).await;
    let registers: Vec<String> = kept(&s.main).await.into_iter().map(|(f, _)| f).collect();
    assert_eq!(
        registers,
        vec![FN.to_string(), String::new(), String::new()]
    );
}

/// One checkbox of a page: `(checked, disabled)`; `None` when the page has no such box.
fn checkbox(page: &str, name: &str) -> Option<(bool, bool)> {
    let at = page.find(&format!("name=\"{name}\""))?;
    let start = page[..at].rfind("<input")?;
    let end = at + page[at..].find('>')?;
    let tag = &page[start..end];
    Some((tag.contains(" checked"), tag.contains(" disabled")))
}

async fn gateway_page(s: &Stand, session: &str) -> String {
    body_of(
        s.router
            .clone()
            .oneshot(get("/shliuz", session))
            .await
            .unwrap(),
    )
    .await
}

/// The "Шлюз" page is where the owner sees which consent is in force.
#[tokio::test]
async fn the_gateway_page_shows_the_consent_in_force() {
    // A collector address configured: each stored level checks exactly its boxes.
    let s = stand().await;
    let (session, _) = sign_in(&s.router).await;
    let queue_dir = s.queue_dir.clone().unwrap();
    for (level, statistics, diagnostics) in [(0u8, false, false), (1, true, false), (2, true, true)]
    {
        consent::set_level(&s.main, level, true, &queue_dir, "test")
            .await
            .unwrap();
        let page = gateway_page(&s, &session).await;
        assert!(
            page.contains("Надсилання розробнику"),
            "level {level}: the section is shown"
        );
        assert_eq!(
            checkbox(&page, "level1"),
            Some((statistics, false)),
            "level {level}: the statistics box"
        );
        assert_eq!(
            checkbox(&page, "level2"),
            Some((diagnostics, false)),
            "level {level}: the diagnostics box"
        );
    }

    // No collector address: it cannot be turned on, and the boxes cannot be ticked.
    let s = stand_with(None, true).await;
    let (session, _) = sign_in(&s.router).await;
    let page = gateway_page(&s, &session).await;
    assert!(page.contains("Увімкнути не можна"), "the reason is shown");
    assert_eq!(checkbox(&page, "level1"), Some((false, true)));
    assert_eq!(checkbox(&page, "level2"), Some((false, true)));
    assert!(page.contains("<button type=\"submit\" disabled>"));

    // No telemetry in the admin state: no section at all.
    let s = stand_with(None, false).await;
    let (session, _) = sign_in(&s.router).await;
    let page = gateway_page(&s, &session).await;
    assert!(!page.contains("Надсилання розробнику"));
    assert_eq!(checkbox(&page, "level1"), None);
    assert_eq!(checkbox(&page, "level2"), None);
}

/// Waiting for the collector's admission, or refused by it: the "Шлюз" page says so, with the
/// id to name to the support service — and says nothing when admitted or with sending off.
#[tokio::test]
async fn the_gateway_page_says_that_the_installation_waits_or_is_refused_with_its_id() {
    use prro::telemetry::admission::{keep, Standing};
    // The stand's configured key: a refusal lasts while it stays the same.
    let key = Some("ENROLL-KEY-5");
    let s = stand().await;
    let (session, _) = sign_in(&s.router).await;
    let queue_dir = s.queue_dir.clone().unwrap();
    let (id, _) = prro::telemetry::install_identity(&s.main).await.unwrap();
    consent::set_level(&s.main, 1, true, &queue_dir, "test")
        .await
        .unwrap();
    let marks = ["telemetry-standing", id.as_str()];
    let page = gateway_page(&s, &session).await;
    assert!(marks.iter().all(|m| !page.contains(m)), "admitted: nothing");

    for (standing, words) in [
        (
            Standing::Waiting,
            "Очікує підтвердження службою підтримки",
        ),
        (
            Standing::Refused,
            "Служба підтримки відмовила цьому встановленню",
        ),
    ] {
        keep(&s.main, standing, key).await.unwrap();
        let page = gateway_page(&s, &session).await;
        assert!(page.contains(words), "{standing:?}");
        assert!(marks.iter().all(|m| page.contains(m)), "{standing:?}");
    }

    consent::set_level(&s.main, 0, true, &queue_dir, "test")
        .await
        .unwrap();
    let page = gateway_page(&s, &session).await;
    assert!(!page.contains("telemetry-standing"), "sending is off");
}

/// The journal page marks, in its register filter, the register the filter is on and no
/// other; and it shows the "Ваші повідомлення" block only once a report has been kept.
#[tokio::test]
async fn the_journal_page_marks_the_chosen_register_and_lists_reports_only_when_kept() {
    const OTHER: &str = "4000000002";
    let s = stand().await;
    let (session, csrf) = sign_in(&s.router).await;
    let page = |path: String| {
        let router = s.router.clone();
        let session = session.clone();
        async move { body_of(router.oneshot(get(&path, &session)).await.unwrap()).await }
    };

    // Nothing reported yet: no block of reports.
    let empty = page("/problemy".into()).await;
    assert!(!empty.contains("Ваші повідомлення"), "no report, no block");

    for (kasa, text) in [(FN, "printer+stopped"), (OTHER, "drawer+jammed")] {
        let r = s
            .router
            .clone()
            .oneshot(post(
                "/problemy/povidomyty",
                &session,
                &format!("csrf={csrf}&text={text}&kasa={kasa}"),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
    }

    // Both reports are listed; with no filter no register is marked as chosen.
    let all = page("/problemy".into()).await;
    assert!(all.contains("Ваші повідомлення"));
    assert!(all.contains("printer stopped") && all.contains("drawer jammed"));
    assert!(all.contains(&format!("<option value=\"{FN}\">")), "{all}");
    assert!(all.contains(&format!("<option value=\"{OTHER}\">")));

    // The filter on one register marks that register, and only it.
    let only = page(format!("/problemy?kasa={FN}")).await;
    assert!(only.contains(&format!("<option value=\"{FN}\" selected>")));
    assert!(only.contains(&format!("<option value=\"{OTHER}\">")));
}
