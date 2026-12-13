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
}

async fn stand() -> Stand {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("main.db");
    let sdb = dir.path().join("secure.db");
    let main = prro::db::open_pool(&db).await.unwrap();
    let secure = prro::db::open_secure_pool(&sdb).await.unwrap();
    let cfg = prro::config::AppConfig::from_toml(&format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
         secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n\n\
         [telemetry]\nurl = \"http://127.0.0.1:9\"\nenrollment_key = \"ENROLL-KEY-5\"\n",
        db.display().to_string().replace('\\', "/"),
        sdb.display().to_string().replace('\\', "/")
    ))
    .unwrap();
    let wake = Arc::new(tokio::sync::Notify::new());
    let handle = TelemetryHandle::new(&cfg, wake.clone(), chrono::Utc::now());
    let state = prro::admin_ui::AdminUiState::with_clock(
        main.clone(),
        secure.clone(),
        None,
        HOST.parse().unwrap(),
        Arc::new(prro::services::time_budget::SystemClock),
        10,
    )
    .with_telemetry(handle);
    Stand {
        _dir: dir,
        main,
        router: prro::admin_ui::router(state),
        wake,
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
