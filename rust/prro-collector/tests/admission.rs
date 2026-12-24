//! Admission at the first exchange: a new installation without an enrollment key waits as one
//! small card; the list of clients or a person lets it in; a refused one only a key.
//! Invented fiscal and tax numbers only.

mod common;

use std::borrow::Cow;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use common::*;
use prro_collector::admission::{self, NotDone};
use prro_collector::gzip::gzip_stored;
use prro_collector::{channel, forced_offline, pace};
use prro_telemetry_contract as c;

const ID: &str = "aaaa0000aaaa0000aaaa0000aaaa0000";
const TAX: &str = "12345678";
const OTHER_TAX: &str = "87654321";
/// Advice is configured everywhere here: an answer to a stranger must not carry it.
const ADVICE: &str = "[advice]\nlatest_version = \"9.9.9\"\nnotice = \"Оновіть шлюз\"\n";

/// How a request says it understands admission.
#[derive(Clone, Copy)]
enum Says {
    Nothing,
    Ordinary,
    Card,
}

struct Req<'a> {
    path: &'a str,
    body: Vec<u8>,
    secret: &'a str,
    key: Option<&'a str>,
    says: Says,
    more: &'a [(&'a str, &'a str)],
}

async fn send(h: &H, r: Req<'_>) -> Resp {
    let mut b = Request::post(r.path)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_ENCODING, "gzip")
        .header(header::AUTHORIZATION, format!("Bearer {}", r.secret));
    b = match r.says {
        Says::Nothing => b,
        Says::Ordinary => b.header(c::ADMISSION_HEADER, c::ADMISSION_ORDINARY),
        Says::Card => b.header(c::ADMISSION_HEADER, c::ADMISSION_CARD),
    };
    if let Some(k) = r.key {
        b = b.header(c::ENROLLMENT_HEADER, k);
    }
    for (name, value) in r.more {
        b = b.header(*name, *value);
    }
    h.send(b.body(Body::from(gzip_stored(&r.body))).unwrap())
        .await
}

async fn show(h: &H, r: &c::Report, says: Says) -> Resp {
    show_as(h, r, says, SECRET, None).await
}

/// The report itself, or — [`Says::Card`] — the card of the PC that made it.
async fn show_as(h: &H, r: &c::Report, says: Says, secret: &str, key: Option<&str>) -> Resp {
    let body = match says {
        Says::Card => serde_json::to_vec(&card_of(r)),
        Says::Nothing | Says::Ordinary => serde_json::to_vec(r),
    };
    show_body(h, body.unwrap(), says, secret, key).await
}

async fn show_body(h: &H, body: Vec<u8>, says: Says, secret: &str, key: Option<&str>) -> Resp {
    send(
        h,
        Req {
            path: c::REPORTS_PATH,
            body,
            secret,
            key,
            says,
            more: &[],
        },
    )
    .await
}

fn card_of(r: &c::Report) -> c::AdmissionCard {
    c::AdmissionCard {
        schema_version: c::SCHEMA_VERSION,
        install_id: r.install_id.clone(),
        version: r.gateway.version.clone(),
        build: r.gateway.build.clone(),
        target: r.gateway.target.clone(),
        registers: r.registers.iter().map(Into::into).collect(),
    }
}

async fn knock(h: &H, id: &str, more: &[(&str, &str)]) -> Resp {
    send(
        h,
        Req {
            path: c::PULSE_PATH,
            body: serde_json::to_vec(&pulse(id, 1, None)).unwrap(),
            secret: SECRET,
            key: None,
            says: Says::Ordinary,
            more,
        },
    )
    .await
}

/// A report of a PC with one register of the business `tax`.
fn report_of(id: &str, seq: u64, tax: &str) -> c::Report {
    let mut r = report(id, seq, "0.3.0");
    r.gateway.target = Some("x86_64-pc-windows-msvc".into());
    let mut g = register(1, "4000000001", "ONLINE");
    g.tax_number = Some(tax.into());
    g.org_name = Some("ТОВ «Кава»".into());
    g.address = Some("вул. Тиха, 1".into());
    r.registers = vec![g];
    r
}

fn waiting(r: &Resp) {
    assert_eq!(
        (r.status, r.body.as_str()),
        (StatusCode::ACCEPTED, c::golden::WAITING)
    );
}

fn admitted(r: &Resp) {
    assert_eq!(
        (r.status, r.body.as_str()),
        (StatusCode::OK, c::golden::ADMITTED)
    );
}

fn refused(r: &Resp) {
    assert_eq!(
        (r.status, r.body.as_str()),
        (StatusCode::FORBIDDEN, c::golden::REFUSED)
    );
}

fn ordinary(r: &Resp) {
    assert_eq!(
        (r.status, r.body.as_str()),
        (StatusCode::OK, c::golden::ORDINARY)
    );
}

async fn cards(h: &H) -> i64 {
    h.count("SELECT COUNT(*) FROM admission_cards").await
}

async fn installs(h: &H) -> i64 {
    h.count("SELECT COUNT(*) FROM installations").await
}

/// Every table that holds a row, but those of admission itself and the issued keys.
async fn tables_with_rows(h: &H, but: &[&str]) -> Vec<String> {
    let names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .fetch_all(&h.st.pool)
            .await
            .unwrap();
    let mut out = Vec::new();
    for n in names {
        let ours = ["admission_cards", "expected_clients", "enrollment_keys"];
        if n.starts_with('_') || n.starts_with("sqlite_") || ours.contains(&n.as_str()) {
            continue;
        }
        if h.count(&format!("SELECT COUNT(*) FROM {n}")).await > 0 && !but.contains(&n.as_str()) {
            out.push(n);
        }
    }
    out
}

