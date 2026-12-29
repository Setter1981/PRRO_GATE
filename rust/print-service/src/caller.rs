//! Who may call: any program, and of the web pages only those whose origin the owner listed
//! ([`crate::origins`]). The service asks nobody who they are, and its port is open to every program
//! that reaches it — a browser is one that lets any page on the internet use it, on the computer of
//! whoever opened the page. Judged by the headers alone, before anything else of the request is
//! read, for every route.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Request, State};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_MAX_AGE, CONTENT_TYPE, ORIGIN, VARY,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use print_contract::reason;

use crate::origins::Origins;
use crate::printers::Registry;
use crate::render::Refusal;
use crate::{api, api_v2};

/// Browsers send it with every request to an address of this computer; no program does.
const SEC_FETCH_SITE: &str = "sec-fetch-site";
/// A browser's question whether a page of the internet may call an address of a private network
/// (this computer's own included), and the answer.
const ASK_PRIVATE_NETWORK: &str = "access-control-request-private-network";
const ALLOW_PRIVATE_NETWORK: HeaderName =
    HeaderName::from_static("access-control-allow-private-network");

pub(crate) async fn check(
    State(reg): State<Arc<Registry>>,
    request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    let path = request.uri().path();
    let v2 = path.starts_with("/v2/");
    // The routes that answer about a job answer so here too; it has no id of the caller's: the body
    // is not read.
    let job = ["/print", "/raw", "/test"]
        .iter()
        .any(|r| path.ends_with(r));
    let refuse = |r: Refusal| match (job, v2) {
        (true, true) => {
            api_v2::job_response(api::refused("-", reg.next_job_id(), r, started).into())
        }
        (true, false) => api::job_response(api::refused("-", reg.next_job_id(), r, started)),
        (false, true) => api_v2::error_response(api::refusal_status(r.code), r.code, r.text),
        (false, false) => api::error_response(api::refusal_status(r.code), r.code, r.text),
    };
    let page = match page(&reg.origins, request.method(), request.headers()) {
        Ok(page) => page,
        Err(r) => return refuse(r),
    };
    let wrong_type = match (request.method() == Method::POST, v2) {
        (true, true) => not_json(request.headers()),
        (true, false) => of_a_form(request.headers()),
        (false, _) => None,
    };
    let mut answer = if let Some(r) = wrong_type {
        refuse(r)
    } else if request.method() == Method::OPTIONS {
        preflight(request.headers())
    } else {
        next.run(request).await
    };
    if let Some(origin) = page {
        // Its own origin, also when any may call: the browser gives the answer to that page.
        let headers = answer.headers_mut();
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.append(VARY, HeaderValue::from_static("Origin"));
    }
    answer
}

/// The origin of the page the request comes from, if it comes from one that may call; `None`: from a
/// program, or from a person who typed the address into a browser.
///
/// A browser sends `Origin` with every POST, whatever the page calls the address, and with every
/// request to another site whose answer the page would read; `Sec-Fetch-Site` also with one that has
/// no `Origin`; and `OPTIONS` to ask whether a page may send a request.
fn page(
    allowed: &Origins,
    method: &Method,
    headers: &HeaderMap,
) -> Result<Option<HeaderValue>, Refusal> {
    let refused = |text: String| Err(Refusal::new(reason::BROWSER_REQUEST, text));
    let mut origins = headers.get_all(ORIGIN).iter();
    if let Some(origin) = origins.next() {
        let known = origin.to_str().is_ok_and(|o| allowed.allow(o));
        return if known && origins.next().is_none() {
            Ok(Some(origin.clone()))
        } else {
            let shown: String = format!("{origin:?}").chars().take(300).collect();
            refused(format!(
                "a web page of the origin {shown} may not call this service: the settings' \
                 allowed_origins (or the flag --allow-origin) does not list it"
            ))
        };
    }
    if *method == Method::OPTIONS {
        return refused(
            "an OPTIONS request without the header Origin: only a browser sends one, for a web page"
                .into(),
        );
    }
    match headers.get(SEC_FETCH_SITE).map(HeaderValue::as_bytes) {
        None | Some(b"none" | b"same-origin") => Ok(None),
        Some(_) => refused(
            "the header Sec-Fetch-Site says that a web page of another site sent the request, and \
             there is no header Origin to know the page by"
                .into(),
        ),
    }
}

/// What a page that may call may send.
fn preflight(asked: &HeaderMap) -> Response {
    let mut answer = StatusCode::NO_CONTENT.into_response();
    let headers = answer.headers_mut();
    let fixed = HeaderValue::from_static;
    headers.insert(ACCESS_CONTROL_ALLOW_METHODS, fixed("GET, POST"));
    headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, fixed("Content-Type"));
    headers.insert(ACCESS_CONTROL_MAX_AGE, fixed("600"));
    if asked.get(ASK_PRIVATE_NETWORK).is_some_and(|v| v == "true") {
        headers.insert(ALLOW_PRIVATE_NETWORK, fixed("true"));
    }
    answer
}

/// The type a `Content-Type` names, without its parameters.
fn kind(given: &HeaderValue) -> Option<&str> {
    let whole = given.to_str().ok()?;
    whole.split(';').next().map(str::trim)
}

/// The types a form on a web page can send.
const FORM_TYPES: [&str; 3] = [
    "application/x-www-form-urlencoded",
    "multipart/form-data",
    "text/plain",
];

/// Version 1 takes a body whatever its type is said to be, as it always did — but for the types of
/// a form: any page can have one sent to this address without asking, and an old browser (Internet
/// Explorer 11, Firefox of its time) sends neither `Origin` nor `Sec-Fetch-Site` with it.
fn of_a_form(headers: &HeaderMap) -> Option<Refusal> {
    let mut kinds = headers.get_all(CONTENT_TYPE).iter().filter_map(kind);
    let form = kinds.find(|k| FORM_TYPES.iter().any(|f| k.eq_ignore_ascii_case(f)))?;
    let text = format!(
        "the header Content-Type is {form}, which a form on any web page can send: send \
         application/json"
    );
    Some(Refusal::new(reason::BROWSER_REQUEST, text))
}

fn not_json(headers: &HeaderMap) -> Option<Refusal> {
    let given = headers.get(CONTENT_TYPE);
    if given
        .and_then(kind)
        .is_some_and(|k| k.eq_ignore_ascii_case("application/json"))
    {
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
