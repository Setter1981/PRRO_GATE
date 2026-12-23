//! The routes: local HTTP + JSON (the contract is the `print-contract` crate).

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use print_contract::{
    reason, ErrorAnswer, InlinePrinter, Item, JobAnswer, Mode, Outcome, PrintRequest, PrinterList,
    PrinterRef, SkippedItem, SystemPrinterList, ITEM_KINDS, MAX_JOB_ID_CHARS, SCHEMA_VERSION,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::watch;

use crate::config::Target;
use crate::printers::{Accepted, JobStatus, NotAccepted, Printer, Registry};
use crate::render::{self, Refusal};

pub fn router(reg: Arc<Registry>) -> Router {
    Router::new()
        .route("/v1/print", post(print))
        .route("/v1/printers", get(list))
        .route("/v1/printers/:name/status", get(status))
        .route("/v1/printers/:name/test", post(test_sheet))
        .route("/v1/system/printers", get(system_printers))
        .with_state(reg)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitQuery {
    wait_ms: Option<u64>,
}

/// A caller's wait, clamped to the service's maximum; the maximum when none is given.
fn clamp_wait(reg: &Registry, wait_ms: Option<u64>) -> Duration {
    let max = reg.limits.max_wait;
    wait_ms.map_or(max, |ms| Duration::from_millis(ms).min(max))
}

fn http_status(a: &JobAnswer) -> StatusCode {
    match a.outcome {
        Outcome::Printed | Outcome::Queued => StatusCode::OK,
        Outcome::AcceptedNotFinished => StatusCode::ACCEPTED,
        Outcome::Failed => StatusCode::BAD_GATEWAY,
        Outcome::Refused => match a.reason_code.as_deref() {
            Some(reason::UNKNOWN_PRINTER) => StatusCode::NOT_FOUND,
            Some(reason::INLINE_PRINTER_OFF) => StatusCode::FORBIDDEN,
            Some(reason::QUEUE_FULL) | Some(reason::STOPPING) => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::BAD_REQUEST,
        },
    }
}

fn job_response(a: JobAnswer) -> Response {
    (http_status(&a), Json(a)).into_response()
}

fn error_response(status: StatusCode, code: &str, text: String) -> Response {
    let a = ErrorAnswer {
        schema_version: SCHEMA_VERSION,
        reason_code: code.to_string(),
        reason_text: text,
    };
    (status, Json(a)).into_response()
}

fn answer(outcome: Outcome, job_id: String) -> JobAnswer {
    JobAnswer {
        schema_version: SCHEMA_VERSION,
        outcome,
        reason_code: None,
        reason_text: None,
        job_id,
        item_index: None,
        character: None,
        skipped: Vec::new(),
        duplicate: false,
        pages: None,
        system_printer: None,
    }
}

/// A refusal, logged as the job's one line (never its text).
fn refused(printer: &str, job_id: String, r: Refusal, started: Instant) -> Response {
    tracing::info!(
        printer,
        job_id = %job_id,
        outcome = "refused",
        reason = r.code,
        bytes = 0u64,
        ms = started.elapsed().as_millis() as u64,
        "job"
    );
    let mut a = answer(Outcome::Refused, job_id);
    a.reason_code = Some(r.code.to_string());
    a.reason_text = Some(r.text);
    a.item_index = r.item_index;
    a.character = r.character.map(String::from);
    job_response(a)
}

fn bad(code: &'static str, text: impl Into<String>) -> Refusal {
    Refusal::new(code, text)
}

fn bad_item(code: &'static str, index: usize, text: impl Into<String>) -> Refusal {
    Refusal {
        code,
        text: format!("item {index}: {}", text.into()),
        item_index: Some(index),
        character: None,
    }
}

/// Read a print request. The checks go in this order, so the answer names the first real
/// problem: JSON, `schema_version`, each item's kind and fields, the printer description,
/// the rest.
fn parse(body: &[u8], allow_inline: bool) -> Result<PrintRequest, Refusal> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| bad(reason::BAD_REQUEST, format!("the body is not JSON: {e}")))?;
    let obj = value
        .as_object()
        .ok_or_else(|| bad(reason::BAD_REQUEST, "the body must be a JSON object"))?;
    match obj.get("schema_version") {
        Some(v) if v.as_u64() == Some(u64::from(SCHEMA_VERSION)) => {}
        Some(v) => {
            return Err(bad(
                reason::BAD_SCHEMA_VERSION,
                format!("schema_version must be {SCHEMA_VERSION}, got {v}"),
            ))
        }
        None => {
            return Err(bad(
                reason::BAD_SCHEMA_VERSION,
                format!("schema_version is missing (it must be {SCHEMA_VERSION})"),
            ))
        }
    }
    let items = obj
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| bad(reason::BAD_REQUEST, "items must be a list"))?;
    if items.is_empty() {
        return Err(bad(reason::BAD_REQUEST, "items is empty: nothing to print"));
    }
    let mut parsed = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let kind = item
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| bad_item(reason::BAD_ITEM, index, "an item needs a \"kind\""))?;
        if !ITEM_KINDS.contains(&kind) {
            return Err(bad_item(
                reason::UNKNOWN_ITEM,
                index,
                format!(
                    "unknown item kind {kind:?} (known: {})",
                    ITEM_KINDS.join(", ")
                ),
            ));
        }
        let item = serde_json::from_value::<Item>(item.clone())
            .map_err(|e| bad_item(reason::BAD_ITEM, index, format!("{kind}: {e}")))?;
        parsed.push(item);
    }
    match obj.get("printer") {
        Some(Value::String(_)) => {}
        Some(d @ Value::Object(_)) => {
            if !allow_inline {
                return Err(bad(
                    reason::INLINE_PRINTER_OFF,
                    "a printer described in the request is not allowed by the settings \
                     (allow_inline_printer = false); name a printer instead",
                ));
            }
            serde_json::from_value::<InlinePrinter>(d.clone())
                .map_err(|e| bad(reason::BAD_PRINTER, format!("printer: {e}")))?;
        }
        _ => {
            return Err(bad(
                reason::BAD_REQUEST,
                "printer must be a printer's name or a printer description",
            ))
        }
    }
    // The rest of the request; its items are the ones read one by one above.
    let mut head = value;
    head["items"] = Value::Array(Vec::new());
    let mut req: PrintRequest =
        serde_json::from_value(head).map_err(|e| bad(reason::BAD_REQUEST, e.to_string()))?;
    req.items = parsed;
    if let Some(id) = &req.job_id {
        let n = id.chars().count();
        if n == 0 || n > MAX_JOB_ID_CHARS || id.chars().any(char::is_control) {
            return Err(bad(
                reason::BAD_REQUEST,
                format!("job_id must be 1 to {MAX_JOB_ID_CHARS} characters, no control characters"),
            ));
        }
    }
    Ok(req)
}

