//! Admin page (slice A) — the protections, pinned at the HTTP level through the real router
//! (no socket): sign-in redirect, Host check, POST origin + CSRF checks, the hardened
//! session cookie and its idle timeout, the security headers, the PIN lock and its audit,
//! the default-PIN banner and PIN change, and the loopback-only bind.

mod admin_ui_common;

use admin_ui_common::*;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use prro::admin_ui::{bind_if_enabled, AdminUiBindError};
use prro::config::AdminUiCfg;

const BANNER: &str = "змініть PIN за замовчуванням";

#[tokio::test]
async fn unauthenticated_pages_redirect_to_login() {
    let ui = ui().await;
    for path in ["/", "/kasa/4000000001", "/pin"] {
        let r = send(&ui.router, get(path, None)).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{path}");
        assert_eq!(
            r.location(),
            Some(format!("/login?next={path}").as_str()),
            "{path}"
        );
    }
    // A made-up session cookie is no session.
    let fake = format!("prro_admin={}", "ab".repeat(32));
    let r = send(&ui.router, get("/", Some(&fake))).await;
    assert_eq!(r.location(), Some("/login?next=/"));
    // The sign-in page itself is reachable and asks for the PIN.
    let r = send(&ui.router, get("/login", None)).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("PIN адміністратора"));
    // ... and does not reveal whether the factory PIN is still in force.
    assert!(!r.body.contains(BANNER));
}