async fn client(h: &H, tax: &str, count: u32, until: Option<&str>) {
    admission::client_add(&h.st.pool, tax, "Кава", count, until, h.now())
        .await
        .unwrap()
        .unwrap();
}

async fn admit(h: &H, prefix: &str) -> Result<String, NotDone> {
    admission::admit(&h.st.pool, &h.st.cfg.silence, prefix)
        .await
        .unwrap()
}

async fn refuse(h: &H, prefix: &str) -> Result<String, NotDone> {
    admission::refuse(&h.st.pool, prefix, h.now())
        .await
        .unwrap()
}

fn id(n: u32) -> String {
    format!("{n:08x}aaaa0000aaaa0000aaaa0000")
}

#[tokio::test]
async fn a_new_installation_without_a_key_waits_as_one_card_and_nothing_else_is_stored() {
    let h = harness(ADVICE).await;
    // The first contact is a pulse: it carries no registers.
    waiting(&knock(&h, ID, &[]).await);
    assert_eq!(cards(&h).await, 1);

    // A level-2 report with everything a report may hold.
    let mut r = report_of(ID, 7, TAX);
    r.consent_level = 2;
    r.cases = Some(vec![case("a1b2c3d4e5f60718")]);
    r.crashes = vec![crash("src/x.rs:1", "0.3.0", "2026-12-14T07:00:00Z")];
    r.user_reports = vec![c::UserReport {
        at: "2026-12-14T07:00:00Z".into(),
        register_ordinal: None,
        text: Some("друкарка".into()),
    }];
    waiting(&show(&h, &r, Says::Ordinary).await);
    assert_eq!(tables_with_rows(&h, &[]).await, Vec::<String>::new());

    let card = &admission::cards(&h.st.pool, "waiting").await.unwrap()[0];
    assert_eq!(card.install_id, ID);
    assert_eq!(card.version.as_deref(), Some("0.3.0"));
    assert_eq!(card.platform.as_deref(), Some("x86_64-pc-windows-msvc"));
    assert_eq!(card.registers[0].fiscal_number, "4000000001");
    assert_eq!(card.registers[0].tax_number, TAX);
    assert_eq!(card.businesses[0].tax_number, TAX);
    assert_eq!(card.businesses[0].name, "ТОВ «Кава»");
    assert_eq!(card.address.as_deref(), Some("10.0.0.1"));
    // Nothing else of the body, the shop's address and a number of the report included.
    let row = format!("{card:?}");
    for other in ["Тиха", "Хліб", "друкарка", "a1b2c3d4", "src/x.rs"] {
        assert!(!row.contains(other), "{other}: {row}");
    }

    // The same installation again: last seen and registers refreshed, still one row.
    h.clock.advance(chrono::Duration::minutes(15));
    let mut again = report_of(ID, 8, TAX);
    again.registers[0].fiscal_number = "4000000009".into();
    waiting(&show(&h, &again, Says::Card).await);
    let after = &admission::cards(&h.st.pool, "waiting").await.unwrap()[0];
    assert_eq!(cards(&h).await, 1);
    assert_eq!(after.registers.len(), 1);
    assert_eq!(after.registers[0].fiscal_number, "4000000009");
    assert_eq!(after.first_seen_at, "2026-12-14T08:00:00Z");
    assert_eq!(after.last_seen_at, "2026-12-14T08:15:00Z");
    assert_eq!(after.times_asked, 3);
    // A pulse keeps the registers it cannot show.
    waiting(&knock(&h, ID, &[]).await);
    let after = &admission::cards(&h.st.pool, "waiting").await.unwrap()[0];
    assert_eq!((after.registers.len(), after.times_asked), (1, 4));
    assert_eq!(tables_with_rows(&h, &[]).await, Vec::<String>::new());
}

/// The fields of an answer, sorted.
fn fields(r: &Resp) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    let mut names: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    names.sort();
    names
}

