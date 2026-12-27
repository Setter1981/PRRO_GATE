//! The header of a register's receipts and reports at its entrances: changed by one action from the
//! register's settings page and by `prro admin set-header` (the same row, the same audit row
//! `ADMIN_FN_HEADER_SET`, the same refusals), and demanded whole wherever a register is added.
//! What a change does to documents — `register_header_edit.rs`. Made-up names and numbers.

mod admin_ui_common;
mod common;
mod console_stand;

use std::path::{Path, PathBuf};
use std::process::Output;

use admin_ui_common::{get, post, send, visible_text};
use console_stand::*;
use prro::admin_ui::glossary;
use prro::admin_w4_z0::{
    run_add_fn, run_set_header, set_register_header_by, AddFnArgs, CfgAdminError, HeaderChange,
};
use prro::db::repositories::fiscal_number_config as fn_repo;
use prro::services::register_header::{HeaderField, HeaderRefusal};
use prro::services::register_health::header_incomplete;
use serde_json::{json, Value};
use sqlx::SqlitePool;

const NAME: &str = "ТОВ «Вигадана»";
const POINT: &str = "Кіоск 1";
const ADDRESS: &str = "м. Умовне, вул. Вигадана, 1";

/// `[name, point name, address, tax number, VAT number]`.
type Row = [Option<String>; 5];

fn row(name: &str, point: &str, address: &str, tax: &str, vat: Option<&str>) -> Row {
    [Some(name), Some(point), Some(address), Some(tax), vat].map(|v| v.map(str::to_string))
}

async fn stored(db: &SqlitePool) -> Row {
    let r = fn_repo::get(db, FN).await.unwrap().expect("the register");
    [
        r.org_name,
        r.point_name,
        r.org_address,
        Some(r.tax_number),
        r.vat_payer_inn,
    ]
}