#[tokio::test]
async fn foreign_or_missing_host_is_403() {
    let ui = ui().await;
    for host in [
        Some("evil.example:18090"),
        Some("127.0.0.1:18091"),
        Some("localhost"),
        None,
    ] {
        let mut b = Request::get("/login");
        if let Some(h) = host {
            b = b.header(header::HOST, h);
        }
        let r = send(&ui.router, b.body(Body::empty()).unwrap()).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{host:?}");
        assert!(
            !r.body.contains("name=\"pin\""),
            "{host:?} must not get the form"
        );
        assert_eq!(r.headers[header::X_FRAME_OPTIONS], "DENY");
    }
    for host in ["localhost:18090", "127.0.0.1:18090", "LocalHost:18090"] {
        let r = send(
            &ui.router,
            Request::get("/login")
                .header(header::HOST, host)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{host}");
    }
    // A DNS-rebound POST with the right PIN is refused before anything is checked.
    let r = send(
        &ui.router,
        Request::post("/login")
            .header(header::HOST, "attacker.example:18090")
            .header(header::ORIGIN, "http://attacker.example:18090")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("csrf=x&pin=2101"))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(admin_audit(&ui.main).await.is_empty(), "no PIN was checked");
}

#[tokio::test]
async fn every_response_carries_the_security_headers() {
    let ui = ui().await;
    let cookie = login(&ui, "2101").await;
    for (path, c) in [
        ("/login", None),
        ("/", Some(cookie.as_str())),
        ("/pin", Some(cookie.as_str())),
        ("/nope", Some(cookie.as_str())),
        ("/static/app.css", None),
    ] {
        let r = send(&ui.router, get(path, c)).await;
        assert_eq!(r.headers[header::X_FRAME_OPTIONS], "DENY", "{path}");
        assert_eq!(
            r.headers[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff",
            "{path}"
        );
        assert_eq!(r.headers[header::REFERRER_POLICY], "same-origin", "{path}");
        assert_eq!(r.headers[header::CACHE_CONTROL], "no-store", "{path}");
        let csp = r.headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
        assert!(csp.contains("default-src 'none'"), "{path}: {csp}");
        assert!(csp.contains("frame-ancestors 'none'"), "{path}: {csp}");
        assert!(
            !csp.contains("http") && !csp.contains('*') && !csp.contains("unsafe"),
            "{path}: no external source in the CSP: {csp}"
        );
        // No page pulls anything from elsewhere.
        assert!(
            !r.body.contains("http://") && !r.body.contains("https://"),
            "{path}"
        );
    }
}

#[tokio::test]
async fn session_cookie_is_random_httponly_strict() {
    let ui = ui().await;
    let r = try_login(&ui, "2101").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let set = r
        .set_cookies()
        .into_iter()
        .find(|c| c.starts_with("prro_admin="))
        .expect("session Set-Cookie");
    assert!(set.contains("HttpOnly"), "{set}");
    assert!(set.contains("SameSite=Strict"), "{set}");
    assert!(set.contains("Path=/"), "{set}");
    let token = r.cookie_value("prro_admin").unwrap();
    assert_eq!(token.len(), 64, "256-bit token as hex");
    assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(
        r.set_cookies()
            .iter()
            .any(|c| c.starts_with("prro_login_csrf=;") && c.contains("Max-Age=0")),
        "sign-in deletes the one-time sign-in token: {:?}",
        r.set_cookies()
    );
    let again = login(&ui, "2101").await;
    assert_ne!(
        format!("prro_admin={token}"),
        again,
        "every sign-in gets a new token"
    );
}

#[tokio::test]
async fn post_without_csrf_token_or_from_a_foreign_origin_is_403() {
    let ui = ui().await;
    // Sign-in without the double-submit token: refused, PIN never checked.
    let r = send(&ui.router, post("/login", None, &[("pin", "2101")])).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(
        &ui.router,
        post(
            "/login",
            Some(&format!("prro_login_csrf={}", "a".repeat(64))),
            &[("csrf", &"b".repeat(64)), ("pin", "2101")],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(r.cookie_value("prro_admin").is_none());
    assert!(admin_audit(&ui.main).await.is_empty(), "no PIN was checked");

    let cookie = login(&ui, "2101").await;
    let page = send(&ui.router, get("/pin", Some(&cookie))).await;
    let csrf = page.csrf();
    let change = [("current", "2101"), ("new", "4826"), ("confirm", "4826")];
    // Signed in, but the form carries no token / a wrong token.
    let r = send(&ui.router, post("/pin", Some(&cookie), &change)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let mut wrong = change.to_vec();
    wrong.push(("csrf", "0000"));
    let r = send(&ui.router, post("/pin", Some(&cookie), &wrong)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // The right token, but a foreign Origin / no Origin and no Referer.
    let mut good = change.to_vec();
    good.push(("csrf", &csrf));
    let r = send(
        &ui.router,
        post_with("/pin", Some(&cookie), &good, Some("http://evil.example")),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(&ui.router, post_with("/pin", Some(&cookie), &good, None)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // Nothing changed: the factory PIN still opens the page.
    assert!(prro::admin_ui::pin::default_in_force(
        &ui.secure,
        prro::db::repositories::ui_credentials::UiRole::Admin,
        "admin"
    )
    .await
    .unwrap());
    // Logout needs the token too.
    let r = send(&ui.router, post("/logout", Some(&cookie), &[])).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(&ui.router, get("/", Some(&cookie))).await;
    assert_eq!(r.status, StatusCode::OK, "still signed in");
    let r = send(
        &ui.router,
        post("/logout", Some(&cookie), &[("csrf", &csrf)]),
    )
    .await;
    assert_eq!(r.location(), Some("/login"));
    assert!(
        r.set_cookies()
            .iter()
            .any(|c| c.starts_with("prro_admin=;") && c.contains("Max-Age=0")),
        "sign-out deletes the cookie: {:?}",
        r.set_cookies()
    );
    let r = send(&ui.router, get("/", Some(&cookie))).await;
    assert_eq!(r.location(), Some("/login?next=/"), "signed out");
}

/// Submits `pin` in the sign-in form `page` — with every hidden field the form holds.
async fn submit_pin(ui: &Ui, page: &Resp, pin: &str) -> Resp {
    let token = page
        .cookie_value("prro_login_csrf")
        .expect("login csrf cookie");
    let next = next_field(page);
    let mut form = vec![("csrf", token.as_str()), ("pin", pin)];
    if let Some(n) = &next {
        form.push(("next", n));
    }
    send(
        &ui.router,
        post("/login", Some(&format!("prro_login_csrf={token}")), &form),
    )
    .await
}

/// The form's hidden `next`, as a browser reads it.
fn next_field(page: &Resp) -> Option<String> {
    let (_, rest) = page.body.split_once("name=\"next\" value=\"")?;
    let (value, _) = rest.split_once('"')?;
    Some(value.replace("&#61;", "=").replace("&amp;", "&"))
}

/// The partner's program opens `/nova-kasa` for the shop's owner: the PIN leads there, not to
/// the main page. The query survives, and a wrong PIN on the way loses nothing.
#[tokio::test]
async fn the_pin_leads_to_the_page_that_was_asked_for() {
    let ui = ui().await;
    for (asked, login_page) in [
        ("/nova-kasa", "/login?next=/nova-kasa"),
        (
            "/kasa/4000000001?page=2&q=%D0%9A+1",
            "/login?next=/kasa/4000000001%3Fpage%3D2%26q%3D%25D0%259A%2B1",
        ),
    ] {
        let r = send(&ui.router, get(asked, None)).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{asked}");
        assert_eq!(r.location(), Some(login_page));

        let form = send(&ui.router, get(login_page, None)).await;
        assert_eq!(form.status, StatusCode::OK);
        let wrong = submit_pin(&ui, &form, "0000").await;
        assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
        assert_eq!(next_field(&wrong).as_deref(), Some(asked), "kept");
        let r = submit_pin(&ui, &wrong, "2101").await;
        assert_eq!(r.status, StatusCode::SEE_OTHER);
        assert_eq!(r.location(), Some(asked));

        // Signed in already: the same address leads there at once.
        let cookie = format!("prro_admin={}", r.cookie_value("prro_admin").unwrap());
        let r = send(&ui.router, get(login_page, Some(&cookie))).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER);
        assert_eq!(r.location(), Some(asked));
    }
}

/// The sign-in never sends a person to another site, nor round in a circle: such an address
/// leads to the main page — from the address line and from a form somebody made up.
#[tokio::test]
async fn the_pin_never_leads_away_from_the_page() {
    let ui = ui().await;
    let cookie = login(&ui, "2101").await;
    let at_the_limit = format!("/{}", "a".repeat(511));
    let over = format!("/{}", "a".repeat(512));
    for (encoded, raw) in [
        ("//host/x", "//host/x"),
        ("https://host/x", "https://host/x"),
        ("/x%3Fto%3Dhttps://host", "/x?to=https://host"),
        ("/%5Chost", "/\\host"),
        ("/%09/host", "/\t/host"),
        ("/x%0D%0ASet-Cookie:a", "/x\r\nSet-Cookie:a"),
        ("/%D0%BA", "/к"),
        ("nova-kasa", "nova-kasa"),
        ("", ""),
        (over.as_str(), over.as_str()),
        ("/login", "/login"),
        ("/login%3Fnext%3D/login", "/login?next=/login"),
        ("/logout", "/logout"),
    ] {
        let address = format!("/login?next={encoded}");
        let form = send(&ui.router, get(&address, None)).await;
        assert_eq!(form.status, StatusCode::OK, "{raw:?}");
        assert_eq!(next_field(&form), None, "{raw:?}");
        let r = send(&ui.router, get(&address, Some(&cookie))).await;
        assert_eq!(r.location(), Some("/"), "{raw:?}: signed in already");

        let token = form.csrf();
        let r = send(
            &ui.router,
            post(
                "/login",
                Some(&format!("prro_login_csrf={token}")),
                &[("csrf", &token), ("pin", "2101"), ("next", raw)],
            ),
        )
        .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{raw:?}");
        assert_eq!(r.location(), Some("/"), "{raw:?}: from the form");
    }
    // The longest address allowed still works; one byte more is asked for without it.
    let r = send(
        &ui.router,
        get(&format!("/login?next={at_the_limit}"), Some(&cookie)),
    )
    .await;
    assert_eq!(r.location(), Some(at_the_limit.as_str()));
    let long_query = format!("/pin?{}", "a".repeat(508));
    let r = send(&ui.router, get(&long_query, None)).await;
    assert_eq!(r.location(), Some("/login"));
}

/// Only a `GET` can be asked again after the PIN: a form's address is not carried.
#[tokio::test]
async fn a_post_without_a_session_goes_to_the_bare_sign_in_page() {
    let ui = ui().await;
    for path in ["/pin", "/logout", "/nova-kasa/kasa"] {
        let r = send(&ui.router, post(path, None, &[("csrf", "x")])).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{path}");
        assert_eq!(r.location(), Some("/login"), "{path}");
    }
}

#[tokio::test]
async fn session_ends_after_fifteen_idle_minutes() {
    let ui = ui().await;
    let cookie = login(&ui, "2101").await;
    ui.clock.advance_secs(14 * 60);
    assert_eq!(
        send(&ui.router, get("/", Some(&cookie))).await.status,
        StatusCode::OK
    );
    // Activity restarts the idle clock; exactly 15 idle minutes is still alive.
    ui.clock.advance_secs(15 * 60);
    assert_eq!(
        send(&ui.router, get("/", Some(&cookie))).await.status,
        StatusCode::OK
    );
    ui.clock.advance_secs(15 * 60 + 1);
    let r = send(&ui.router, get("/", Some(&cookie))).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location(), Some("/login?next=/"));
    // Gone for good, not just this once.
    let r = send(&ui.router, get("/", Some(&cookie))).await;
    assert_eq!(r.location(), Some("/login?next=/"));
}

/// The address the page asks for by itself, taken from the page: (seconds, address).
fn own_refresh(page: &Resp) -> (i64, String) {
    let content = page
        .body
        .split("http-equiv=\"refresh\" content=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("the overview refreshes itself");
    let (secs, address) = content
        .split_once(";url=")
        .unwrap_or_else(|| panic!("no address of its own: {content}"));
    (secs.parse().unwrap(), address.to_string())
}

/// A page left open asks for itself again and again: that is nobody at the computer, and the
/// session ends at the idle limit. A person's request extends it as before.
#[tokio::test]
async fn a_page_left_open_does_not_keep_its_session() {
    let ui = ui().await;
    // Under the factory PIN the overview does not refresh itself: a PIN of one's own first.
    let cookie = login(&ui, "2101").await;
    let csrf = send(&ui.router, get("/pin", Some(&cookie))).await.csrf();
    let form = [
        ("csrf", csrf.as_str()),
        ("current", "2101"),
        ("new", "4826"),
        ("confirm", "4826"),
    ];
    let changed = send(&ui.router, post("/pin", Some(&cookie), &form)).await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
    let cookie = login(&ui, "4826").await;

    // A person comes back at the fourteenth minute: the idle clock starts again.
    ui.clock.advance_secs(14 * 60);
    let mut page = send(&ui.router, get("/", Some(&cookie))).await;
    assert_eq!(page.status, StatusCode::OK);

    let mut left_alone = 0;
    while page.status == StatusCode::OK {
        assert!(left_alone <= 15 * 60, "alive after {left_alone} s alone");
        let (secs, address) = own_refresh(&page);
        ui.clock.advance_secs(secs);
        left_alone += secs;
        page = send(&ui.router, get(&address, Some(&cookie))).await;
    }
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert_eq!(left_alone, 15 * 60 + 15, "the first refresh past the limit");
    // Gone for good, for a person too.
    let r = send(&ui.router, get("/", Some(&cookie))).await;
    assert_eq!(r.location(), Some("/login?next=/"));
}

/// The entries made during a lock are not checked, so anybody can make thousands: one audit row
/// per lock, and one more with the count of the others at the first entry after it.
#[tokio::test]
async fn entries_during_a_lock_leave_one_row_and_a_count() {
    let ui = ui().await;
    let failed = || async {
        let mut rows = admin_audit(&ui.main).await;
        rows.retain(|(event, _)| event == "ADMIN_UI_LOGIN_FAILED");
        rows.into_iter()
            .map(|(_, payload)| serde_json::from_str::<serde_json::Value>(&payload).unwrap())
            .collect::<Vec<_>>()
    };
    let lock = || async {
        for _ in 0..5 {
            try_login(&ui, "1111").await;
        }
    };
    lock().await;
    assert_eq!(failed().await.len(), 5);
    for n in 0..40 {
        let r = try_login(&ui, "2101").await;
        assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{n}");
        ui.clock.advance_secs(1);
    }
    let rows = failed().await;
    assert_eq!(rows.len(), 6, "one row for the whole lock: {rows:?}");
    assert!(rows.iter().filter(|r| r["reason"] == "locked").count() == 1);

    // The lock is over: the count is written, once.
    ui.clock.advance_secs(5 * 60);
    login(&ui, "2101").await;
    login(&ui, "2101").await;
    let rows = failed().await;
    assert_eq!(rows.len(), 7, "{rows:?}");
    let count = |r: &serde_json::Value| r["suppressed"].as_u64();
    let counts: Vec<_> = rows.iter().filter_map(count).collect();
    assert_eq!(counts, [39], "{rows:?}");

    // Another lock is another period: its first entry has a row again.
    lock().await;
    try_login(&ui, "2101").await;
    try_login(&ui, "2101").await;
    assert_eq!(failed().await.len(), 7 + 5 + 1);
}

#[tokio::test]
async fn five_wrong_pins_lock_for_five_minutes_and_are_audited() {
    let ui = ui().await;
    for (n, left) in [
        (1, "Залишилось 4 спроби"),
        (2, "Залишилось 3 спроби"),
        (3, "Залишилось 2 спроби"),
        (4, "Залишилась 1 спроба"),
    ] {
        let r = try_login(&ui, "1111").await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "attempt {n}");
        assert!(r.body.contains("Невірний PIN"), "attempt {n}");
        assert!(r.body.contains(left), "attempt {n}: {left}");
        assert!(r.cookie_value("prro_admin").is_none());
    }
    let r = try_login(&ui, "1112").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "5th wrong locks");
    assert!(r.body.contains("заблоковано"));
    // The right PIN does not open a locked page.
    let r = try_login(&ui, "2101").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(r.cookie_value("prro_admin").is_none());

    let audit = admin_audit(&ui.main).await;
    let failed = audit
        .iter()
        .filter(|(e, _)| e == "ADMIN_UI_LOGIN_FAILED")
        .count();
    let locked = audit.iter().filter(|(e, _)| e == "ADMIN_UI_LOCKED").count();
    assert_eq!(failed, 6, "5 wrong + 1 while locked: {audit:?}");
    assert_eq!(locked, 1, "{audit:?}");
    for (_, payload) in &audit {
        for pin in ["1111", "1112", "2101"] {
            assert!(
                !payload.contains(pin),
                "a PIN leaked into the audit: {payload}"
            );
        }
    }

    // A second before the five minutes are up it still holds; at five minutes it is over.
    ui.clock.advance_secs(5 * 60 - 1);
    assert_eq!(
        try_login(&ui, "2101").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    ui.clock.advance_secs(1);
    let cookie = login(&ui, "2101").await;
    assert_eq!(
        send(&ui.router, get("/", Some(&cookie))).await.status,
        StatusCode::OK
    );
    assert!(admin_audit(&ui.main)
        .await
        .iter()
        .any(|(e, _)| e == "ADMIN_UI_LOGIN_OK"));
}

/// The lock counts wrong entries IN A ROW: a correct one starts the count again.
#[tokio::test]
async fn a_correct_pin_restarts_the_wrong_entry_count() {
    let ui = ui().await;
    for _ in 0..4 {
        assert_eq!(
            try_login(&ui, "1111").await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    login(&ui, "2101").await;
    for n in 1..=4 {
        let r = try_login(&ui, "1111").await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "attempt {n} after a success"
        );
    }
    assert_eq!(
        try_login(&ui, "1111").await.status,
        StatusCode::TOO_MANY_REQUESTS,
        "the 5th in a row locks"
    );
}

#[tokio::test]
async fn default_pin_banner_until_changed_then_the_old_pin_is_rejected() {
    let ui = ui().await;
    let cookie = login(&ui, "2101").await;
    for path in ["/", "/pin"] {
        let r = send(&ui.router, get(path, Some(&cookie))).await;
        assert!(r.body.contains(BANNER), "{path} shows the banner");
        assert!(
            r.body.contains("action=\"/pin\""),
            "{path} banner has the form"
        );
    }
    // While the banner (with its form) is up, the overview does not auto-refresh.
    let r = send(&ui.router, get("/", Some(&cookie))).await;
    assert!(!r.body.contains("http-equiv=\"refresh\""));
    let csrf = r.csrf();

    // Refusals: the factory PIN again, a mismatch, a non-digit PIN.
    for (new, confirm) in [
        ("2101", "2101"),
        ("4826", "4827"),
        ("48a6", "48a6"),
        ("12", "12"),
    ] {
        let r = send(
            &ui.router,
            post(
                "/pin",
                Some(&cookie),
                &[
                    ("csrf", &csrf),
                    ("current", "2101"),
                    ("new", new),
                    ("confirm", confirm),
                ],
            ),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{new}/{confirm}");
    }
    // A wrong current PIN is refused (and counted).
    let r = send(
        &ui.router,
        post(
            "/pin",
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("current", "9999"),
                ("new", "4826"),
                ("confirm", "4826"),
            ],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    let r = send(
        &ui.router,
        post(
            "/pin",
            Some(&cookie),
            &[
                ("csrf", &csrf),
                ("current", "2101"),
                ("new", "4826"),
                ("confirm", "4826"),
            ],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.body.contains("PIN змінено"));
    assert!(!r.body.contains(BANNER));
    let fresh = format!(
        "prro_admin={}",
        r.cookie_value("prro_admin").expect("new session")
    );
    // The old session ended with the change; the new one works and has no banner.
    assert_eq!(
        send(&ui.router, get("/", Some(&cookie))).await.location(),
        Some("/login?next=/")
    );
    let r = send(&ui.router, get("/", Some(&fresh))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(!r.body.contains(BANNER));
    assert!(r
        .body
        .contains("http-equiv=\"refresh\" content=\"15;url=/?auto\""));

    // The factory PIN no longer opens the page; the new one does.
    assert_eq!(
        try_login(&ui, "2101").await.status,
        StatusCode::UNAUTHORIZED
    );
    login(&ui, "4826").await;

    // Stored as a salted hash — never the PIN.
    let (salt, hash): (Vec<u8>, Vec<u8>) = sqlx::query_as(
        "SELECT salt, pin_hash FROM ui_credentials WHERE role = 'admin' AND subject_id = 'admin'",
    )
    .fetch_one(&ui.secure)
    .await
    .unwrap();
    assert_eq!((salt.len(), hash.len()), (16, 32));
    assert!(!hash.windows(4).any(|w| w == b"4826"));
    let audit = admin_audit(&ui.main).await;
    assert!(audit.iter().any(|(e, _)| e == "ADMIN_UI_PIN_CHANGED"));
    assert!(audit
        .iter()
        .all(|(_, p)| !p.contains("4826") && !p.contains("9999")));
}

#[tokio::test]
async fn not_bound_when_disabled_and_a_non_loopback_address_is_refused() {
    let cfg = |enabled: bool, listen: &str| AdminUiCfg {
        enabled,
        listen: listen.to_string(),
        keys_dir: None,
    };
    // Disabled: nothing is bound, whatever the address says.
    assert!(bind_if_enabled(&cfg(false, "0.0.0.0:8090"))
        .await
        .unwrap()
        .is_none());
    assert!(bind_if_enabled(&cfg(false, "127.0.0.1:0"))
        .await
        .unwrap()
        .is_none());
    // Enabled on a non-loopback / unparseable address: refused.
    for addr in ["0.0.0.0:0", "[::]:0", "192.168.1.10:8090", "10.0.0.1:0"] {
        assert!(
            matches!(
                bind_if_enabled(&cfg(true, addr)).await,
                Err(AdminUiBindError::NonLoopback(_))
            ),
            "{addr}"
        );
    }
    for addr in ["localhost:8090", "127.0.0.1", "garbage"] {
        assert!(
            matches!(
                bind_if_enabled(&cfg(true, addr)).await,
                Err(AdminUiBindError::Unparseable(_))
            ),
            "{addr}"
        );
    }
    // Enabled on loopback: bound there.
    let l = bind_if_enabled(&cfg(true, "127.0.0.1:0"))
        .await
        .unwrap()
        .expect("bound");
    assert!(l.local_addr().unwrap().ip().is_loopback());
}

/// The form body limit is 16 KiB: a sign-in form carrying a few KiB of extra fields is
/// read; one over 16 KiB is refused with 413 before anything is checked.
#[tokio::test]
async fn form_bodies_up_to_sixteen_kib_are_read_larger_ones_refused() {
    assert_eq!(prro::admin_ui::MAX_BODY_BYTES, 16 * 1024);
    let ui = ui().await;
    let page = send(&ui.router, get("/login", None)).await;
    let token = page.cookie_value("prro_login_csrf").unwrap();
    let cookie = format!("prro_login_csrf={token}");
    let pad = "p".repeat(4 * 1024);
    let r = send(
        &ui.router,
        post(
            "/login",
            Some(&cookie),
            &[("csrf", &token), ("pin", "2101"), ("pad", &pad)],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "a 4 KiB form is read");
    let big = "p".repeat(17 * 1024);
    let r = send(
        &ui.router,
        post(
            "/login",
            Some(&cookie),
            &[("csrf", &token), ("pin", "2101"), ("pad", &big)],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
}

/// The sign-in token must be a full 256-bit token: a short cookie value that merely equals
/// the form field (both chosen by whoever sends the request) is refused.
#[tokio::test]
async fn a_short_sign_in_token_is_refused_even_when_cookie_and_form_agree() {
    let ui = ui().await;
    for t in ["abc", "", &"a".repeat(63)] {
        let r = send(
            &ui.router,
            post(
                "/login",
                Some(&format!("prro_login_csrf={t}")),
                &[("csrf", t), ("pin", "2101")],
            ),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{t:?}");
        assert!(r.cookie_value("prro_admin").is_none());
    }
    assert!(admin_audit(&ui.main).await.is_empty(), "no PIN was checked");
}
