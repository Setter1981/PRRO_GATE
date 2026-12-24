//! Test scaffolding: a collector over a temp-file database with a hand-moved clock and a
//! hand-set "free disk" figure, requests driven through the router, a Telegram stub, and a
//! typical report built with the contract types.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use prro_collector::config::Config;
use prro_collector::gzip::gzip_stored;
use prro_collector::state::{build, open_db, DiskProbe, Shared, TestClock};
use prro_telemetry_contract as c;
use tower::ServiceExt;

pub const PASSWORD: &str = "correct horse battery";
pub const SECRET: &str = "0123456789abcdef0123456789abcdef";
pub const GIB: u64 = 1 << 30;

pub struct H {
    pub st: Shared,
    pub app: Router,
    pub clock: Arc<TestClock>,
    pub free: Arc<AtomicU64>,
    pub key: String,
    pub dir: tempfile::TempDir,
    pub ip: Mutex<[u8; 4]>,
}

pub fn t(s: &str) -> DateTime<Utc> {
    prro_collector::util::parse_ts(s).unwrap()
}

/// Monday 2026-12-14 10:00 in Kyiv.
pub const MONDAY_10_KYIV: &str = "2026-12-14T08:00:00Z";

pub async fn harness(config: &str) -> H {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::parse(config).unwrap();
    cfg.database = dir.path().join("collector.sqlite");
    if cfg.ui.password_hash.is_none() {
        cfg.ui.password_hash = Some(prro_collector::web::hash_password(PASSWORD, 1000));
    }
    let pool = open_db(&cfg.database).await.unwrap();
    let clock = TestClock::new(t(MONDAY_10_KYIV));
    let free = Arc::new(AtomicU64::new(100 * GIB));
    let path = cfg.database.clone();
    let st = build(
        cfg,
        pool,
        path,
        clock.clone(),
        DiskProbe::Fixed(free.clone()),
    );
    let (_, key) = prro_collector::auth::issue_key(&st.pool, "test", clock_now(&clock))
        .await
        .unwrap();
    let app = prro_collector::router(st.clone());
    H {
        st,
        app,
        clock,
        free,
        key,
        dir,
        ip: Mutex::new([10, 0, 0, 1]),
    }
}

fn clock_now(c: &TestClock) -> DateTime<Utc> {
    use prro_collector::state::Clock;
    c.now()
}

pub struct Resp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl H {
    pub fn now(&self) -> DateTime<Utc> {
        clock_now(&self.clock)
    }

    pub async fn send(&self, mut req: Request<Body>) -> Resp {
        let ip = *self.ip.lock().unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from((ip, 40000))));
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        Resp {
            status,
            headers,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    /// POST the way the gateway does.
    pub async fn post_raw(
        &self,
        path: &str,
        body: Vec<u8>,
        gzip: bool,
        secret: Option<&str>,
        key: Option<&str>,
    ) -> Resp {
        let mut b = Request::post(format!("{}{path}", self.st.cfg.base_path))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::USER_AGENT, "prro-gateway/0.1.0")
            .header(header::CONTENT_LENGTH, body.len());
        if gzip {
            b = b.header(header::CONTENT_ENCODING, "gzip");
        }
        if let Some(s) = secret {
            b = b.header(header::AUTHORIZATION, format!("Bearer {s}"));
        }
        if let Some(k) = key {
            b = b.header(c::ENROLLMENT_HEADER, k);
        }
        self.send(b.body(Body::from(body)).unwrap()).await
    }

    pub async fn report_json(&self, json: &[u8], secret: &str) -> Resp {
        self.post_raw(
            c::REPORTS_PATH,
            gzip_stored(json),
            true,
            Some(secret),
            Some(&self.key),
        )
        .await
    }

    pub async fn report(&self, r: &c::Report) -> Resp {
        self.report_json(&serde_json::to_vec(r).unwrap(), SECRET)
            .await
    }

    pub async fn pulse(&self, p: &c::Pulse) -> Resp {
        self.post_raw(
            c::PULSE_PATH,
            serde_json::to_vec(p).unwrap(),
            false,
            Some(SECRET),
            Some(&self.key),
        )
        .await
    }

    pub async fn get(&self, path: &str, cookie: Option<&str>) -> Resp {
        let mut b = Request::get(format!("{}{path}", self.st.cfg.base_path));
        if let Some(c) = cookie {
            b = b.header(header::COOKIE, c);
        }
        self.send(b.body(Body::empty()).unwrap()).await
    }

    pub async fn post_form(&self, path: &str, form: &str, cookie: Option<&str>) -> Resp {
        let mut b = Request::post(format!("{}{path}", self.st.cfg.base_path))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some(c) = cookie {
            b = b.header(header::COOKIE, c);
        }
        self.send(b.body(Body::from(form.to_string())).unwrap())
            .await
    }

    /// Log in → (cookie, csrf).
    pub async fn login(&self) -> (String, String) {
        let r = self
            .post_form(
                "/login",
                &format!("password={}", PASSWORD.replace(' ', "+")),
                None,
            )
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        let set = r.headers[header::SET_COOKIE].to_str().unwrap();
        let cookie = set.split(';').next().unwrap().to_string();
        let page = self.get("/", Some(&cookie)).await;
        let csrf = page
            .body
            .split("name=\"csrf\" value=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_string();
        (cookie, csrf)
    }

    pub async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&self.st.pool)
            .await
            .unwrap()
    }

    pub async fn alerts(&self) -> Vec<(String, String)> {
        sqlx::query_as("SELECT kind, dedup_key FROM alerts_log ORDER BY id")
            .fetch_all(&self.st.pool)
            .await
            .unwrap()
    }

    pub async fn alerts_of(&self, kind: &str) -> usize {
        self.alerts()
            .await
            .iter()
            .filter(|(k, _)| k == kind)
            .count()
    }
}

