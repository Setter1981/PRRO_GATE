//! The routes of version 2 (`print_contract::v2`): the printer is described in the request.
//!
//! A job is run by the same functions as a version 1 job ([`crate::api`]); what is here is
//! reading a version 2 request, finding the printer it describes, and writing the answers in
//! their version 2 form.

use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::prelude::{Engine, BASE64_STANDARD};
use print_contract::v2::label::{
    Font, FontRequest, Label, LabelPreview, LabelProfile, LabelRequest, Record, Stock,
    TestLabelRequest, ITEM_KINDS, MAX_FONT_BODY_BYTES,
};
use print_contract::v2::{self, reason, SCHEMA_VERSION};
use serde_json::Value;

use crate::api::{
    bad, check_job_id, clamp_wait, http_status, list_wait, no_list, print_sheet, read_body,
    read_items, read_request, refusal_status, refused, run, system_list, Answered, Order, Sheet,
    WaitQuery, What,
};
use crate::described::{self, Checked, Described};
use crate::fit;
use crate::label;
use crate::label_font;
use crate::label_printers::add_the_stock;
use crate::picture::Way;
use crate::preview::lines;
use crate::printers::{wire_capabilities, InUse, Limits, Registry, Repeats, Style};
use crate::render::Refusal;
use crate::substitute::Substituted;
use crate::table;

pub(crate) fn routes() -> Router<Arc<Registry>> {
    let a_font = || DefaultBodyLimit::max(MAX_FONT_BODY_BYTES);
    Router::new()
        .route("/v2/print", post(print))
        .route("/v2/raw", post(raw))
        .route("/v2/label", post(print_label))
        .route("/v2/label/preview", post(preview_label))
        .route("/v2/label/test", post(print_test_label))
        .route("/v2/label/test/preview", post(preview_test_label))
        // The inner of two limits is the one that holds: these two bring a file.
        .route("/v2/label/font", post(send_font).layer(a_font()))
        .route("/v2/label/font/preview", post(preview_font).layer(a_font()))
        .route("/v2/preview", post(preview))
        .route("/v2/look", post(look))
        .route("/v2/test", post(test_sheet))
        .route("/v2/about", get(about))
        .route("/v2/printers", get(printers))
        .route("/v2/system/printers", get(system_printers))
        .route("/v2/system/serial", get(system_serial))
        .route("/v2/system/usb", get(system_usb))
}

// ── the answers in their version 2 form ──────────────────────────────────────

fn outcome(o: print_contract::Outcome) -> v2::Outcome {
    match o {
        print_contract::Outcome::Printed => v2::Outcome::Printed,
        print_contract::Outcome::Queued => v2::Outcome::Queued,
        print_contract::Outcome::AcceptedNotFinished => v2::Outcome::AcceptedNotFinished,
        print_contract::Outcome::Refused => v2::Outcome::Refused,
        print_contract::Outcome::Failed => v2::Outcome::Failed,
    }
}

fn substituted(s: &Substituted) -> Option<v2::Substituted> {
    let named: Vec<String> = s.characters.iter().map(char::to_string).collect();
    (s.count > 0).then(|| v2::Substituted {
        count: s.count,
        characters: named.join(" "),
    })
}

/// A count that is left out when there is nothing to count.
fn some(count: usize) -> Option<usize> {
    (count > 0).then_some(count)
}

fn skipped(items: Vec<print_contract::SkippedItem>) -> Vec<v2::SkippedItem> {
    let named = items.into_iter().map(|s| v2::SkippedItem {
        index: s.index,
        kind: s.kind,
    });
    named.collect()
}