/// The audit rows of the action: `(actor, severity, register, payload)`.
async fn audited(db: &SqlitePool) -> Vec<(Option<String>, String, String, Value)> {
    let rows: Vec<(Option<String>, String, String, String)> = sqlx::query_as(
        "SELECT actor, severity, entity_id, event_payload_json FROM audit_log \
         WHERE event_type = 'ADMIN_FN_HEADER_SET' ORDER BY audit_id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(actor, severity, id, p)| (actor, severity, id, serde_json::from_str(&p).unwrap()))
        .collect()
}

/// What the audit row says of a change.
fn change_row(new: &Row, was: &Row) -> Value {
    let of = |r: &Row| {
        json!({"name": r[0], "point_name": r[1], "address": r[2], "tax_number": r[3],
               "vat_number": r[4]})
    };
    let mut payload = of(new);
    payload["fn"] = json!(FN);
    payload["previous"] = of(was);
    payload
}

fn whole() -> HeaderChange {
    HeaderChange {
        org_name: Some(NAME.into()),
        point_name: Some(POINT.into()),
        address: Some(ADDRESS.into()),
        ..HeaderChange::default()
    }
}

/// Every change that must be refused over a whole header, with what the command line says of it.
fn refusals() -> Vec<(HeaderChange, &'static str)> {
    let some = |v: &str| Some(v.to_string());
    let none = HeaderChange::default;
    vec![
        (
            HeaderChange {
                org_name: some(" "),
                ..none()
            },
            "HEADER_FIELD_EMPTY: the business's name",
        ),
        (
            HeaderChange {
                point_name: some(""),
                ..none()
            },
            "HEADER_FIELD_EMPTY: the point's name",
        ),
        (
            HeaderChange {
                address: some("  "),
                ..none()
            },
            "HEADER_FIELD_EMPTY: the point's address",
        ),
        (
            HeaderChange {
                address: some("Київ → Львів"),
                ..none()
            },
            "HEADER_FIELD_NOT_CP1251: the point's address has the character '→' (U+2192)",
        ),
        (
            HeaderChange {
                org_name: some("Кав'ярня ☕"),
                ..none()
            },
            "HEADER_FIELD_NOT_CP1251: the business's name",
        ),
        (
            HeaderChange {
                tax_number: some(""),
                ..none()
            },
            "tax_number \"\"",
        ),
        (
            HeaderChange {
                tax_number: some("1234567"),
                ..none()
            },
            "1234567",
        ),
        (
            HeaderChange {
                vat_number: some("12345678901"),
                ..none()
            },
            "12345678901",
        ),
    ]
}

/// A refused change writes nothing; a good one is one row and one audit row, the same again
/// nothing; a value not given stays, `""` clears the VAT number.
#[tokio::test]
async fn the_writer_refuses_by_field_and_writes_once() {
    let s = stand_with(false).await;
    let db = s.db();
    let set = |change| set_register_header_by(db, FN, change, Some("tester"));
    let bare = stored(db).await;

    // The register was added without a header: one value does not make it whole, nothing is written.
    let only_the_name = HeaderChange {
        org_name: Some(NAME.into()),
        ..HeaderChange::default()
    };
    assert!(matches!(
        set(only_the_name).await,
        Err(CfgAdminError::Header(HeaderRefusal::Empty(
            HeaderField::PointName
        )))
    ));
    assert!(matches!(
        set(HeaderChange::default()).await,
        Err(CfgAdminError::HeaderNothingToChange)
    ));
    assert_eq!(stored(db).await, bare);
    let register = fn_repo::get(db, FN).await.unwrap().unwrap();
    assert!(header_incomplete(&register));

    assert!(set(whole()).await.unwrap());
    let first = row(NAME, POINT, ADDRESS, "12345678", None);
    assert_eq!(stored(db).await, first);
    let register = fn_repo::get(db, FN).await.unwrap().unwrap();
    assert!(!header_incomplete(&register), "the sign is gone");

    for (change, says) in refusals() {
        let refusal = set(change).await.expect_err(says);
        assert!(refusal.to_string().contains(says), "{says}: {refusal}");
        assert_eq!(refusal.exit_code(), 64, "{says}");
        assert_eq!(stored(db).await, first, "{says}");
    }

    let numbers = HeaderChange {
        point_name: Some("  Кіоск 2 ".into()),
        tax_number: Some("87654321".into()),
        vat_number: Some("210987654321".into()),
        ..HeaderChange::default()
    };
    assert!(set(numbers.clone()).await.unwrap());
    let second = row(NAME, "Кіоск 2", ADDRESS, "87654321", Some("210987654321"));
    assert_eq!(stored(db).await, second);
    assert!(!set(numbers).await.unwrap(), "the same again");
    let no_vat = HeaderChange {
        vat_number: Some(String::new()),
        ..HeaderChange::default()
    };
    assert!(set(no_vat.clone()).await.unwrap());
    assert!(!set(no_vat).await.unwrap(), "cleared already");
    let third = row(NAME, "Кіоск 2", ADDRESS, "87654321", None);
    assert_eq!(stored(db).await, third);

    let by_tester = |payload| {
        (
            Some("tester".to_string()),
            "INFO".to_string(),
            FN.to_string(),
            payload,
        )
    };
    assert_eq!(
        audited(db).await,
        [
            by_tester(change_row(&first, &bare)),
            by_tester(change_row(&second, &first)),
            by_tester(change_row(&third, &second)),
        ]
    );
}

#[tokio::test]
async fn the_writer_refuses_an_unknown_register() {
    let s = stand_with(false).await;
    assert!(matches!(
        set_register_header_by(s.db(), " ", whole(), None).await,
        Err(CfgAdminError::EmptyArgument("fn"))
    ));
    assert!(matches!(
        set_register_header_by(s.db(), "4999999999", whole(), None).await,
        Err(CfgAdminError::FiscalNumberNotInConfig(_))
    ));
    assert_eq!(audited(s.db()).await, []);
}

/// The section «Шапка чека» of a page.
fn section(body: &str) -> &str {
    let at = body.find("id=\"shapka\"").expect("the section");
    &body[at..at + body[at..].find("</section>").unwrap()]
}

/// The page: the empty fields named while the status says `HEADER_INCOMPLETE`, the form filled with
/// what is stored; its change is the command line's change with the page's actor; it refuses what
/// the command line refuses, by the field's own name.
#[tokio::test]
async fn the_settings_page_names_what_is_missing_and_changes_the_header() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let page = send(
        &s.router,
        get(&format!("/kasa/{FN}/nalashtuvannia"), Some(&cookie)),
    )
    .await;
    assert_eq!(page.status.as_u16(), 200);
    let register = fn_repo::get(s.db(), FN).await.unwrap().unwrap();
    assert!(header_incomplete(&register));
    let sign = glossary::attention("HEADER_INCOMPLETE").unwrap();
    assert!(sign.contains("розділ «Шапка чека»"), "{sign}");
    let bare = section(&page.body);
    assert!(
        bare.contains("<details open>")
            && bare.contains("Не заповнено: Назва підприємства, Назва точки, Адреса."),
        "{bare}"
    );

    let action = format!("/kasa/{FN}/nalashtuvannia/shapka");
    let form = |name: &str, point: &str, address: &str, tax: &str, vat: &str| {
        [
            ("csrf", csrf.as_str()),
            ("org_name", name),
            ("point_name", point),
            ("org_address", address),
            ("tax_number", tax),
            ("vat_payer_inn", vat),
        ]
        .map(|(k, v)| (k, v.to_string()))
    };
    let send_form = |fields: [(&'static str, String); 6]| {
        let (router, action, cookie) = (s.router.clone(), action.clone(), cookie.clone());
        async move {
            let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
            send(&router, post(&action, Some(&cookie), &fields)).await
        }
    };
    let before = stored(s.db()).await;
    for (fields, says) in [
        (
            form("", POINT, ADDRESS, "12345678", ""),
            "Поле «Назва підприємства» порожнє",
        ),
        (
            form(NAME, " ", ADDRESS, "12345678", ""),
            "Поле «Назва точки» порожнє",
        ),
        (
            form(NAME, POINT, "", "12345678", ""),
            "Поле «Адреса» порожнє",
        ),
        (
            form(NAME, POINT, "Київ → Львів", "12345678", ""),
            "У полі «Адреса» є символ «→» (U+2192), якого немає в windows-1251",
        ),
        (
            form(NAME, POINT, ADDRESS, "123", ""),
            "Податковий номер — від 8 до 12 цифр",
        ),
        (
            form(NAME, POINT, ADDRESS, "12345678", "123"),
            "ІПН платника ПДВ — рівно 12 цифр",
        ),
    ] {
        let r = send_form(fields).await;
        assert_eq!(r.status.as_u16(), 400, "{says}: {}", r.body);
        assert!(visible_text(&r.body).contains(says), "{says}: {}", r.body);
    }
    assert_eq!(stored(s.db()).await, before);

    let r = send_form(form(NAME, POINT, ADDRESS, "12345678", "210987654321")).await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
    let text = visible_text(&r.body);
    assert!(
        text.contains("Шапку чека збережено. Діє з наступного документа."),
        "{text}"
    );
    assert!(!text.contains("Не заповнено"), "{text}");
    let filled = section(&r.body);
    for value in [NAME, POINT, ADDRESS, "12345678", "210987654321"] {
        assert!(filled.contains(&format!("value=\"{value}\"")), "{filled}");
    }
    let after = row(NAME, POINT, ADDRESS, "12345678", Some("210987654321"));
    assert_eq!(stored(s.db()).await, after);
    let r = send_form(form(NAME, POINT, ADDRESS, "12345678", "210987654321")).await;
    assert!(visible_text(&r.body).contains("Шапка чека вже така — нічого не змінено."));
    assert_eq!(
        audited(s.db()).await,
        [(
            Some("admin_ui".to_string()),
            "INFO".to_string(),
            FN.to_string(),
            change_row(&after, &before)
        )]
    );
    assert_eq!(
        glossary::audit_event("ADMIN_FN_HEADER_SET"),
        Some("змінено шапку чеків і звітів каси")
    );

    // A number with a shift open: refused in words, naming the shift; the names alone are taken.
    sqlx::query(
        "INSERT INTO shifts (shift_id, fiscal_number, serial, state, open_mode, \
         opened_by_cashier_id) \
         VALUES (x'000102030405060708090a0b0c0d0e0f', ?, 1, 'OPENED', 'ONLINE', '1111111111')",
    )
    .bind(FN)
    .execute(s.db())
    .await
    .expect("an open shift");
    let r = send_form(form("ТОВ «Інша»", POINT, ADDRESS, "12345678", "")).await;
    assert_eq!(r.status.as_u16(), 400);
    let text = visible_text(&r.body);
    assert!(
        text.contains("зміну каси не закрито (стан: відкрита)")
            && text.contains("Нічого не змінено"),
        "{text}"
    );
    assert_eq!(stored(s.db()).await, after);
    let r = send_form(form(
        "ТОВ «Інша»",
        POINT,
        ADDRESS,
        "12345678",
        "210987654321",
    ))
    .await;
    assert_eq!(r.status.as_u16(), 200, "{}", visible_text(&r.body));
}

/// The flat form of «Нова каса» demands the header by the same check: refused by the field's name,
/// no register added; whole — added.
#[tokio::test]
async fn the_new_register_form_demands_the_header() {
    let s = stand().await;
    let (cookie, csrf) = sign_in(&s.router).await;
    let other = "4000000056";
    for (name, point, address, says) in [
        (
            "",
            POINT,
            ADDRESS,
            Some("Поле «Назва підприємства» порожнє"),
        ),
        (NAME, "", ADDRESS, Some("Поле «Назва точки» порожнє")),
        (NAME, POINT, " ", Some("Поле «Адреса» порожнє")),
        (NAME, POINT, "Київ → Львів", Some("символ «→» (U+2192)")),
        (NAME, POINT, ADDRESS, None),
    ] {
        let fields = [
            ("csrf", csrf.as_str()),
            ("fn", other),
            ("tax_number", "12345678"),
            ("fiscal_mode", "test"),
            ("org_name", name),
            ("point_name", point),
            ("org_address", address),
            ("offline_enabled", "1"),
            ("min_offline_codes", "0"),
            ("max_offline_codes", "0"),
        ];
        let r = send(&s.router, post("/nova-kasa", Some(&cookie), &fields)).await;
        let text = visible_text(&r.body);
        let added = fn_repo::get(s.db(), other).await.unwrap().is_some();
        match says {
            Some(says) => {
                assert_eq!(r.status.as_u16(), 400, "{says}: {text}");
                assert!(text.contains(says), "{says}: {text}");
                assert!(!added, "{says}");
            }
            None => assert!(r.status.as_u16() == 200 && added, "{text}"),
        }
    }
}

// ── the command line ────────────────────────────────────────────────────────

/// Both databases migrated, no register; the config file.
async fn migrated(dir: &Path) -> PathBuf {
    let cfg_path = dir.join("prro.toml");
    let text = config_toml(dir);
    std::fs::write(&cfg_path, &text).expect("write config");
    drop(
        prro::app::App::boot(prro::config::AppConfig::from_toml(&text).expect("config"))
            .await
            .expect("boot"),
    );
    cfg_path
}

fn add_args() -> AddFnArgs {
    AddFnArgs {
        fiscal_number: FN.into(),
        tax_number: "12345678".into(),
        fiscal_mode: "test".into(),
        vat_payer_inn: None,
        org_name: Some(NAME.into()),
        point_name: Some(POINT.into()),
        org_address: Some(ADDRESS.into()),
        no_offline: false,
        national_check: false,
        tsp: false,
        min_offline_codes: 0,
        max_offline_codes: 0,
    }
}

/// `add-fn` demands the whole header by the same check — nothing written without it — and
/// `set-header` changes the register added.
#[tokio::test]
async fn add_fn_demands_the_header_and_set_header_changes_it_through_the_config_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = migrated(dir.path()).await;
    let some = |v: &str| Some(v.to_string());
    for (args, says) in [
        (
            AddFnArgs {
                org_name: None,
                ..add_args()
            },
            "HEADER_FIELD_EMPTY: the business's name",
        ),
        (
            AddFnArgs {
                point_name: some(" "),
                ..add_args()
            },
            "HEADER_FIELD_EMPTY: the point's name",
        ),
        (
            AddFnArgs {
                org_address: None,
                ..add_args()
            },
            "HEADER_FIELD_EMPTY: the point's address",
        ),
        (
            AddFnArgs {
                org_address: some("Київ → Львів"),
                ..add_args()
            },
            "HEADER_FIELD_NOT_CP1251: the point's address",
        ),
    ] {
        let refusal = run_add_fn(&cfg, args).await.expect_err(says);
        assert!(refusal.to_string().contains(says), "{says}: {refusal}");
        assert_eq!(refusal.exit_code(), 64);
    }
    // A line break is no reason to refuse: in the header it is a space, added or changed.
    let broken = AddFnArgs {
        org_address: some("м. Умовне,\nвул. Вигадана, 1"),
        ..add_args()
    };
    run_add_fn(&cfg, broken).await.expect("added");

    let point = |name: &str| HeaderChange {
        point_name: some(name),
        ..HeaderChange::default()
    };
    let refusal = run_set_header(&cfg, FN.into(), point(""))
        .await
        .expect_err("empty");
    assert!(refusal
        .to_string()
        .contains("HEADER_FIELD_EMPTY: the point's name"));
    assert!(run_set_header(&cfg, FN.into(), point("Кіоск\r\n2"))
        .await
        .unwrap());
    assert!(!run_set_header(&cfg, FN.into(), point("Кіоск 2"))
        .await
        .unwrap());

    let pool = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .expect("reopen");
    let was = row(NAME, POINT, ADDRESS, "12345678", None);
    let now = row(NAME, "Кіоск 2", ADDRESS, "12345678", None);
    assert_eq!(stored(&pool).await, now);
    let added: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE event_type = 'ADMIN_FN_REGISTERED'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(added, 1, "the refused ones wrote nothing");
    assert_eq!(
        audited(&pool).await,
        [(
            None,
            "INFO".to_string(),
            FN.to_string(),
            change_row(&now, &was)
        )]
    );
    pool.close().await;
}