/// The `job_id` of a body that could not be read whole, for the refusal's answer.
fn job_id_hint(body: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let id = v.get("job_id")?.as_str()?;
    let n = id.chars().count();
    (n > 0 && n <= MAX_JOB_ID_CHARS).then(|| id.to_string())
}

/// Answer an accepted job by the request's kind of waiting.
async fn follow(
    printer: &Printer,
    job_id: String,
    accepted: Accepted,
    mode: Mode,
    wait: Duration,
    skipped: Vec<SkippedItem>,
    started: Instant,
) -> Response {
    let Accepted {
        mut status,
        duplicate,
    } = accepted;
    // The outcome as known now; the pages of a drawn job once it was handed over.
    let now = |s: &JobStatus| -> (Outcome, Option<(String, String)>, Option<u32>) {
        match s {
            JobStatus::Pending => (Outcome::Queued, None, None),
            JobStatus::Printed(h) => (Outcome::Printed, None, h.pages()),
            JobStatus::Failed(e) => (
                Outcome::Failed,
                Some((e.code.to_string(), e.text.clone())),
                None,
            ),
        }
    };
    // A wait-mode answer about a job in a print queue of the system: what the queue shows.
    let mut queue_text = None;
    let (outcome, failure, pages) = match mode {
        Mode::Queue if !duplicate => (Outcome::Queued, None, None),
        Mode::Queue => now(&status.borrow()),
        Mode::Wait => {
            let deadline = tokio::time::Instant::now() + wait;
            match wait_final(&mut status, wait).await {
                Some(JobStatus::Printed(h)) => match h.queue_job() {
                    Some(job) => {
                        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                        let (outcome, text) = printer.follow(job, left).await;
                        tracing::debug!(printer = %printer.name, job_id = %job_id, queue_job = job.number, outcome = ?outcome, "followed in the print queue");
                        queue_text = text;
                        (outcome, None, h.pages())
                    }
                    None => (Outcome::Printed, None, h.pages()),
                },
                Some(s) => now(&s),
                None => (Outcome::AcceptedNotFinished, None, None),
            }
        }
    };
    // Where a job of an `@default` printer went; a new job in queue mode is answered before that
    // is known.
    let system_printer = match (mode, &*status.borrow()) {
        (Mode::Queue, _) if !duplicate => None,
        (_, JobStatus::Printed(h)) => h.system_printer().map(String::from),
        (_, JobStatus::Failed(e)) => e.system_printer.clone(),
        (_, JobStatus::Pending) => None,
    };
    if duplicate {
        tracing::info!(
            printer = %printer.name,
            job_id = %job_id,
            outcome = "duplicate",
            bytes = 0u64,
            ms = started.elapsed().as_millis() as u64,
            "job"
        );
    }
    let mut a = answer(outcome, job_id);
    if let Some((code, text)) = failure {
        a.reason_code = Some(code);
        a.reason_text = Some(text);
    }
    if queue_text.is_some() {
        a.reason_text = queue_text;
    }
    a.skipped = skipped;
    a.duplicate = duplicate;
    a.pages = pages;
    a.system_printer = system_printer;
    job_response(a)
}

