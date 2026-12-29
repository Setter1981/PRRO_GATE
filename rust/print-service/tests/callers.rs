//! Who may call: any program, and of the web pages only those of an origin the settings allow.

mod support;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request};
use axum::Router;
use serde_json::{json, Value};
use support::{file, job};
use tower::ServiceExt;

/// The service with one named printer, a folder; version 2 describes the same one.
struct Desk {
    app: Router,
    dir: tempfile::TempDir,
}

impl Desk {
    fn new() -> Desk {
        Desk::allowing("[]")
    }

    /// With these `allowed_origins`.
    fn allowing(origins: &str) -> Desk {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "allow_file_connection = true\nallowed_origins = {origins}\n{}",
            file("front", dir.path(), "")
        );
        let settings = print_service::Settings::from_toml(&toml).unwrap();
        let reg = print_service::printers::Registry::start(&settings);
        Desk {
            app: print_service::api::router(reg),
            dir,
        }
    }

    fn v1_job(&self) -> Value {
        job("front", "wait", json!([{"kind": "text", "text": "x"}]))
    }

    fn v2_look(&self) -> Value {
        let dir = self.dir.path().to_str().unwrap();
        json!({"schema_version": 2, "printer": {
            "connection": {"kind": "file", "dir": dir}, "profile": {"base": "58mm"}}})
    }

    fn v2_job(&self) -> Value {
        let mut b = self.v2_look();
        b["mode"] = json!("wait");
        b["items"] = json!([{"kind": "text", "text": "x"}]);
        b
    }

    fn v2_raw(&self) -> Value {
        let connection = &self.v2_look()["printer"]["connection"];
        json!({"schema_version": 2, "connection": connection, "mode": "wait", "data": "eA=="})
    }

    /// Ask as one who gets no CORS header.
    async fn ask(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: &Value,
    ) -> (u16, Value) {
        let (code, headers, answer) = self.send(method, path, headers, body).await;
        assert_eq!(cors(&headers), [""; 0], "{path}");
        (code, answer)
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: &Value,
    ) -> (u16, HeaderMap, Value) {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let r = self.app.clone().oneshot(request).await.unwrap();
        let (head, body) = r.into_parts();
        let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
        let answer = serde_json::from_slice(&bytes).unwrap_or_default();
        (head.status.as_u16(), head.headers, answer)
    }

    /// How many jobs are in the folder.
    fn printed(&self) -> usize {
        std::fs::read_dir(self.dir.path()).unwrap().count()
    }
}

/// The CORS headers and `Vary` of an answer, `name: value`, sorted.
fn cors(headers: &HeaderMap) -> Vec<String> {
    let is_one = |name: &str| name.starts_with("access-control-") || name == "vary";
    let shown = headers.iter().filter(|(name, _)| is_one(name.as_str()));
    let mut shown: Vec<String> = shown
        .map(|(name, value)| format!("{name}: {}", value.to_str().unwrap()))
        .collect();
    shown.sort();
    shown
}

const JSON: (&str, &str) = ("content-type", "application/json");
const TEXT: (&str, &str) = ("content-type", "text/plain");
const ORIGIN: (&str, &str) = ("origin", "https://shop.example");
const CROSS_SITE: (&str, &str) = ("sec-fetch-site", "cross-site");

#[tokio::test]
async fn a_web_page_cannot_print_in_either_version() {
    let desk = Desk::new();
    for (path, schema, body) in [
        ("/v1/print", 1, desk.v1_job()),
        ("/v2/print", 2, desk.v2_job()),
        ("/v2/raw", 2, desk.v2_raw()),
        ("/v1/printers/front/test", 1, Value::Null),
        ("/v2/test", 2, desk.v2_look()),
    ] {
        for headers in [
            [TEXT, ORIGIN],
            [JSON, ORIGIN],
            [TEXT, CROSS_SITE],
            [JSON, CROSS_SITE],
            // What a page that got its own name to this computer's address sends.
            [JSON, ("origin", "http://127.0.0.1:9120")],
            [JSON, ("sec-fetch-site", "same-site")],
            [JSON, ("origin", "null")],
        ] {
            let (code, a) = desk.ask(Method::POST, path, &headers, &body).await;
            assert_eq!(code, 403, "{path} {headers:?}: {a}");
            assert_eq!(a["schema_version"], schema, "{path}: {a}");
            assert_eq!(a["outcome"], "refused", "{path}: {a}");
            assert_eq!(a["reason_code"], "browser_request", "{path}: {a}");
            assert!(!a["job_id"].as_str().unwrap().is_empty(), "{path}: {a}");
        }
    }
    assert_eq!(desk.printed(), 0);
}