pub(crate) fn job_response(done: Answered) -> Response {
    let Answered {
        answer: a,
        reused,
        notes,
        not_ready,
        queue,
        record_index,
    } = done;
    let (status, outcome, reason_code) = match not_ready {
        Some(_) => (StatusCode::SERVICE_UNAVAILABLE, v2::Outcome::NotReady, None),
        None => (http_status(&a), outcome(a.outcome), a.reason_code),
    };
    let answer = v2::JobAnswer {
        schema_version: SCHEMA_VERSION,
        outcome,
        reason_code,
        reason_text: a.reason_text,
        job_id: a.job_id,
        item_index: a.item_index,
        record_index,
        character: a.character,
        skipped: skipped(a.skipped),
        duplicate: a.duplicate,
        job_id_reused: reused,
        pages: a.pages,
        system_printer: a.system_printer,
        substituted: substituted(&notes.substituted),
        texts_cut: some(notes.texts_cut),
        qr_size_used: notes.qr_size_used,
        qr_as_text: notes.qr_as_text,
        barcode_as_text: notes.barcode_as_text,
        beep_unsupported: notes.beep_unsupported,
        text_scale_lowered: notes.text_scale_lowered,
        image_skipped: notes.image_skipped,
        logo_skipped: notes.logo_skipped,
        status: not_ready,
        queue,
    };
    (status, Json(answer)).into_response()
}

pub(crate) fn error_response(status: StatusCode, code: &str, text: String) -> Response {
    let answer = v2::ErrorAnswer {
        schema_version: SCHEMA_VERSION,
        reason_code: code.to_string(),
        reason_text: text,
    };
    (status, Json(answer)).into_response()
}

fn state(s: print_contract::State) -> v2::State {
    match s {
        print_contract::State::Ready => v2::State::Ready,
        print_contract::State::Unreachable => v2::State::Unreachable,
        print_contract::State::Unknown => v2::State::Unknown,
    }
}

fn capabilities(d: &Described) -> v2::Capabilities {
    let caps = &d.style.caps;
    let mut c = of_version_1(wire_capabilities(d.method, caps));
    c.qr = match (c.qr, caps.picture) {
        (v2::QrDrawing::Native, Some(Way::Raster)) => v2::QrDrawing::Raster,
        (v2::QrDrawing::Native, Some(Way::BitImage)) => v2::QrDrawing::BitImage,
        (qr, _) => qr,
    };
    c.print_area_dots = Some(caps.print_area_dots.unwrap_or(0));
    c
}

/// The capabilities version 1 tells of, and no more.
fn of_version_1(c: print_contract::Capabilities) -> v2::Capabilities {
    v2::Capabilities {
        base: match c.base {
            print_contract::Base::Mm58 => v2::PaperBase::Mm58,
            print_contract::Base::Mm80 => v2::PaperBase::Mm80,
        },
        chars_per_line: c.chars_per_line,
        code_page: c.code_page,
        code_page_number: c.code_page_number,
        cut: match c.cut {
            print_contract::Cut::None => v2::Cutter::None,
            print_contract::Cut::Partial => v2::Cutter::Partial,
            print_contract::Cut::Full => v2::Cutter::Full,
        },
        qr: match c.qr {
            print_contract::Qr::None => v2::QrDrawing::None,
            print_contract::Qr::Native => v2::QrDrawing::Native,
        },
        drawer: c.drawer,
        print_area_dots: None,
    }
}

fn page(p: print_contract::DriverPage) -> v2::DriverPage {
    v2::DriverPage {
        printable_width_px: p.printable_width_px,
        printable_height_px: p.printable_height_px,
        printable_width_mm: p.printable_width_mm,
        dpi_x: p.dpi_x,
        dpi_y: p.dpi_y,
        cell_width_px: p.cell_width_px,
        cell_height_px: p.cell_height_px,
        font: p.font,
        font_height_px: p.font_height_px,
    }
}

// ── the requests ─────────────────────────────────────────────────────────────

/// Refused, unless the settings let a request describe a printer.
fn may_describe(reg: &Registry) -> Result<(), Refusal> {
    if !reg.limits.allow_described_printer {
        return Err(bad(
            reason::DESCRIBED_PRINTER_OFF,
            "a printer described in the request is not allowed by the settings \
             (allow_described_printer = false): only the printers the settings name can be \
             printed to (version 1, and labels)",
        ));
    }
    Ok(())
}

/// The printer of a label: one the settings name, with its stock, or one the request describes.
fn label_printer_of<'r>(
    reg: &'r Registry,
    request: &Value,
) -> Result<(Checked, LabelProfile, Option<&'r Stock>), Refusal> {
    let printer = request.get("printer");
    let Some(name) = printer.and_then(Value::as_str) else {
        may_describe(reg)?;
        let (printer, profile) = described::of_a_label(printer, reg.host())?;
        return Ok((printer, profile, None));
    };
    let Some(named) = reg.label_printers.iter().find(|p| p.name == name) else {
        let text = format!("no label printer named {name:?}");
        return Err(bad(reason::UNKNOWN_PRINTER, text));
    };
    let mut printer = described::check_label_printer(&named.printer, reg.host(), "")?;
    printer.by_the_settings = true;
    let profile = named.printer.label_profile.clone();
    Ok((printer, profile, Some(&named.stock)))
}

