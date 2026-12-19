//! Steps 1–2: ingestion, auth, idempotency, and every host-protection limit.

mod common;

use axum::http::StatusCode;
use chrono::Duration;
use common::*;
use prro_collector::gzip::gzip_stored;
use prro_telemetry_contract as c;
use std::sync::atomic::Ordering;

const ID: &str = "0123456789abcdef0123456789abcdef";
const ID2: &str = "fedcba9876543210fedcba9876543210";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_report_posted_the_way_the_gateway_posts_it_shows_up_on_the_pages() {
    let h = harness("[advice]\nlatest_version = \"0.2.0\"\nnotice = \"Є оновлення\"").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = h.app.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let key = h.key.clone();
    let base = format!("http://{addr}");
    let report_body = serde_json::to_vec(&report(ID, 1, "0.1.0")).unwrap();
    let pulse_body = serde_json::to_vec(&pulse(ID, 1, Some(c::PulseEvent::Start))).unwrap();
    // Exactly the gateway's sender (`telemetry/send.rs`): ureq, no redirects, gzip with stored
    // blocks for reports, plain JSON for pulses, Bearer secret, the enrollment header.
    let answers = tokio::task::spawn_blocking(move || {
        let agent = ureq::AgentBuilder::new()
            .user_agent("prro-gateway/0.1.0")
            .redirects(0)
            .build();
        let mut out = Vec::new();
        for (path, body, gz) in [
            (c::PULSE_PATH, pulse_body, false),
            (c::REPORTS_PATH, report_body, true),
        ] {
            let mut req = agent
                .post(&format!("{base}{path}"))
                .set("Content-Type", "application/json")
                .set("Authorization", &format!("Bearer {SECRET}"))
                .set(c::ENROLLMENT_HEADER, &key);
            let body = if gz {
                req = req.set("Content-Encoding", "gzip");
                gzip_stored(&body)
            } else {
                body
            };
            let resp = req.send_bytes(&body).unwrap();
            out.push((resp.status(), resp.into_string().unwrap()));
        }
        out
    })
    .await
    .unwrap();
    for (status, body) in &answers {
        assert_eq!(*status, 200);
        // The advice is the only thing in the answer.
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["latest_version", "notice"], "{body}");
        let a: c::Advice = serde_json::from_str(body).unwrap();
        assert_eq!(a.latest_version.as_deref(), Some("0.2.0"));
        assert_eq!(a.notice.as_deref(), Some("Є оновлення"));
    }

    let (cookie, _) = h.login().await;
    let overview = h.get("/", Some(&cookie)).await;
    assert!(overview.body.contains(ID) && overview.body.contains("0.1.0"));
    assert!(overview.body.contains("на зв'язку"));
    let inst = h.get(&format!("/install/{ID}"), Some(&cookie)).await;
    for needle in [
        "4000162280",
        "4000162281",
        "webcheck-mirror",
        "Windows 10 Pro 22H2",
        "src/transports/dps/channel.rs:210",
        "start 0.1.0",
    ] {
        assert!(inst.body.contains(needle), "{needle} missing");
    }
    let problems = h.get("/problems", Some(&cookie)).await;
    assert!(problems.body.contains("a1b2c3d4e5f60718"));
    let one = h.get("/problem/a1b2c3d4e5f60718", Some(&cookie)).await;
    assert!(one.body.contains(ID));
    let found = h.get("/search?q=4000162281", Some(&cookie)).await;
    assert!(found.body.contains(&format!("/install/{ID}")));
    assert!(h
        .get("/versions", Some(&cookie))
        .await
        .body
        .contains("0.1.0"));
    assert_eq!(h.get("/health", None).await.body, "ok");
}

