//! Receipt printing, slice B1 — the print-ready page ("Друк"): a document, the X report of the
//! open shift or a period report laid out exactly as the print block handed to the register
//! software, as a STANDALONE page (no admin chrome) the browser prints on the shop's own printer.
//!
//! Routes (all `GET`, signed-in session as every other page; the register must exist):
//! - `/kasa/:fn/chek/:doc/druk` — any document with a printed form;
//! - `/kasa/:fn/druk/x` — the X report of the open shift;
//! - `/kasa/:fn/zvit/druk?from=&to=` — the period report (the period page's own parameters);
//! - `/kasa/:fn/druk/ostannii`, `/kasa/:fn/druk/ostannii-z` — the last receipt / the last Z.
//!
//! Parameters: `w=57|80` — the paper roll for this page (beats the register's stored setting,
//! which beats the default; anything else → `400`); `copy=1` — the `КОПІЯ` mark
//! (`LayoutOptions::copy`); `auto=1` — print on load, honoured only for a request the browser
//! marks `Sec-Fetch-Site: same-origin` or `none` ([`auto_print_allowed`]: cookies are shared
//! across local ports, so another local page must not make a kiosk-mode browser print). A
//! refusal of the view builder is a plain
//! page with its code: `404` (no such document / register / open shift / Z in the period), `409`
//! (no printed form: not issued, a kind never printed, a missing requisite), `400` (an inverted
//! period); an unreadable ledger is the admin UI's `500`.
//!
//! **One source.** The document view and the register's profile (its stored print settings
//! included) come from `services::printable::view`, the items from `services::printable::block`
//! — the very mapping of the print block in the ingress answer; this page decides no line.
//!
//! **Scripts.** The admin UI runs no script anywhere ([`security::CSP`]). This page alone gets
//! [`security::PRINT_CSP`], which adds same-origin script FILES: `/static/druk/druk.js` (the
//! «Друк» button calls `window.print()`) on every print page, `/static/druk/auto.js` (print on
//! load) only with `auto=1`. Inline scripts stay refused. The QR is an inline SVG drawn here on
//! the server ([`qr_svg`]); nothing is fetched from anywhere.
//!
//! **Posture: read-only.** Pool reads only (the view builder's), never inside a write
//! transaction; no network, no crypto; nothing is stored.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use prro_print::{render_item, Align, Paper, PrintItem, Width};
use qrcode::{Color, EcLevel, QrCode};

use super::html::{self, esc};
use super::ledger::{bad_request, known_register, not_found, period_days, PERIOD_DATES_FORMAT};
use super::pages::{internal_error, now, session, to_login};
use super::security::PrintPagePolicy;
use super::AdminUiState;
use crate::db::repositories::print_settings::{paper_from_mm, paper_mm};
use crate::services::print_view::{Missing, PrintViewError, Selector};
use crate::services::printable::{
    self, document_id_from_hex, PrintBlock, PrintBlockError, PrintSource,
};

/// The quiet zone around the QR, in modules (the QR standard's four).
pub const QR_QUIET_ZONE: usize = 4;

