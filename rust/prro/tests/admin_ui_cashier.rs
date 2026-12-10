//! Admin page, slice C — "Додати касира": a key container (a JKS built by the harness,
//! opened by the service's own loader) uploaded or named by path; the page shows what the
//! key is; the password and the key bytes pass through once — never on a page, in the
//! audit log, in the logs, or in the secure database in clear; uploads that are not plain,
//! small key files are refused and leave nothing behind; the same registration as
//! `prro admin add-operator`.

mod admin_ui_common;
mod admin_ui_write_common;

use std::io::Write;
use std::sync::{Arc, Mutex};

use admin_ui_common::{get, send, visible_text};
use admin_ui_write_common::*;
use axum::http::StatusCode;
use prro::admin_w4_z0::{add_fn, AddFnArgs};
use prro::runtime::coding::Coding;
use sqlx::SqlitePool;

const PASSWORD: &str = "Kv1t-Pass-90417";
const INN: &str = "3456789012";
const NAME: &str = "Ірина Касирка";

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

/// Everything the service logs while `f` runs (TRACE and up), as text.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn install(&self) -> tracing::dispatcher::DefaultGuard {
        let me = self.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || me.clone())
            .finish();
        tracing::dispatcher::set_default(&tracing::Dispatch::new(subscriber))
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

async fn operators(secure: &SqlitePool) -> Vec<(String, String, String, Vec<u8>)> {
    sqlx::query_as(
        "SELECT operator_id, fiscal_number, key_path, key_pass_enc FROM operators ORDER BY rowid",
    )
    .fetch_all(secure)
    .await
    .unwrap()
}

/// The password appears nowhere in the audit log, in any column.
async fn assert_no_password_in_audit(main: &SqlitePool, password: &str) {
    for row in audit_rows(main).await {
        let all = format!("{row:?}");
        assert!(!all.contains(password), "password in an audit row: {all}");
    }
}

#[tokio::test]
async fn an_uploaded_key_is_opened_shown_saved_and_the_cashier_registered() {
    let ui = wui_at(while_valid()).await;
    add_register(&ui.main, &ui.secure, FN_A).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let before = audit_rows(&ui.main).await.len();
    let key = cashier_jks(PASSWORD);

    let logs = Captured::default();
    let guard = logs.install();
    let r = send(
        &ui.router,
        multipart(
            &format!("/kasa/{FN_A}/kasyr"),
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("name", NAME),
                ("inn", INN),
                ("password", PASSWORD),
            ],
            Some(("key_file", "cashier.jks", &key)),
        ),
    )
    .await;
    drop(guard);
    ok_page(&r);
    let text = visible_text(&r.body);
    assert!(text.contains("Касира додано"), "{text}");
    // What the key is: holder, CA, validity — from the certificate the loader selected.
    assert!(text.contains("Wakanda"), "holder: {text}");
    assert!(text.contains("Very Much CA"), "CA: {text}");
    // 22:13 UTC on 14.11.2023 is already the 15th in Kyiv.
    assert!(text.contains("15.11.2023"), "valid to: {text}");
    assert!(text.contains(INN) && text.contains(NAME));
    // The listener the config has for this register.
    assert!(text.contains(&LISTENER_PORT.to_string()), "{text}");

    // Never on the page, in the log, or in the audit trail.
    assert!(!r.body.contains(PASSWORD), "password on the page");
    assert!(!logs.text().contains(PASSWORD), "password in the log");
    assert_no_password_in_audit(&ui.main, PASSWORD).await;

    // Saved as a new file in the keys folder, the operator pointing at it.
    let files = files_under(&ui.keys_dir);
    assert_eq!(files.len(), 1, "{files:?}");
    let saved = &files[0];
    assert_eq!(saved.file_name().unwrap(), "cashier.jks");
    assert_eq!(std::fs::read(saved).unwrap(), key);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(saved).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o077, 0, "key file readable by others: {mode:o}");
    }
    let ops = operators(&ui.secure).await;
    assert_eq!(ops.len(), 1);
    let (op, f, key_path, enc) = &ops[0];
    assert_eq!((op.as_str(), f.as_str()), (INN, FN_A));
    assert_eq!(std::path::Path::new(key_path), saved.as_path());
    // Stored exactly as add-operator stores it — and not in clear.
    assert_eq!(enc, &Coding::encode(PASSWORD.as_bytes()).unwrap());
    assert!(!enc
        .windows(PASSWORD.len())
        .any(|w| w == PASSWORD.as_bytes()));

    // add-operator's audit rows, marked as the admin page's.
    let rows = audit_after(&ui.main, before).await;
    let events: Vec<(&str, Option<&str>)> = rows
        .iter()
        .map(|r| (r.2.as_str(), r.4.as_deref()))
        .collect();
    assert_eq!(
        events,
        [
            ("ADMIN_OPERATOR_REGISTRATION_ATTEMPTED", Some("admin_ui")),
            ("ADMIN_OPERATOR_REGISTERED", Some("admin_ui")),
        ]
    );
}

