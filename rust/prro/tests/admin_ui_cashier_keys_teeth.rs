//! Teeth of the admin page's cashiers of a register (`admin_ui::cashier`): what the mutation
//! diff gate of PR #492 showed no test noticing. Each test says what the person at the page
//! sees:
//!
//! * the "new key" form takes a file OR a path — an empty file field beside a path is no file,
//!   a chosen file is a file even if it is empty — and refuses, in its own words, a file that
//!   is not a key or is over the size limit (and takes one at the limit);
//! * the page lists the register's ACTIVE cashiers only, each with HIS key's validity;
//! * a staged key that could not be switched to says why, in the person's words.

mod admin_ui_common;
mod admin_ui_write_common;
mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use admin_ui_common::{get, post, send, visible_text, Resp, BOUND};
use admin_ui_write_common::*;
use async_trait::async_trait;
use axum::http::StatusCode;
use axum::Router;
use chrono::{DateTime, Timelike, Utc};
use prro::admin_ui::{self, AdminSettings, AdminUiState, MAX_KEY_BYTES};
use prro::admin_w4_z0::{add_fn, AddFnArgs};
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::repositories::operators as ops_repo;
use prro::db::{open_pool, open_secure_pool};
use prro::runtime::bindings::{
    BindingsRegistry, KeyLoadFailure, OperatorKeyLoader, RegistryHandle,
};
use prro::runtime::coding::Coding;
use prro::services::time_budget::Clock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::error::DpsError;
use sqlx::SqlitePool;

const PASSWORD: &str = "Kv1t-Pass-90417";
const INN: &str = "3456789012";
const OTHER: &str = "4567890123";
/// A cashier of another register.
const THIRD: &str = "5678901234";

async fn add_register(main: &SqlitePool, secure: &SqlitePool, fiscal_number: &str) {
    let new = AddFnArgs {
        fiscal_number: fiscal_number.into(),
        tax_number: "12345678".into(),
        fiscal_mode: "test".into(),
        vat_payer_inn: None,
        org_name: None,
        point_name: None,
        org_address: None,
        no_offline: false,
        national_check: false,
        tsp: false,
        min_offline_codes: 0,
        max_offline_codes: 0,
    }
    .into_new_fn_config()
    .unwrap();
    add_fn(main, secure, &new).await.unwrap();
}

/// The register's cashier `inn` on the one key file (the page's key loader is the real one).
async fn add_cashier(ui: &WUi, fiscal_number: &str, inn: &str) -> String {
    let key_path = ui.dir.path().join("cashier.jks");
    if !key_path.exists() {
        std::fs::write(&key_path, cashier_jks(PASSWORD)).unwrap();
    }
    let key_path = key_path.display().to_string();
    prro::admin::register_operator(
        &ui.main,
        &ui.secure,
        &NoNetwork,
        &prro::runtime::key_loader::JksOperatorKeyLoader,
        prro::admin::AddOperatorInput {
            operator_id: inn.into(),
            name: format!("Касир {inn}"),
            key_path: key_path.clone(),
            fiscal_number: fiscal_number.into(),
            password: zeroize::Zeroizing::new(PASSWORD.as_bytes().to_vec()),
        },
        while_valid(),
        None,
    )
    .await
    .expect("registered");
    key_path
}

/// `FN_A` with INN (primary) and OTHER.
async fn two_cashiers(ui: &WUi) -> String {
    add_register(&ui.main, &ui.secure, FN_A).await;
    let key_path = add_cashier(ui, FN_A, INN).await;
    add_cashier(ui, FN_A, OTHER).await;
    key_path
}

/// The card of cashier `inn` on a cashiers page.
fn card_of<'a>(body: &'a str, inn: &str) -> &'a str {
    body.split("<div class=\"card\">")
        .find(|c| c.contains(&format!("<dd class=\"mono\">{inn}</dd>")))
        .unwrap_or_else(|| panic!("no card of {inn} on the page:\n{body}"))
}

// ── the "new key" form ─────────────────────────────────────────────────────