pub fn pulse(id: &str, seq: u64, event: Option<c::PulseEvent>) -> c::Pulse {
    c::Pulse {
        schema_version: c::SCHEMA_VERSION,
        install_id: id.into(),
        seq,
        sent_at: "2026-12-14T08:00:00Z".into(),
        version: "0.1.0".into(),
        uptime_s: 60,
        registers_total: 2,
        registers_stopped: 0,
        consent_level: 1,
        event,
        // A gateway from before the build was sent; tests that need one set it.
        build: None,
        target: None,
    }
}

pub fn problem(fp: &str, version: &str, count: u64) -> c::Problem {
    c::Problem {
        fingerprint: fp.into(),
        class: "TAX_SERVICE".into(),
        source: "DPS".into(),
        kind: "REJECT".into(),
        code: "-5".into(),
        register_ordinal: Some(1),
        count,
        first_seen_at: "2026-12-14T07:00:00Z".into(),
        last_seen_at: "2026-12-14T07:50:00Z".into(),
        gateway_version: version.into(),
        document: Some(c::DocRef {
            local_number: 1234,
            fiscal_number: Some("3000123456".into()),
            offline_fiscal_number: None,
            doc_type: "SALE".into(),
            state: "REJECTED".into(),
        }),
    }
}

pub fn register(ordinal: u32, fiscal: &str, node_mode: &str) -> c::Register {
    c::Register {
        ordinal,
        fiscal_number: fiscal.into(),
        mode: "production".into(),
        node_mode: node_mode.into(),
        shift_state: "OPENED".into(),
        free_offline_codes: 120,
        offline_seconds_this_month: 3_600,
        held_documents: 0,
        oldest_non_terminal_age_s: None,
        // A gateway from before the not-final count; tests that need one set it.
        not_final_documents: None,
        // The gateway reads the cashiers' key end dates: without one a register that has
        // worked is «немає даних» (yellow); tests about that set `None` themselves.
        key_expires_in_days: Some(200),
        shift_ever_opened: None,
        shift_opened_at: None,
        shift_open_s: None,
        tax_number: None,
        org_name: None,
        point_name: None,
        address: None,
        detached_shifts: None,
        // A gateway from before the settings and the number of cashiers.
        settings: None,
        cashiers: None,
    }
}