/// The printer a request describes.
fn printer_of(reg: &Registry, request: &Value) -> Result<Checked, Refusal> {
    may_describe(reg)?;
    let printer = described::read(request.get("printer"))?;
    described::describe(&printer, reg.host(), &reg.fonts)
}

fn raw_disabled() -> Refusal {
    bad(
        reason::RAW_DISABLED,
        "raw jobs are not allowed by the settings (allow_raw = false, or the flag --no-raw)",
    )
}

/// Read a raw job: its request, its bytes and its printer.
fn parse_raw(reg: &Registry, body: &[u8]) -> Result<(v2::RawRequest, Vec<u8>, Checked), Refusal> {
    let request = read_body(body, SCHEMA_VERSION)?;
    if !reg.limits.allow_raw {
        return Err(raw_disabled());
    }
    may_describe(reg)?;
    let printer = described::of_a_raw_job(request.get("connection"), reg.host())?;
    let head: v2::RawRequest = described::read_object(&request, "", None, reason::BAD_REQUEST)?;
    check_job_id(head.job_id.as_deref())?;
    let bytes = raw_bytes(&head.data).map_err(|e| bad(reason::BAD_REQUEST, e))?;
    Ok((head, bytes, printer))
}

/// The bytes of a raw job's `data`.
fn raw_bytes(data: &str) -> Result<Vec<u8>, String> {
    let max = v2::MAX_RAW_BYTES;
    let bytes = BASE64_STANDARD
        .decode(data)
        .map_err(|e| format!("data is not base64: {e}"))?;
    match bytes.len() {
        0 => Err("data is empty: nothing to print".into()),
        n if n > max => Err(format!("data has {n} bytes, more than {max}")),
        _ => Ok(bytes),
    }
}

/// What a request asks of a label printer, read and made ready.
struct LabelJob {
    job_id: Option<String>,
    mode: print_contract::Mode,
    wait_ms: Option<u64>,
    ready: label::Ready,
    /// The time the printer may take over it; `None`: the time of any job (`write_timeout_ms`).
    within: Option<Duration>,
    printer: Checked,
}

/// Read the request of a label and make the label's bytes. The checks go in the order of
/// [`parse_print`]'s, and what the sizes of the label decide comes last.
fn parse_label(reg: &Registry, body: &[u8]) -> Result<LabelJob, Refusal> {
    let mut request = read_body(body, SCHEMA_VERSION)?;
    let Some(asked) = request.get("label").filter(|label| label.is_object()) else {
        return Err(bad(
            reason::BAD_REQUEST,
            "label must be a label: {\"width_mm\": …, \"height_mm\": …, \"items\": […]}",
        ));
    };
    let code = reason::BAD_REQUEST;
    let items = read_items(asked, ITEM_KINDS, |item, kind| {
        described::read_object(item, kind, Some("kind"), code)
    })?;
    // What is no list is left for the reading of the label.
    let records = asked.get("records").and_then(Value::as_array);
    let records = records.map(|list| read_records(list));
    let records = records.transpose()?;
    let (printer, profile, stock) = label_printer_of(reg, &request)?;
    if let (Some(stock), Some(asked)) = (stock, request["label"].as_object_mut()) {
        add_the_stock(asked, stock);
    }
    // The rest of the request, as of a print.
    request["label"]["items"] = Value::Array(Vec::new());
    if records.is_some() {
        request["label"]["records"] = Value::Null;
    }
    described::read_object::<Label>(&request["label"], "label", None, code)?;
    let mut head: LabelRequest = described::read_object(&request, "", None, code)?;
    head.label.items = items;
    head.label.records = records;
    check_job_id(head.job_id.as_deref())?;
    let Limits {
        write_timeout,
        label_time,
        ..
    } = reg.limits;
    let records = head.label.records.as_deref();
    Ok(LabelJob {
        ready: label::ready(&head.label, &profile, &reg.fonts)?,
        within: records.map(|r| label::time_of_a_batch(r, write_timeout, label_time)),
        job_id: head.job_id,
        mode: head.mode,
        wait_ms: head.wait_ms,
        printer,
    })
}