/// The refusals, as the page words them after "Касир <ІПН>: ".
const ONE_OF_TWO: &str = "оберіть файл нового ключа або вкажіть шлях до нього — щось одне.";
const NOT_A_KEY: &str = "файл не схожий на ключ, який шлюз уміє відкрити";
/// The key was taken and opened: its certificate (the test key's) names no tax number.
const NO_TAX_NUMBER: &str = "У сертифікаті нового ключа не зазначено податковий номер власника";

/// POST the "new key" form of INN: the password, an optional typed path and an optional file
/// field `(file name, bytes)`.
async fn renew(
    ui: &WUi,
    cookie: &str,
    csrf: &str,
    key_path: Option<&str>,
    file: Option<(&str, &[u8])>,
) -> Resp {
    let mut fields = vec![("csrf", csrf), ("password", PASSWORD)];
    if let Some(p) = key_path {
        fields.push(("key_path", p));
    }
    send(
        &ui.router,
        multipart(
            &format!("/kasa/{FN_A}/kasyr/{INN}/klyuch"),
            Some(cookie),
            &fields,
            file.map(|(name, data)| ("key_file", name, data)),
        ),
    )
    .await
}

/// The page refused with `what` (its banner, after the cashier's ІПН).
fn assert_says(r: &Resp, what: &str) {
    let text = visible_text(&r.body);
    assert!(
        text.contains(&format!("Касир {INN}: {what}")),
        "expected «{what}» on the page:\n{text}"
    );
}

async fn staged_count(secure: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM operators WHERE next_key_path IS NOT NULL")
        .fetch_one(secure)
        .await
        .unwrap()
}

