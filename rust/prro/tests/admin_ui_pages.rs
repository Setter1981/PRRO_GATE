//! Admin page (slice A) — what the pages show, through the real router over registers
//! seeded in real migrated databases: the overview in Ukrainian words, the register's
//! journal paginated newest first, the documents the tax service did not accept, hostile
//! strings escaped, and no key password / key path anywhere.

mod admin_ui_common;
mod admin_ui_write_common;

use admin_ui_common::*;
use axum::http::StatusCode;
use prro::admin_ui::glossary;
use prro::db::models::enums::{FiscalMode, NodeMode, Severity, ShiftState};
use prro::db::repositories::fiscal_number_config::{self as fn_repo, NewFnConfig};
use prro::db::repositories::operators::{self, NewOperator};
use prro::db::repositories::{audit_log, node_state};
use prro::services::register_health::{self, Counters};
use prro::services::time_budget::Clock;
use sqlx::SqlitePool;

const FN_A: &str = "4000000001";
const FN_B: &str = "4000000002";
const CASHIER: &str = "1234567890";
const KEY_PATH: &str = "/srv/keys/SECRET-KEY-PATH-7731.jks";
const KEY_PASS: &[u8] = b"PASSWORD-BYTES-XYZ";

async fn seed_register(main: &SqlitePool, fiscal_number: &str, mode: FiscalMode, org: &str) {
    fn_repo::insert(
        main,
        &NewFnConfig {
            fiscal_number: fiscal_number.to_string(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: mode,
            org_name: Some(org.to_string()),
            point_name: Some("Магазин на Подолі".into()),
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .expect("seed fn config");
}

async fn seed_cashier(secure: &SqlitePool, fiscal_number: &str, name: &str) {
    operators::insert(
        secure,
        &NewOperator {
            operator_id: CASHIER.to_string(),
            fiscal_number: fiscal_number.to_string(),
            name: name.to_string(),
            key_path: KEY_PATH.to_string(),
            key_pass_enc: KEY_PASS.to_vec(),
        },
    )
    .await
    .expect("seed operator");
}

/// An open shift of `fiscal_number`, opened by [`CASHIER`], with its SHIFT_OPEN document.
async fn seed_open_shift(main: &SqlitePool, fiscal_number: &str) {
    let shift = [fiscal_number.as_bytes()[9]; 16];
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, serial, state, open_mode, opened_by_cashier_id) \
         VALUES (?, ?, 1, 'OPENED', 'ONLINE', ?)",
    )
    .bind(&shift[..])
    .bind(fiscal_number)
    .bind(CASHIER)
    .execute(main)
    .await
    .unwrap();
    insert_doc(
        main,
        fiscal_number,
        Some(&shift),
        1,
        "SHIFT_OPEN",
        "ACK",
        None,
        "{}",
    )
    .await;
    sqlx::query("UPDATE node_state SET current_shift_id = ? WHERE fiscal_number = ?")
        .bind(&shift[..])
        .bind(fiscal_number)
        .execute(main)
        .await
        .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn insert_doc(
    main: &SqlitePool,
    fiscal_number: &str,
    shift: Option<&[u8; 16]>,
    lnd: i64,
    doc_type: &str,
    state: &str,
    offline_no: Option<i64>,
    payload: &str,
) -> Vec<u8> {
    let mut id = [0u8; 16];
    id[0] = lnd as u8;
    id[1] = fiscal_number.as_bytes()[9];
    let mut req = id;
    req[15] = 0xEE;
    sqlx::query(
        "INSERT INTO fiscal_documents (document_id, request_id, fiscal_number, shift_id, lnd, \
             doc_type, state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
             offline_fiscal_no, total_sum_kop, payload_json, payload_sha256_canonical) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 'b', 't', ?, '2026-12-09T06:15:00Z', ?, ?, ?, ?)",
    )
    .bind(&id[..])
    .bind(&req[..])
    .bind(fiscal_number)
    .bind(shift.map(|s| s.to_vec()))
    .bind(lnd)
    .bind(doc_type)
    .bind(state)
    .bind(if offline_no.is_some() {
        "OFFLINE"
    } else {
        "ONLINE"
    })
    .bind(offline_no)
    .bind(offline_no.map(|_| 12_345_i64))
    .bind(payload)
    .bind(&[0u8; 32][..])
    .execute(main)
    .await
    .expect("insert doc");
    id.to_vec()
}