/// A key named by its path on this computer goes through the very function the command
/// line uses: same row, same audit rows (bar the actor).
#[tokio::test]
async fn a_key_path_registers_the_same_way_as_the_command_line() {
    let ui = wui_at(while_valid()).await;
    add_register(&ui.main, &ui.secure, FN_A).await;
    add_register(&ui.main, &ui.secure, FN_B).await;
    let key_path = ui.dir.path().join("elsewhere.jks");
    std::fs::write(&key_path, cashier_jks(PASSWORD)).unwrap();
    let key_path = key_path.display().to_string();
    let (cookie, csrf) = sign_in(&ui.router).await;

    let before = audit_rows(&ui.main).await.len();
    let r = send(
        &ui.router,
        multipart(
            &format!("/kasa/{FN_A}/kasyr"),
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("name", NAME),
                ("inn", INN),
                ("key_path", &key_path),
                ("password", PASSWORD),
            ],
            None,
        ),
    )
    .await;
    ok_page(&r);
    let by_page = audit_after(&ui.main, before).await;

    let before = audit_rows(&ui.main).await.len();
    prro::admin::register_operator(
        &ui.main,
        &ui.secure,
        &NoNetwork,
        &prro::runtime::key_loader::JksOperatorKeyLoader,
        prro::admin::AddOperatorInput {
            operator_id: INN.into(),
            name: NAME.into(),
            key_path: key_path.clone(),
            fiscal_number: FN_B.into(),
            password: zeroize::Zeroizing::new(PASSWORD.as_bytes().to_vec()),
        },
        while_valid(),
        None,
    )
    .await
    .expect("the command line's function");
    let by_cli = audit_after(&ui.main, before).await;

    let ops = operators(&ui.secure).await;
    assert_eq!(ops.len(), 2);
    assert_eq!(
        (&ops[0].0, &ops[0].2, &ops[0].3),
        (&ops[1].0, &ops[1].2, &ops[1].3)
    );
    assert_eq!((ops[0].1.as_str(), ops[1].1.as_str()), (FN_A, FN_B));
    assert!(files_under(&ui.keys_dir).is_empty(), "nothing uploaded");

    assert_eq!(by_page.len(), by_cli.len());
    for (p, c) in by_page.iter().zip(&by_cli) {
        assert_eq!((&p.0, &p.2, &p.3, &p.5), (&c.0, &c.2, &c.3, &c.5));
        assert_eq!((p.1.as_str(), c.1.as_str()), (FN_A, FN_B));
        assert_eq!((p.4.as_deref(), c.4.as_deref()), (Some("admin_ui"), None));
    }
}

#[tokio::test]
async fn a_wrong_password_is_refused_in_words_and_nothing_is_kept() {
    let ui = wui_at(while_valid()).await;
    add_register(&ui.main, &ui.secure, FN_A).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let wrong = "Wrong-Pass-55120";
    let logs = Captured::default();
    let guard = logs.install();
    let r = send(
        &ui.router,
        multipart(
            &format!("/kasa/{FN_A}/kasyr"),
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("name", NAME),
                ("inn", INN),
                ("password", wrong),
            ],
            Some(("key_file", "cashier.jks", &cashier_jks(PASSWORD))),
        ),
    )
    .await;
    drop(guard);
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(
        visible_text(&r.body).contains("Невірний пароль до ключа"),
        "{}",
        r.body
    );
    assert!(!r.body.contains(wrong) && !logs.text().contains(wrong));
    // The form comes back with what was typed — never the password.
    assert!(r.body.contains(NAME) && r.body.contains(INN));
    assert!(!r.body.contains("name=\"password\" value"));
    assert!(operators(&ui.secure).await.is_empty());
    assert!(
        files_under(&ui.keys_dir).is_empty(),
        "the upload is removed"
    );
    assert_no_password_in_audit(&ui.main, wrong).await;
}