/// Read the request of a test label and make its bytes.
fn parse_test_label(reg: &Registry, body: &[u8]) -> Result<LabelJob, Refusal> {
    let mut request = read_body(body, SCHEMA_VERSION)?;
    let (printer, profile, stock) = label_printer_of(reg, &request)?;
    // What is there and is no label is left for the reading of it.
    let asked = &mut request["label"];
    if asked.is_null() {
        *asked = Value::Object(serde_json::Map::new());
    }
    if let (Some(stock), Some(asked)) = (stock, asked.as_object_mut()) {
        add_the_stock(asked, stock);
    }
    let code = reason::BAD_REQUEST;
    let stock: Stock = described::read_object(asked, "label", None, code)?;
    let head: TestLabelRequest = described::read_object(&request, "", None, code)?;
    check_job_id(head.job_id.as_deref())?;
    Ok(LabelJob {
        ready: label::ready_test(stock, &profile, &head.fonts.unwrap_or_default())?,
        within: None,
        job_id: head.job_id,
        mode: head.mode,
        wait_ms: head.wait_ms,
        printer,
    })
}

/// The records of a batch, read one by one, so that a refusal names the record.
fn read_records(list: &[Value]) -> Result<Vec<Record>, Refusal> {
    label::check_number_of_records(list.len())?;
    let read = list.iter().enumerate().map(|(n, record)| {
        let read = described::read_object(record, "", None, reason::BAD_REQUEST);
        read.map_err(|r| r.in_record(n))
    });
    read.collect()
}

/// Read the request of a font for a label printer's memory. Its file is the caller's bytes, as a raw
/// job is, so the settings that leave those out leave it out too.
fn parse_font(reg: &Registry, body: &[u8]) -> Result<LabelJob, Refusal> {
    let mut request = read_body(body, SCHEMA_VERSION)?;
    if !reg.limits.allow_raw {
        return Err(raw_disabled());
    }
    let code = reason::BAD_REQUEST;
    let Some(asked) = request.get("font").filter(|font| font.is_object()) else {
        return Err(bad(
            code,
            "font must be a font: {\"action\": \"load\", \"name\": …, \"data\": …}",
        ));
    };
    let font: Font = described::read_object(asked, "font", None, code)?;
    let (printer, profile, _) = label_printer_of(reg, &request)?;
    // The rest of the request, without the megabytes that are read already.
    request["font"]["data"] = Value::Null;
    let head: FontRequest = described::read_object(&request, "", None, code)?;
    check_job_id(head.job_id.as_deref())?;
    let ready = label_font::ready(&font, &profile)?;
    let within = reg.limits.font_write_timeout;
    if let Some(baud) = printer.baud() {
        label_font::in_time(ready.bytes().len(), baud, within)?;
    }
    Ok(LabelJob {
        ready,
        within: Some(within),
        job_id: head.job_id,
        mode: head.mode,
        wait_ms: head.wait_ms,
        printer,
    })
}

/// Read a print request. The checks go in this order, so the answer names the first real
/// problem: JSON, `schema_version`, each item, the printer's description, the rest.
fn parse_print(reg: &Registry, body: &[u8]) -> Result<(v2::PrintRequest, Checked), Refusal> {
    let mut request = read_body(body, SCHEMA_VERSION)?;
    let items = read_items(&request, v2::ITEM_KINDS, read_item)?;
    let mut printer = printer_of(reg, &request)?;
    // The rest of the request; its items are the ones read one by one above.
    request["items"] = Value::Array(Vec::new());
    let mut head: v2::PrintRequest =
        described::read_object(&request, "", None, reason::BAD_REQUEST)?;
    head.items = items;
    check_job_id(head.job_id.as_deref())?;
    printer.frame.beep = head.beep;
    Ok((head, printer))
}

