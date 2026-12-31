//! The routes: HTTP + JSON (the contract is the `print-contract` crate). Here are the routes of
//! version 1 and what both versions share — reading a body, running a job, following it; the
//! routes of version 2 are in [`crate::api_v2`].

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::StatusCode;
use axum::middleware::from_fn_with_state;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use print_contract::{
    reason, v2, ErrorAnswer, InlinePrinter, Item, JobAnswer, Mode, Outcome, PrintRequest,
    PrinterList, PrinterRef, SkippedItem, SystemPrinter, SystemPrinterList, ITEM_KINDS,
    MAX_JOB_ID_CHARS, SCHEMA_VERSION,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::watch;

use crate::config::Target;
use crate::device::DeviceError;
use crate::fit::Notes;
use crate::printers::{
    Accepted, JobStatus, NotAccepted, Prepared, Printer, Registry, Repeats, Style,
};
use crate::render::{self, Refusal};

/// The longest body of a request, in bytes: a longer one is refused `bad_request`. A receipt has a
/// few kilobytes. The two routes of a font have their own (`print_contract::v2::label`).
pub const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

pub fn router(reg: Arc<Registry>) -> Router {
    Router::new()
        .route("/v1/print", post(print))
        .route("/v1/printers", get(list))
        .route("/v1/printers/:name/status", get(status))
        .route("/v1/printers/:name/test", post(test_sheet))
        .route("/v1/system/printers", get(system_printers))
        .merge(crate::api_v2::routes())
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        // Outside everything else, the paths and methods that are not there included.
        .layer(from_fn_with_state(reg.clone(), crate::caller::check))
        .with_state(reg)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WaitQuery {
    wait_ms: Option<u64>,
}

/// A caller's wait, clamped to the service's maximum; the maximum when none is given.
pub(crate) fn clamp_wait(reg: &Registry, wait_ms: Option<u64>) -> Duration {
    let max = reg.limits.max_wait;
    wait_ms.map_or(max, |ms| Duration::from_millis(ms).min(max))
}

pub(crate) fn http_status(a: &JobAnswer) -> StatusCode {
    match a.outcome {
        Outcome::Printed | Outcome::Queued => StatusCode::OK,
        Outcome::AcceptedNotFinished => StatusCode::ACCEPTED,
        Outcome::Failed => StatusCode::BAD_GATEWAY,
        Outcome::Refused => refusal_status(a.reason_code.as_deref().unwrap_or_default()),
    }
}

/// The HTTP status of a refusal, by its reason code (both versions' codes).
pub(crate) fn refusal_status(code: &str) -> StatusCode {
    match code {
        reason::UNKNOWN_PRINTER => StatusCode::NOT_FOUND,
        reason::BROWSER_REQUEST
        | reason::INLINE_PRINTER_OFF
        | v2::reason::DESCRIBED_PRINTER_OFF
        | v2::reason::RAW_DISABLED => StatusCode::FORBIDDEN,
        reason::QUEUE_FULL
        | reason::QUEUE_BYTES_FULL
        | reason::STOPPING
        | v2::reason::TOO_MANY_PRINTERS => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_REQUEST,
    }
}

pub(crate) fn job_response(a: JobAnswer) -> Response {
    (http_status(&a), Json(a)).into_response()
}

pub(crate) fn error_response(status: StatusCode, code: &str, text: String) -> Response {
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
pub(crate) fn refused(printer: &str, job_id: String, r: Refusal, started: Instant) -> JobAnswer {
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
    a
}

pub(crate) fn bad(code: &'static str, text: impl Into<String>) -> Refusal {
    Refusal::new(code, text)
}

fn bad_item(code: &'static str, index: usize, text: impl Into<String>) -> Refusal {
    Refusal::item(code, index, text)
}

/// The body of a request as a JSON object of the contract's version `schema`.
pub(crate) fn read_body(body: &[u8], schema: u32) -> Result<Value, Refusal> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| bad(reason::BAD_REQUEST, format!("the body is not JSON: {e}")))?;
    let obj = value
        .as_object()
        .ok_or_else(|| bad(reason::BAD_REQUEST, "the body must be a JSON object"))?;
    match obj.get("schema_version") {
        Some(v) if v.as_u64() == Some(u64::from(schema)) => Ok(value),
        Some(v) => Err(bad(
            reason::BAD_SCHEMA_VERSION,
            format!("schema_version must be {schema}, got {v}"),
        )),
        None => Err(bad(
            reason::BAD_SCHEMA_VERSION,
            format!("schema_version is missing (it must be {schema})"),
        )),
    }
}

/// A request's items, read one by one with `read` (it gets the item and its kind), so that a
/// refusal names the item. `kinds` are the kinds this version of the contract has.
pub(crate) fn read_items<T>(
    request: &Value,
    kinds: &[&str],
    read: impl Fn(&Value, &str) -> Result<T, Refusal>,
) -> Result<Vec<T>, Refusal> {
    let items = request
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
        if !kinds.contains(&kind) {
            return Err(bad_item(
                reason::UNKNOWN_ITEM,
                index,
                format!("unknown item kind {kind:?} (known: {})", kinds.join(", ")),
            ));
        }
        parsed.push(read(item, kind).map_err(|r| bad_item(r.code, index, r.text))?);
    }
    Ok(parsed)
}