#[tokio::test]
async fn uploads_that_are_not_plain_small_key_files_are_refused_and_leave_nothing() {
    let ui = wui_at(while_valid()).await;
    add_register(&ui.main, &ui.secure, FN_A).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let key = cashier_jks(PASSWORD);
    let mut too_big = key.clone();
    too_big.resize(prro::admin_ui::MAX_KEY_BYTES + 1, 0);
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        ("../escaped.jks", key.clone(), "Назва файлу ключа"),
        ("..\\escaped.jks", key.clone(), "Назва файлу ключа"),
        ("sub/escaped.jks", key.clone(), "Назва файлу ключа"),
        ("C:escaped.jks", key.clone(), "Назва файлу ключа"),
        ("big.jks", too_big, "завеликий"),
        (
            "notes.jks",
            b"just some text, not a key".to_vec(),
            "не схожий на ключ",
        ),
    ];
    for (name, data, why) in cases {
        let r = send(
            &ui.router,
            multipart(
                &format!("/kasa/{FN_A}/kasyr"),
                Some(&cookie),
                &[
                    ("csrf", &csrf),
                    ("name", NAME),
                    ("inn", INN),
                    ("password", PASSWORD),
                ],
                Some(("key_file", name, &data)),
            ),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{name}: {}", r.body);
        assert!(visible_text(&r.body).contains(why), "{name}: {}", r.body);
        assert!(!r.body.contains(PASSWORD));
    }
    assert!(files_under(&ui.keys_dir).is_empty());
    let stray: Vec<_> = files_under(ui.dir.path())
        .into_iter()
        .filter(|p| p.to_string_lossy().contains("escaped"))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");
    assert!(operators(&ui.secure).await.is_empty());

    // A file of that name already in the folder is never overwritten.
    std::fs::create_dir_all(&ui.keys_dir).unwrap();
    std::fs::write(ui.keys_dir.join("cashier.jks"), b"somebody's key").unwrap();
    let r = send(
        &ui.router,
        multipart(
            &format!("/kasa/{FN_A}/kasyr"),
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("name", NAME),
                ("inn", INN),
                ("password", PASSWORD),
            ],
            Some(("key_file", "cashier.jks", &key)),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&r.body).contains("уже є файл"), "{}", r.body);
    assert_eq!(
        std::fs::read(ui.keys_dir.join("cashier.jks")).unwrap(),
        b"somebody's key"
    );
}

#[tokio::test]
async fn the_cashier_form_needs_a_session_its_token_and_our_origin() {
    let ui = wui_at(while_valid()).await;
    add_register(&ui.main, &ui.secure, FN_A).await;
    let (cookie, csrf) = sign_in(&ui.router).await;
    let key = cashier_jks(PASSWORD);
    let path = format!("/kasa/{FN_A}/kasyr");
    let fields = |token: &str| -> Vec<(String, String)> {
        vec![
            ("csrf".into(), token.into()),
            ("name".into(), NAME.into()),
            ("inn".into(), INN.into()),
            ("password".into(), PASSWORD.into()),
        ]
    };
    let send_with = |cookie: Option<String>, token: String, origin: Option<&'static str>| {
        let f = fields(&token);
        let refs: Vec<(&str, &str)> = f.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let mut req = multipart(
            &path,
            cookie.as_deref(),
            &refs,
            Some(("key_file", "k.jks", &key)),
        );
        if let Some(o) = origin {
            req.headers_mut()
                .insert(axum::http::header::ORIGIN, o.parse().unwrap());
        }
        send(&ui.router, req)
    };
    // No session: to the sign-in page.
    let r = send_with(None, csrf.clone(), None).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location(), Some("/login"));
    // A session but a wrong token: forbidden.
    let r = send_with(Some(cookie.clone()), "0".repeat(64), None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // From another site: forbidden.
    let r = send_with(
        Some(cookie.clone()),
        csrf.clone(),
        Some("http://evil.example"),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(operators(&ui.secure).await.is_empty());
    assert!(files_under(&ui.keys_dir).is_empty());

    // The form page itself is for the signed-in only, and never pre-fills a password.
    assert_eq!(
        send(&ui.router, get(&path, None)).await.status,
        StatusCode::SEE_OTHER
    );
    let form = send(&ui.router, get(&path, Some(&cookie))).await;
    ok_page(&form);
    assert!(form.body.contains("type=\"password\" autocomplete=\"off\""));
    assert!(!form.body.contains("name=\"password\" value"));
}