#[tokio::test]
async fn a_browser_is_shown_nothing_on_any_route() {
    let desk = Desk::new();
    let look = desk.v2_look();
    for (method, path, schema) in [
        (Method::GET, "/v1/printers", 1),
        (Method::GET, "/v1/printers/front/status", 1),
        (Method::GET, "/v1/system/printers", 1),
        (Method::GET, "/v1/nowhere", 1),
        (Method::GET, "/v2/about", 2),
        (Method::GET, "/v2/printers", 2),
        (Method::GET, "/v2/system/printers", 2),
        (Method::GET, "/v2/system/serial", 2),
        (Method::GET, "/v2/system/usb", 2),
        (Method::GET, "/v2/nowhere", 2),
        (Method::POST, "/v2/look", 2),
        (Method::GET, "/v2/look", 2),
    ] {
        for header in [ORIGIN, CROSS_SITE, ("sec-fetch-site", "same-site")] {
            let (code, a) = desk.ask(method.clone(), path, &[JSON, header], &look).await;
            assert_eq!(code, 403, "{method} {path} {header:?}: {a}");
            assert_eq!(a["schema_version"], schema, "{path}: {a}");
            assert_eq!(a["reason_code"], "browser_request", "{path}: {a}");
        }
    }
}

/// The question a browser asks before a page's request that is more than a plain form.
#[tokio::test]
async fn options_is_refused_on_every_route() {
    let desk = Desk::new();
    let wanted = ("access-control-request-method", "POST");
    for path in [
        "/v1/print",
        "/v1/printers",
        "/v1/printers/front/status",
        "/v1/printers/front/test",
        "/v1/system/printers",
        "/v2/print",
        "/v2/raw",
        "/v2/look",
        "/v2/test",
        "/v2/about",
        "/v2/printers",
        "/v2/system/printers",
        "/v2/system/serial",
        "/v2/system/usb",
    ] {
        for headers in [&[ORIGIN, wanted][..], &[][..]] {
            let (code, a) = desk.ask(Method::OPTIONS, path, headers, &Value::Null).await;
            assert_eq!(code, 403, "{path} {headers:?}: {a}");
            assert_eq!(a["reason_code"], "browser_request", "{path}: {a}");
        }
    }
}

/// A person looks: the address typed into the browser, a link of the shown page followed.
#[tokio::test]
async fn an_address_typed_into_a_browser_shows_the_answer() {
    let desk = Desk::new();
    for site in ["none", "same-origin"] {
        let headers = [("sec-fetch-site", site), ("sec-fetch-mode", "navigate")];
        for path in ["/v2/about", "/v1/printers", "/v1/printers/front/status"] {
            let (code, a) = desk.ask(Method::GET, path, &headers, &Value::Null).await;
            assert_eq!(code, 200, "{path} {site}: {a}");
            assert!(a["schema_version"].is_u64(), "{path} {site}: {a}");
        }
    }
    let (_, a) = desk.ask(Method::GET, "/v2/about", &[], &Value::Null).await;
    assert_eq!(a["browser_origins"], 0, "{a}");
}