/// The wishes — more frequent reports, another update channel, a register offline or back — go
/// with the ordinary answers to an admitted installation. An answer about admission carries
/// `admission` and nothing else: to one that waits, to a refused one, to the request that admits,
/// and to the card of an installation all of them are wished for.
#[tokio::test]
async fn an_answer_about_admission_carries_no_wish_and_nothing_else() {
    let h = harness(ADVICE).await;
    let (waits, barred) = (id(8), id(9));
    waiting(&knock(&h, &waits, &[]).await);
    waiting(&knock(&h, &barred, &[]).await);
    refuse(&h, &barred).await.unwrap();
    let mut r = report_of(ID, 1, TAX);
    r.registers.push(register(2, "4000000002", "ONLINE"));
    waiting(&show(&h, &r, Says::Card).await);
    admit(&h, ID).await.unwrap();
    ordinary(&show(&h, &r, Says::Ordinary).await);

    // Asked of everyone: of the admitted one alone.
    let (p, now) = (&h.st.pool, h.now());
    let all = forced_offline::Which::default();
    let second = forced_offline::Which {
        install_id: None,
        fiscal_number: Some("4000000002"),
    };
    assert_eq!(pace::set(p, None, 30, 7_200, now).await.unwrap(), 1);
    assert_eq!(channel::set(p, None, "pilot", now).await.unwrap(), 1);
    assert_eq!(forced_offline::force(p, all, 7_200, now).await.unwrap(), 2);
    assert_eq!(forced_offline::end(p, second, now).await.unwrap(), 1);
    assert_eq!(pace::set(p, Some(&waits), 30, 600, now).await.unwrap(), 0);
    assert_eq!(
        channel::set(p, Some(&barred), "pilot", now).await.unwrap(),
        0
    );
    let every_field = [
        "forced_offline",
        "latest_version",
        "notice",
        "report_faster",
        "return_online",
        "update_channel",
    ];
    for told in [
        knock(&h, ID, &[]).await,
        show(&h, &r, Says::Ordinary).await, // a repeated report
    ] {
        assert_eq!(told.status, StatusCode::OK);
        assert_eq!(fields(&told), every_field);
        let a: c::Advice = serde_json::from_str(&told.body).unwrap();
        assert_eq!(a.report_faster.map(|f| f.every_s), Some(30));
        assert_eq!(a.update_channel.as_deref(), Some("pilot"));
        assert_eq!(a.forced_offline[0].fiscal_number, "4000000001");
        assert_eq!(a.return_online[0].fiscal_number, "4000000002");
    }

    client(&h, OTHER_TAX, 1, None).await;
    let of = |who: &str| report_of(who, 1, TAX);
    let listed = report_of(&id(7), 1, OTHER_TAX);
    for (is, answer) in [
        (waiting as fn(&Resp), knock(&h, &waits, &[]).await),
        (waiting, show(&h, &of(&waits), Says::Ordinary).await),
        (waiting, show(&h, &of(&waits), Says::Card).await),
        (refused, knock(&h, &barred, &[]).await),
        (refused, show(&h, &of(&barred), Says::Ordinary).await),
        (refused, show(&h, &of(&barred), Says::Card).await),
        (admitted, show(&h, &listed, Says::Ordinary).await),
        (admitted, show(&h, &r, Says::Card).await),
    ] {
        assert_eq!(fields(&answer), ["admission"], "{}", answer.body);
        for field in every_field {
            assert!(!answer.body.contains(field), "{field}: {}", answer.body);
        }
        is(&answer);
    }

    // Admitted, it is wished for like any other, from its first ordinary answer on.
    admit(&h, &waits).await.unwrap();
    assert_eq!(pace::set(p, Some(&waits), 30, 600, now).await.unwrap(), 1);
    let told = knock(&h, &waits, &[]).await;
    assert_eq!(fields(&told), ["latest_version", "notice", "report_faster"]);
}

/// The collector starts on a database of the schema before admission (16), whose rows stay, and
/// on an empty one: the same schema, and the next start changes nothing.
#[tokio::test]
async fn it_starts_on_a_database_from_before_admission_and_on_an_empty_one() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old.sqlite");
    let now = t("2026-12-14T08:00:00Z");
    {
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&old)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = sqlx::SqlitePool::connect_with(opts).await.unwrap();
        let mut before = sqlx::migrate!("./migrations");
        let first: Vec<_> = before
            .migrations
            .iter()
            .filter(|m| m.version <= 16)
            .cloned()
            .collect();
        assert_eq!(first.len(), 16);
        before.migrations = Cow::Owned(first);
        before.run(&pool).await.unwrap();
        for sql in [
            "INSERT INTO enrollment_keys (id, key_sha256, key_prefix, label, created_at) \
             VALUES (1, 'k', 'pek_', 'shop', '2026-12-10T08:00:00Z')",
            "INSERT INTO installations (install_id, secret_sha256, enrollment_key_id, \
             first_seen_at, last_seen_at) VALUES ('aaaa0000aaaa0000aaaa0000aaaa0000', 's', 1, \
             '2026-12-10T08:00:00Z', '2026-12-14T07:00:00Z')",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        assert_eq!(pace::set(&pool, Some(ID), 30, 600, now).await.unwrap(), 1);
        channel::set(&pool, Some(ID), "pilot", now).await.unwrap();
        pool.close().await;
    }

    let mut schemas: Vec<Vec<(String, Option<String>)>> = Vec::new();
    for path in [old.clone(), dir.path().join("empty.sqlite")] {
        let first = prro_collector::state::open_db(&path).await.unwrap();
        first.close().await;
        let pool = prro_collector::state::open_db(&path).await.unwrap();
        let applied: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success ORDER BY version")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(applied, (1..=17).collect::<Vec<_>>());
        schemas.push(
            sqlx::query_as("SELECT name, sql FROM sqlite_master ORDER BY name")
                .fetch_all(&pool)
                .await
                .unwrap(),
        );
        let reserved: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM enrollment_keys WHERE key_sha256 LIKE 'reserved:%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(reserved, 2);
        let on_the_list = admission::client_add(&pool, TAX, "Кава", 1, None, now).await;
        assert_eq!(on_the_list.unwrap(), Ok(()));
        if path == old {
            let by: String = sqlx::query_scalar("SELECT admitted_by FROM installations")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(by, "key");
            assert!(pace::wish(&pool, ID, now).await.unwrap().is_some());
            let wished = channel::wish(&pool, ID).await.unwrap();
            assert_eq!(wished.as_deref(), Some("pilot"));
        }
        pool.close().await;
    }
    assert_eq!(schemas[0], schemas[1]);
}