async fn audit(main: &SqlitePool, entity_type: &str, entity_id: &str, event: &str, payload: &str) {
    audit_log::append(
        main,
        entity_type,
        entity_id,
        event,
        Severity::Info,
        None,
        Some(payload),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn overview_shows_two_registers_in_ukrainian_words() {
    let ui = ui().await;
    seed_register(&ui.main, FN_A, FiscalMode::Test, "ФОП Петренко").await;
    seed_register(&ui.main, FN_B, FiscalMode::Prod, "ТОВ Ромашка").await;
    node_state::upsert_initial(&ui.main, FN_A, NodeMode::Online, ShiftState::Opened, 2)
        .await
        .unwrap();
    node_state::upsert_initial(&ui.main, FN_B, NodeMode::StopMode, ShiftState::Closed, 1)
        .await
        .unwrap();
    seed_open_shift(&ui.main, FN_A).await;
    // B's node still names a shift although its shift state is CLOSED: no opener is shown.
    seed_open_shift(&ui.main, FN_B).await;
    seed_cashier(&ui.secure, FN_A, "Іван Петренко").await;

    let cookie = login(&ui, "2101").await;
    let r = send(&ui.router, get("/", Some(&cookie))).await;
    assert_eq!(r.status, StatusCode::OK);
    let b = &r.body;
    // Register A — test, online, shift open by the named cashier (in the cell's title).
    let (row_a, row_b) = ("href=\"/kasa/4000000001\"", "href=\"/kasa/4000000002\"");
    let a = &b[b.find(row_a).expect("row A")..b.find(row_b).expect("row B")];
    assert!(
        a.contains("</a> <span class=\"badge info\">тест</span></td>"),
        "{a}"
    );
    // The payer's tax number in its own cell; no VAT payer number — an empty cell.
    assert!(
        a.contains("<td class=\"mono\">12345678</td><td class=\"mono\"></td>"),
        "{a}"
    );
    assert!(a.contains("онлайн"), "{a}");
    assert!(
        a.contains(
            "<td title=\"з 09.12.2026 08:15, касир Іван Петренко\"><span class=\"badge ok\">\
             відкрита</span></td>"
        ),
        "{a}"
    );
    assert!(a.contains("касир Іван Петренко"), "{a}");
    assert!(
        a.contains("09.12.2026 08:15"),
        "opened-at in Kyiv time: {a}"
    );
    assert!(a.contains("з 36 год") || a.contains("ліміт 36 год"), "{a}");
    assert!(a.contains("0:00 з 168 год"), "{a}");
    assert!(
        a.contains(
            "<td title=\"ключ не завантажено\"><span class=\"badge bad\">не завантажено</span></td>"
        ),
        "{a}"
    );
    // Register B — production (no «тест» mark), stopped, the reason as a sentence.
    let bb = &b[b.find(row_b).unwrap()..];
    assert!(
        bb.starts_with("href=\"/kasa/4000000002\">4000000002</a></td>"),
        "{bb}"
    );
    assert!(
        bb.contains(
            "<td title=\"стоп — потрібна людина\"><span class=\"badge bad\">стоп</span></td>"
        ),
        "{bb}"
    );
    assert!(
        bb.contains("<td><span class=\"badge neutral\">закрита</span>"),
        "{bb}"
    );
    assert!(bb.contains("Каса зупинена (стоп)"), "{bb}");
    assert!(
        !bb.contains("касир Іван"),
        "a closed shift shows no opener: {bb}"
    );
    // When the page was built, in Kyiv time.
    let built = ui
        .clock
        .now_utc()
        .with_timezone(&chrono_tz::Europe::Kiev)
        .format("%d.%m.%Y %H:%M:%S")
        .to_string();
    assert!(b.contains(&format!("Оновлено {built} (Київ)")), "{built}");
    // No raw enum names on screen.
    for raw in [
        "STOP_MODE",
        "ONLINE",
        "OPENED",
        "CLOSED",
        "NO_SIGNING_KEY",
        "NODE_",
    ] {
        assert!(!b.contains(raw), "raw name {raw} on the overview");
    }
    // Each card links to its detail page.
    assert!(b.contains("href=\"/kasa/4000000001\""));
}

#[tokio::test]
async fn register_journal_paginates_newest_first_and_stays_on_its_register() {
    let ui = ui().await;
    seed_register(&ui.main, FN_A, FiscalMode::Test, "А").await;
    seed_register(&ui.main, FN_B, FiscalMode::Test, "Б").await;
    node_state::upsert_initial(&ui.main, FN_A, NodeMode::Online, ShiftState::Created, 1)
        .await
        .unwrap();
    for i in 0..118 {
        audit(
            &ui.main,
            "node_state",
            FN_A,
            "ADMIN_GO_OFFLINE",
            &format!("{{\"seq\":{i}}}"),
        )
        .await;
    }
    // A document of register A, audited under its hex id, and an unknown event type.
    let doc = insert_doc(&ui.main, FN_A, None, 1, "SELL", "ACK", None, "{}").await;
    let hex: String = doc.iter().map(|b| format!("{b:02x}")).collect();
    audit(
        &ui.main,
        "fiscal_document",
        &hex,
        "SOME_NEW_EVENT",
        "{\"seq\":118}",
    )
    .await;
    audit(
        &ui.main,
        "fiscal_document",
        "unrelated",
        "STAGE_FINALIZE_ACK",
        "{\"seq\":119}",
    )
    .await;
    // Register B's rows never show on A's page.
    audit(
        &ui.main,
        "node_state",
        FN_B,
        "ADMIN_GO_OFFLINE",
        "{\"seq\":9999}",
    )
    .await;

    let cookie = login(&ui, "2101").await;
    let p1 = send(&ui.router, get("/kasa/4000000001", Some(&cookie))).await;
    assert_eq!(p1.status, StatusCode::OK);
    let rows = |body: &str| body.matches("seq: ").count();
    assert_eq!(rows(&p1.body), 50);
    // Newest first: the document's row (seq 118) heads page 1, before seq 117.
    let first = p1.body.find("seq: 118").expect("doc row on page 1");
    assert!(first < p1.body.find("seq: 117").unwrap());
    assert!(
        p1.body.contains("SOME_NEW_EVENT"),
        "unknown event falls back to its raw name"
    );
    assert!(p1.body.contains("оператор перевів касу в офлайн"));
    assert!(!p1.body.contains("seq: 119") && !p1.body.contains("seq: 9999"));
    assert!(p1.body.contains("href=\"/kasa/4000000001?page=2\""));
    assert!(!p1.body.contains("Новіші"));

    let p3 = send(&ui.router, get("/kasa/4000000001?page=3", Some(&cookie))).await;
    assert_eq!(rows(&p3.body), 19, "119 rows of A: 50 + 50 + 19");
    assert!(
        p3.body.contains("seq: 0;") || p3.body.ends_with("seq: 0") || p3.body.contains("seq: 0<")
    );
    assert!(p3.body.contains("href=\"/kasa/4000000001?page=2\""));
    assert!(!p3.body.contains("Старіші"));

    // An unknown register is a 404, not an error.
    let r = send(&ui.router, get("/kasa/4999999999", Some(&cookie))).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn documents_the_tax_service_did_not_accept_are_listed_for_reissue() {
    let ui = ui().await;
    seed_register(&ui.main, FN_A, FiscalMode::Test, "А").await;
    node_state::upsert_initial(&ui.main, FN_A, NodeMode::Online, ShiftState::Created, 9)
        .await
        .unwrap();
    let payload = r#"{"items":[{"code":"1","name":"Хліб житній","price_kop":2550,"quantity_thousandths":2000,"sum_kop":5100,"uktzed":"1905"}],"payments":[]}"#;
    insert_doc(
        &ui.main,
        FN_A,
        None,
        7,
        "SELL",
        "REQUIRES_MANUAL_RECONCILIATION",
        Some(4711),
        payload,
    )
    .await;
    // Not shown: held without an offline number, and an accepted offline document.
    insert_doc(
        &ui.main,
        FN_A,
        None,
        8,
        "SELL",
        "REQUIRES_MANUAL_RECONCILIATION",
        None,
        payload,
    )
    .await;
    insert_doc(&ui.main, FN_A, None, 9, "SELL", "ACK", Some(4712), payload).await;

    let cookie = login(&ui, "2101").await;
    let r = send(&ui.router, get("/kasa/4000000001", Some(&cookie))).await;
    let section = &r.body
        [r.body.find("Чеки, які ДПС не прийняв").unwrap()..r.body.find("<h2>Журнал").unwrap()];
    // Local number 7; no code row was seeded, so the offline number reads "unknown" —
    // our ordinal (4711) is never shown in its place.
    assert!(section.contains(">7</a>"), "{section}");
    assert!(section.contains("код невідомий"), "{section}");
    assert!(!has_token(&visible_text(section), "4711"), "{section}");
    assert!(section.contains("Хліб житній — 2 × 25,50"), "{section}");
    assert!(section.contains("51,00"), "{section}");
    assert!(section.contains("123,45"), "total: {section}");
    assert!(section.contains("продаж"), "{section}");
    assert!(section.contains("(УКТЗЕД 1905)"), "{section}");
    assert!(
        !has_token(&visible_text(section), "4712")
            && !section.contains(">8</a>")
            && !section.contains(">9</a>"),
        "{section}"
    );
}

#[tokio::test]
async fn journal_states_the_severity_in_words() {
    let ui = ui().await;
    seed_register(&ui.main, FN_A, FiscalMode::Test, "А").await;
    for (sev, event) in [
        (Severity::Info, "TEST_INFO"),
        (Severity::Warning, "TEST_WARNING"),
        (Severity::Error, "TEST_ERROR"),
        (Severity::Critical, "TEST_CRITICAL"),
    ] {
        audit_log::append(&ui.main, "node_state", FN_A, event, sev, None, None)
            .await
            .unwrap();
    }
    let cookie = login(&ui, "2101").await;
    let r = send(&ui.router, get("/kasa/4000000001", Some(&cookie))).await;
    for (event, word) in [
        ("TEST_INFO", "інформація"),
        ("TEST_WARNING", "попередження"),
        ("TEST_ERROR", "помилка"),
        ("TEST_CRITICAL", "критично"),
    ] {
        let row_start = r.body.find(&format!("<td>{event}</td>")).expect(event);
        let row = &r.body[row_start..row_start + r.body[row_start..].find("</tr>").unwrap()];
        assert!(row.contains(word), "{event}: {row}");
    }
}

/// The register's page leads to the problem journal filtered by that register, which shows its
/// problems and not another register's.
#[tokio::test]
async fn the_register_page_links_to_its_problem_journal() {
    use prro::problems::store::{self, Occurrence};
    let ui = ui().await;
    seed_register(&ui.main, FN_A, FiscalMode::Test, "А").await;
    seed_register(&ui.main, FN_B, FiscalMode::Test, "Б").await;
    for (fiscal_number, kind) in [(FN_A, "PROBLEM_OF_A"), (FN_B, "PROBLEM_OF_B")] {
        let occurrence = Occurrence {
            source: prro::problems::Source::Audit,
            kind: kind.to_string(),
            code: String::new(),
            fiscal_number: fiscal_number.to_string(),
            count: 1,
            first_seen_at: "2026-12-16 10:00:00".to_string(),
            last_seen_at: "2026-12-16 10:00:00".to_string(),
            document_id: None,
        };
        store::record(&ui.main, &occurrence, "test").await.unwrap();
    }
    let cookie = login(&ui, "2101").await;
    let page = send(&ui.router, get("/kasa/4000000001", Some(&cookie))).await;
    assert_eq!(page.status.as_u16(), 200);
    assert!(
        page.body
            .contains("<a href=\"/problemy?kasa=4000000001\">Журнал проблем каси →</a>"),
        "{}",
        page.body
    );
    let journal = send(&ui.router, get("/problemy?kasa=4000000001", Some(&cookie))).await;
    assert_eq!(journal.status.as_u16(), 200);
    assert!(
        journal.body.contains("PROBLEM_OF_A") && !journal.body.contains("PROBLEM_OF_B"),
        "{}",
        visible_text(&journal.body)
    );
}

#[tokio::test]
async fn hostile_strings_are_escaped_everywhere() {
    let ui = ui().await;
    let evil = "<script>alert(1)</script>\"'><img src=x onerror=alert(2)>";
    seed_register(&ui.main, FN_A, FiscalMode::Test, evil).await;
    node_state::upsert_initial(&ui.main, FN_A, NodeMode::Online, ShiftState::Opened, 2)
        .await
        .unwrap();
    seed_open_shift(&ui.main, FN_A).await;
    seed_cashier(&ui.secure, FN_A, "<b>Bob</b><svg onload=alert(3)>").await;
    audit(
        &ui.main,
        "node_state",
        FN_A,
        "<svg/onload=alert(4)>",
        &format!("{{\"reason\":{}}}", serde_json::to_string(evil).unwrap()),
    )
    .await;
    audit(
        &ui.main,
        "node_state",
        FN_A,
        "ADMIN_GO_OFFLINE",
        "not json <script>x</script>",
    )
    .await;

    let cookie = login(&ui, "2101").await;
    for path in [
        "/",
        "/kasa/4000000001",
        "/kasa/%3Cscript%3Ealert(5)%3C%2Fscript%3E",
    ] {
        let r = send(&ui.router, get(path, Some(&cookie))).await;
        let b = &r.body;
        for bad in ["<script", "<img", "<svg", "<b>", "onerror=", "onload="] {
            assert!(!b.contains(bad), "{path}: unescaped {bad}");
        }
        assert!(
            b.contains("&lt;"),
            "{path}: the hostile text is shown escaped"
        );
    }
}

#[tokio::test]
async fn no_page_shows_a_key_password_or_a_key_path() {
    let ui = ui().await;
    seed_register(&ui.main, FN_A, FiscalMode::Test, "А").await;
    node_state::upsert_initial(&ui.main, FN_A, NodeMode::Online, ShiftState::Opened, 2)
        .await
        .unwrap();
    seed_open_shift(&ui.main, FN_A).await;
    seed_cashier(&ui.secure, FN_A, "Іван").await;
    audit(
        &ui.main,
        "operator",
        FN_A,
        "OPERATOR_KEY_LOAD_FAILED",
        &format!(
            "{{\"fiscal_number\":\"{FN_A}\",\"key_path\":\"{KEY_PATH}\",\"key_pass\":\"hunter2-xyz\",\
             \"source\":\"C:\\\\keys\\\\k-7731.pfx\",\"reason\":\"bad password\"}}"
        ),
    )
    .await;

    let cookie = login(&ui, "2101").await;
    let mut seen_journal_row = false;
    for path in ["/", "/kasa/4000000001", "/pin", "/login"] {
        let c = (path != "/login").then_some(cookie.as_str());
        let r = send(&ui.router, get(path, c)).await;
        for secret in [
            "SECRET-KEY-PATH-7731",
            ".jks",
            "/srv/keys",
            "PASSWORD-BYTES-XYZ",
            "hunter2-xyz",
            "k-7731.pfx",
        ] {
            assert!(!r.body.contains(secret), "{path} shows {secret}");
        }
        seen_journal_row |= r.body.contains("не вдалося завантажити ключ касира");
    }
    assert!(
        seen_journal_row,
        "the row itself is shown, only its secrets are not"
    );
}

/// The sidebar of every signed-in page marks the section the page belongs to — that entry
/// only; a register's own page belongs to "Каси".
#[tokio::test]
async fn each_page_marks_its_own_section_in_the_sidebar() {
    let ui = ui().await;
    seed_register(&ui.main, FN_A, FiscalMode::Test, "А").await;
    let cookie = login(&ui, "2101").await;
    for (path, marked) in [
        ("/", "/"),
        ("/kasa/4000000001", "/"),
        ("/shliuz", "/shliuz"),
        ("/problemy", "/problemy"),
        ("/diahnostyka", "/diahnostyka"),
        ("/pin", "/pin"),
    ] {
        let r = send(&ui.router, get(path, Some(&cookie))).await;
        let b = &r.body;
        let side = &b[b.find("<aside").expect(path)..b.find("</aside>").expect(path)];
        assert_eq!(side.matches("aria-current").count(), 1, "{path}: {side}");
        assert!(
            side.contains(&format!(
                "<a href=\"{marked}\" class=\"on\" aria-current=\"page\">"
            )),
            "{path}: {side}"
        );
    }
}

/// Every attention code production can raise has a Ukrainian sentence.
#[test]
fn every_attention_code_has_a_sentence() {
    let worst = Counters {
        offline_backlog: 1,
        manual_reconciliation: 1,
        ruled_out: 1,
        offline_codes_free: 0,
        offline_month_seconds_used: i64::MAX,
        offline_enabled: true,
        auto_replenish_stopped: true,
        shift_seconds: Some(i64::MAX),
    };
    for mode in [
        NodeMode::Online,
        NodeMode::GoingOffline,
        NodeMode::Offline,
        NodeMode::GoingOnline,
        NodeMode::Blocked,
        NodeMode::StopMode,
        NodeMode::CryptoDegraded,
    ] {
        assert!(glossary::node_mode(mode.as_str()).is_some(), "{mode:?}");
        for shift in [
            ShiftState::Created,
            ShiftState::Opening,
            ShiftState::OpenedLocalPendingDrain,
            ShiftState::Opened,
            ShiftState::ClosingLocalPendingDrain,
            ShiftState::Closing,
            ShiftState::Closed,
            ShiftState::RequiresManualReconciliation,
            ShiftState::Error,
        ] {
            assert!(glossary::shift_state(shift.as_str()).is_some(), "{shift:?}");
            for code in register_health::attention(mode, shift, false, true, &worst) {
                assert!(
                    glossary::attention(code).is_some(),
                    "no sentence for {code}"
                );
            }
        }
    }
}

/// The pages with settings from a config whose `[offline]` block is `offline` (the emergency
/// regime reaches the overview and the register's page through it), the clock fixed at `now`;
/// the provider fails the test should a page sign or go to the network.
async fn ui_with_offline(
    offline: &str,
    now: &str,
) -> (tempfile::TempDir, SqlitePool, axum::Router) {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = |name: &str| {
        dir.path()
            .join(name)
            .display()
            .to_string()
            .replace('\\', "/")
    };
    let cfg = prro::config::AppConfig::from_toml(&format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
         secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = true\nlisten = \"{BOUND}\"\n\n\
         [offline]\n{offline}\n",
        p("main.db"),
        p("secure.db"),
    ))
    .expect("config");
    let main = prro::db::open_pool(&cfg.database.db_path)
        .await
        .expect("main");
    let secure = prro::db::open_secure_pool(&cfg.database.secure_db_path)
        .await
        .expect("secure");
    let state = prro::admin_ui::AdminUiState::with_clock(
        main.clone(),
        secure,
        None,
        BOUND.parse().unwrap(),
        std::sync::Arc::new(prro::services::time_budget::FixedClock::from_rfc3339(now)),
        10,
    )
    .with_settings(prro::admin_ui::AdminSettings {
        config: cfg,
        keys_dir: dir.path().join("keys"),
        loader: std::sync::Arc::new(prro::runtime::key_loader::JksOperatorKeyLoader),
        provider: std::sync::Arc::new(admin_ui_write_common::NoNetwork),
    });
    (dir, main, prro::admin_ui::router(state))
}

/// The emergency regime on the pages (`[offline] emergency_regime = true`), a register 193 h
/// offline this month: the overview's row says it in one short line — the month yellow, not red,
/// and not listed as needing attention, the register's other reasons still listed —; the
/// register's own page says it in full beside the session and the month.
#[tokio::test]
async fn with_the_offline_limits_lifted_the_overview_says_so_briefly_and_the_register_page_in_full()
{
    let (_dir, main, router) =
        ui_with_offline("emergency_regime = true", "2026-07-20T12:00:00Z").await;
    seed_register(&main, FN_A, FiscalMode::Test, "ФОП Петренко").await;
    node_state::upsert_initial(&main, FN_A, NodeMode::Online, ShiftState::Closed, 1)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO offline_sessions (offline_session_id, fiscal_number, state, opened_at, \
         closed_at) VALUES (randomblob(16), ?, 'CLOSED', '2026-07-02T00:00:00Z', \
         '2026-07-10T01:00:00Z')",
    )
    .bind(FN_A)
    .execute(&main)
    .await
    .unwrap();
    let (cookie, _) = admin_ui_write_common::sign_in(&router).await;
    let month = "Вичерпано місячний ліміт роботи офлайн (168 год).";
    let note =
        "ліміт знято на період воєнного / надзвичайного стану, каса працює, поки є офлайн-коди";

    let r = send(&router, get("/", Some(&cookie))).await;
    assert_eq!(r.status, StatusCode::OK);
    let b = &r.body;
    assert!(
        b.contains(
            "<td title=\"Офлайн-сесія: зараз не в офлайні (ліміт 36 год). Не передано в ДПС: \
             нічого. Ліміти офлайну знято.\"><span class=\"badge warn\">193:00 з 168 год · \
             ліміти знято</span></td>"
        ),
        "{b}"
    );
    assert!(
        !b.contains(note),
        "the full words are the register page's: {b}"
    );
    // The attention badge's title says its sentences with one full stop at the end.
    assert!(!b.contains(month.trim_end_matches('.')), "{b}");
    // No key, no offline codes: those reasons are still counted and said.
    assert!(
        b.contains("<td><a class=\"badge bad\" href=\"/kasa/4000000001\" title=\""),
        "{b}"
    );
    assert!(b.contains(" aria-label=\"потребує уваги: "), "{b}");
    assert!(!b.contains("Усе гаразд"), "{b}");

    let r = send(&router, get("/kasa/4000000001", Some(&cookie))).await;
    assert_eq!(r.status, StatusCode::OK);
    let b = &r.body;
    for part in [
        format!("<dt>Офлайн-сесія</dt><dd>зараз не в офлайні (ліміт 36 год) — {note}</dd>"),
        format!(
            "<dt>Офлайн за місяць</dt><dd><span class=\"badge warn\">193 год 00 хв з 168 год — \
             {note}</span></dd>"
        ),
        "<p><span class=\"badge bad\">Потребує уваги</span></p><ul class=\"attn\"><li>".to_string(),
    ] {
        assert!(b.contains(&part), "{part}: {b}");
    }
    assert!(!b.contains(month), "{b}");
}
