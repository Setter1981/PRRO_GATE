//! The pages' walls: the password, the lock-out, the CSRF token, escaping, the sub-path.

mod common;

use axum::http::StatusCode;
use chrono::Duration;
use common::*;
use prro_license_contract::CheckRegister;

const PAGES: [&str; 5] = [
    "/",
    "/register/4000000001",
    "/dealers",
    "/attention",
    "/journal",
];
const POSTS: [(&str, &str); 5] = [
    ("/register/4000000001", "action=extend&months=1&basis=paid"),
    ("/dealers", "action=add&edrpou=20000001&name=x"),
    ("/attention", "delegation=x"),
    ("/export", "action=json"),
    ("/logout", ""),
];

#[tokio::test]
async fn pages_need_a_login_and_lock_out_after_repeated_failures() {
    let h = harness().await;
    for path in PAGES {
        for cookie in [None, Some("prro_licenses_session=forged")] {
            let r = h.get(path, cookie).await;
            assert_eq!(r.status, StatusCode::SEE_OTHER, "{path}");
            assert_eq!(r.headers["location"], "/login");
        }
    }
    for _ in 0..5 {
        assert_eq!(
            h.post_form("/login", "password=wrong", None).await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    // Locked: even the right password is refused — at this address only.
    let right = format!("password={}", PASSWORD.replace(' ', "+"));
    assert_eq!(
        h.post_form("/login", &right, None).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    *h.ip.lock().unwrap() = [192, 0, 2, 9];
    let ok = h.post_form("/login", &right, None).await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER);
    let cookie = ok.headers["set-cookie"].to_str().unwrap();
    for part in ["HttpOnly", "SameSite=Strict", "; Secure"] {
        assert!(cookie.contains(part), "{cookie}");
    }
    *h.ip.lock().unwrap() = [192, 0, 2, 1];
    h.clock.advance(Duration::minutes(16));
    assert_eq!(
        h.post_form("/login", &right, None).await.status,
        StatusCode::SEE_OTHER
    );
}

/// Many addresses together are locked out too.
#[tokio::test]
async fn failures_from_many_addresses_lock_everyone_out() {
    let h = harness().await;
    for i in 0..20 {
        *h.ip.lock().unwrap() = [192, 0, 2, 100 + i];
        h.post_form("/login", "password=wrong", None).await;
    }
    *h.ip.lock().unwrap() = [192, 0, 2, 1];
    let right = format!("password={}", PASSWORD.replace(' ', "+"));
    assert_eq!(
        h.post_form("/login", &right, None).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn every_post_needs_the_sessions_csrf_token() {
    let h = harness().await;
    h.ask(reg(REG)).await;
    let (cookie, csrf) = h.login().await;
    let before = h.audit().await;
    for (path, form) in POSTS {
        let none = h.post_form(path, form, Some(&cookie)).await;
        assert_eq!(none.status, StatusCode::FORBIDDEN, "{path}");
        let wrong = format!("csrf=deadbeef&{form}");
        let r = h.post_form(path, &wrong, Some(&cookie)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
        // The token without the session is nothing.
        let r = h
            .post_form(path, &format!("csrf={csrf}&{form}"), None)
            .await;
        assert_eq!(r.headers["location"], "/login", "{path}");
    }
    assert_eq!(h.audit().await, before, "nothing was done");
    assert_eq!(h.paid_until(REG).await, None);
    let r = h
        .post_form("/logout", &format!("csrf={csrf}"), Some(&cookie))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        h.get("/", Some(&cookie)).await.status,
        StatusCode::SEE_OTHER,
        "logged out"
    );
}

#[tokio::test]
async fn a_session_ends_by_itself() {
    let h = harness().await;
    let (cookie, _) = h.login().await;
    h.clock.advance(Duration::hours(12) - Duration::seconds(1));
    assert_eq!(h.get("/", Some(&cookie)).await.status, StatusCode::OK);
    h.clock.advance(Duration::seconds(1));
    assert_eq!(
        h.get("/", Some(&cookie)).await.status,
        StatusCode::SEE_OTHER
    );
}

#[tokio::test]
async fn script_planted_in_every_text_field_is_escaped_on_every_page() {
    let h = harness().await;
    let evil = "%3Cscript%3Ealert(1)%3C%2Fscript%3E%22%27";
    let mut request = h.request(&[CheckRegister {
        dealer_named: Some("20000001".into()),
        ..reg(REG)
    }]);
    request.gateway_version = "<script>v</script>\"'".into();
    let r = h.post_check(serde_json::to_string(&request).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);
    h.done(
        "/dealers",
        &format!("action=add&edrpou=20000001&name={evil}"),
    )
    .await;
    let page = format!("/register/{REG}");
    for form in [
        format!("action=extend&months=1&basis=paid&note={evil}"),
        format!("action=client_name&name={evil}"),
        "action=dealer_confirm&dealer=20000001".to_string(),
    ] {
        h.done(&page, &form).await;
    }
    let (cookie, _) = h.login().await;
    let search = format!("/?q={evil}");
    for path in PAGES.into_iter().chain([search.as_str()]) {
        let r = h.get(path, Some(&cookie)).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        assert!(!r.body.to_lowercase().contains("<script"), "{path}");
        if path != "/attention" {
            assert!(
                r.body.contains("&lt;script&gt;"),
                "{path}: not shown at all"
            );
        }
        let csp = r.headers["content-security-policy"].to_str().unwrap();
        assert!(csp.contains("default-src 'none'") && !csp.contains("script"));
    }
}

#[tokio::test]
async fn everything_works_under_a_sub_path() {
    let h = harness_without_delegation("base_path = \"/licenses\"").await;
    h.delegate(365).await;
    h.licence(&h.ask(reg(REG)).await);
    assert_eq!(h.get("/health", None).await.body, "ok");
    assert_eq!(
        h.get("/", None).await.headers["location"],
        "/licenses/login"
    );
    let page = h.page("/").await;
    assert!(page.contains("href=\"/licenses/register/4000000001\""));
    assert!(page.contains("action=\"/licenses/export\""));
    h.done(
        &format!("/register/{REG}"),
        "action=extend&months=1&basis=paid",
    )
    .await;
}

/// Behind a proxy the limits go by the named header alone: what the sender wrote in another one
/// is not read.
#[tokio::test]
async fn the_senders_address_comes_from_the_named_header_only() {
    use axum::http::HeaderMap;
    use prro_license_server::limits::sender;
    let named = harness_without_delegation("client_ip_header = \"CF-Connecting-IP\"").await;
    let plain = harness_without_delegation("").await;
    let local = Some("127.0.0.1:5000".parse().unwrap());
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-forwarded-for",
        "198.51.100.1, 198.51.100.2".parse().unwrap(),
    );
    assert_eq!(sender(&named.st, local, &headers), None);
    assert_eq!(
        sender(&plain.st, local, &headers),
        Some("198.51.100.2".parse().unwrap())
    );
    headers.insert("cf-connecting-ip", "198.51.100.7".parse().unwrap());
    assert_eq!(
        sender(&named.st, local, &headers),
        Some("198.51.100.7".parse().unwrap())
    );
    // A direct peer that is not the local proxy is believed by its own address.
    let direct = Some("192.0.2.5:5000".parse().unwrap());
    assert_eq!(
        sender(&named.st, direct, &headers),
        Some("192.0.2.5".parse().unwrap())
    );
}