/// The body the gateway's tests assert it sends.
#[tokio::test]
async fn the_golden_card_is_read_and_the_list_matches_by_its_tax_number() {
    let h = harness(ADVICE).await;
    let golden = || c::golden::CARD.as_bytes().to_vec();
    waiting(&show_body(&h, golden(), Says::Card, SECRET, None).await);
    let card = admission::cards(&h.st.pool, "waiting").await.unwrap()[0].clone();
    assert_eq!(card.install_id, "c4d00000c4d00000c4d00000c4d00000");
    assert_eq!(card.version.as_deref(), Some("0.3.0"));
    assert_eq!(card.platform.as_deref(), Some("x86_64-pc-windows-msvc"));
    let register = |f: &str, t: &str| admission::CardRegister {
        fiscal_number: f.into(),
        tax_number: t.into(),
    };
    assert_eq!(
        card.registers,
        [register("4000000001", TAX), register("4000000002", "")]
    );
    assert_eq!(card.businesses.len(), 1);
    assert_eq!(card.businesses[0].name, "ТОВ «Кава»");

    client(&h, OTHER_TAX, 1, None).await;
    waiting(&show_body(&h, golden(), Says::Card, SECRET, None).await);
    client(&h, TAX, 1, None).await;
    admitted(&show_body(&h, golden(), Says::Card, SECRET, None).await);
    assert_eq!(tables_with_rows(&h, &["installations"]).await, vec![""; 0]);
}

/// Whoever sends it — a stranger, a waiting one, an admitted one, one with a key.
#[tokio::test]
async fn a_card_send_that_carries_anything_of_a_report_is_400_and_leaves_no_trace() {
    let h = harness(ADVICE).await;
    client(&h, TAX, 5, None).await;
    let mut r = report_of(ID, 3, TAX);
    r.consent_level = 2;
    r.cases = Some(vec![case("a1b2c3d4e5f60718")]);
    let mut bodies = vec![serde_json::to_value(&r).unwrap()];
    for (field, value) in [
        ("seq", serde_json::json!(3)),
        ("problems", serde_json::json!([])),
        ("cases", serde_json::to_value(&r.cases).unwrap()),
    ] {
        let mut v = serde_json::to_value(card_of(&r)).unwrap();
        v[field] = value;
        bodies.push(v);
    }
    let mut v = serde_json::to_value(card_of(&r)).unwrap();
    v["registers"][0]["address"] = "вул. Тиха, 1".into();
    bodies.push(v);

    let refused_all = |key: Option<String>| {
        let (h, bodies) = (&h, &bodies);
        async move {
            for b in bodies {
                let body = serde_json::to_vec(b).unwrap();
                let r = show_body(h, body, Says::Card, SECRET, key.as_deref()).await;
                assert_eq!(
                    (r.status, r.body.as_str()),
                    (StatusCode::BAD_REQUEST, "not an admission card"),
                    "{b}"
                );
            }
        }
    };
    refused_all(None).await;
    refused_all(Some(h.key.clone())).await;
    assert_eq!((cards(&h).await, installs(&h).await), (0, 0));
    waiting(&knock(&h, ID, &[]).await);
    let before = admission::cards(&h.st.pool, "waiting").await.unwrap();
    refused_all(None).await;
    assert_eq!(
        admission::cards(&h.st.pool, "waiting").await.unwrap(),
        before
    );
    // The twin: the card alone is let in; and then again the same.
    admitted(&show(&h, &r, Says::Card).await);
    refused_all(None).await;
    assert_eq!(tables_with_rows(&h, &["installations"]).await, vec![""; 0]);
    // And a card is no report.
    let body = serde_json::to_vec(&card_of(&r)).unwrap();
    let resp = show_body(&h, body, Says::Ordinary, SECRET, None).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
}

/// An older gateway would take a 202 for a delivery: without the header it gets what it always
/// got, and no card is made.
#[tokio::test]
async fn a_gateway_that_does_not_say_it_understands_admission_gets_401_as_before() {
    let h = harness(ADVICE).await;
    client(&h, TAX, 1, None).await;
    let r = show(&h, &report_of(ID, 1, TAX), Says::Nothing).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!((cards(&h).await, installs(&h).await), (0, 0));
    // The twin, with the header, on the same installation.
    waiting(&show(&h, &report_of(ID, 1, OTHER_TAX), Says::Ordinary).await);
    let r = show(&h, &report_of(ID, 1, OTHER_TAX), Says::Nothing).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "waiting, no header");
}

#[tokio::test]
async fn the_secret_of_a_waiting_id_is_bound_and_a_wrong_one_is_401_even_with_a_key() {
    let h = harness(ADVICE).await;
    waiting(&show(&h, &report_of(ID, 1, TAX), Says::Ordinary).await);
    let before = admission::cards(&h.st.pool, "waiting").await.unwrap();
    client(&h, OTHER_TAX, 1, None).await;
    let wrong = "ffffffffffffffffffffffffffffffff";
    for (says, key) in [
        (Says::Ordinary, None),
        (Says::Card, None),
        (Says::Ordinary, Some(h.key.as_str())),
    ] {
        let r = show_as(&h, &report_of(ID, 2, OTHER_TAX), says, wrong, key).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    }
    assert_eq!(
        admission::cards(&h.st.pool, "waiting").await.unwrap(),
        before
    );
    assert_eq!(installs(&h).await, 0);
}