/// A typical level-1 report of a shop with two registers.
pub fn report(id: &str, seq: u64, version: &str) -> c::Report {
    let at = "2026-12-14T07:45:00Z".to_string();
    // For the whole PC, as a gateway from before the registers' counts.
    let doc = |t: &str, s: &str, n: u64| c::DocCount {
        register_ordinal: None,
        doc_type: t.into(),
        state: s.into(),
        count: n,
    };
    c::Report {
        schema_version: c::SCHEMA_VERSION,
        consent_level: 1,
        install_id: id.into(),
        seq,
        sent_at: "2026-12-14T08:00:00Z".into(),
        period: c::Period {
            from: at.clone(),
            to: "2026-12-14T08:00:00Z".into(),
        },
        gateway: c::Gateway {
            version: version.into(),
            git_sha: Some("4707264e".into()),
            started_at: "2026-12-14T06:00:00Z".into(),
            uptime_s: 7_200,
            build: None,
            target: None,
        },
        host: c::Host {
            os_family: "windows".into(),
            os_version: Some("Windows 10 Pro 22H2".into()),
            os_build: Some("19045.5247".into()),
            arch: "x86_64".into(),
            cpu_model: Some("Intel(R) Core(TM) i3-10100 CPU @ 3.60GHz".into()),
            logical_cores: Some(8),
            ram_total_bytes: Some(8 * GIB),
            ram_available_bytes: Some(3 * GIB),
            data_volume_total_bytes: Some(237 * GIB),
            data_volume_free_bytes: Some(101 * GIB),
            machine_uptime_s: Some(9_000),
            time_zone: Some("Europe/Kyiv".into()),
            utc_offset_minutes: Some(120),
            locale: Some("uk-UA".into()),
            run_as: "windows_service".into(),
            exe_location: "installed".into(),
            hostname: None,
        },
        process: c::Process {
            pid: 4242,
            started_at: "2026-12-14T06:00:00Z".into(),
            uptime_s: 7_200,
            starts_last_24h: Some(1),
            previous_stop: Some("graceful".into()),
            rss_bytes: Some(61 << 20),
            rss_peak_bytes: Some(83 << 20),
            threads: Some(24),
            open_handles: Some(310),
            db_main_bytes: Some(31 << 20),
            db_secure_bytes: Some(1 << 20),
            wal_bytes: Some(4 << 20),
            data_disk_free_bytes: Some(101 * GIB),
            telemetry_queue_bytes: Some(0),
            telemetry_dropped: 0,
            telemetry_set_aside: 0,
        },
        registers: vec![
            register(1, "4000162280", "ONLINE"),
            register(2, "4000162281", "ONLINE"),
        ],
        counters: c::Counters {
            documents: vec![
                doc("SALE", "ACK", 140),
                doc("RETURN", "ACK", 3),
                doc("SALE", "REJECTED", 1),
                doc("SERVICE_IN", "ACK", 1),
                doc("SALE", "OFFLINE_LOCAL_ACK", 2),
            ],
            refusals: vec![c::CodeCount {
                register_ordinal: Some(1),
                code: "VALIDATION".into(),
                count: 2,
            }],
            tax_service_errors: vec![c::CodeCount {
                register_ordinal: Some(1),
                code: "-5".into(),
                count: 1,
            }],
            online_sale_latency_ms: Some(c::Histogram {
                upper_bounds_ms: vec![100, 200, 300, 500, 750, 1000, 1500, 2000, 3000, 5000, 10000],
                counts: vec![0, 12, 60, 50, 10, 4, 2, 1, 0, 1, 0, 0],
            }),
            // A gateway from before the offline codes per register.
            offline_codes: vec![],
        },
        problems: vec![problem("a1b2c3d4e5f60718", version, 1)],
        crashes: vec![],
        log_errors: vec![c::LogError {
            target: "prro::transports::dps".into(),
            location: "src/transports/dps/channel.rs:210".into(),
            level: "WARN".into(),
            count: 3,
            first_at: at.clone(),
            last_at: at.clone(),
            last_message: None,
        }],
        companions: vec![c::Companion {
            component: "webcheck-mirror".into(),
            version: Some("1.2.0".into()),
            pid: Some(5000),
            started_at: Some("2026-12-14T06:00:00Z".into()),
            updated_at: Some(at.clone()),
            stale: false,
            state: "alive".into(),
            host: BTreeMap::from([(
                "os".to_string(),
                Some(c::HostScalar::Text("windows".into())),
            )]),
            rss_bytes: Some(20 << 20),
            counters: BTreeMap::from([
                ("match".to_string(), 140),
                ("diverged".to_string(), 0),
                ("not_mirrored".to_string(), 2),
            ]),
            last_errors: vec![],
            // A mirror from before the counters kept since its installation.
            counters_since: None,
        }],
        pc_clock: Some(c::PcClock {
            skew_ms: 350,
            checked_at: at,
        }),
        cases: None,
        cases_dropped: 0,
        user_reports: vec![],
        // A gateway from before the offline sessions.
        offline_sessions: vec![],
        // A gateway from before the pace was said.
        pace: None,
        // … and before the updates were.
        updates: None,
        offline_wishes: vec![],
    }
}