/// The job's final status within `wait`; `None` when the wait ran out (or the job was dropped
/// by a stop).
async fn wait_final(status: &mut watch::Receiver<JobStatus>, wait: Duration) -> Option<JobStatus> {
    match tokio::time::timeout(wait, status.wait_for(JobStatus::is_final)).await {
        Ok(Ok(s)) => Some(s.clone()),
        Ok(Err(_)) | Err(_) => None,
    }
}

fn not_accepted(n: NotAccepted, printer: &Printer) -> Refusal {
    match n {
        NotAccepted::QueueFull => bad(
            reason::QUEUE_FULL,
            format!(
                "the queue of printer {:?} is full; try again later",
                printer.name
            ),
        ),
        NotAccepted::Stopping => bad(reason::STOPPING, "the service is stopping"),
    }
}

async fn print(State(reg): State<Arc<Registry>>, body: Result<Bytes, BytesRejection>) -> Response {
    let started = Instant::now();
    let body = match body {
        Ok(b) => b,
        Err(e) => {
            let r = bad(reason::BAD_REQUEST, e.body_text());
            return refused("-", reg.next_job_id(), r, started);
        }
    };
    let fallback_id = || job_id_hint(&body).unwrap_or_else(|| reg.next_job_id());
    if reg.is_stopping() {
        let r = bad(reason::STOPPING, "the service is stopping");
        return refused("-", fallback_id(), r, started);
    }
    let req = match parse(&body, reg.limits.allow_inline_printer) {
        Ok(req) => req,
        Err(r) => return refused("-", fallback_id(), r, started),
    };
    let from_caller = req.job_id.is_some();
    let job_id = req.job_id.clone().unwrap_or_else(|| reg.next_job_id());
    let (printer, caps) = match &req.printer {
        PrinterRef::Name(name) => match reg.find(name) {
            Some(p) => {
                let caps = p.caps.clone();
                (p, caps)
            }
            None => {
                let r = bad(
                    reason::UNKNOWN_PRINTER,
                    format!("no printer named {name:?}"),
                );
                return refused(name, job_id, r, started);
            }
        },
        PrinterRef::Inline(d) => match reg.inline(d) {
            Ok(x) => x,
            Err(r) => return refused("-", job_id, r, started),
        },
    };
    let prepared = match printer.prepare(&req.items, &caps) {
        Ok(r) => r,
        Err(r) => return refused(&printer.name, job_id, r, started),
    };
    let accepted = match printer.submit(&job_id, from_caller, prepared.payload) {
        Ok(a) => a,
        Err(n) => {
            let r = not_accepted(n, &printer);
            return refused(&printer.name, job_id, r, started);
        }
    };
    let wait = clamp_wait(&reg, req.wait_ms);
    follow(
        &printer,
        job_id,
        accepted,
        req.mode,
        wait,
        prepared.skipped,
        started,
    )
    .await
}