#[tokio::test]
async fn the_list_admits_in_the_same_request_and_only_as_many_as_it_says() {
    let h = harness(ADVICE).await;
    client(&h, TAX, 1, None).await;
    // Another business: not on the list.
    waiting(&show(&h, &report_of(&id(9), 1, OTHER_TAX), Says::Ordinary).await);
    // No tax number at all: matches nothing.
    waiting(&show(&h, &report(&id(8), 1, "0.3.0"), Says::Ordinary).await);
    assert_eq!(installs(&h).await, 0);

    // The first PC: admitted by its first report, which is not stored.
    waiting(&knock(&h, ID, &[]).await);
    h.clock.advance(chrono::Duration::minutes(5));
    admitted(&show(&h, &report_of(ID, 3, TAX), Says::Ordinary).await);
    assert_eq!(tables_with_rows(&h, &["installations"]).await, vec![""; 0]);
    let row: (String, String, String, Option<i64>) = sqlx::query_as(
        "SELECT admitted_by, first_seen_at, last_seen_at, last_report_seq FROM installations",
    )
    .fetch_one(&h.st.pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "list".into(),
            "2026-12-14T08:00:00Z".into(),
            "2026-12-14T08:05:00Z".into(),
            None
        )
    );
    let list = admission::clients(&h.st.pool).await.unwrap();
    assert_eq!((list[0].may_admit, list[0].left), (1, 0));
    assert_eq!(cards(&h).await, 2, "its own card is gone");
    // The same report again, the ordinary way: stored now.
    ordinary(&show(&h, &report_of(ID, 3, TAX), Says::Ordinary).await);
    assert_eq!(h.count("SELECT COUNT(*) FROM reports_raw").await, 1);

    // The second PC of a one-PC entry waits.
    waiting(&show(&h, &report_of(&id(2), 1, TAX), Says::Ordinary).await);
    // The entry set anew: it is let in with its next card.
    client(&h, TAX, 1, None).await;
    admitted(&show(&h, &report_of(&id(2), 2, TAX), Says::Card).await);
}

#[tokio::test]
async fn an_entry_of_the_list_admits_through_its_last_day_and_not_after() {
    let h = harness(ADVICE).await;
    client(&h, TAX, 5, Some("2026-12-14")).await;
    // 23:59 in the shops' zone.
    h.clock.set(t("2026-12-14T21:59:00Z"));
    admitted(&show(&h, &report_of(&id(1), 1, TAX), Says::Ordinary).await);
    h.clock.set(t("2026-12-14T22:01:00Z"));
    waiting(&show(&h, &report_of(&id(2), 1, TAX), Says::Ordinary).await);
    assert_eq!(admission::clients(&h.st.pool).await.unwrap()[0].left, 4);
}

/// Admitted by hand while its queue holds reports 3-5: the card send learns it and leaves
/// nothing, then the queue goes in order and none of it is late.
#[tokio::test]
async fn admitted_by_hand_its_queue_is_stored_in_order_and_nothing_is_late() {
    let h = harness(ADVICE).await;
    waiting(&show(&h, &report_of(ID, 5, TAX), Says::Card).await);
    h.clock.advance(chrono::Duration::minutes(1));
    assert_eq!(admit(&h, &ID[..6]).await, Ok(ID.to_string()));
    let row: (String, String) =
        sqlx::query_as("SELECT admitted_by, last_seen_at FROM installations")
            .fetch_one(&h.st.pool)
            .await
            .unwrap();
    assert_eq!(row, ("hand".into(), "2026-12-14T08:00:00Z".into()));
    assert_eq!(cards(&h).await, 0);

    // Twice: the first answer was lost on its way.
    for _ in 0..2 {
        admitted(&show(&h, &report_of(ID, 5, TAX), Says::Card).await);
        assert_eq!(tables_with_rows(&h, &["installations"]).await, vec![""; 0]);
    }
    for seq in 3..=5u64 {
        let mut r = report_of(ID, seq, TAX);
        r.period.to = format!("2026-12-14T08:{:02}:00Z", seq * 10);
        r.problems = vec![problem("a1b2c3d4e5f60718", "0.3.0", seq)];
        ordinary(&show(&h, &r, Says::Ordinary).await);
        assert_eq!(
            h.count("SELECT last_report_seq FROM installations").await,
            seq as i64,
            "taken as the newest one, not as a late one"
        );
    }
    assert_eq!(h.count("SELECT COUNT(*) FROM reports_raw").await, 3);
    assert_eq!(h.count("SELECT COUNT(*) FROM report_seq_resets").await, 0);
    assert_eq!(h.count("SELECT total_count FROM problems").await, 5);
}

#[tokio::test]
async fn a_refused_installation_stays_refused_and_only_a_key_lets_it_in() {
    let h = harness(ADVICE).await;
    waiting(&show(&h, &report_of(ID, 1, TAX), Says::Ordinary).await);
    assert_eq!(refuse(&h, ID).await, Ok(ID.to_string()));
    refused(&show(&h, &report_of(ID, 2, TAX), Says::Ordinary).await);
    refused(&show(&h, &report_of(ID, 2, TAX), Says::Card).await);
    refused(&knock(&h, ID, &[]).await);
    // Neither the list, nor a person, nor time.
    client(&h, TAX, 1, None).await;
    refused(&show(&h, &report_of(ID, 3, TAX), Says::Ordinary).await);
    assert_eq!(admission::clients(&h.st.pool).await.unwrap()[0].left, 1);
    assert_eq!(admit(&h, ID).await, Err(NotDone::RefusedBefore));
    h.clock.advance(chrono::Duration::days(90));
    prro_collector::retention::run(&h.st).await.unwrap();
    refused(&show(&h, &report_of(ID, 3, TAX), Says::Ordinary).await);
    assert_eq!(tables_with_rows(&h, &[]).await, Vec::<String>::new());

    // A dead key is 401; a live one lets it in the ordinary way.
    let dead = show_as(
        &h,
        &report_of(ID, 3, TAX),
        Says::Ordinary,
        SECRET,
        Some("pek_no"),
    )
    .await;
    assert_eq!(dead.status, StatusCode::UNAUTHORIZED);
    ordinary(
        &show_as(
            &h,
            &report_of(ID, 3, TAX),
            Says::Ordinary,
            SECRET,
            Some(&h.key),
        )
        .await,
    );
    let row: (String, String) =
        sqlx::query_as("SELECT admitted_by, first_seen_at FROM installations")
            .fetch_one(&h.st.pool)
            .await
            .unwrap();
    assert_eq!(row, ("key".into(), "2026-12-14T08:00:00Z".into()));
    assert_eq!(cards(&h).await, 0);
    assert_eq!(h.count("SELECT COUNT(*) FROM reports_raw").await, 1);
}