/// One item. What version 2 has more and no printer could print is the caller's mistake
/// (`bad_request`).
fn read_item(item: &Value, kind: &str) -> Result<v2::Item, Refusal> {
    let code = match kind {
        "barcode" | "table" | "image" | "logo" => reason::BAD_REQUEST,
        _ => reason::BAD_ITEM,
    };
    if kind == "table" {
        check_parts(item)?;
    }
    let item = described::read_object(item, kind, Some("kind"), code)?;
    check_item(&item).map_err(|text| bad(reason::BAD_REQUEST, text))?;
    Ok(item)
}

/// Each column and cell of a table read by itself, so that the text says which one is wrong.
fn check_parts(table: &Value) -> Result<(), Refusal> {
    let code = reason::BAD_REQUEST;
    let list = |key: &str| {
        let list = table.get(key).and_then(Value::as_array);
        list.into_iter().flatten().enumerate()
    };
    for (i, column) in list("columns") {
        described::read_object::<v2::Column>(column, &format!("table.columns[{i}]"), None, code)?;
    }
    for (i, row) in list("rows") {
        let at = format!("table.rows[{i}]");
        let Some(cells) = row.as_array() else {
            return Err(bad(code, format!("{at}: it must be a list of cells")));
        };
        for (k, cell) in cells.iter().enumerate() {
            described::read_object::<v2::Cell>(cell, &format!("{at}[{k}]"), None, code)?;
        }
    }
    Ok(())
}

/// What is wrong with an item whatever printer it goes to; what depends on the printer, the layout
/// refuses.
fn check_item(item: &v2::Item) -> Result<(), String> {
    let within = |field: &str, n: Option<u8>, allowed: RangeInclusive<u8>| match n {
        Some(n) if !allowed.contains(&n) => Err(format!(
            "{field} {n} is outside {}..={}",
            allowed.start(),
            allowed.end()
        )),
        _ => Ok(()),
    };
    match item {
        v2::Item::Text {
            size,
            width,
            height,
            ..
        } => {
            if size.is_some() && (width.is_some() || height.is_some()) {
                return Err(
                    "text.size and text.width or text.height: give one or the other".into(),
                );
            }
            within("text.width", *width, v2::TEXT_SCALES)?;
            within("text.height", *height, v2::TEXT_SCALES)
        }
        v2::Item::Barcode { data, height, .. } => {
            let chars = v2::BARCODE_CHARS;
            let ascii = data.chars().all(|c| (' '..='~').contains(&c));
            if !ascii || !chars.contains(&data.len()) {
                return Err(format!(
                    "barcode.data must be {} to {} characters of ASCII, space to \"~\"",
                    chars.start(),
                    chars.end()
                ));
            }
            within("barcode.height", *height, v2::BARCODE_HEIGHTS)
        }
        v2::Item::Table { columns, rows, .. } => table::check(columns, rows),
        v2::Item::Image {
            width_dots: Some(0),
            ..
        } => Err("image.width_dots must be above 0".into()),
        v2::Item::Logo { number } => within("logo.number", *number, 1..=u8::MAX),
        v2::Item::Image { .. }
        | v2::Item::Pair { .. }
        | v2::Item::Rule { .. }
        | v2::Item::Qr { .. }
        | v2::Item::Feed { .. }
        | v2::Item::Cut {}
        | v2::Item::Drawer {} => Ok(()),
    }
}

fn parse_look(reg: &Registry, body: &[u8]) -> Result<(v2::LookRequest, Checked), Refusal> {
    let request = read_body(body, SCHEMA_VERSION)?;
    let printer = printer_of(reg, &request)?;
    let head = described::read_object(&request, "", None, reason::BAD_REQUEST)?;
    Ok((head, printer))
}

/// The queue of the printer a request describes, held for the request; made if it is not there.
fn find(reg: &Registry, printer: Checked) -> Result<(InUse, Described), Refusal> {
    let d = described::supported(printer, &reg.connections())?;
    Ok((reg.described(&d)?, d))
}

async fn print(State(reg): State<Arc<Registry>>, body: Result<Bytes, BytesRejection>) -> Response {
    job_response(print_described(&reg, body).await)
}

async fn print_described(reg: &Registry, body: Result<Bytes, BytesRejection>) -> Answered {
    let started = Instant::now();
    let (req, printer) = match read_request(reg, body, started, |b| parse_print(reg, b)) {
        Ok(x) => x,
        Err(answer) => return (*answer).into(),
    };
    let asked = Asked {
        job_id: req.job_id,
        mode: req.mode,
        wait_ms: req.wait_ms,
        started,
    };
    print_on(reg, printer, What::Items(&req.items), asked).await
}