/// The page's stylesheet, common to both rolls (served at `/static/druk/57.css` and
/// `/static/druk/80.css` with the roll's own size after it).
const PAGE_CSS: &str = r#"
*{box-sizing:border-box}
body{margin:0;background:#e9ebef;color:#000}
.controls{display:flex;flex-wrap:wrap;gap:10px 16px;align-items:center;padding:10px 14px;
font:15px/1.4 system-ui,"Segoe UI",Roboto,Arial,sans-serif}
.controls a{color:#2457c5}.controls a.on{font-weight:700;color:#000;text-decoration:none}
.controls button{font:inherit;padding:6px 16px;border-radius:6px;border:1px solid #2457c5;
background:#2457c5;color:#fff;cursor:pointer}
.paper{background:#fff;margin:0 auto 24px;padding:3mm 2mm;line-height:1.25;
font-family:Consolas,"Lucida Console","Courier New",monospace}
.t{white-space:pre}.b{font-weight:700}.c{text-align:center}
.paper hr{border:0;border-top:1px dashed #000;margin:.4em 0}
svg.qr{display:block;margin:.5em auto;width:30mm;height:30mm}
@media print{body{background:#fff}.controls{display:none}.paper{margin:0;padding:0 1mm}}
"#;

/// The 57 mm roll (the 57/58 mm paper, 29 characters).
const CSS_57: &str = "@page{size:58mm auto;margin:0}.paper{width:48mm;font-size:2.7mm}\n";
/// The 80 mm roll (40 characters).
const CSS_80: &str = "@page{size:80mm auto;margin:0}.paper{width:72mm;font-size:2.9mm}\n";

/// The «Друк» button: prints when clicked, never by itself.
const BUTTON_JS: &str = "document.addEventListener('DOMContentLoaded',function(){\
var b=document.getElementById('druk');\
if(b){b.addEventListener('click',function(){window.print();});}});\n";

/// Print on load — included only with `auto=1`.
const AUTO_JS: &str = "window.addEventListener('load',function(){window.print();});\n";

/// The script tag `auto=1` adds (and nothing else does).
pub const AUTO_PRINT_TAG: &str = "<script src=\"/static/druk/auto.js\" defer></script>";

/// `GET /static/druk/:file` — the print page's stylesheets and its two scripts.
pub(super) async fn asset(Path(file): Path<String>) -> Response {
    let (content_type, body) = match file.as_str() {
        "57.css" => ("text/css; charset=utf-8", format!("{PAGE_CSS}{CSS_57}")),
        "80.css" => ("text/css; charset=utf-8", format!("{PAGE_CSS}{CSS_80}")),
        "druk.js" => ("text/javascript; charset=utf-8", BUTTON_JS.to_string()),
        "auto.js" => ("text/javascript; charset=utf-8", AUTO_JS.to_string()),
        _ => return super::pages::not_found().await,
    };
    ([(header::CONTENT_TYPE, content_type)], body).into_response()
}

/// A `w` parameter: exactly `57` or `80`; `None` for anything else.
pub fn parse_paper(raw: &str) -> Option<Paper> {
    if raw.len() != 2 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    paper_from_mm(raw.parse().ok()?)
}

/// What the page was asked for besides the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PageRequest {
    /// `w`: the roll for this page; `None` — the register's own.
    paper: Option<Paper>,
    /// `auto=1`: print on load.
    auto: bool,
    /// `copy=1`: the `КОПІЯ` mark.
    copy: bool,
}

impl PageRequest {
    /// `None` when `w` is present and not a roll.
    fn parse(q: &HashMap<String, String>) -> Option<Self> {
        let paper = match q.get("w") {
            None => None,
            Some(raw) => Some(parse_paper(raw)?),
        };
        Some(PageRequest {
            paper,
            auto: q.get("auto").is_some_and(|v| v == "1"),
            copy: q.get("copy").is_some_and(|v| v == "1"),
        })
    }
}

/// Where the page's links lead.
struct Target {
    /// This page's path (the 57 / 80 switch links to it).
    path: String,
    /// Parameters the switch keeps (the period's dates).
    keep: Vec<(&'static str, String)>,
    /// «Назад».
    back: String,
}

impl Target {
    /// This page on roll `mm` (never with `auto`: switching the roll does not print).
    fn on_roll(&self, mm: i64, copy: bool) -> String {
        let mut href = format!("{}?w={mm}", self.path);
        for (k, v) in &self.keep {
            href.push_str(&format!("&{k}={v}"));
        }
        if copy {
            href.push_str("&copy=1");
        }
        href
    }
}

// ───────────────────────────── routes ─────────────────────────────

/// `GET /kasa/:fn/chek/:doc/druk`.
pub(super) async fn document(
    State(st): State<AdminUiState>,
    Path((fiscal_number, doc_hex)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if let Err(r) = known_register(&st, &sess.csrf, &fiscal_number).await {
        return r;
    }
    let Some(id) = document_id_from_hex(&doc_hex) else {
        return not_found(&sess.csrf, "Такого документа немає.");
    };
    let doc = doc_hex.to_ascii_lowercase();
    let target = Target {
        path: format!("/kasa/{fiscal_number}/chek/{doc}/druk"),
        keep: Vec::new(),
        back: format!("/kasa/{fiscal_number}/chek/{doc}"),
    };
    let source = PrintSource::Stored(Selector::Id(id));
    render(
        &st,
        &sess.csrf,
        &headers,
        &fiscal_number,
        &source,
        &q,
        &target,
    )
    .await
}

/// `GET /kasa/:fn/druk/ostannii` — the register's last receipt.
pub(super) async fn last_receipt(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    stored_by_selector(
        st,
        fiscal_number,
        q,
        headers,
        Selector::LastReceipt,
        "ostannii",
    )
    .await
}

/// `GET /kasa/:fn/druk/ostannii-z` — the register's last Z report.
pub(super) async fn last_z(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    stored_by_selector(st, fiscal_number, q, headers, Selector::LastZ, "ostannii-z").await
}

async fn stored_by_selector(
    st: AdminUiState,
    fiscal_number: String,
    q: HashMap<String, String>,
    headers: HeaderMap,
    selector: Selector,
    segment: &str,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if let Err(r) = known_register(&st, &sess.csrf, &fiscal_number).await {
        return r;
    }
    let target = Target {
        path: format!("/kasa/{fiscal_number}/druk/{segment}"),
        keep: Vec::new(),
        back: format!("/kasa/{fiscal_number}"),
    };
    let source = PrintSource::Stored(selector);
    render(
        &st,
        &sess.csrf,
        &headers,
        &fiscal_number,
        &source,
        &q,
        &target,
    )
    .await
}

/// `GET /kasa/:fn/druk/x` — the X report of the open shift, as of now.
pub(super) async fn x_report(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if let Err(r) = known_register(&st, &sess.csrf, &fiscal_number).await {
        return r;
    }
    let target = Target {
        path: format!("/kasa/{fiscal_number}/druk/x"),
        keep: Vec::new(),
        back: format!("/kasa/{fiscal_number}"),
    };
    render(
        &st,
        &sess.csrf,
        &headers,
        &fiscal_number,
        &PrintSource::XReport,
        &q,
        &target,
    )
    .await
}

/// `GET /kasa/:fn/zvit/druk?from=YYYY-MM-DD&to=YYYY-MM-DD` — the period report.
pub(super) async fn period(
    State(st): State<AdminUiState>,
    Path(fiscal_number): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if let Err(r) = known_register(&st, &sess.csrf, &fiscal_number).await {
        return r;
    }
    let Some((from, to)) = period_days(&st, &q) else {
        return bad_request(&sess.csrf, PERIOD_DATES_FORMAT);
    };
    let target = Target {
        path: format!("/kasa/{fiscal_number}/zvit/druk"),
        keep: vec![("from", from.to_string()), ("to", to.to_string())],
        back: format!("/kasa/{fiscal_number}/zvit?from={from}&to={to}"),
    };
    let source = PrintSource::Period { from, to };
    render(
        &st,
        &sess.csrf,
        &headers,
        &fiscal_number,
        &source,
        &q,
        &target,
    )
    .await
}

// ───────────────────────────── the page ─────────────────────────────

/// May this request print on load? Only when the browser says the page was asked for by this
/// very origin (a link of the admin UI) or by the user (address bar, bookmark):
/// `Sec-Fetch-Site: same-origin` / `none`. Any other value — `same-site` is another local port,
/// whose page would carry the session cookie too — and a missing header: no; the page is shown
/// and the «Друк» button works.
pub fn auto_print_allowed(headers: &HeaderMap) -> bool {
    matches!(
        headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()),
        Some("same-origin" | "none")
    )
}

/// The page of `source` (the caller checked the session — `csrf` is its token — and that the
/// register exists).
async fn render(
    st: &AdminUiState,
    csrf: &str,
    headers: &HeaderMap,
    fiscal_number: &str,
    source: &PrintSource,
    q: &HashMap<String, String>,
    target: &Target,
) -> Response {
    let Some(mut req) = PageRequest::parse(q) else {
        return bad_request(csrf, "Ширина паперу — 57 або 80 (мм).");
    };
    // `auto=1` prints on load only when asked for from this origin or by the user.
    req.auto = req.auto && auto_print_allowed(headers);
    let (doc, mut rp) = match printable::view(
        &st.inner.main,
        &st.inner.secure,
        fiscal_number,
        source,
        now(st),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return refused(csrf, &e),
    };
    // The page's `w` beats the register's stored roll; the stored roll beats the default
    // (`print_settings::get` answers the default when nothing is stored).
    rp.settings.paper = req.paper.unwrap_or(rp.settings.paper);
    rp.settings.layout.copy = req.copy;
    let width = rp.settings.width();
    let block = match printable::block(&doc, &rp, width) {
        Ok(b) => b,
        Err(e) => return refused(csrf, &PrintBlockError::Layout(e)),
    };
    let mut resp = Html(page_html(&block, rp.settings.paper, width, req, target)).into_response();
    resp.extensions_mut().insert(PrintPagePolicy);
    resp
}

/// A refusal of the view builder or the layout: a plain page with its code.
fn refused(csrf: &str, e: &PrintBlockError) -> Response {
    let (status, title, say) = match e {
        PrintBlockError::View(PrintViewError::NotFound(m)) => (
            StatusCode::NOT_FOUND,
            "Не знайдено",
            match m {
                Missing::Register => "Такої каси у шлюзі немає.",
                Missing::Document => "Такого документа немає.",
                Missing::OpenShift => "Зміна не відкрита — X-звіт друкується лише під час зміни.",
                Missing::ZReportsInPeriod => "За цей період Z-звітів немає.",
            },
        ),
        PrintBlockError::View(PrintViewError::NotPrintable(_)) | PrintBlockError::Layout(_) => (
            StatusCode::CONFLICT,
            "Друк неможливий",
            "Цей документ не має друкованої форми (не виданий або без потрібного реквізиту).",
        ),
        PrintBlockError::View(PrintViewError::InvertedPeriod) => (
            StatusCode::BAD_REQUEST,
            "Помилка запиту",
            "Кінець періоду раніше за його початок.",
        ),
        PrintBlockError::View(PrintViewError::Unreadable(_)) => {
            return internal_error("print_view", e)
        }
    };
    (
        status,
        Html(html::page(
            title,
            Some(csrf),
            None,
            &format!(
                "<div class=\"card\"><h1>{}</h1><p>{}</p><p class=\"small\">Код: \
                 <span class=\"mono\" id=\"refusal\">{}</span></p>\
                 <p><a href=\"/\">До списку кас</a></p></div>",
                esc(title),
                esc(say),
                esc(e.code())
            ),
        )),
    )
        .into_response()
}

fn kind_title(kind: &str) -> &'static str {
    match kind {
        "SALE" => "чек",
        "RETURN" => "видатковий чек",
        "SERVICE_IN" => "службове внесення",
        "SERVICE_OUT" => "службова видача",
        "CASH_ADVANCE" => "видача готівки",
        "Z_REPORT" => "Z-звіт",
        "X_REPORT" => "X-звіт",
        "PERIOD_REPORT" => "звіт за період",
        "SHIFT_OPEN" => "відкриття зміни",
        "OFFLINE_BEGIN" | "OFFLINE_END" => "офлайн-режим",
        _ => "документ",
    }
}

/// The standalone page: the controls (hidden in print) and the paper.
fn page_html(
    block: &PrintBlock,
    paper: Paper,
    width: Width,
    req: PageRequest,
    target: &Target,
) -> String {
    let mm = paper_mm(paper);
    let switch: String = [57, 80]
        .into_iter()
        .map(|w| {
            format!(
                "<a href=\"{}\" id=\"w{w}\"{}>{w} мм</a>",
                esc(&target.on_roll(w, req.copy)),
                if w == mm { " class=\"on\"" } else { "" }
            )
        })
        .collect();
    let auto = if req.auto { AUTO_PRINT_TAG } else { "" };
    format!(
        "<!doctype html><html lang=\"uk\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Друк: {title}</title>\
         <link rel=\"stylesheet\" href=\"/static/druk/{mm}.css\">\
         <script src=\"/static/druk/druk.js\" defer></script>{auto}</head>\
         <body class=\"druk\" data-kind=\"{kind}\" data-paper=\"{mm}\" data-chars=\"{chars}\">\
         <div class=\"controls\"><button type=\"button\" id=\"druk\">Друк</button>{switch}\
         <a href=\"{back}\" id=\"back\">Назад</a></div>\
         <div class=\"paper\">{items}</div></body></html>",
        title = esc(kind_title(&block.kind)),
        kind = esc(&block.kind),
        chars = width.chars(),
        back = esc(&target.back),
        items = items_html(&block.items, width),
    )
}

/// One `<div>` per text item (its fixed-width lines, as the text form prints them), a rule per
/// separator, the QR as an inline SVG. Feed and cut have no on-page form.
fn items_html(items: &[PrintItem], width: Width) -> String {
    let mut out = String::new();
    for item in items {
        match item {
            PrintItem::Text { align, bold, .. } => {
                let mut class = String::from("t");
                if *bold {
                    class.push_str(" b");
                }
                if *align == Align::Center {
                    class.push_str(" c");
                }
                out.push_str(&format!(
                    "<div class=\"{class}\">{}</div>",
                    esc(&render_item(item, width).join("\n"))
                ));
            }
            PrintItem::Separator => out.push_str("<hr>"),
            PrintItem::Qr { content } => match qr_svg(content) {
                Some(svg) => out.push_str(&svg),
                // Not encodable (never for a check link): the link as text, so it is not lost.
                None => out.push_str(&format!("<div class=\"t\">{}</div>", esc(content))),
            },
            PrintItem::Feed { .. } | PrintItem::Cut => {}
        }
    }
    out
}

/// The QR code of `content` as an inline SVG: error correction level M, a
/// [`QR_QUIET_ZONE`]-module quiet zone, one unit per module, every dark module one square of
/// the path. The content is carried in `data-link` and `<title>` (escaped). `None` when the
/// content does not fit a QR code. Pure: the same content gives the same bytes.
pub fn qr_svg(content: &str) -> Option<String> {
    let code = QrCode::with_error_correction_level(content.as_bytes(), EcLevel::M).ok()?;
    let n = code.width();
    let size = n + 2 * QR_QUIET_ZONE;
    let mut path = String::new();
    for y in 0..n {
        for x in 0..n {
            if code[(x, y)] == Color::Dark {
                path.push_str(&format!(
                    "M{} {}h1v1h-1z",
                    x + QR_QUIET_ZONE,
                    y + QR_QUIET_ZONE
                ));
            }
        }
    }
    let link = esc(content);
    Some(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" class=\"qr\" viewBox=\"0 0 {size} {size}\" \
         shape-rendering=\"crispEdges\" role=\"img\" data-link=\"{link}\"><title>{link}</title>\
         <rect width=\"{size}\" height=\"{size}\" fill=\"#fff\"/>\
         <path fill=\"#000\" d=\"{path}\"/></svg>"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    const LINK: &str = "https://cabinet.tax.gov.ua/cashregs/check?id=123456789&date=20261213\
                        &time=1051&fn=4000000055&sm=60.00";

    /// The dark modules of an SVG of [`qr_svg`], and its side.
    fn modules(svg: &str) -> (usize, BTreeSet<(usize, usize)>) {
        let vb = svg.split("viewBox=\"0 0 ").nth(1).unwrap();
        let size: usize = vb.split(' ').next().unwrap().parse().unwrap();
        let d = svg
            .split(" d=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let set = d
            .split('M')
            .filter(|s| !s.is_empty())
            .map(|s| {
                let s = s.strip_suffix("h1v1h-1z").expect("one square per module");
                let (x, y) = s.split_once(' ').unwrap();
                (x.parse().unwrap(), y.parse().unwrap())
            })
            .collect();
        (size, set)
    }

    fn dark(content: &str, level: EcLevel) -> (usize, BTreeSet<(usize, usize)>) {
        let code = QrCode::with_error_correction_level(content.as_bytes(), level).unwrap();
        let n = code.width();
        let mut set = BTreeSet::new();
        for y in 0..n {
            for x in 0..n {
                if code[(x, y)] == Color::Dark {
                    set.insert((x + QR_QUIET_ZONE, y + QR_QUIET_ZONE));
                }
            }
        }
        (n, set)
    }

    #[test]
    fn the_svg_is_the_level_m_code_of_the_link_with_a_quiet_zone() {
        let svg = qr_svg(LINK).expect("a check link fits");
        let (size, set) = modules(&svg);
        let (n, want) = dark(LINK, EcLevel::M);
        assert_eq!(size, n + 2 * QR_QUIET_ZONE, "side = modules + quiet zone");
        assert_eq!(set, want, "exactly the level-M modules of the link");
        assert_ne!(set, dark(LINK, EcLevel::L).1, "not level L");
        assert_ne!(set, dark(LINK, EcLevel::Q).1, "not level Q");
        // The quiet zone is empty.
        assert!(set.iter().all(|&(x, y)| {
            (QR_QUIET_ZONE..QR_QUIET_ZONE + n).contains(&x)
                && (QR_QUIET_ZONE..QR_QUIET_ZONE + n).contains(&y)
        }));
        // The encoded content is this link: another link is another matrix.
        let other = LINK.replace("sm=60.00", "sm=60.01");
        assert_ne!(set, modules(&qr_svg(&other).unwrap()).1);
        // The link is carried, escaped.
        assert!(svg.contains(&format!("data-link=\"{}\"", esc(LINK))));
        assert!(svg.contains(&format!("<title>{}</title>", esc(LINK))));
        assert!(!svg.contains("&fn="), "the link's markup is escaped");
    }

    #[test]
    fn the_svg_is_deterministic() {
        assert_eq!(qr_svg(LINK), qr_svg(LINK));
    }

    #[test]
    fn hostile_content_cannot_break_out_of_the_svg() {
        let svg = qr_svg("\"><script>alert(1)</script>").unwrap();
        assert!(!svg.contains("<script"), "{svg}");
        assert!(
            svg.contains("data-link=\"&quot;&gt;&lt;script&gt;"),
            "{svg}"
        );
    }

    #[test]
    fn the_roll_parameter_is_57_or_80_only() {
        assert_eq!(parse_paper("57"), Some(Paper::Mm58));
        assert_eq!(parse_paper("80"), Some(Paper::Mm80));
        for bad in [
            "", "58", "29", "40", "+57", " 57", "57 ", "080", "8O", "-80",
        ] {
            assert_eq!(parse_paper(bad), None, "{bad:?}");
        }
    }
}