/// A key configured while waiting: the gateway's next send is still a card send.
#[tokio::test]
async fn a_live_key_on_a_card_send_enrols_and_stores_nothing_of_it() {
    let h = harness(ADVICE).await;
    waiting(&show(&h, &report_of(ID, 1, TAX), Says::Ordinary).await);
    admitted(&show_as(&h, &report_of(ID, 2, TAX), Says::Card, SECRET, Some(&h.key)).await);
    assert_eq!(tables_with_rows(&h, &["installations"]).await, vec![""; 0]);
    assert_eq!((cards(&h).await, installs(&h).await), (0, 1));
}

#[tokio::test]
async fn a_full_waiting_list_turns_a_stranger_away_but_not_a_listed_client() {
    let h = harness(&format!("{ADVICE}[admission]\nmax_waiting = 2\n")).await;
    client(&h, TAX, 1, None).await;
    waiting(&show(&h, &report_of(&id(1), 1, OTHER_TAX), Says::Ordinary).await);
    waiting(&show(&h, &report_of(&id(2), 1, OTHER_TAX), Says::Ordinary).await);
    let r = show(&h, &report_of(&id(3), 1, OTHER_TAX), Says::Ordinary).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(r.headers.contains_key(header::RETRY_AFTER));
    assert_eq!(cards(&h).await, 2, "no row for it");
    // One that waits already goes on waiting.
    waiting(&show(&h, &report_of(&id(1), 2, OTHER_TAX), Says::Card).await);
    // A listed one is let in: it takes no waiting place.
    admitted(&show(&h, &report_of(ID, 1, TAX), Says::Ordinary).await);
    // The refused ones are counted apart: refusing frees the place.
    refuse(&h, &id(2)).await.unwrap();
    waiting(&show(&h, &report_of(&id(3), 1, OTHER_TAX), Says::Ordinary).await);
}

#[tokio::test]
async fn new_cards_are_limited_per_hour_by_address_and_all_together() {
    let h = harness(&format!(
        "{ADVICE}[admission]\nnew_per_address_per_hour = 2\nnew_per_hour = 4\n"
    ))
    .await;
    let from = |n: u8| *h.ip.lock().unwrap() = [10, 0, 0, n];
    let status = |r: Resp| r.status.as_u16();
    from(1);
    assert_eq!(status(knock(&h, &id(1), &[]).await), 202);
    assert_eq!(status(knock(&h, &id(2), &[]).await), 202);
    assert_eq!(
        status(knock(&h, &id(3), &[]).await),
        429,
        "the third from it"
    );
    from(2);
    assert_eq!(status(knock(&h, &id(3), &[]).await), 202);
    from(3);
    assert_eq!(status(knock(&h, &id(4), &[]).await), 202);
    from(4);
    assert_eq!(
        status(knock(&h, &id(5), &[]).await),
        429,
        "the fifth of all"
    );
    assert_eq!(cards(&h).await, 4);
    assert_eq!(status(knock(&h, &id(1), &[]).await), 202, "no new card");
    h.clock.advance(chrono::Duration::minutes(61));
    assert_eq!(status(knock(&h, &id(5), &[]).await), 202, "the next hour");
}

/// `client_ip_header` named: only it gives the address; a request without it has none — never
/// the one the caller wrote into X-Real-IP — and only the limit of all together holds it.
#[tokio::test]
async fn only_the_named_header_gives_the_address_and_without_it_the_address_is_unknown() {
    let h = harness(&format!(
        "client_ip_header = \"CF-Connecting-IP\"\n{ADVICE}[admission]\n\
         new_per_address_per_hour = 1\nnew_per_hour = 5\n"
    ))
    .await;
    *h.ip.lock().unwrap() = [127, 0, 0, 1];
    let forged = [
        ("X-Real-IP", "203.0.113.7"),
        ("X-Forwarded-For", "203.0.113.8"),
    ];
    let mut named = forged.to_vec();
    named.push(("CF-Connecting-IP", "198.51.100.1"));
    waiting(&knock(&h, &id(1), &named).await);
    let r = knock(&h, &id(2), &named).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "one per address");
    // Without it: unknown, not limited by address …
    for n in 3..=6 {
        waiting(&knock(&h, &id(n), &forged).await);
    }
    // … but by all together.
    let r = knock(&h, &id(7), &forged).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    let addresses: Vec<Option<String>> =
        sqlx::query_scalar("SELECT address FROM admission_cards ORDER BY install_id")
            .fetch_all(&h.st.pool)
            .await
            .unwrap();
    let mut want = vec![Some("198.51.100.1".to_string())];
    want.extend(vec![None; 4]);
    assert_eq!(addresses, want);

    // Not named: as before.
    let h = harness(ADVICE).await;
    *h.ip.lock().unwrap() = [127, 0, 0, 1];
    waiting(&knock(&h, ID, &named).await);
    let card = &admission::cards(&h.st.pool, "waiting").await.unwrap()[0];
    assert_eq!(card.address.as_deref(), Some("203.0.113.7"));
}

