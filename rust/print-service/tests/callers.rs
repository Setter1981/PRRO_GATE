//! Who may call: any program, never a web page in a browser.

mod support;

use axum::body::Body;
use axum::http::{Method, Request};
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
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "allow_file_connection = true\n{}",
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

    async fn ask(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: &Value,
    ) -> (u16, Value) {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let r = self.app.clone().oneshot(request).await.unwrap();
        let cors = |h: &axum::http::HeaderName| h.as_str().starts_with("access-control-");
        assert!(!r.headers().keys().any(cors), "{path}: {:?}", r.headers());
        let code = r.status().as_u16();
        let bytes = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (code, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    /// How many jobs are in the folder.
    fn printed(&self) -> usize {
        std::fs::read_dir(self.dir.path()).unwrap().count()
    }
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
            [JSON, ("sec-fetch-site", "same-origin")],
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
        (Method::GET, "/v2/system/printers", 2),
        (Method::GET, "/v2/system/serial", 2),
        (Method::GET, "/v2/nowhere", 2),
        (Method::POST, "/v2/look", 2),
        (Method::GET, "/v2/look", 2),
    ] {
        // `none`: the address typed into the browser itself.
        for header in [ORIGIN, CROSS_SITE, ("sec-fetch-site", "none")] {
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
        "/v2/look",
        "/v2/test",
        "/v2/about",
        "/v2/system/printers",
        "/v2/system/serial",
    ] {
        for headers in [&[ORIGIN, wanted][..], &[][..]] {
            let (code, a) = desk
                .ask(Method::OPTIONS, path, headers, &Value::Null)
                .await;
            assert_eq!(code, 403, "{path} {headers:?}: {a}");
            assert_eq!(a["reason_code"], "browser_request", "{path}: {a}");
        }
    }
}

#[tokio::test]
async fn a_version_1_program_is_answered_whatever_type_it_says() {
    let desk = Desk::new();
    let types: [&[(&str, &str)]; 3] = [&[JSON], &[TEXT], &[]];
    for (n, headers) in types.into_iter().enumerate() {
        let (code, a) = desk
            .ask(Method::POST, "/v1/print", headers, &desk.v1_job())
            .await;
        assert_eq!(code, 200, "{headers:?}: {a}");
        assert_eq!(a["outcome"], "printed", "{headers:?}: {a}");
        assert_eq!(desk.printed(), n + 1);
    }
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