async fn list(State(reg): State<Arc<Registry>>) -> Json<PrinterList> {
    Json(PrinterList {
        schema_version: SCHEMA_VERSION,
        printers: reg.all().iter().map(|p| p.status()).collect(),
    })
}

async fn status(
    State(reg): State<Arc<Registry>>,
    Path(name): Path<String>,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> Response {
    let wait_ms = match query {
        Ok(Query(q)) => q.wait_ms,
        Err(e) => {
            return error_response(StatusCode::BAD_REQUEST, reason::BAD_REQUEST, e.body_text())
        }
    };
    let Some(printer) = reg.find(&name) else {
        return error_response(
            StatusCode::NOT_FOUND,
            reason::UNKNOWN_PRINTER,
            format!("no printer named {name:?}"),
        );
    };
    let wait = clamp_wait(&reg, wait_ms);
    Json(printer.look(wait).await).into_response()
}

async fn system_printers(
    State(reg): State<Arc<Registry>>,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> Response {
    let wait_ms = match query {
        Ok(Query(q)) => q.wait_ms,
        Err(e) => {
            return error_response(StatusCode::BAD_REQUEST, reason::BAD_REQUEST, e.body_text())
        }
    };
    let wait = clamp_wait(&reg, wait_ms);
    let (supported, printers) = match reg.system_printers(wait).await {
        Ok(None) => (false, Vec::new()),
        Ok(Some(list)) => (true, list),
        Err(e) => {
            let status = if e.code == reason::DEVICE_TIMEOUT {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_GATEWAY
            };
            return error_response(status, e.code, e.text);
        }
    };
    Json(SystemPrinterList {
        schema_version: SCHEMA_VERSION,
        supported,
        printers,
    })
    .into_response()
}

async fn test_sheet(
    State(reg): State<Arc<Registry>>,
    Path(name): Path<String>,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> Response {
    let started = Instant::now();
    let job_id = reg.next_job_id();
    let wait_ms = match query {
        Ok(Query(q)) => q.wait_ms,
        Err(e) => {
            return refused(
                &name,
                job_id,
                bad(reason::BAD_REQUEST, e.body_text()),
                started,
            )
        }
    };
    if reg.is_stopping() {
        return refused(
            &name,
            job_id,
            bad(reason::STOPPING, "the service is stopping"),
            started,
        );
    }
    let Some(printer) = reg.find(&name) else {
        let r = bad(
            reason::UNKNOWN_PRINTER,
            format!("no printer named {name:?}"),
        );
        return refused(&name, job_id, r, started);
    };
    let mut wait = clamp_wait(&reg, wait_ms);
    let items = match &printer.target {
        // The sheet tells what the driver says of its page: ask it now, within the wait.
        Target::WindowsDriver(d) => {
            let asked = Instant::now();
            let st = printer.look(wait).await;
            wait = wait.saturating_sub(asked.elapsed());
            let why = st
                .last_error
                .clone()
                .unwrap_or_else(|| "the driver did not answer in time".into());
            let page = match (&st.state, &st.page) {
                (print_contract::State::Ready, Some(p)) => Ok(p),
                _ => Err(why.as_str()),
            };
            // An `@default` printer's sheet says which Windows printer it is now.
            let mut d = d.clone();
            if let Some(name) = &st.system_printer {
                d.printer = format!("{} = {name}", d.printer);
            }
            crate::driver::test_sheet(&printer.name, &printer.caps, &d, page)
        }
        _ => render::test_sheet(&printer.name, printer.method, &printer.caps),
    };
    let prepared = match printer.prepare(&items, &printer.caps) {
        Ok(r) => r,
        Err(r) => return refused(&printer.name, job_id, r, started),
    };
    let accepted = match printer.submit(&job_id, false, prepared.payload) {
        Ok(a) => a,
        Err(n) => {
            let r = not_accepted(n, &printer);
            return refused(&printer.name, job_id, r, started);
        }
    };
    follow(
        &printer,
        job_id,
        accepted,
        Mode::Wait,
        wait,
        prepared.skipped,
        started,
    )
    .await
}