/// A path alone is the one thing asked for: the key at it is opened and checked (and here
/// refused for its certificate) — not refused as "both or neither". A file AND a path is.
#[tokio::test]
async fn a_path_alone_is_taken_and_its_key_is_checked() {
    let ui = wui_at(while_valid()).await;
    let key_path = two_cashiers(&ui).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let r = renew(&ui, &cookie, &csrf, Some(&key_path), None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_says(&r, NO_TAX_NUMBER);
    assert!(!visible_text(&r.body).contains(ONE_OF_TWO));
    assert_eq!(staged_count(&ui.secure).await, 0);

    let jks = cashier_jks(PASSWORD);
    let r = renew(
        &ui,
        &cookie,
        &csrf,
        Some(&key_path),
        Some(("new.jks", &jks)),
    )
    .await;
    assert_says(&r, ONE_OF_TWO);
}

/// A browser sends an untouched file field as a part with an empty name and no bytes: that
/// is no file, and the typed path is taken.
#[tokio::test]
async fn an_untouched_file_field_beside_a_path_is_no_file() {
    let ui = wui_at(while_valid()).await;
    let key_path = two_cashiers(&ui).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let r = renew(&ui, &cookie, &csrf, Some(&key_path), Some(("", b""))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_says(&r, NO_TAX_NUMBER);
}

/// A chosen file that has no bytes is still a file (the person chose it): refused as not a
/// key — not as "choose a file or a path".
#[tokio::test]
async fn a_chosen_empty_file_is_a_file_and_is_refused_as_not_a_key() {
    let ui = wui_at(while_valid()).await;
    two_cashiers(&ui).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let r = renew(&ui, &cookie, &csrf, None, Some(("new.jks", b""))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_says(&r, NOT_A_KEY);
}

/// A small file that is not a key container is refused as such before anything is written
/// into the keys folder.
#[tokio::test]
async fn a_file_that_is_not_a_key_is_refused_and_nothing_is_written() {
    let ui = wui_at(while_valid()).await;
    two_cashiers(&ui).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let r = renew(
        &ui,
        &cookie,
        &csrf,
        None,
        Some(("new.jks", b"this is a letter, not a key")),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_says(&r, NOT_A_KEY);
    assert!(files_under(&ui.keys_dir).is_empty());
    assert_eq!(staged_count(&ui.secure).await, 0);
}

/// A key container (a JKS) padded to `len` bytes.
fn jks_of_size(len: usize) -> Vec<u8> {
    let mut data = cashier_jks(PASSWORD);
    assert!(data.len() < len);
    data.resize(len, 0);
    data
}

/// The size limit: a key file is taken up to `MAX_KEY_BYTES` inclusive (it is opened and
/// checked), one byte more is refused before anything is written.
#[tokio::test]
async fn a_key_file_is_taken_up_to_the_size_limit_and_refused_one_byte_over_it() {
    let ui = wui_at(while_valid()).await;
    two_cashiers(&ui).await;
    let (cookie, csrf) = sign_in(&ui.router).await;

    // A key of a few kilobytes: taken, opened, checked.
    let r = renew(
        &ui,
        &cookie,
        &csrf,
        None,
        Some(("small.jks", &cashier_jks(PASSWORD))),
    )
    .await;
    assert_says(&r, NO_TAX_NUMBER);

    // Exactly at the limit: taken, opened, checked.
    let r = renew(
        &ui,
        &cookie,
        &csrf,
        None,
        Some(("limit.jks", &jks_of_size(MAX_KEY_BYTES))),
    )
    .await;
    assert_says(&r, NO_TAX_NUMBER);

    // One byte over: refused before anything is written.
    let r = renew(
        &ui,
        &cookie,
        &csrf,
        None,
        Some(("over.jks", &jks_of_size(MAX_KEY_BYTES + 1))),
    )
    .await;
    assert_says(&r, NOT_A_KEY);
    assert!(files_under(&ui.keys_dir).is_empty());
    assert_eq!(staged_count(&ui.secure).await, 0);
}

// ── the list ───────────────────────────────────────────────────────────────

/// The page of `FN_A` lists `FN_A`'s active cashiers: not a cashier removed from it, not a
/// cashier of another register.
#[tokio::test]
async fn the_page_lists_the_registers_active_cashiers_only() {
    let ui = wui_at(while_valid()).await;
    two_cashiers(&ui).await;
    add_register(&ui.main, &ui.secure, FN_B).await;
    add_cashier(&ui, FN_B, THIRD).await;
    prro::cashier_keys::remove_cashier(
        &ui.main,
        &ui.secure,
        FN_A,
        OTHER,
        prro::cashier_keys::Lease::Held,
        None,
    )
    .await
    .expect("removed");

    let (cookie, _csrf) = sign_in(&ui.router).await;
    let page = send(
        &ui.router,
        get(&format!("/kasa/{FN_A}/kasyr"), Some(&cookie)),
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page
        .body
        .contains(&format!("action=\"/kasa/{FN_A}/kasyr/{INN}/klyuch\"")));
    assert!(
        !page.body.contains(&format!("/kasa/{FN_A}/kasyr/{OTHER}/")),
        "the removed cashier is listed"
    );
    assert!(
        !page.body.contains(THIRD),
        "another register's cashier is listed"
    );
}

// ── each cashier's own key ─────────────────────────────────────────────────

/// A stand-in certificate whose subject is `inn` and whose validity ends at `valid_to`.
fn cert_until(inn: &str, valid_to: DateTime<Utc>) -> Vec<u8> {
    fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let n = content.len();
        if n < 0x80 {
            out.push(n as u8);
        } else if n < 0x100 {
            out.extend([0x81, n as u8]);
        } else {
            out.extend([0x82, (n >> 8) as u8, n as u8]);
        }
        out.extend_from_slice(content);
        out
    }
    fn name(attrs: &[(&[u8], &str)]) -> Vec<u8> {
        let mut rdns = Vec::new();
        for (oid, value) in attrs {
            let atv = tlv(
                0x30,
                &[tlv(0x06, oid), tlv(0x0c, value.as_bytes())].concat(),
            );
            rdns.extend(tlv(0x31, &atv));
        }
        tlv(0x30, &rdns)
    }
    let not_after = valid_to.format("%y%m%d%H%M%SZ").to_string();
    let tbs = [
        tlv(0x02, &[1]),
        tlv(0x30, &[]),
        name(&[(&[0x55, 0x04, 0x03], "Test CA")]),
        tlv(
            0x30,
            &[tlv(0x17, b"250101000000Z"), tlv(0x17, not_after.as_bytes())].concat(),
        ),
        name(&[
            (&[0x55, 0x04, 0x03], &format!("Касир {inn}")),
            (&[0x55, 0x04, 0x05], &format!("TINUA-{inn}")),
        ]),
    ]
    .concat();
    tlv(0x30, &tlv(0x30, &tbs))
}

/// Keys by path: their certificate and end of validity (any password opens them).
struct Keys(HashMap<String, (Vec<u8>, DateTime<Utc>)>);

#[async_trait]
impl OperatorKeyLoader for Keys {
    async fn load(
        &self,
        operator_id: &str,
        key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        let path = key_path.to_str().unwrap().to_string();
        let Some((cert, valid_to)) = self.0.get(&path).cloned() else {
            return Err(KeyLoadFailure::FileNotFound(PathBuf::from(path)));
        };
        let mut ctx = common::det_signing_ctx_for(operator_id);
        ctx.session = SigningSession::new_for_test_valid_until(
            operator_id.to_string(),
            [7u8; 32],
            cert,
            valid_to,
        );
        Ok(ctx)
    }
}

struct At(DateTime<Utc>);

impl Clock for At {
    fn now_utc(&self) -> DateTime<Utc> {
        self.0
    }
}

/// The page over a running service's registry: `FN_A` with INN (primary) and OTHER, their
/// keys valid until the given dates; the page's clock at `now`.
async fn page_with_registry(
    dir: &Path,
    now: DateTime<Utc>,
    inn_until: DateTime<Utc>,
    other_until: DateTime<Utc>,
) -> Router {
    let cfg = AppConfig::from_toml(&config_toml(dir)).expect("config");
    let main = open_pool(&cfg.database.db_path).await.expect("main");
    let secure = open_secure_pool(&cfg.database.secure_db_path)
        .await
        .expect("secure");
    add_register(&main, &secure, FN_A).await;
    let mut keys = HashMap::new();
    for (inn, until) in [(INN, inn_until), (OTHER, other_until)] {
        let key_path = format!("/keys/{inn}.jks");
        keys.insert(key_path.clone(), (cert_until(inn, until), until));
        ops_repo::insert(
            &secure,
            &ops_repo::NewOperator {
                operator_id: inn.into(),
                fiscal_number: FN_A.into(),
                name: format!("Касир {inn}"),
                key_path,
                key_pass_enc: Coding::encode(PASSWORD.as_bytes()).unwrap(),
            },
        )
        .await
        .unwrap();
    }
    let keys = Keys(keys);
    let registry = BindingsRegistry::build_from_db(
        &secure,
        &main,
        Arc::new(common::StubDpsChannel::new(Err(DpsError::Transport(
            "not used".into(),
        )))),
        &keys,
    )
    .await
    .expect("registry");
    let state = AdminUiState::with_clock(
        main,
        secure,
        Some(RegistryHandle::fixed(Arc::new(registry))),
        BOUND.parse().unwrap(),
        Arc::new(At(now)),
        10,
    )
    .with_settings(AdminSettings {
        config: cfg.clone(),
        keys_dir: admin_ui::keys_dir_for(&cfg),
        loader: Arc::new(prro::runtime::key_loader::JksOperatorKeyLoader),
        provider: Arc::new(NoNetwork),
    });
    admin_ui::router(state)
}

/// Each cashier's card shows the validity of HIS key in force — not another cashier's.
#[tokio::test]
async fn each_cashiers_card_shows_his_own_keys_validity() {
    let dir = tempfile::tempdir().unwrap();
    let now = Utc::now().with_nanosecond(0).unwrap();
    let router = page_with_registry(
        dir.path(),
        now,
        now + chrono::Duration::days(100),
        now + chrono::Duration::days(20),
    )
    .await;
    let (cookie, _csrf) = sign_in(&router).await;
    let page = send(&router, get(&format!("/kasa/{FN_A}/kasyr"), Some(&cookie))).await;
    assert_eq!(page.status, StatusCode::OK);
    let inn = visible_text(card_of(&page.body, INN));
    let other = visible_text(card_of(&page.body, OTHER));
    assert!(inn.contains("діє ще 100 днів"), "{inn}");
    assert!(!inn.contains("20 днів"), "{inn}");
    assert!(other.contains("закінчується через 20 днів"), "{other}");
    assert!(!other.contains("100 днів"), "{other}");
}

// ── why a staged key was not switched to ───────────────────────────────────

/// Stage a key on the active row of `inn` and record why it could not be switched to.
async fn staged_with_problem(secure: &SqlitePool, inn: &str, problem: &str) {
    let row = ops_repo::find_active_operator(secure, FN_A, inn)
        .await
        .unwrap()
        .expect("an active row");
    assert!(ops_repo::stage_next_key(
        secure,
        row.id,
        "/keys/next.jks",
        &Coding::encode(b"next secret").unwrap(),
        "2020-06-01T09:00:00Z",
        Some("2021-06-01T09:00:00Z"),
    )
    .await
    .unwrap());
    assert!(ops_repo::set_next_problem(secure, row.id, Some(problem))
        .await
        .unwrap());
}

/// The cashier page says, in the person's words, why each staged key was not switched to:
/// an expired certificate as such, a reason it has no words for as "does not open (reason)".
#[tokio::test]
async fn the_page_says_in_words_why_a_staged_key_was_not_switched_to() {
    let ui = wui_at(while_valid()).await;
    two_cashiers(&ui).await;
    staged_with_problem(&ui.secure, INN, "Expired 2020-05-01T00:00:00Z").await;
    staged_with_problem(&ui.secure, OTHER, "Other").await;

    let (cookie, _csrf) = sign_in(&ui.router).await;
    let page = send(
        &ui.router,
        get(&format!("/kasa/{FN_A}/kasyr"), Some(&cookie)),
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
    let inn = visible_text(card_of(&page.body, INN));
    let other = visible_text(card_of(&page.body, OTHER));
    assert!(
        inn.contains("Перейти на новий ключ не вдалося: сертифікат ключа закінчився."),
        "{inn}"
    );
    assert!(
        other.contains("Перейти на новий ключ не вдалося: ключ не відкривається (Other)."),
        "{other}"
    );
}

// ── the primary change overtaken by a removal ──────────────────────────────

/// OTHER was staged to become the primary; the primary INN was removed on the page and OTHER
/// became the primary from that staged change (PRRO_GATE-0b3). The page shows him as the
/// primary, not as "becomes the primary after the shift closes", offers no cancelling of a
/// change — and the cancel step says no change is planned and writes no CANCELLED row.
#[tokio::test]
async fn a_staged_primary_promoted_by_a_removal_is_shown_as_the_primary_with_nothing_to_cancel() {
    let ui = wui_at(while_valid()).await;
    two_cashiers(&ui).await;
    let staged = prro::cashier_keys::set_primary(
        &ui.main,
        &ui.secure,
        FN_A,
        OTHER,
        prro::cashier_keys::Lease::Held,
        true,
        None,
    )
    .await
    .expect("staged");
    assert_eq!(staged, prro::cashier_keys::PrimaryOutcome::Staged);
    let (cookie, csrf) = sign_in(&ui.router).await;
    let removed = send(
        &ui.router,
        post(
            &format!("/kasa/{FN_A}/kasyr/{INN}/vyluchennia"),
            Some(&cookie),
            &[("csrf", &csrf)],
        ),
    )
    .await;
    assert_eq!(
        removed.status,
        StatusCode::OK,
        "{}",
        visible_text(&removed.body)
    );

    let page = send(
        &ui.router,
        get(&format!("/kasa/{FN_A}/kasyr"), Some(&cookie)),
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
    let card = visible_text(card_of(&page.body, OTHER));
    assert!(card.contains("· основний"), "{card}");
    assert!(
        !card.contains("Стане основним після закриття зміни"),
        "{card}"
    );
    let cancel = format!("/kasa/{FN_A}/kasyr-osnovnyi/skasuvannia");
    assert!(!page.body.contains(&format!("action=\"{cancel}\"")));

    let r = send(&ui.router, post(&cancel, Some(&cookie), &[("csrf", &csrf)])).await;
    let text = visible_text(&r.body);
    assert!(
        text.contains("Зміни основного касира не заплановано."),
        "{text}"
    );
    let events: Vec<String> = audit_rows(&ui.main)
        .await
        .into_iter()
        .map(|row| row.2)
        .collect();
    assert!(
        events.iter().any(|e| e == "ADMIN_PRIMARY_OPERATOR_STAGED"),
        "the audit rows are read: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| e == "ADMIN_PRIMARY_OPERATOR_STAGE_CANCELLED"),
        "{events:?}"
    );
}