async fn raw(State(reg): State<Arc<Registry>>, body: Result<Bytes, BytesRejection>) -> Response {
    job_response(print_raw(&reg, body).await)
}

async fn print_raw(reg: &Registry, body: Result<Bytes, BytesRejection>) -> Answered {
    let started = Instant::now();
    let (req, bytes, printer) = match read_request(reg, body, started, |b| parse_raw(reg, b)) {
        Ok(x) => x,
        Err(answer) => return (*answer).into(),
    };
    let asked = Asked {
        job_id: req.job_id,
        mode: req.mode,
        wait_ms: req.wait_ms,
        started,
    };
    print_on(reg, printer, What::Raw(bytes), asked).await
}

async fn print_label(
    State(reg): State<Arc<Registry>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    job_response(on_a_label_printer(&reg, body, parse_label).await)
}

async fn send_font(
    State(reg): State<Arc<Registry>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    job_response(on_a_label_printer(&reg, body, parse_font).await)
}

async fn print_test_label(
    State(reg): State<Arc<Registry>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    job_response(on_a_label_printer(&reg, body, parse_test_label).await)
}

/// What is read by `parse`, through the queue of its printer.
async fn on_a_label_printer(
    reg: &Registry,
    body: Result<Bytes, BytesRejection>,
    parse: fn(&Registry, &[u8]) -> Result<LabelJob, Refusal>,
) -> Answered {
    let started = Instant::now();
    let mut record_index = None;
    let read = read_request(reg, body, started, |b| {
        parse(reg, b).inspect_err(|r| record_index = r.record_index)
    });
    let LabelJob {
        job_id,
        mode,
        wait_ms,
        ready,
        within,
        printer,
    } = match read {
        Ok(job) => job,
        Err(answer) => {
            return Answered {
                record_index: record_index.map(usize::from),
                ..(*answer).into()
            }
        }
    };
    let asked = Asked {
        job_id,
        mode,
        wait_ms,
        started,
    };
    let bytes = ready.bytes();
    let notes = fit::Notes {
        substituted: ready.substituted,
        texts_cut: ready.texts_cut,
        ..fit::Notes::default()
    };
    print_on(reg, printer, What::Label(bytes, notes, within), asked).await
}

async fn preview_label(
    State(reg): State<Arc<Registry>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    show_commands(&reg, body, parse_label)
}

async fn preview_font(
    State(reg): State<Arc<Registry>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    show_commands(&reg, body, parse_font)
}

async fn preview_test_label(
    State(reg): State<Arc<Registry>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    show_commands(&reg, body, parse_test_label)
}

/// What a label printer would get: the same reading and the same bytes, and no printer.
fn show_commands(
    reg: &Registry,
    body: Result<Bytes, BytesRejection>,
    parse: fn(&Registry, &[u8]) -> Result<LabelJob, Refusal>,
) -> Response {
    let read = body
        .map_err(|e| bad(reason::BAD_REQUEST, e.body_text()))
        .and_then(|b| parse(reg, &b));
    let ready = match read {
        Ok(job) => job.ready,
        Err(r) => return error_response(refusal_status(r.code), r.code, r.text),
    };
    Json(LabelPreview {
        schema_version: SCHEMA_VERSION,
        commands: ready.shown(),
        bytes: ready.bytes().len(),
        substituted: substituted(&ready.substituted),
        texts_cut: some(ready.texts_cut),
    })
    .into_response()
}

/// How a request asks for its job, whatever it prints.
struct Asked {
    job_id: Option<String>,
    mode: print_contract::Mode,
    wait_ms: Option<u64>,
    started: Instant,
}