pub fn crash(location: &str, version: &str, at: &str) -> c::Crash {
    c::Crash {
        at: at.into(),
        version: version.into(),
        git_sha: Some("4707264e".into()),
        thread: Some("tokio-runtime-worker".into()),
        location: Some(location.into()),
        message_sha256: prro_collector::util::sha256_hex(at.as_bytes()),
        message: None,
        backtrace: vec!["prro::x::y".into(), "src/x.rs:10".into()],
        fatal: true,
    }
}

pub fn case(fp: &str) -> c::Case {
    c::Case {
        problem_fingerprint: fp.into(),
        register_ordinal: Some(1),
        fiscal_number: "4000162280".into(),
        document: c::CaseDocument {
            local_number: 1234,
            doc_type: "SALE".into(),
            state: "REJECTED".into(),
            fs_mode: "ONLINE".into(),
            business_ts: "2026-12-14T07:50:00Z".into(),
            fiscal_number: None,
            offline_fiscal_number: None,
            command_json: Some(format!(
                "{{\"items\":[{}]}}",
                "{\"name\":\"Хліб\",\"qty\":1,\"price\":2500},".repeat(20)
            )),
            unsigned_xml: Some(format!(
                "<CHECK>{}</CHECK>",
                "<ROW><NAME>Хліб</NAME><SUM>25.00</SUM></ROW>".repeat(30)
            )),
            state_history: vec![c::StateEvent {
                at: "2026-12-14T07:50:00Z".into(),
                event: "REJECTED".into(),
                severity: "WARN".into(),
            }],
            tax_service_answers: vec![c::Answer {
                attempt_no: 1,
                started_at: "2026-12-14T07:50:00Z".into(),
                finished_at: Some("2026-12-14T07:50:01Z".into()),
                outcome_kind: Some("REJECTED".into()),
                status_code: Some(-5),
                message: Some("Помилка перевірки".into()),
            }],
        },
        neighbours: vec![],
        truncated: false,
    }
}

/// A Telegram stub: records each `sendMessage` text; fails the first `fail_first` calls (500).
pub struct Telegram {
    pub base: String,
    pub texts: Arc<Mutex<Vec<String>>>,
    pub paths: Arc<Mutex<Vec<String>>>,
}

pub async fn telegram_stub(fail_first: usize) -> Telegram {
    let texts = Arc::new(Mutex::new(Vec::new()));
    let paths = Arc::new(Mutex::new(Vec::new()));
    let fails = Arc::new(AtomicUsize::new(fail_first));
    let (t2, p2, f2) = (texts.clone(), paths.clone(), fails.clone());
    let app = Router::new().route(
        "/:bot/sendMessage",
        post(
            move |axum::extract::Path(bot): axum::extract::Path<String>,
                  Json(v): Json<serde_json::Value>| {
                let (t, p, f) = (t2.clone(), p2.clone(), f2.clone());
                async move {
                    p.lock().unwrap().push(bot);
                    if f.load(Ordering::SeqCst) > 0 {
                        f.fetch_sub(1, Ordering::SeqCst);
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({"ok": false})),
                        );
                    }
                    t.lock()
                        .unwrap()
                        .push(v["text"].as_str().unwrap_or("").to_string());
                    (StatusCode::OK, Json(serde_json::json!({"ok": true})))
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Telegram {
        base: format!("http://{addr}"),
        texts,
        paths,
    }
}