fn prro(args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_prro"))
        .args(args)
        .env("RUST_LOG", "error")
        .output()
        .expect("the prro binary must start")
}

/// The real binary: each flag of `set-header` reaches its own value; a refusal is exit 64 with its
/// code; the same values again are said to change nothing.
#[tokio::test]
async fn the_set_header_command_passes_each_flag() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = migrated(dir.path()).await;
    run_add_fn(&cfg, add_args()).await.expect("added");
    let cfg = cfg.to_str().expect("utf-8 path");
    let set = |flags: &[&str]| {
        let mut args = vec!["admin", "set-header", "--config", cfg, "--fn", FN];
        args.extend(flags);
        let out = prro(&args);
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let every = [
        "--name",
        "ТОВ «Інша»",
        "--point-name",
        "Кіоск 2",
        "--address",
        "м. Умовне, вул. Інша, 2",
        "--tax-number",
        "87654321",
        "--vat-number",
        "210987654321",
    ];
    let first = set(&every);
    assert_eq!(first.0, Some(0), "{}", first.1);
    assert!(!first.1.contains("nothing was changed"), "{}", first.1);
    let again = set(&every);
    assert_eq!(again.0, Some(0));
    assert!(again.1.contains("nothing was changed"), "{}", again.1);
    let empty = set(&["--address", ""]);
    assert_eq!(empty.0, Some(64));
    assert!(empty.1.contains("HEADER_FIELD_EMPTY"), "{}", empty.1);
    let nothing = set(&[]);
    assert_eq!(nothing.0, Some(64), "{}", nothing.1);

    let pool = prro::db::open_pool(&dir.path().join("main.db"))
        .await
        .expect("reopen");
    assert_eq!(
        stored(&pool).await,
        row(
            "ТОВ «Інша»",
            "Кіоск 2",
            "м. Умовне, вул. Інша, 2",
            "87654321",
            Some("210987654321")
        )
    );
    assert_eq!(audited(&pool).await.len(), 1);
    pool.close().await;
}