/// Print on the printer a request describes.
async fn print_on(reg: &Registry, printer: Checked, what: What<'_>, asked: Asked) -> Answered {
    let Asked {
        job_id,
        mode,
        wait_ms,
        started,
    } = asked;
    let repeats = match job_id {
        Some(_) => Repeats::ByIdAndPayload,
        None => Repeats::Never,
    };
    let job_id = job_id.unwrap_or_else(|| reg.next_job_id());
    let (printer, d) = match find(reg, printer) {
        Ok(x) => x,
        Err(r) => return refused("-", job_id, r, started).into(),
    };
    let order = Order {
        what,
        style: &d.style,
        job_id,
        repeats,
        mode,
        wait: clamp_wait(reg, wait_ms),
        started,
    };
    run(&printer, order).await
}

/// What a print would put on paper: the same reading and the same laying out, and no printer.
async fn preview(
    State(reg): State<Arc<Registry>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let laid_out = body
        .map_err(|e| bad(reason::BAD_REQUEST, e.body_text()))
        .and_then(|b| parse_print(&reg, &b))
        .and_then(|(req, p)| {
            fit::ready(&req.items, &p.caps, &p.frame, p.unencodable, p.is_drawn())
        });
    let fit::Ready { layout, notes, .. } = match laid_out {
        Ok(ready) => ready,
        Err(r) => return error_response(refusal_status(r.code), r.code, r.text),
    };
    Json(v2::Preview {
        schema_version: SCHEMA_VERSION,
        chars_per_line: layout.chars_per_line,
        lines: lines(&layout),
        skipped: skipped(layout.skipped),
        substituted: substituted(&notes.substituted),
        qr_size_used: notes.qr_size_used,
        qr_as_text: notes.qr_as_text,
        barcode_as_text: notes.barcode_as_text,
        beep_unsupported: notes.beep_unsupported,
        text_scale_lowered: notes.text_scale_lowered,
        image_skipped: notes.image_skipped,
        logo_skipped: notes.logo_skipped,
    })
    .into_response()
}

async fn look(State(reg): State<Arc<Registry>>, body: Result<Bytes, BytesRejection>) -> Response {
    let read = body
        .map_err(|e| bad(reason::BAD_REQUEST, e.body_text()))
        .and_then(|b| parse_look(&reg, &b))
        .and_then(|(req, printer)| Ok((req, find(&reg, printer)?)));
    let (req, (printer, d)) = match read {
        Ok(x) => x,
        Err(r) => return error_response(refusal_status(r.code), r.code, r.text),
    };
    let wait = clamp_wait(&reg, req.wait_ms);
    let (st, looked) = printer.look_with(Some(&d.style), wait).await;
    let v2::Status { ready, source, .. } = looked.status;
    // The Windows queue answered: the printer was looked at, whatever version 1 calls that.
    let queue_is_not = ready == v2::Ready::No && source == v2::StatusSource::WindowsQueue;
    Json(v2::PrinterStatus {
        schema_version: SCHEMA_VERSION,
        // The key, also when the printer is one the settings name.
        name: d.key.clone(),
        method: d.kind.to_string(),
        state: match (st.state, ready) {
            _ if queue_is_not => v2::State::NotReady,
            (print_contract::State::Ready, v2::Ready::No) => v2::State::NotReady,
            (reached, _) => state(reached),
        },
        state_text: looked.text,
        status: Some(looked.status),
        queued: st.queued,
        capabilities: capabilities(&d),
        last_error: st.last_error,
        last_error_at: st.last_error_at,
        last_printed_at: st.last_printed_at,
        page: looked.page.map(page),
        system_printer: st.system_printer,
        windows_queue: looked.windows_queue,
    })
    .into_response()
}

/// The most of a printer's key that goes on its test sheet, in characters.
const NAME_ON_SHEET: usize = 64;

async fn test_sheet(
    State(reg): State<Arc<Registry>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    job_response(test_described(&reg, body).await)
}

async fn test_described(reg: &Registry, body: Result<Bytes, BytesRejection>) -> Answered {
    let started = Instant::now();
    let (req, printer) = match read_request(reg, body, started, |b| parse_look(reg, b)) {
        Ok(x) => x,
        Err(answer) => return (*answer).into(),
    };
    let job_id = reg.next_job_id();
    let (printer, d) = match find(reg, printer) {
        Ok(x) => x,
        Err(r) => return refused("-", job_id, r, started).into(),
    };
    // The sheet shows what the code page lacks (the printer's own name may have such letters
    // too): it is never refused for that.
    let style = Style {
        unencodable: v2::Unencodable::Substitute,
        ..d.style
    };
    let name: String = d.key.chars().take(NAME_ON_SHEET).collect();
    let sheet = Sheet {
        name: &name,
        target: &d.target,
        style: &style,
        sample: true,
    };
    print_sheet(
        &printer,
        sheet,
        job_id,
        clamp_wait(reg, req.wait_ms),
        started,
    )
    .await
}

