//! "Журнал проблем" — what went wrong on this gateway, by class, newest first, with a plain
//! explanation per kind; a filter by register; a mark "переглянуто" that deletes nothing.
//!
//! The rows in words come from [`crate::problems::report`] — the very lines
//! `prro admin problems` prints (one implementation, two entries). The mark is the one write
//! of this page: a single UPDATE of the journal's own table, behind the page's guards
//! (session, CSRF token, Origin / Referer, Host).

use std::collections::HashMap;

use axum::extract::{Form, Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};

use super::glossary::Tone;
use super::html::{esc, Section};
use super::pages::{badge, internal_error, session, signed_in_page_in, to_login};
use super::AdminUiState;
use crate::problems::report;
use crate::problems::{store, ProblemClass};

fn tone(class: ProblemClass) -> Tone {
    match class {
        ProblemClass::OurDefect => Tone::Bad,
        ProblemClass::TaxService | ProblemClass::OperatorAction => Tone::Warn,
        ProblemClass::Environment | ProblemClass::KnownDifference => Tone::Info,
    }
}

/// Where a class's table starts on the page.
fn class_anchor(class: ProblemClass) -> String {
    format!("klas-{}", class.as_str().to_ascii_lowercase())
}

/// The classes the journal has lines of, in the display order, at the side of the list: each a
/// link to its table, with how many lines it has and, when there are any, how many are new.
fn class_list(lines: &[report::Line]) -> String {
    let mut out = String::from("<nav class=\"card side-list\" aria-label=\"Види проблем\"><ul>");
    for class in ProblemClass::ALL {
        let total = lines.iter().filter(|l| l.class == class).count();
        if total == 0 {
            continue;
        }
        let new = lines
            .iter()
            .filter(|l| l.class == class && l.is_new)
            .count();
        let new_line = if new == 0 {
            String::new()
        } else {
            format!("<span class=\"small\">нових: {new}</span>")
        };
        out.push_str(&format!(
            "<li><a href=\"#{}\">{}{new_line}</a>{}</li>",
            class_anchor(class),
            esc(class.title_uk()),
            badge(&total.to_string(), tone(class))
        ));
    }
    out.push_str("</ul></nav>");
    out
}

/// `GET /problemy[?kasa=FN]`.
pub(super) async fn page(
    State(st): State<AdminUiState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    let filter = q
        .get("kasa")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let lines = match report::load(&st.inner.main, filter.as_deref()).await {
        Ok(l) => l,
        Err(e) => return internal_error("problems", &e),
    };
    let registers: Vec<String> =
        match sqlx::query_scalar("SELECT DISTINCT fiscal_number FROM problems ORDER BY 1")
            .fetch_all(&st.inner.main)
            .await
        {
            Ok(r) => r,
            Err(e) => return internal_error("problems", &e),
        };

    let mut body = String::from(
        "<h1>Журнал проблем</h1><p class=\"small\">Що пішло не так на цьому шлюзі: кожен вид \
         проблеми — один рядок із лічильником. «Переглянуто» лише позначає рядок; якщо проблема \
         повториться, рядок знову стане новим. Те саме показує команда \
         <span class=\"mono\">prro admin problems</span>.</p>",
    );
    // The register filter.
    body.push_str("<form method=\"get\" action=\"/problemy\" class=\"row-form\"><label>Каса ");
    body.push_str("<select name=\"kasa\"><option value=\"\">усі</option>");
    for r in &registers {
        let selected = if filter.as_deref() == Some(r.as_str()) {
            " selected"
        } else {
            ""
        };
        body.push_str(&format!(
            "<option value=\"{}\"{selected}>{}</option>",
            esc(r),
            esc(&report::register_word(r))
        ));
    }
    body.push_str(
        "</select></label> <button class=\"secondary\" type=\"submit\">Показати</button></form>",
    );
    // "Повідомити про проблему" and the last reports.
    body.push_str(&format!(
        "<details class=\"card\"><summary>Повідомити про проблему</summary>\
         <form method=\"post\" action=\"/problemy/povidomyty\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <p><label>Каса (необов'язково) <input name=\"kasa\" value=\"{}\"></label></p>\
         <p><textarea name=\"text\" rows=\"4\" cols=\"60\" maxlength=\"4000\"></textarea></p>\
         <p><button type=\"submit\">Зберегти</button></p></form></details>",
        esc(&sess.csrf),
        esc(filter.as_deref().unwrap_or(""))
    ));
    let reports: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT created_at, fiscal_number, text FROM user_reports ORDER BY rowid DESC LIMIT 20",
    )
    .fetch_all(&st.inner.main)
    .await
    .unwrap_or_default();
    if !reports.is_empty() {
        body.push_str("<h2>Ваші повідомлення</h2><div class=\"card\"><ul>");
        for (at, f, text) in &reports {
            body.push_str(&format!(
                "<li>{} · {} — {}</li>",
                esc(&super::html::kyiv_str(at)),
                esc(&report::register_word(f)),
                esc(text)
            ));
        }
        body.push_str("</ul></div>");
    }

    if lines.is_empty() {
        body.push_str("<p class=\"empty\">Журнал проблем порожній.</p>");
    } else {
        body.push_str("<div class=\"split\">");
        body.push_str(&class_list(&lines));
        body.push_str("<div class=\"split-main\">");
    }
    let mut current: Option<ProblemClass> = None;
    for l in &lines {
        if current != Some(l.class) {
            if current.is_some() {
                body.push_str("</tbody></table></div>");
            }
            body.push_str(&format!(
                "<h2 id=\"{}\">{}</h2><div class=\"table-wrap\"><table><thead><tr>\
                 <th>Що сталося</th><th>Каса</th><th class=\"num\">Разів</th>\
                 <th>Востаннє</th><th>Версія</th><th></th></tr></thead><tbody>",
                class_anchor(l.class),
                badge(l.class.title_uk(), tone(l.class)),
            ));
            current = Some(l.class);
        }
        let mark = if l.is_new {
            format!(
                "{} <form method=\"post\" action=\"/problemy/{}/perehlianuto\" class=\"row-form\">\
                 <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
                 <button class=\"secondary\" type=\"submit\">Переглянуто</button></form>",
                badge("нове", Tone::Warn),
                l.problem_id,
                esc(&sess.csrf)
            )
        } else {
            badge("переглянуто", Tone::Ok)
        };
        body.push_str(&format!(
            "<tr id=\"p{id}\"><td>{expl}<div class=\"small mono\">{kind}{code}</div></td>\
             <td class=\"mono\">{reg}</td><td class=\"num\">{count}</td>\
             <td class=\"when\">{last}<div class=\"small\">вперше {first}</div></td>\
             <td class=\"mono\">{ver}</td><td class=\"mark\">{mark}</td></tr>",
            id = l.problem_id,
            expl = esc(&l.explanation),
            reg = esc(&l.register),
            kind = esc(&l.kind),
            code = if l.code.is_empty() {
                String::new()
            } else {
                format!(" · {}", esc(&l.code))
            },
            count = l.count,
            first = esc(&l.first_seen),
            last = esc(&l.last_seen),
            ver = esc(&l.version),
        ));
    }
    if current.is_some() {
        body.push_str("</tbody></table></div></div></div>");
    }
    signed_in_page_in(
        &st,
        &sess,
        Section::Problems,
        "Журнал проблем",
        false,
        &body,
    )
    .await
}

