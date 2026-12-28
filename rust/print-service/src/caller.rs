//! Who may not call: a web page. The service asks nobody who they are, and its port is open to every
//! program that reaches it — a browser is one that lets any page on the internet use it, on the
//! computer of whoever opened the page. Judged by the headers alone, before anything else of the
//! request is read, for every route.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Request, State};
use axum::http::header::{CONTENT_TYPE, ORIGIN};
use axum::http::{HeaderMap, Method};
use axum::middleware::Next;
use axum::response::Response;
use print_contract::reason;

use crate::printers::Registry;
use crate::render::Refusal;
use crate::{api, api_v2};

/// Browsers send it with every request to an address of this computer; no program does.
const SEC_FETCH_SITE: &str = "sec-fetch-site";

pub(crate) async fn check(
    State(reg): State<Arc<Registry>>,
    request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    let path = request.uri().path();
    let v2 = path.starts_with("/v2/");
    let mut why = browser(request.method(), request.headers());
    // Version 1 takes a body whatever its type is said to be, as it always did.
    if why.is_none() && v2 && request.method() == Method::POST {
        why = not_json(request.headers());
    }
    let Some(r) = why else {
        return next.run(request).await;
    };
    // The two routes that answer about a job answer so here too; it has no id of the caller's: the
    // body is not read.
    let job = path.ends_with("/print") || path.ends_with("/test");
    match (job, v2) {
        (true, true) => {
            api_v2::job_response(api::refused("-", reg.next_job_id(), r, started).into())
        }
        (true, false) => api::job_response(api::refused("-", reg.next_job_id(), r, started)),
        (false, true) => api_v2::error_response(api::refusal_status(r.code), r.code, r.text),
        (false, false) => api::error_response(api::refusal_status(r.code), r.code, r.text),
    }
}

/// A browser sends `Origin` with every POST, whatever the page calls the address; `Sec-Fetch-Site`
/// also with a request that has no `Origin`; and `OPTIONS` to ask whether a page may send a request.
fn browser(method: &Method, headers: &HeaderMap) -> Option<Refusal> {
    let sign = if *method == Method::OPTIONS {
        "is an OPTIONS request"
    } else if headers.contains_key(ORIGIN) {
        "has the header Origin"
    } else if headers.contains_key(SEC_FETCH_SITE) {
        "has the header Sec-Fetch-Site"
    } else {
        return None;
    };
    Some(Refusal::new(
        reason::BROWSER_REQUEST,
        format!(
            "the request {sign}: it comes from a web page or a browser, and only programs may call"
        ),
    ))
}

fn not_json(headers: &HeaderMap) -> Option<Refusal> {
    let given = headers.get(CONTENT_TYPE);
    let kind = given
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(str::trim);
    if kind.is_some_and(|k| k.eq_ignore_ascii_case("application/json")) {
        return None;
    }
    let got = match given {
        Some(v) => format!("{v:?}").chars().take(100).collect(),
        None => "none".to_string(),
    };
    Some(Refusal::new(
        reason::BAD_REQUEST,
        format!("the header Content-Type must be application/json, got {got}"),
    ))
}