/// A trading program that runs in a browser.
#[tokio::test]
async fn a_page_of_an_allowed_origin_prints_and_reads_its_answers() {
    let desk = Desk::allowing(r#"["https://Shop.example", "http://192.0.2.7:8080"]"#);
    // As browsers write them; the first is in the settings with another case.
    for (n, origin) in ["https://shop.example", "http://192.0.2.7:8080"]
        .into_iter()
        .enumerate()
    {
        let page = [JSON, ("origin", origin), CROSS_SITE];
        let its = [
            format!("access-control-allow-origin: {origin}"),
            "vary: Origin".into(),
        ];
        let (code, headers, a) = desk
            .send(Method::POST, "/v2/print", &page, &desk.v2_job())
            .await;
        assert_eq!((code, &a["outcome"]), (200, &json!("printed")), "{a}");
        assert_eq!(cors(&headers), its, "{origin}");
        assert_eq!(desk.printed(), n + 1);

        // Version 1, a look, a refusal and a route that is not there: the page is shown them too.
        for (method, path, kind, want) in [
            (Method::GET, "/v1/printers", JSON, 200),
            (Method::GET, "/v2/about", JSON, 200),
            (Method::POST, "/v2/print", JSON, 400),
            (Method::POST, "/v2/print", TEXT, 400),
            (Method::GET, "/v2/nowhere", JSON, 404),
        ] {
            let page = [kind, ("origin", origin)];
            let (code, headers, a) = desk.send(method, path, &page, &Value::Null).await;
            assert_eq!(code, want, "{path}: {a}");
            assert_eq!(cors(&headers), its, "{path}");
        }
    }
    let (_, a) = desk.ask(Method::GET, "/v2/about", &[], &Value::Null).await;
    assert_eq!(a["browser_origins"], 2, "{a}");
}

#[tokio::test]
async fn an_origin_is_allowed_whole_or_not_at_all() {
    let desk = Desk::allowing(r#"["https://shop.example", "http://192.0.2.7:8080"]"#);
    let own = desk.v2_job();
    for origin in [
        "http://shop.example",
        "https://shop.example:8443",
        "https://shop.example.evil.example",
        "https://shop.exampl",
        "https://till.shop.example",
        "http://192.0.2.7",
        "http://192.0.2.7:80801",
        "https://192.0.2.7:8080",
        "null",
        "",
    ] {
        let (code, a) = desk
            .ask(Method::POST, "/v2/print", &[JSON, ("origin", origin)], &own)
            .await;
        assert_eq!(code, 403, "{origin}: {a}");
        assert_eq!(a["reason_code"], "browser_request", "{origin}: {a}");
        // What a person needs to allow it.
        let text = a["reason_text"].as_str().unwrap();
        assert!(text.contains(origin), "{origin}: {text}");
        assert!(text.contains("allowed_origins"), "{origin}: {text}");
    }
    // An allowed origin beside another one: no browser sends that.
    let two = [JSON, ORIGIN, ("origin", "https://other.example")];
    let (code, a) = desk.ask(Method::POST, "/v2/print", &two, &own).await;
    assert_eq!(code, 403, "{a}");
    assert_eq!(desk.printed(), 0);
}

#[tokio::test]
async fn the_preflight_is_answered_for_an_allowed_origin_only() {
    let desk = Desk::allowing(r#"["https://shop.example"]"#);
    let wanted = ("access-control-request-method", "POST");
    let private = |value| ("access-control-request-private-network", value);
    let mut its = vec![
        "access-control-allow-headers: Content-Type",
        "access-control-allow-methods: GET, POST",
        "access-control-allow-origin: https://shop.example",
        "access-control-max-age: 600",
        "vary: Origin",
    ];
    for path in ["/v1/print", "/v2/print", "/v2/look", "/v2/about"] {
        for asked in [
            &[ORIGIN, wanted][..],
            &[ORIGIN, wanted, private("false")][..],
        ] {
            let (code, headers, a) = desk.send(Method::OPTIONS, path, asked, &Value::Null).await;
            assert_eq!((code, a), (204, Value::Null), "{path}");
            assert_eq!(cors(&headers), its, "{path} {asked:?}");
        }
        for other in ["https://shop.example:8443", "null"] {
            let asked = [("origin", other), wanted, private("true")];
            let (code, a) = desk.ask(Method::OPTIONS, path, &asked, &Value::Null).await;
            assert_eq!(code, 403, "{path} {other}: {a}");
            assert_eq!(a["reason_code"], "browser_request", "{path}: {a}");
        }
    }
    // A page of the internet that calls this very computer.
    its.insert(3, "access-control-allow-private-network: true");
    let asked = [ORIGIN, wanted, private("true")];
    let (code, headers, _) = desk
        .send(Method::OPTIONS, "/v2/print", &asked, &Value::Null)
        .await;
    assert_eq!(code, 204);
    assert_eq!(cors(&headers), its);
}

/// The owner's explicit choice; the answer still names the page's own origin.
#[tokio::test]
async fn any_page_may_call_when_the_settings_say_so() {
    let desk = Desk::allowing(r#"["*"]"#);
    for (n, origin) in ["https://shop.example", "http://a:1", "null"]
        .into_iter()
        .enumerate()
    {
        let page = [JSON, ("origin", origin)];
        let (code, headers, a) = desk
            .send(Method::POST, "/v2/print", &page, &desk.v2_job())
            .await;
        assert_eq!(code, 200, "{a}");
        assert_eq!(desk.printed(), n + 1);
        let its = [
            format!("access-control-allow-origin: {origin}"),
            "vary: Origin".into(),
        ];
        assert_eq!(cors(&headers), its);
    }
    // One that does not say which page it is.
    let page = [JSON, CROSS_SITE];
    let (code, a) = desk
        .ask(Method::GET, "/v2/about", &page, &Value::Null)
        .await;
    assert_eq!(code, 403, "{a}");
}

#[tokio::test]
async fn a_version_1_program_is_answered_unless_its_type_is_a_forms() {
    let desk = Desk::new();
    let types: [&[(&str, &str)]; 4] = [
        &[JSON],
        &[],
        &[("content-type", "application/json; charset=utf-8")],
        &[("content-type", "application/octet-stream")],
    ];
    for (n, headers) in types.into_iter().enumerate() {
        let (code, a) = desk
            .ask(Method::POST, "/v1/print", headers, &desk.v1_job())
            .await;
        assert_eq!(code, 200, "{headers:?}: {a}");
        assert_eq!(a["outcome"], "printed", "{headers:?}: {a}");
        assert_eq!(desk.printed(), n + 1);
    }
    let before = desk.printed();
    // What a form of a page of any site sends, by a browser that says nothing of the page.
    for kind in [
        "text/plain",
        "Text/Plain; charset=utf-8",
        "application/x-www-form-urlencoded",
        "multipart/form-data; boundary=x",
    ] {
        for (path, body) in [
            ("/v1/print", desk.v1_job()),
            ("/v1/printers/front/test", Value::Null),
        ] {
            let headers = [("content-type", kind)];
            let (code, a) = desk.ask(Method::POST, path, &headers, &body).await;
            assert_eq!(code, 403, "{path} {kind}: {a}");
            assert_eq!(a["schema_version"], 1, "{path} {kind}: {a}");
            assert_eq!(a["reason_code"], "browser_request", "{path} {kind}: {a}");
            let text = a["reason_text"].as_str().unwrap();
            assert!(text.contains("send application/json"), "{text}");
        }
    }
    assert_eq!(desk.printed(), before);
    // A look at a printer has no body to be of a type.
    let (code, a) = desk
        .ask(Method::GET, "/v1/printers", &[TEXT], &Value::Null)
        .await;
    assert_eq!(code, 200, "{a}");
}

#[tokio::test]
async fn a_version_2_request_must_say_it_is_json() {
    let desk = Desk::new();
    for (path, body) in [
        ("/v2/print", desk.v2_job()),
        ("/v2/look", desk.v2_look()),
        ("/v2/test", desk.v2_look()),
    ] {
        let wrong: [(&[(&str, &str)], &str); 4] = [
            (&[TEXT], "text/plain"),
            (&[], "none"),
            (
                &[("content-type", "application/x-www-form-urlencoded")],
                "urlencoded",
            ),
            (&[("content-type", "application/jsonp")], "jsonp"),
        ];
        for (headers, said) in wrong {
            let (code, a) = desk.ask(Method::POST, path, headers, &body).await;
            assert_eq!(code, 400, "{path} {headers:?}: {a}");
            assert_eq!(a["reason_code"], "bad_request", "{path}: {a}");
            let text = a["reason_text"].as_str().unwrap();
            assert!(text.contains("Content-Type"), "{path}: {text}");
            assert!(text.contains(said), "{path}: {text}");
        }
    }
    assert_eq!(desk.printed(), 0);

    for (n, kind) in ["application/json; charset=utf-8", "Application/JSON"]
        .into_iter()
        .enumerate()
    {
        let headers = [("content-type", kind)];
        let (code, a) = desk
            .ask(Method::POST, "/v2/print", &headers, &desk.v2_job())
            .await;
        assert_eq!(code, 200, "{kind}: {a}");
        assert_eq!(desk.printed(), n + 1);
    }
}