/// `POST /problemy/:id/perehlianuto` — mark a row "переглянуто".
pub(super) async fn acknowledge(
    State(st): State<AdminUiState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let Some(sess) = session(&st, &headers) else {
        return to_login();
    };
    if !sess.csrf_ok(form.get("csrf").map(String::as_str)) {
        return super::forbidden("Форма застаріла або підроблена. Оновіть сторінку.");
    }
    let now = store::ts(st.inner.clock.now_utc());
    match store::acknowledge(&st.inner.main, id, &now).await {
        Ok(true) => Redirect::to(&format!("/problemy#p{id}")).into_response(),
        Ok(false) => super::pages::not_found().await,
        Err(e) => internal_error("problems", &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(id: i64, class: ProblemClass, is_new: bool) -> report::Line {
        report::Line {
            problem_id: id,
            class,
            register: "4000000001".into(),
            kind: "K".into(),
            code: String::new(),
            explanation: "E".into(),
            count: 1,
            first_seen: String::new(),
            last_seen: String::new(),
            version: "0.1.0".into(),
            is_new,
        }
    }

    /// The side list: only the classes with lines, in the display order, each linking to its
    /// table, with its number of lines (in the class's tone) and its new ones when there are
    /// any.
    #[test]
    fn the_class_list_counts_lines_and_new_ones_per_class() {
        let lines = [
            line(1, ProblemClass::OurDefect, true),
            line(2, ProblemClass::OurDefect, false),
            line(3, ProblemClass::OurDefect, true),
            line(4, ProblemClass::Environment, false),
        ];
        let html = class_list(&lines);
        assert_eq!(
            html,
            format!(
                "<nav class=\"card side-list\" aria-label=\"Види проблем\"><ul>\
                 <li><a href=\"#klas-our_defect\">Можлива вада шлюзу\
                 <span class=\"small\">нових: 2</span></a>\
                 <span class=\"badge bad\">3</span></li>\
                 <li><a href=\"#klas-environment\">{}</a>\
                 <span class=\"badge info\">1</span></li></ul></nav>",
                ProblemClass::Environment.title_uk()
            )
        );
        for class in ProblemClass::ALL {
            assert_eq!(
                class_anchor(class),
                format!("klas-{}", class.as_str().to_ascii_lowercase())
            );
        }
    }
}