pub(crate) fn check_job_id(job_id: Option<&str>) -> Result<(), Refusal> {
    if let Some(id) = job_id {
        let n = id.chars().count();
        if n == 0 || n > MAX_JOB_ID_CHARS || id.chars().any(char::is_control) {
            return Err(bad(
                reason::BAD_REQUEST,
                format!("job_id must be 1 to {MAX_JOB_ID_CHARS} characters, no control characters"),
            ));
        }
    }
    Ok(())
}

/// Read a print request. The checks go in this order, so the answer names the first real
/// problem: JSON, `schema_version`, each item's kind and fields, the printer description,
/// the rest.
fn parse(body: &[u8], allow_inline: bool) -> Result<PrintRequest, Refusal> {
    let value = read_body(body, SCHEMA_VERSION)?;
    let parsed = read_items(&value, ITEM_KINDS, |item, kind| {
        serde_json::from_value::<Item>(item.clone())
            .map_err(|e| bad(reason::BAD_ITEM, format!("{kind}: {e}")))
    })?;
    match value.get("printer") {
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
    check_job_id(req.job_id.as_deref())?;
    Ok(req)
}

/// The `job_id` of a body that could not be read whole, for the refusal's answer.
fn job_id_hint(body: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let id = v.get("job_id")?.as_str()?;
    let n = id.chars().count();
    (n > 0 && n <= MAX_JOB_ID_CHARS).then(|| id.to_string())
}

/// What a job came to: the answer both versions share, and what only version 2 says.
pub(crate) struct Answered {
    pub answer: JobAnswer,
    /// [`Accepted::reused`].
    pub reused: bool,
    pub notes: Notes,
    /// The printer was not ready and got nothing; `answer`, which has no such outcome, says that it
    /// failed.
    pub not_ready: Option<v2::Status>,
    /// What was seen of the job in a Windows queue; `None` for a version 1 request too.
    pub queue: Option<v2::QueueSeen>,
    /// [`Refusal::record_index`].
    pub record_index: Option<usize>,
}

/// A job that was not accepted.
impl From<JobAnswer> for Answered {
    fn from(answer: JobAnswer) -> Answered {
        Answered {
            answer,
            reused: false,
            notes: Notes::default(),
            not_ready: None,
            queue: None,
            record_index: None,
        }
    }
}

/// Version 1 has no reason code of its own for a job that a version 2 request had deleted from its
/// Windows queue: the caller is told that the job failed, and why in words.
const DELETED_IN_VERSION_1: &str = reason::DEVICE_CONNECT;

/// How a request waits for its job.
struct Waits {
    mode: Mode,
    wait: Duration,
    /// [`Style::stuck`].
    stuck: Option<v2::StuckJob>,
}

/// Answer an accepted job by the request's kind of waiting.
async fn follow(
    printer: &Printer,
    job_id: String,
    accepted: Accepted,
    waits: Waits,
    skipped: Vec<SkippedItem>,
    started: Instant,
) -> Answered {
    let Accepted {
        mut status,
        duplicate,
        reused,
        notes,
    } = accepted;
    let Waits { mode, wait, stuck } = waits;
    // The job was handed to a Windows queue, and the service deleted it there.
    let deleted = |s: &JobStatus| match s {
        JobStatus::Printed(h) => h.queue_job()?.fate.cancelled(),
        _ => None,
    };
    // The outcome as known now; the pages of a drawn job once it was handed over.
    let now = |s: &JobStatus| -> (Outcome, Option<(&'static str, String)>, Option<u32>) {
        match s {
            JobStatus::Pending => (Outcome::Queued, None, None),
            JobStatus::Printed(h) => match deleted(s) {
                Some(w) => {
                    let code = w.code.filter(|_| stuck.is_some());
                    let code = code.unwrap_or(DELETED_IN_VERSION_1);
                    let text = w.text.clone().unwrap_or_default();
                    (w.outcome(), Some((code, text)), h.pages())
                }
                None => (Outcome::Printed, None, h.pages()),
            },
            JobStatus::Failed(e) => (Outcome::Failed, Some((e.code, e.text.clone())), None),
            // Version 1 sees one only as the repeat of a version 2 job that had not ended yet.
            JobStatus::NotReady(_, text) => (
                Outcome::Failed,
                Some((reason::DEVICE_CONNECT, text.clone())),
                None,
            ),
        }
    };
    // A wait-mode answer about a job in a print queue of the system: what the queue shows.
    let mut queue_text = None;
    let mut queue = None;
    let (outcome, failure, pages) = match mode {
        Mode::Queue if !duplicate => (Outcome::Queued, None, None),
        Mode::Queue => {
            queue = deleted(&status.borrow()).map(|w| w.queue);
            now(&status.borrow())
        }
        Mode::Wait => {
            let deadline = tokio::time::Instant::now() + wait;
            match wait_final(&mut status, wait).await {
                Some(JobStatus::Printed(h)) => match h.queue_job() {
                    Some(job) => {
                        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                        let (outcome, code, text) = match stuck {
                            Some(stuck) => {
                                let w = printer.watch(job, left, stuck).await;
                                queue = Some(w.queue);
                                (w.outcome(), w.code, w.text)
                            }
                            None => {
                                let (outcome, text) = printer.follow(job, left).await;
                                let failed = outcome == Outcome::Failed;
                                (outcome, failed.then_some(DELETED_IN_VERSION_1), text)
                            }
                        };
                        tracing::debug!(printer = %printer.name, job_id = %job_id, queue_job = job.number, outcome = ?outcome, "followed in the print queue");
                        let failure = code.map(|code| (code, text.clone().unwrap_or_default()));
                        queue_text = text;
                        (outcome, failure, h.pages())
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
        (_, JobStatus::Pending | JobStatus::NotReady(..)) => None,
    };
    let not_ready = match &*status.borrow() {
        JobStatus::NotReady(s, _) if outcome == Outcome::Failed => Some(s.clone()),
        _ => None,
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
        a.reason_code = Some(code.to_string());
        a.reason_text = Some(text);
    }
    if queue_text.is_some() {
        a.reason_text = queue_text;
    }
    a.skipped = skipped;
    a.duplicate = duplicate;
    a.pages = pages;
    a.system_printer = system_printer;
    Answered {
        answer: a,
        reused,
        notes,
        not_ready,
        queue,
        record_index: None,
    }
}

/// What a job puts on paper.
pub(crate) enum What<'a> {
    Items(&'a [v2::Item]),
    /// The printer's bytes, made by the caller.
    Raw(Vec<u8>),
    /// The bytes of a label, and what was replaced in it; or those of a font for a label printer, which
    /// has a time of its own.
    Label(Vec<u8>, Notes, Option<Duration>),
}

/// One job for a printer, as a request asks for it.
pub(crate) struct Order<'a> {
    pub what: What<'a>,
    pub style: &'a Style,
    pub job_id: String,
    /// By the rule of the version the request came through.
    pub repeats: Repeats,
    pub mode: Mode,
    pub wait: Duration,
    pub started: Instant,
}

/// Lay the job out (a raw one and a label are ready), queue it, and answer by the request's kind of
/// waiting.
pub(crate) async fn run(printer: &Printer, order: Order<'_>) -> Answered {
    let Order {
        what,
        style,
        job_id,
        repeats,
        mode,
        wait,
        started,
    } = order;
    let prepared = match what {
        What::Items(items) => printer.prepare(items, style),
        What::Raw(bytes) => Ok(Prepared::raw(bytes, style.line, None)),
        What::Label(bytes, notes, within) => Ok(Prepared {
            notes,
            ..Prepared::raw(bytes, style.line, within)
        }),
    };
    let looks_first = style.ask.before_job && printer.has_a_windows_queue();
    let Prepared {
        payload,
        mark,
        skipped,
        notes,
    } = match prepared {
        Ok(r) if looks_first => r.if_the_queue_is_ready(),
        Ok(r) => r,
        Err(r) => return refused(&printer.name, job_id, r, started).into(),
    };
    let accepted = match printer.submit(&job_id, repeats, mark, payload, notes) {
        Ok(a) => a,
        Err(n) => {
            let r = not_accepted(n, printer);
            return refused(&printer.name, job_id, r, started).into();
        }
    };
    let waits = Waits {
        mode,
        wait,
        stuck: style.stuck,
    };
    follow(printer, job_id, accepted, waits, skipped, started).await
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
        NotAccepted::TooManyBytes => bad(
            reason::QUEUE_BYTES_FULL,
            "with this job the queued jobs of all printers would have more bytes than the service \
             keeps (max_queued_bytes); try again later",
        ),
        NotAccepted::Stopping => bad(reason::STOPPING, "the service is stopping"),
    }
}

/// The request of a job, read with `parse`; else its refusal (a stopping service refuses every
/// one), with the `job_id` of the body when it has one.
pub(crate) fn read_request<T>(
    reg: &Registry,
    body: Result<Bytes, BytesRejection>,
    started: Instant,
    parse: impl FnOnce(&[u8]) -> Result<T, Refusal>,
) -> Result<T, Box<JobAnswer>> {
    let refused = |job_id, r| Box::new(refused("-", job_id, r, started));
    let body = match body {
        Ok(b) => b,
        Err(e) => {
            let r = bad(reason::BAD_REQUEST, e.body_text());
            return Err(refused(reg.next_job_id(), r));
        }
    };
    let read = if reg.is_stopping() {
        Err(bad(reason::STOPPING, "the service is stopping"))
    } else {
        parse(&body)
    };
    read.map_err(|r| {
        let id = job_id_hint(&body).unwrap_or_else(|| reg.next_job_id());
        refused(id, r)
    })
}

async fn print(State(reg): State<Arc<Registry>>, body: Result<Bytes, BytesRejection>) -> Response {
    job_response(print_named(&reg, body).await)
}

async fn print_named(reg: &Registry, body: Result<Bytes, BytesRejection>) -> JobAnswer {
    let started = Instant::now();
    let allow_inline = reg.limits.allow_inline_printer;
    let req = match read_request(reg, body, started, |b| parse(b, allow_inline)) {
        Ok(req) => req,
        Err(answer) => return *answer,
    };
    let repeats = match req.job_id {
        Some(_) => Repeats::ById,
        None => Repeats::Never,
    };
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
    let items: Vec<v2::Item> = req.items.into_iter().map(v2::Item::from).collect();
    let order = Order {
        what: What::Items(&items),
        style: &Style::from(caps),
        job_id,
        repeats,
        mode: req.mode,
        wait: clamp_wait(reg, req.wait_ms),
        started,
    };
    run(&printer, order).await.answer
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

/// Why a list of the operating system's was not given: the HTTP status, reason code and text.
pub(crate) type NoList = (StatusCode, &'static str, String);

/// The wait of a request for a list.
pub(crate) fn list_wait(
    reg: &Registry,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> Result<Duration, NoList> {
    match query {
        Ok(Query(q)) => Ok(clamp_wait(reg, q.wait_ms)),
        Err(e) => Err((StatusCode::BAD_REQUEST, reason::BAD_REQUEST, e.body_text())),
    }
}

/// The operating system did not give a list.
pub(crate) fn no_list(e: DeviceError) -> NoList {
    let status = if e.code == reason::DEVICE_TIMEOUT {
        StatusCode::GATEWAY_TIMEOUT
    } else {
        StatusCode::BAD_GATEWAY
    };
    (status, e.code, e.text)
}

/// The printers the operating system knows (`None`: this build has no such list).
pub(crate) async fn system_list(
    reg: &Registry,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> Result<Option<Vec<SystemPrinter>>, NoList> {
    let wait = list_wait(reg, query)?;
    reg.system_printers(wait).await.map_err(no_list)
}

async fn system_printers(
    State(reg): State<Arc<Registry>>,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> Response {
    match system_list(&reg, query).await {
        Ok(list) => Json(SystemPrinterList {
            schema_version: SCHEMA_VERSION,
            supported: list.is_some(),
            printers: list.unwrap_or_default(),
        })
        .into_response(),
        Err((status, code, text)) => error_response(status, code, text),
    }
}

async fn test_sheet(
    State(reg): State<Arc<Registry>>,
    Path(name): Path<String>,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> Response {
    job_response(test_named(&reg, name, query).await)
}

async fn test_named(
    reg: &Registry,
    name: String,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> JobAnswer {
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
    let style = Style::from(printer.caps.clone());
    let sheet = Sheet {
        name: printer.v1_name(),
        target: &printer.target,
        style: &style,
        sample: false,
    };
    let wait = clamp_wait(reg, wait_ms);
    let done = print_sheet(&printer, sheet, job_id, wait, started).await;
    done.answer
}

/// What a test sheet is about: the name on it, the printer's settings and how it is laid out.
pub(crate) struct Sheet<'a> {
    pub name: &'a str,
    pub target: &'a Target,
    pub style: &'a Style,
    /// Whether [`render::sample`] is on it, and the code pages after it (version 2).
    pub sample: bool,
}

/// Print the test sheet and wait for it.
pub(crate) async fn print_sheet(
    printer: &Printer,
    sheet: Sheet<'_>,
    job_id: String,
    mut wait: Duration,
    started: Instant,
) -> Answered {
    let Sheet {
        name,
        target,
        style,
        sample,
    } = sheet;
    let mut items = match target {
        // The sheet tells what the driver says of its page: ask it now, within the wait.
        Target::WindowsDriver(d) => {
            let asked = Instant::now();
            let (st, looked) = printer.look_with(Some(style), wait).await;
            wait = wait.saturating_sub(asked.elapsed());
            let why = st
                .last_error
                .clone()
                .unwrap_or_else(|| "the driver did not answer in time".into());
            let page = looked.page.as_ref().ok_or(why.as_str());
            // An `@default` printer's sheet says which Windows printer it is now.
            let mut d = d.clone();
            if let Some(now) = &st.system_printer {
                d.printer = format!("{} = {now}", d.printer);
            }
            crate::driver::test_sheet(name, &style.caps, &d, page)
        }
        _ => render::test_sheet(name, printer.method, &style.caps),
    };
    let mut style = style.clone();
    if sample {
        // Before the QR, the feed and the cut that end the sheet.
        let is_text = |i: &Item| matches!(i, Item::Text { .. } | Item::Pair { .. });
        let at = items.iter().rposition(is_text).map_or(0, |i| i + 1);
        items.insert(at, render::sample());
        if !matches!(target, Target::WindowsDriver(_)) {
            style.frame.code_pages_before = Some(at + 1);
        }
    }
    let items: Vec<v2::Item> = items.into_iter().map(v2::Item::from).collect();
    let order = Order {
        what: What::Items(&items),
        style: &style,
        job_id,
        repeats: Repeats::Never,
        mode: Mode::Wait,
        wait,
        started,
    };
    run(printer, order).await
}