#[tokio::test]
async fn a_waiting_card_not_seen_for_30_days_goes_and_a_refused_one_stays() {
    let h = harness(ADVICE).await;
    for n in 1..=3 {
        waiting(&knock(&h, &id(n), &[]).await);
    }
    refuse(&h, &id(3)).await.unwrap();
    h.clock.advance(chrono::Duration::days(20));
    waiting(&knock(&h, &id(2), &[]).await);
    h.clock.advance(chrono::Duration::days(11));
    prro_collector::retention::run(&h.st).await.unwrap();
    let left: Vec<String> =
        sqlx::query_scalar("SELECT install_id FROM admission_cards ORDER BY install_id")
            .fetch_all(&h.st.pool)
            .await
            .unwrap();
    assert_eq!(
        left,
        vec![id(2), id(3)],
        "seen 11 days ago; refused 31 days ago"
    );
}

#[tokio::test]
async fn an_oversized_card_is_cut_and_one_with_too_many_registers_is_refused() {
    let h = harness(ADVICE).await;
    let mut r = report_of(ID, 1, &"9".repeat(500));
    r.gateway.version = "v".repeat(500);
    r.gateway.target = Some("t\u{0}\u{1b}".repeat(500));
    r.registers = (1..=32)
        .map(|n| {
            let mut g = register(n, &format!("{n}").repeat(300), "ONLINE");
            g.tax_number = Some(format!("{n:02}").repeat(300));
            g.org_name = Some("Щ\u{7}\"".repeat(3000));
            g
        })
        .collect();
    waiting(&show(&h, &r, Says::Ordinary).await);
    let bytes = h
        .count(
            "SELECT length(CAST(registers_json || businesses_json || version || platform AS BLOB)) \
             FROM admission_cards",
        )
        .await;
    assert!(bytes < 12 * 1024, "{bytes}");
    let card = admission::cards(&h.st.pool, "waiting").await.unwrap()[0].clone();
    assert_eq!((card.registers.len(), card.businesses.len()), (32, 32));
    assert!(card.businesses.iter().all(|b| b.name.len() <= 100));
    assert!(
        card.businesses[0].name.starts_with("Щ\"Щ"),
        "no control characters"
    );

    // One register more: refused, nothing kept, the card as it was.
    r.registers.push(register(33, "4000000033", "ONLINE"));
    for who in [ID.to_string(), id(1)] {
        r.install_id = who;
        for says in [Says::Ordinary, Says::Card] {
            let resp = show(&h, &r, says).await;
            assert_eq!(
                (resp.status, resp.body.as_str()),
                (StatusCode::BAD_REQUEST, "too many registers")
            );
        }
    }
    assert_eq!(cards(&h).await, 1);
    // A listed client with as many is let in: no card is needed.
    client(&h, TAX, 1, None).await;
    r.registers[32].tax_number = Some(TAX.into());
    admitted(&show(&h, &r, Says::Ordinary).await);
}