async fn about(State(reg): State<Arc<Registry>>) -> Json<v2::About> {
    Json(v2::About {
        schema_version: SCHEMA_VERSION,
        service_version: env!("CARGO_PKG_VERSION").to_string(),
        build: Some(crate::BUILD.to_string()),
        target: Some(crate::TARGET.to_string()),
        platform: std::env::consts::OS.to_string(),
        schemas: vec![print_contract::SCHEMA_VERSION, SCHEMA_VERSION],
        described_printers: reg.limits.allow_described_printer,
        connections: reg.connections().into_iter().map(String::from).collect(),
        features: reg.features().into_iter().map(String::from).collect(),
        ignored_settings: reg.ignored_settings.clone(),
        browser_origins: reg.origins.count(),
        session: reg.session,
        listen: reg.listen.to_string(),
    })
}

/// The printers of the settings. Version 1's list cannot have those of labels: its callers refuse a
/// field they do not know.
async fn printers(State(reg): State<Arc<Registry>>) -> Json<v2::PrinterList> {
    let of_labels = reg.label_printers.iter().map(|p| v2::LabelPrinterInfo {
        name: p.name.clone(),
        language: p.printer.label_profile.language.name().to_string(),
        connection: p.printer.connection.kind().to_string(),
        width_mm: p.stock.width_mm,
        height_mm: p.stock.height_mm,
    });
    let of_receipts = reg.all().into_iter().map(|p| {
        let st = p.status();
        v2::PrinterStatus {
            schema_version: SCHEMA_VERSION,
            name: st.name,
            method: st.method.name().to_string(),
            state: state(st.state),
            state_text: None,
            status: None,
            queued: st.queued,
            capabilities: of_version_1(st.capabilities),
            last_error: st.last_error,
            last_error_at: st.last_error_at,
            last_printed_at: st.last_printed_at,
            page: st.page.map(page),
            system_printer: st.system_printer,
            windows_queue: None,
        }
    });
    Json(v2::PrinterList {
        schema_version: SCHEMA_VERSION,
        printers: of_receipts.collect(),
        label_printers: of_labels.collect(),
        fonts: reg.fonts.names(),
    })
}

async fn system_printers(
    State(reg): State<Arc<Registry>>,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> Response {
    match system_list(&reg, query).await {
        Ok(list) => Json(v2::SystemPrinterList {
            schema_version: SCHEMA_VERSION,
            supported: list.is_some(),
            printers: list
                .unwrap_or_default()
                .into_iter()
                .map(|p| v2::SystemPrinter {
                    name: p.name,
                    driver: p.driver,
                    port: p.port,
                    default: p.default,
                })
                .collect(),
        })
        .into_response(),
        Err((status, code, text)) => error_response(status, code, text),
    }
}

async fn system_serial(
    State(reg): State<Arc<Registry>>,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> Response {
    let list = match list_wait(&reg, query) {
        Ok(wait) => reg.system_serial(wait).await.map_err(no_list),
        Err(e) => Err(e),
    };
    match list {
        Ok(ports) => Json(v2::SerialPortList {
            schema_version: SCHEMA_VERSION,
            supported: ports.is_some(),
            ports: ports.unwrap_or_default(),
        })
        .into_response(),
        Err((status, code, text)) => error_response(status, code, text),
    }
}

async fn system_usb(
    State(reg): State<Arc<Registry>>,
    query: Result<Query<WaitQuery>, QueryRejection>,
) -> Response {
    let list = match list_wait(&reg, query) {
        Ok(wait) => reg.system_usb(wait).await.map_err(no_list),
        Err(e) => Err(e),
    };
    match list {
        Ok(printers) => Json(v2::UsbPrinterList {
            schema_version: SCHEMA_VERSION,
            supported: printers.is_some(),
            printers: printers.unwrap_or_default(),
        })
        .into_response(),
        Err((status, code, text)) => error_response(status, code, text),
    }
}