#[tokio::test]
async fn auth_unknown_key_no_key_wrong_secret_revoked_key() {
    let h = harness("").await;
    let body = serde_json::to_vec(&pulse(ID, 1, None)).unwrap();
    let post = |secret: Option<&'static str>, key: Option<String>| {
        let body = body.clone();
        let h = &h;
        async move {
            h.post_raw(c::PULSE_PATH, body, false, secret, key.as_deref())
                .await
                .status
        }
    };
    assert_eq!(
        post(
            Some(SECRET),
            Some("pek_00000000000000000000000000000000".into())
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(Some(SECRET), None).await,
        StatusCode::UNAUTHORIZED,
        "a new install needs a key"
    );
    assert_eq!(
        post(None, Some(h.key.clone())).await,
        StatusCode::UNAUTHORIZED,
        "no secret"
    );
    assert_eq!(h.count("SELECT COUNT(*) FROM installations").await, 0);

    assert_eq!(
        post(Some(SECRET), Some(h.key.clone())).await,
        StatusCode::OK,
        "trust on first use"
    );
    assert_eq!(
        post(
            Some("ffffffffffffffffffffffffffffffff"),
            Some(h.key.clone())
        )
        .await,
        StatusCode::UNAUTHORIZED,
        "the secret is bound now"
    );
    assert_eq!(
        post(Some(SECRET), None).await,
        StatusCode::OK,
        "known: the secret is enough"
    );
    let stored: String = sqlx::query_scalar("SELECT secret_sha256 FROM installations")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert!(
        !stored.contains(SECRET) && stored.len() == 64,
        "only a hash is kept"
    );

    assert!(
        prro_collector::auth::revoke_key(&h.st.pool, &h.key, h.now())
            .await
            .unwrap()
    );
    assert_eq!(
        post(Some(SECRET), None).await,
        StatusCode::UNAUTHORIZED,
        "enrolled under a revoked key"
    );
    let (_, fresh) = prro_collector::auth::issue_key(&h.st.pool, "x", h.now())
        .await
        .unwrap();
    assert_eq!(
        post(Some(SECRET), Some(fresh.clone())).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(Some(SECRET), Some(h.key.clone())).await,
        StatusCode::UNAUTHORIZED
    );
    // A different, new installation with the fresh key is fine.
    let r = h
        .post_raw(
            c::PULSE_PATH,
            serde_json::to_vec(&pulse(ID2, 1, None)).unwrap(),
            false,
            Some(SECRET),
            Some(&fresh),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn reports_are_idempotent_by_install_and_seq_and_count_journal_growth() {
    let h = harness("").await;
    let r1 = report(ID, 1, "0.1.0");
    assert_eq!(h.report(&r1).await.status, StatusCode::OK);
    assert_eq!(
        h.report(&r1).await.status,
        StatusCode::OK,
        "a repeat is acknowledged"
    );
    assert_eq!(h.count("SELECT COUNT(*) FROM report_receipts").await, 1);
    assert_eq!(h.count("SELECT COUNT(*) FROM reports_raw").await, 1);
    assert_eq!(
        h.count("SELECT SUM(count) FROM daily_docs WHERE doc_type = 'SALE' AND state = 'ACK'")
            .await,
        140
    );
    // The journal's count is cumulative: 1 → 3 is two more.
    let mut r2 = report(ID, 2, "0.1.0");
    r2.problems = vec![problem("a1b2c3d4e5f60718", "0.1.0", 3)];
    h.report(&r2).await;
    assert_eq!(h.count("SELECT total_count FROM problems").await, 3);
    assert_eq!(
        h.count("SELECT SUM(count) FROM problem_occurrences").await,
        3
    );
    // A gap in seq is counted (a dropped report).
    h.report(&report(ID, 4, "0.1.0")).await;
    assert_eq!(
        h.count("SELECT reports_missing FROM installations").await,
        1
    );
    assert_eq!(
        h.count("SELECT SUM(count) FROM daily_docs WHERE doc_type = 'SALE' AND state = 'ACK'")
            .await,
        420
    );
    // Unknown fields are tolerated and kept in the raw body.
    let mut v = serde_json::to_value(report(ID, 5, "0.1.0")).unwrap();
    v["from_the_future"] = serde_json::json!({"x": 1});
    v["gateway"]["new_field"] = serde_json::json!([1, 2]);
    assert_eq!(
        h.report_json(&serde_json::to_vec(&v).unwrap(), SECRET)
            .await
            .status,
        StatusCode::OK
    );
    let raw: Vec<u8> = sqlx::query_scalar("SELECT body FROM reports_raw WHERE seq = 5")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert!(String::from_utf8(raw).unwrap().contains("from_the_future"));
    // received_at is the server's clock, not sent_at.
    h.clock.advance(Duration::hours(3));
    h.report(&report(ID, 6, "0.1.0")).await;
    let got: String = sqlx::query_scalar("SELECT received_at FROM reports_raw WHERE seq = 6")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert_eq!(got, "2026-12-14T11:00:00Z");
}

#[tokio::test]
async fn the_free_disk_guard_answers_503_and_writes_nothing() {
    let h = harness("").await;
    h.free.store(5 * GIB - 1, Ordering::SeqCst);
    let p = h.pulse(&pulse(ID, 1, None)).await;
    assert_eq!(p.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(p.headers["retry-after"], "600");
    assert_eq!(
        h.report(&report(ID, 1, "0.1.0")).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    for t in [
        "installations",
        "reports_raw",
        "report_receipts",
        "pulse_last",
        "install_daily_bytes",
        "problems",
    ] {
        assert_eq!(
            h.count(&format!("SELECT COUNT(*) FROM {t}")).await,
            0,
            "{t}"
        );
    }
    h.free.store(5 * GIB, Ordering::SeqCst);
    assert_eq!(
        h.report(&report(ID, 1, "0.1.0")).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn size_caps_answer_413() {
    let h = harness("[limits]\nmax_report_wire_bytes = 20000\nmax_report_inflated_bytes = 20000\nmax_case_bytes = 3000").await;
    let mut p = serde_json::to_value(pulse(ID, 1, None)).unwrap();
    p["pad"] = serde_json::Value::String("x".repeat(4200));
    let r = h
        .post_raw(
            c::PULSE_PATH,
            serde_json::to_vec(&p).unwrap(),
            false,
            Some(SECRET),
            Some(&h.key),
        )
        .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    let mut v = serde_json::to_value(report(ID, 1, "0.1.0")).unwrap();
    v["pad"] = serde_json::Value::String("x".repeat(21000));
    assert_eq!(
        h.report_json(&serde_json::to_vec(&v).unwrap(), SECRET)
            .await
            .status,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // A level-2 case over its own cap is dropped; the report is accepted.
    let mut r = report(ID, 2, "0.1.0");
    r.consent_level = 2;
    let small = c::Case {
        document: c::CaseDocument {
            command_json: Some("{}".into()),
            unsigned_xml: Some("<CHECK/>".into()),
            ..case("a1b2c3d4e5f60718").document
        },
        ..case("a1b2c3d4e5f60718")
    };
    r.cases = Some(vec![case("a1b2c3d4e5f60718"), small]);
    assert_eq!(h.report(&r).await.status, StatusCode::OK);
    assert_eq!(h.count("SELECT COUNT(*) FROM cases").await, 1);
    // Not gzip / compressed blocks.
    let bad = h
        .post_raw(
            c::REPORTS_PATH,
            b"not gzip".to_vec(),
            true,
            Some(SECRET),
            Some(&h.key),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    let mut fixed = gzip_stored(&serde_json::to_vec(&report(ID, 3, "0.1.0")).unwrap());
    fixed[10] = 0b011;
    let r = h
        .post_raw(c::REPORTS_PATH, fixed, true, Some(SECRET), Some(&h.key))
        .await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn the_daily_quota_per_installation_answers_429_until_the_next_day() {
    let one = gzip_stored(&serde_json::to_vec(&report(ID, 1, "0.1.0")).unwrap()).len();
    let h = harness(&format!("[limits]\ninstall_daily_bytes = {}", one * 3 / 2)).await;
    assert_eq!(
        h.report(&report(ID, 1, "0.1.0")).await.status,
        StatusCode::OK
    );
    let r = h.report(&report(ID, 2, "0.1.0")).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        h.count("SELECT COUNT(*) FROM report_receipts").await,
        1,
        "nothing written"
    );
    h.clock.advance(Duration::days(1));
    assert_eq!(
        h.report(&report(ID, 2, "0.1.0")).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn the_per_address_rate_limit_answers_429() {
    let h = harness("[limits]\nip_burst = 3\nip_requests_per_minute = 1").await;
    for i in 1..=3 {
        assert_eq!(h.pulse(&pulse(ID, i, None)).await.status, StatusCode::OK);
    }
    assert_eq!(
        h.pulse(&pulse(ID, 4, None)).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    *h.ip.lock().unwrap() = [10, 0, 0, 2];
    assert_eq!(
        h.pulse(&pulse(ID, 5, None)).await.status,
        StatusCode::OK,
        "another address"
    );
    *h.ip.lock().unwrap() = [10, 0, 0, 1];
    h.clock.advance(Duration::seconds(61));
    assert_eq!(
        h.pulse(&pulse(ID, 6, None)).await.status,
        StatusCode::OK,
        "refilled"
    );
    // Behind the web server: the peer is loopback, the client is in X-Real-IP.
    assert!(prro_collector::config::Config::parse("")
        .unwrap()
        .listen
        .starts_with("127.0.0.1:"));
}

#[tokio::test]
async fn over_the_database_cap_raw_reports_go_oldest_first_and_aggregates_stay() {
    let cap = 700_000u64;
    let h = harness(&format!("[limits]\ndb_max_bytes = {cap}")).await;
    for seq in 1..=30u64 {
        let mut r = report(ID, seq, "0.1.0");
        r.problems = vec![problem("a1b2c3d4e5f60718", "0.1.0", seq)];
        let mut v = serde_json::to_value(r).unwrap();
        v["pad"] = serde_json::Value::String("y".repeat(40_000));
        let resp = h
            .report_json(&serde_json::to_vec(&v).unwrap(), SECRET)
            .await;
        assert_eq!(resp.status, StatusCode::OK, "seq {seq}");
    }
    let kept = h.count("SELECT COUNT(*) FROM reports_raw").await;
    assert!(kept < 30 && kept > 0, "kept {kept}");
    assert!(
        h.count("SELECT MIN(seq) FROM reports_raw").await > 1,
        "the oldest went first"
    );
    assert_eq!(h.count("SELECT MAX(seq) FROM reports_raw").await, 30);
    // Aggregates are all there.
    assert_eq!(h.count("SELECT COUNT(*) FROM report_receipts").await, 30);
    assert_eq!(
        h.count("SELECT SUM(count) FROM daily_docs WHERE doc_type = 'SALE' AND state = 'ACK'")
            .await,
        140 * 30
    );
    assert_eq!(h.count("SELECT total_count FROM problems").await, 30);
    assert_eq!(
        h.count("SELECT SUM(count) FROM problem_occurrences").await,
        30
    );
    assert_eq!(h.count("SELECT COUNT(*) FROM registers").await, 2);
    // The cap is enforced before each write (`limits::make_room`), so the last report may
    // leave the file above it until the next request: measure after one.
    assert_eq!(h.pulse(&pulse(ID, 1, None)).await.status, StatusCode::OK);
    let used = prro_collector::limits::db_used_bytes(&h.st.pool)
        .await
        .unwrap();
    assert!(used <= cap, "used {used}");
}

#[tokio::test]
async fn over_the_cap_with_only_aggregates_left_ingestion_answers_503() {
    let h = harness("[limits]\ndb_max_bytes = 40000").await;
    assert_eq!(
        h.report(&report(ID, 1, "0.1.0")).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(h.count("SELECT COUNT(*) FROM installations").await, 0);
}

#[tokio::test]
async fn level_two_cases_keep_their_own_quota_oldest_first() {
    let one = serde_json::to_string(&case("f")).unwrap().len();
    let h = harness(&format!("[limits]\ncases_max_bytes = {}", one * 2 + 10)).await;
    for seq in 1..=4u64 {
        let mut r = report(ID, seq, "0.1.0");
        r.consent_level = 2;
        r.cases = Some(vec![case("f")]);
        h.clock.advance(Duration::minutes(1));
        assert_eq!(h.report(&r).await.status, StatusCode::OK);
    }
    assert_eq!(h.count("SELECT COUNT(*) FROM cases").await, 2);
    let oldest: String = sqlx::query_scalar("SELECT MIN(received_at) FROM cases")
        .fetch_one(&h.st.pool)
        .await
        .unwrap();
    assert_eq!(oldest, "2026-12-14T08:03:00Z");
    // Level 1 never stores cases even if a sender put some in.
    let mut r = report(ID, 5, "0.1.0");
    r.cases = Some(vec![case("f")]);
    h.report(&r).await;
    assert_eq!(h.count("SELECT COUNT(*) FROM cases").await, 2);
}

#[tokio::test]
async fn retention_ages_raw_data_out_and_keeps_aggregates() {
    let h = harness("").await;
    let mut r = report(ID, 1, "0.1.0");
    r.consent_level = 2;
    r.cases = Some(vec![case("a1b2c3d4e5f60718")]);
    h.report(&r).await;
    h.clock.advance(Duration::days(31));
    prro_collector::retention::run(&h.st).await.unwrap();
    assert_eq!(h.count("SELECT COUNT(*) FROM reports_raw").await, 0);
    assert_eq!(
        h.count("SELECT COUNT(*) FROM cases").await,
        1,
        "cases live 90 days"
    );
    h.clock.advance(Duration::days(60));
    prro_collector::retention::run(&h.st).await.unwrap();
    assert_eq!(h.count("SELECT COUNT(*) FROM cases").await, 0);
    assert_eq!(h.count("SELECT COUNT(*) FROM problems").await, 1);
    assert_eq!(h.count("SELECT SUM(count) FROM daily_docs").await, 147);
}

/// Not an assertion of behaviour: prints the sizes used to size the disk cap.
#[tokio::test]
async fn measure_typical_report_size() {
    let h = harness("").await;
    let json = serde_json::to_vec(&report(ID, 1, "0.1.0")).unwrap();
    let mut l2 = report(ID, 1, "0.1.0");
    l2.consent_level = 2;
    l2.cases = Some(vec![case("a1b2c3d4e5f60718")]);
    let l2_json = serde_json::to_vec(&l2).unwrap();
    let before = prro_collector::limits::db_used_bytes(&h.st.pool)
        .await
        .unwrap();
    for seq in 1..=200u64 {
        h.report(&report(ID, seq, "0.1.0")).await;
    }
    let after = prro_collector::limits::db_used_bytes(&h.st.pool)
        .await
        .unwrap();
    println!(
        "typical L1 report: {} B JSON, {} B on the wire; L2 with one case: {} B; \
         database growth per L1 report (raw + aggregates): {} B",
        json.len(),
        gzip_stored(&json).len(),
        l2_json.len(),
        (after - before) / 200
    );
}