/// An installation admitted without a key hangs on a reserved row of the keys: it cannot be
/// revoked, by mistake or on purpose, and no key equals it.
#[tokio::test]
async fn the_reserved_rows_are_no_keys_and_revoke_key_leaves_them_alone() {
    let h = harness(ADVICE).await;
    waiting(&show(&h, &report_of(ID, 1, TAX), Says::Ordinary).await);
    admit(&h, ID).await.unwrap();
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, key_sha256 FROM enrollment_keys WHERE key_sha256 LIKE 'reserved:%'",
    )
    .fetch_all(&h.st.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    for (row, sentinel) in rows {
        let which = row.to_string();
        assert!(prro_collector::auth::reserved_row(&h.st.pool, &which)
            .await
            .unwrap()
            .is_some());
        for w in [which.as_str(), sentinel.as_str()] {
            assert!(!prro_collector::auth::revoke_key(&h.st.pool, w, h.now())
                .await
                .unwrap());
        }
        let r = show_as(
            &h,
            &report_of(&id(1), 1, TAX),
            Says::Ordinary,
            SECRET,
            Some(&sentinel),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
    ordinary(&show(&h, &report_of(ID, 1, TAX), Says::Ordinary).await);
    assert_eq!(
        prro_collector::auth::reserved_row(&h.st.pool, &h.key)
            .await
            .unwrap(),
        None
    );
}

/// The ordinary answers the gateway must go on understanding (the golden bodies).
#[tokio::test]
async fn an_admitted_installation_is_answered_as_before() {
    let h = harness(ADVICE).await;
    ordinary(&h.report(&report_of(ID, 1, TAX)).await);
    let h = harness("").await;
    let r = h.report(&report_of(ID, 1, TAX)).await;
    assert_eq!(r.body, c::golden::OLD_COLLECTOR);
}

#[tokio::test]
async fn a_beginning_of_the_id_must_be_long_enough_and_name_one_card() {
    let h = harness(ADVICE).await;
    let (a, b) = ("abcd1111", "abcd11112222");
    for i in [a, b, "abcd_x00"] {
        waiting(&knock(&h, i, &[]).await);
    }
    assert_eq!(admit(&h, "abc").await, Err(NotDone::PrefixTooShort));
    assert_eq!(admit(&h, "abcd").await, Err(NotDone::Ambiguous(3)));
    assert_eq!(
        admit(&h, "abcd_").await,
        Ok("abcd_x00".into()),
        "no wildcard"
    );
    assert_eq!(refuse(&h, "eeee").await, Err(NotDone::NoSuchCard));
    assert_eq!(admit(&h, a).await, Ok(a.into()), "a full id is itself");
    assert_eq!(refuse(&h, "abcd").await, Ok(b.into()));
    assert_eq!(installs(&h).await, 2);
}

#[tokio::test]
async fn an_entry_of_the_list_is_checked_before_it_is_kept() {
    let h = harness("").await;
    let add = |tax: &'static str, count, until: Option<&'static str>| {
        let pool = h.st.pool.clone();
        let now = h.now();
        async move {
            admission::client_add(&pool, tax, "x", count, until, now)
                .await
                .unwrap()
        }
    };
    assert_eq!(add("12 34", 1, None).await, Err(NotDone::BadTaxNumber));
    assert_eq!(add("", 1, None).await, Err(NotDone::BadTaxNumber));
    assert_eq!(add(TAX, 0, None).await, Err(NotDone::BadCount));
    assert_eq!(add(TAX, 1001, None).await, Err(NotDone::BadCount));
    assert_eq!(
        add(TAX, 1, Some("31.12.2026")).await,
        Err(NotDone::BadUntil)
    );
    assert!(admission::clients(&h.st.pool).await.unwrap().is_empty());
    assert_eq!(add(TAX, 2, Some("2026-12-5")).await, Ok(()));
    let list = admission::clients(&h.st.pool).await.unwrap();
    assert_eq!(list[0].until.as_deref(), Some("2026-12-05"));
    assert_eq!(
        admission::client_remove(&h.st.pool, OTHER_TAX)
            .await
            .unwrap(),
        Err(NotDone::NoSuchClient)
    );
    assert_eq!(
        admission::client_remove(&h.st.pool, TAX).await.unwrap(),
        Ok(())
    );
    assert!(admission::clients(&h.st.pool).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_page_shows_and_does_what_the_commands_do() {
    let h = harness(ADVICE).await;
    let mut r = report_of(&id(1), 1, OTHER_TAX);
    r.registers[0].org_name = Some("<script>alert(1)</script>".into());
    waiting(&show(&h, &r, Says::Ordinary).await);
    waiting(&show(&h, &report_of(&id(2), 1, OTHER_TAX), Says::Ordinary).await);
    assert_eq!(
        h.get("/admission", None).await.status,
        StatusCode::SEE_OTHER,
        "signed in only"
    );
    let (cookie, csrf) = h.login().await;
    let page = h.get("/admission", Some(&cookie)).await.body;
    assert!(page.contains("Чекають на допуск: 2 з 500"), "{page}");
    assert!(page.contains(&id(1)) && page.contains("4000000001") && page.contains(OTHER_TAX));
    assert!(
        page.contains("<td>10.0.0.1</td><td>2</td>"),
        "cards by address"
    );
    assert!(!page.contains("<script>") && page.contains("&lt;script&gt;"));

    // The list: added, spent, removed.
    let form = |f: String| {
        let h = &h;
        let cookie = cookie.clone();
        async move { h.post_form("/admission/client", &f, Some(&cookie)).await }
    };
    let add = format!("csrf={csrf}&action=add&tax_number={TAX}&label=Kava&count=1&until=");
    assert_eq!(
        form(add.replace(&csrf, "forged")).await.status,
        StatusCode::FORBIDDEN
    );
    assert!(admission::clients(&h.st.pool).await.unwrap().is_empty());
    assert_eq!(form(add.clone()).await.status, StatusCode::SEE_OTHER);
    let page = h.get("/admission", Some(&cookie)).await.body;
    assert!(
        page.contains("<td>1 з 1</td>") && page.contains("діє"),
        "{page}"
    );
    admitted(&show(&h, &report_of(ID, 1, TAX), Says::Ordinary).await);
    let page = h.get("/admission", Some(&cookie)).await.body;
    assert!(page.contains("<td>0 з 1</td>") && page.contains("кількість вичерпано"));
    let bad = form(add.replace("count=1", "count=many")).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert!(bad.body.contains("кількість — від 1 до 1000"));
    let r = form(format!("csrf={csrf}&action=remove&tax_number={TAX}")).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(admission::clients(&h.st.pool).await.unwrap().is_empty());

    // Admit one, refuse the other.
    let act = |who: String, f: String| {
        let h = &h;
        let cookie = cookie.clone();
        async move {
            h.post_form(&format!("/admission/installation/{who}"), &f, Some(&cookie))
                .await
        }
    };
    let r = act(id(1), "csrf=forged&action=admit".into()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(installs(&h).await, 1, "the listed one only");
    let r = act(id(1), format!("csrf={csrf}&action=admit")).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let r = act(id(2), format!("csrf={csrf}&action=refuse")).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let r = act(id(2), format!("csrf={csrf}&action=admit")).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("відмовлено раніше"), "{}", r.body);
    let page = h.get("/admission", Some(&cookie)).await.body;
    assert!(page.contains("Чекають на допуск: 0 з 500") && page.contains("Відмовлено: 1"));

    // The PC's own page says how it was admitted.
    for (who, words) in [(id(1), "вручну"), (ID.to_string(), "за списком клієнтів")]
    {
        let page = h.get(&format!("/install/{who}"), Some(&cookie)).await.body;
        assert!(page.contains(&format!("<td>{words}</td>")), "{who}");
    }
}

#[tokio::test]
async fn an_export_carries_the_cards_without_their_secrets() {
    let h = harness(ADVICE).await;
    waiting(&show(&h, &report_of(ID, 1, TAX), Says::Ordinary).await);
    let v = prro_collector::export::export(&h.st.pool, None, false)
        .await
        .unwrap();
    assert_eq!(v["admission_cards"][0]["install_id"], ID);
    let hash = prro_collector::util::sha256_hex(SECRET.as_bytes());
    assert!(!v.to_string().contains(&hash));
}
