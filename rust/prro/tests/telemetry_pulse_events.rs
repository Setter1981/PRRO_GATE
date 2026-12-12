//! The pulse's `start` / `stopping` events through the real telemetry loop, against a local
//! stub (never a real server): the start pulse, the stopping pulse on a graceful stop, none of
//! them with consent off, a collector that never answers does not lengthen the stop beyond
//! the 2 s budget (measured), and the collector's advice shown on the admin overview as text.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use prro::telemetry::runner::{spawn_loop, Runner, STOPPING_TIMEOUT};

/// The operator's bound on the stopping pulse (a literal: the test must not move with the code).
const LIMIT: Duration = Duration::from_secs(2);
use prro::telemetry::{consent, TelemetryHandle};
use sqlx::SqlitePool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

#[derive(Clone)]
struct Stub {
    url: String,
    pulses: Arc<Mutex<Vec<serde_json::Value>>>,
    hang: Arc<AtomicBool>,
}

async fn stub(hang: bool) -> Stub {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let pulses = Arc::new(Mutex::new(Vec::new()));
    let hang = Arc::new(AtomicBool::new(hang));
    let (p, h) = (pulses.clone(), hang.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let (p, h) = (p.clone(), h.clone());
            tokio::spawn(async move {
                if h.load(Ordering::SeqCst) {
                    // Accept, never answer.
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    drop(sock);
                    return;
                }
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let head_end = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let len: usize = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse().ok())
                    .unwrap_or(0);
                while buf.len() < head_end + len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                if head.starts_with("POST /v1/pulse") {
                    if let Ok(v) = serde_json::from_slice(&buf[head_end..]) {
                        p.lock().unwrap().push(v);
                    }
                }
                let answer = br#"{"latest_version":"9.9.9","notice":"<b>planned works</b>"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    answer.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(answer).await;
            });
        }
    });
    Stub { url, pulses, hang }
}

struct Gw {
    _dir: tempfile::TempDir,
    main: SqlitePool,
    secure: SqlitePool,
    handle: TelemetryHandle,
}

async fn gateway(url: &str, level: u8) -> Gw {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("main.db");
    let sdb = dir.path().join("secure.db");
    let main = prro::db::open_pool(&db).await.unwrap();
    let secure = prro::db::open_secure_pool(&sdb).await.unwrap();
    let cfg = prro::config::AppConfig::from_toml(&format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
         secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n\n\
         [telemetry]\nurl = \"{url}\"\ntimeout_seconds = 10\n",
        db.display(),
        sdb.display()
    ))
    .unwrap();
    let handle = TelemetryHandle::new(
        &cfg,
        Arc::new(tokio::sync::Notify::new()),
        chrono::Utc::now(),
    );
    if level > 0 {
        consent::set_level(&main, level, true, &handle.queue_dir, "test")
            .await
            .unwrap();
    }
    Gw {
        _dir: dir,
        main,
        secure,
        handle,
    }
}

fn start(
    g: &Gw,
) -> (
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let (tx, rx) = tokio::sync::watch::channel(false);
    let runner = Runner::new(g.main.clone(), g.handle.clone());
    let task = spawn_loop(
        runner,
        Arc::new(prro::services::time_budget::SystemClock),
        rx,
    );
    (tx, task)
}

async fn wait_for(s: &Stub, n: usize) {
    for _ in 0..100 {
        if s.pulses.lock().unwrap().len() >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{n} pulse(s) never arrived: {:?}", s.pulses.lock().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_start_pulse_then_the_stopping_pulse_on_a_graceful_stop() {
    let s = stub(false).await;
    let g = gateway(&s.url, 1).await;
    let (tx, task) = start(&g);
    wait_for(&s, 1).await;
    assert_eq!(s.pulses.lock().unwrap()[0]["event"], "start");
    tx.send(true).unwrap();
    task.await.unwrap().unwrap();
    let pulses = s.pulses.lock().unwrap().clone();
    let last = pulses.last().unwrap();
    assert_eq!(last["event"], "stopping", "{pulses:?}");
    assert!(last["seq"].as_u64().unwrap() > pulses[0]["seq"].as_u64().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_start_or_stopping_pulse_with_consent_off() {
    let s = stub(false).await;
    let g = gateway(&s.url, 0).await;
    let (tx, task) = start(&g);
    tokio::time::sleep(Duration::from_millis(400)).await;
    tx.send(true).unwrap();
    task.await.unwrap().unwrap();
    assert!(
        s.pulses.lock().unwrap().is_empty(),
        "consent off: no pulse at all"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_collector_that_never_answers_does_not_lengthen_the_stop() {
    let s = stub(true).await;
    let g = gateway(&s.url, 1).await;
    let (tx, task) = start(&g);
    // The first tick's pulse is now stuck on the silent collector.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(STOPPING_TIMEOUT <= LIMIT);
    let t0 = Instant::now();
    tx.send(true).unwrap();
    task.await.unwrap().unwrap();
    let took = t0.elapsed();
    assert!(
        took < LIMIT + Duration::from_millis(700),
        "the stop took {took:?}"
    );
    // And the stopping pulse alone keeps its budget.
    let mut r = Runner::new(g.main.clone(), g.handle.clone());
    let t1 = Instant::now();
    let sent = r.stopping_pulse(chrono::Utc::now()).await;
    assert!(t1.elapsed() < LIMIT + Duration::from_millis(500));
    assert!(matches!(sent, Some(prro::telemetry::send::Sent::Failed(_))));
    assert!(s.hang.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_collectors_advice_is_shown_on_the_overview_as_text_only() {
    let s = stub(false).await;
    let g = gateway(&s.url, 1).await;
    let mut r = Runner::new(g.main.clone(), g.handle.clone());
    r.tick_at(chrono::Utc::now()).await.unwrap();
    let state = prro::admin_ui::AdminUiState::with_clock(
        g.main.clone(),
        g.secure.clone(),
        None,
        "127.0.0.1:18090".parse().unwrap(),
        Arc::new(prro::services::time_budget::SystemClock),
        10,
    );
    let router = prro::admin_ui::router(state);
    let req = |method: &str, path: &str, cookie: &str, body: String| {
        Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:18090")
            .header("origin", "http://127.0.0.1:18090")
            .header("cookie", cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap()
    };
    let page = router
        .clone()
        .oneshot(req("GET", "/login", "", String::new()))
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
    let login = router
        .clone()
        .oneshot(req(
            "POST",
            "/login",
            &format!("prro_login_csrf={token}"),
            format!("csrf={token}&pin=2101"),
        ))
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::SEE_OTHER);
    let session = login
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_string())
        .find(|c| !c.starts_with("prro_login_csrf="))
        .unwrap();
    let overview = router
        .clone()
        .oneshot(req("GET", "/", &session, String::new()))
        .await
        .unwrap();
    let body = axum::body::to_bytes(overview.into_body(), 1 << 22)
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(
        body.contains("Є новіша версія шлюзу: <b>9.9.9</b>"),
        "{body}"
    );
    assert!(
        body.contains("&lt;b&gt;planned works&lt;/b&gt;"),
        "the notice is text, escaped"
    );
}
