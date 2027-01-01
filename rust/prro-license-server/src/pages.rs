//! «Каси», a register's page, «Дилери», «Увага», «Журнал». What a person does here goes through
//! the same functions as the commands ([`crate::actions`]); what a gateway sent was written by
//! a stranger, so every value is escaped.

use axum::extract::{Form, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use chrono::{DateTime, Utc};
use prro_license_contract::{is_fiscal_number, AttachmentState};
use serde::Deserialize;
use sqlx::Row;

use crate::actions::{self, Basis, Change, DealerChange, Fail, NotDone};
use crate::attention::{attention, DelegationSays};
use crate::export;
use crate::keys::install_delegation;
use crate::state::{AppState, Shared};
use crate::store::{all_registers, dealers, licences, one_register, terms, time_of, Register};
use crate::term::{replay, standing, trial_end, Standing};
use crate::web::{
    badge, esc, guard_headers, opt, page, server_error, session, session_of_post, table, when,
};

/// The `who` of everything done here (there is one password).
pub const WHO: &str = "page";
/// The most registers «Каси» shows at once.
const SHOWN: usize = 500;

pub fn routes(base: &str) -> Router<Shared> {
    let p = |path: &str| format!("{base}{path}");
    let r = Router::new()
        .route(&p("/"), get(registers_page))
        .route(
            &p("/register/:fiscal_number"),
            get(register_page).post(register_post),
        )
        .route(&p("/dealers"), get(dealers_page).post(dealers_post))
        .route(&p("/attention"), get(attention_page).post(delegation_post))
        .route(&p("/journal"), get(journal_page))
        .route(&p("/export"), post(export_post));
    if base.is_empty() {
        r
    } else {
        r.route(base, get(registers_page))
    }
}

/// Why an action was not done, in the page's language.
fn words(e: &NotDone) -> String {
    match e {
        NotDone::NoSuchRegister => "такої каси немає".into(),
        NotDone::TestRegister => "тестовій касі ліцензія не потрібна".into(),
        NotDone::BadMonths => format!("кількість місяців — від 1 до {}", actions::MAX_MONTHS),
        NotDone::BadDate => "дата — у вигляді РРРР-ММ-ДД, не надто далека".into(),
        NotDone::BadBasis => "невідома підстава".into(),
        NotDone::NoteNeeded => {
            "потрібна примітка: чий це строк або чия каса і на якій підставі".into()
        }
        NotDone::WouldShorten => "пільга закінчилась би раніше за чинний строк".into(),
        NotDone::TermInForce => "строк діє: пробний період не потрібен".into(),
        NotDone::TrialNotOver => "пробний період ще не закінчився або вже наданий".into(),
        NotDone::NoDealerAsked => "жодна перевірка не назвала дилера, що чекає на відповідь".into(),
        NotDone::AnotherDealerAsked(e) => format!("перевірка вже називає іншого дилера: {e}"),
        NotDone::NoSuchDealer => "такого дилера немає: спершу додайте його".into(),
        NotDone::DealerSuspended => "дилера призупинено".into(),
        NotDone::DealerExists => "дилер з таким ЄДРПОУ вже є".into(),
        NotDone::OurselvesInConfig => {
            "дилер 0 — це ми: назву задає конфігурація, призупинити його не можна".into()
        }
        NotDone::BadEdrpou => "ЄДРПОУ — 8 цифр (номер ФОП — 10)".into(),
        NotDone::EmptyName => "назва порожня".into(),
        NotDone::NoSuchClient => "такого клієнта немає".into(),
        NotDone::BadTaxNumber => "податковий номер — від 1 до 20 літер, цифр і «-»".into(),
        NotDone::NoIssuingKey => {
            "на сервері немає ключа видачі або після його створення сервер не перезапускали".into()
        }
        NotDone::NotADelegation => "це не файл доручення".into(),
        NotDone::DelegationRefused(r) => format!("доручення не справжнє: {r}"),
        NotDone::DelegationOfAnotherKey => "доручення для іншого ключа видачі".into(),
        NotDone::DelegationOver => "строк доручення минув".into(),
    }
}

/// Back to `path`, or why the action was not done.
fn done<T>(st: &AppState, csrf: &str, path: &str, r: Result<T, Fail>) -> Response {
    let back = format!("{}{path}", st.cfg.base_path);
    match r {
        Ok(_) => Redirect::to(&back).into_response(),
        Err(Fail::NotDone(e)) => {
            let body = format!(
                "<p class=\"err\">Не зроблено: {}.</p><p><a href=\"{}\">Назад</a></p>",
                esc(&words(&e)),
                esc(&back)
            );
            let mut r = page(st, "Не зроблено", Some(csrf), &body);
            *r.status_mut() = StatusCode::BAD_REQUEST;
            r
        }
        Err(Fail::Db(e)) => server_error(e),
    }
}

fn no_such_action() -> Response {
    (StatusCode::BAD_REQUEST, "немає такої дії").into_response()
}

fn no_such_register() -> Response {
    (StatusCode::NOT_FOUND, "такої каси немає").into_response()
}

fn token(csrf: &str) -> String {
    format!(
        "<input type=\"hidden\" name=\"csrf\" value=\"{}\">",
        esc(csrf)
    )
}

fn register_link(st: &AppState, fiscal_number: &str) -> String {
    let f = esc(fiscal_number);
    format!(
        "<a href=\"{}/register/{f}\">{f}</a>",
        esc(&st.cfg.base_path)
    )
}

fn dealer_words(r: &Register) -> String {
    let own = match &r.dealer {
        Some(d) => format!("{} {}", esc(&d.edrpou), esc(&d.name)),
        None => "—".into(),
    };
    let asked = opt(r.dealer_asked.as_deref());
    match r.attachment {
        Some(AttachmentState::Requested) => {
            format!(
                "{} {asked}",
                badge("y", "названо перевіркою, не підтверджено")
            )
        }
        Some(AttachmentState::ChangeRequested) => {
            format!(
                "{own}<br>{} {asked}",
                badge("y", "перевірка називає іншого")
            )
        }
        Some(AttachmentState::Refused) => format!("{own}<br>{} {asked}", badge("n", "відмовлено")),
        _ => own,
    }
}

/// The state and what is left of it: whole days to the end of the last paid day or of the trial.
fn state_cells(st: &AppState, r: &Register, now: DateTime<Utc>) -> [String; 3] {
    if !r.production {
        return [badge("n", "тестова"), "—".into(), "—".into()];
    }
    let paid = r
        .paid_until
        .map_or("—".to_string(), |d| d.format("%d.%m.%Y").to_string());
    match standing(r.paid_until, r.trial_started_at, now, st.tz) {
        Standing::Term { .. } => {
            let left = r.paid_until.map_or(0, |d| (d - st.day(now)).num_days());
            if left < 0 {
                [badge("y", "пільгові дні"), paid, "0".into()]
            } else {
                [badge("g", "ліцензія"), paid, left.to_string()]
            }
        }
        Standing::Trial { ends, .. } => [
            badge("y", "пробний період"),
            format!("{paid}<br>пробний до {}", when(st, ends)),
            actions::days_left(ends, now).to_string(),
        ],
        Standing::Nothing => [badge("r", "без ліцензії"), paid, "0".into()],
    }
}

fn register_rows(st: &AppState, list: &[Register], now: DateTime<Utc>) -> Vec<Vec<String>> {
    list.iter()
        .map(|r| {
            let [state, paid, left] = state_cells(st, r, now);
            let mut client = format!("{}<br>{}", opt(r.tax_number.as_deref()), esc(&r.client));
            if let Some(other) = r.another_tax_number() {
                client.push_str(&format!(
                    "<br>{} {}",
                    badge("y", "перевірка називає"),
                    esc(other)
                ));
            }
            vec![
                register_link(st, &r.fiscal_number),
                client,
                state,
                paid,
                left,
                dealer_words(r),
                when(st, r.last_seen_at),
                opt(r.gateway_version.as_deref()),
            ]
        })
        .collect()
}

const REGISTER_HEAD: [&str; 8] = [
    "ФН",
    "Клієнт",
    "Стан",
    "Сплачено до",
    "Днів лишилось",
    "Дилер",
    "Остання перевірка",
    "Версія",
];

#[derive(Deserialize)]
struct Search {
    #[serde(default)]
    q: String,
}

async fn registers_page(
    State(st): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<Search>,
) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let all = async { all_registers(&mut *st.pool.acquire().await?).await }.await;
    let all = match all {
        Ok(a) => a,
        Err(e) => return server_error(e),
    };
    let total = all.len();
    let q = q.q.trim().to_string();
    let wanted = q.to_lowercase();
    let mut found: Vec<Register> = all
        .into_iter()
        .filter(|r| {
            wanted.is_empty()
                || r.fiscal_number.contains(&wanted)
                || r.tax_number
                    .as_deref()
                    .is_some_and(|t| t.to_lowercase().contains(&wanted))
                || r.client.to_lowercase().contains(&wanted)
        })
        .collect();
    let matched = found.len();
    found.truncate(SHOWN);
    let base = esc(&st.cfg.base_path);
    let body = format!(
        "<form method=\"get\" action=\"{base}/\"><input name=\"q\" size=\"30\" value=\"{}\"> \
         <button>Знайти</button></form><p>Кас: {total}, знайдено: {matched}, показано: {}.</p>{}\
         <form method=\"post\" action=\"{base}/export\">{}\
         <button name=\"action\" value=\"csv\">Каси зі строками (CSV)</button> \
         <button name=\"action\" value=\"json\">Усі дані (JSON)</button></form>",
        esc(&q),
        found.len(),
        table(&REGISTER_HEAD, &register_rows(&st, &found, st.now())),
        token(&csrf),
    );
    page(&st, "Каси", Some(&csrf), &body)
}

// ---------------------------------------------------------------- one register

fn basis_words(word: &str) -> &str {
    match word {
        "paid" => "оплата",
        "benefit" => "пільга",
        "other_product" => "сплачено за інший продукт",
        "manual" => "вручну",
        other => other,
    }
}

fn kind_words(word: &str) -> &str {
    match word {
        "trial" => "пробна",
        "paid" => "сплачена",
        "benefit" => "пільгова",
        other => other,
    }
}

async fn register_page(
    State(st): State<Shared>,
    headers: HeaderMap,
    Path(fiscal_number): Path<String>,
) -> Response {
    if !is_fiscal_number(&fiscal_number) {
        return no_such_register();
    }
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    match register_body(&st, &fiscal_number, &csrf).await {
        Ok(Some(b)) => page(&st, &format!("Каса {fiscal_number}"), Some(&csrf), &b),
        Ok(None) => no_such_register(),
        Err(e) => server_error(e),
    }
}

async fn register_body(
    st: &AppState,
    fiscal_number: &str,
    csrf: &str,
) -> sqlx::Result<Option<String>> {
    let mut conn = st.pool.acquire().await?;
    let Some(r) = one_register(&mut conn, fiscal_number).await? else {
        return Ok(None);
    };
    let log = terms(&mut conn, fiscal_number).await?;
    let issued = licences(&mut conn, fiscal_number, 100).await?;
    let trials = sqlx::query(
        "SELECT given_at, given_by, note, started_at FROM trials WHERE fiscal_number = ? \
         ORDER BY id DESC",
    )
    .bind(fiscal_number)
    .fetch_all(&mut *conn)
    .await?;
    let now = st.now();
    let mut b = table(
        &REGISTER_HEAD,
        &register_rows(st, std::slice::from_ref(&r), now),
    );
    b.push_str(&format!(
        "<p>Вперше: {}. Установка: {}.</p>",
        when(st, r.first_seen_at),
        opt(r.install_id.as_deref())
    ));
    if !r.production {
        return Ok(Some(b));
    }
    b.push_str(&forms(st, &r, csrf));

    b.push_str("<h2>Журнал строків</h2>");
    let rows: Vec<_> = log.iter().map(|t| t.row.clone()).collect();
    if replay(&rows) != Ok(r.paid_until) {
        b.push_str("<p class=\"err\">Строк каси не збігається з журналом.</p>");
    }
    let rows: Vec<Vec<String>> = log
        .iter()
        .rev()
        .map(|t| {
            Ok(vec![
                when(st, time_of(&t.at)?),
                esc(&t.who),
                t.row
                    .from
                    .map_or("—".to_string(), |d| d.format("%d.%m.%Y").to_string()),
                t.row.to.format("%d.%m.%Y").to_string(),
                t.row
                    .months
                    .map_or("до дати".to_string(), |m| m.to_string()),
                esc(basis_words(&t.basis)),
                esc(&t.note),
            ])
        })
        .collect::<sqlx::Result<_>>()?;
    b.push_str(&table(
        &[
            "Коли",
            "Хто",
            "Було до",
            "Стало до",
            "Місяців",
            "Підстава",
            "Примітка",
        ],
        &rows,
    ));

    b.push_str("<h2>Пробні періоди</h2>");
    let rows: Vec<Vec<String>> = trials
        .iter()
        .map(|t| {
            let by: String = t.try_get(1)?;
            let note: String = t.try_get(2)?;
            let started: Option<String> = t.try_get(3)?;
            let (from, to) = match started.as_deref().map(time_of).transpose()? {
                Some(s) => (when(st, s), when(st, trial_end(s))),
                None => ("з наступною перевіркою".into(), "—".into()),
            };
            Ok(vec![
                when(st, time_of(t.try_get(0)?)?),
                if by == "check" {
                    "перша перевірка".into()
                } else {
                    esc(&by)
                },
                from,
                to,
                esc(&note),
            ])
        })
        .collect::<sqlx::Result<_>>()?;
    b.push_str(&table(
        &["Надано", "Ким", "Почався", "Кінець", "Примітка"],
        &rows,
    ));

    b.push_str("<h2>Видані ліцензії</h2>");
    let rows: Vec<Vec<String>> = issued
        .iter()
        .map(|l| {
            vec![
                l.serial.to_string(),
                esc(kind_words(&l.kind)),
                when(st, l.issued_at),
                when(st, l.valid_to),
                esc(&l.tax_number),
                opt(Some(&l.dealer)),
            ]
        })
        .collect();
    b.push_str(&table(
        &["№", "Вид", "Видано", "Діє до", "Податковий номер", "Дилер"],
        &rows,
    ));
    Ok(Some(b))
}

/// What a person may do with a production register.
fn forms(st: &AppState, r: &Register, csrf: &str) -> String {
    let open = format!(
        "<form method=\"post\" action=\"{}/register/{}\">{}",
        esc(&st.cfg.base_path),
        esc(&r.fiscal_number),
        token(csrf)
    );
    let basis = |allowed: &[Basis]| {
        let options: String = allowed
            .iter()
            .map(|b| {
                format!(
                    "<option value=\"{}\">{}</option>",
                    b.word(),
                    basis_words(b.word())
                )
            })
            .collect();
        format!("<label>Підстава <select name=\"basis\">{options}</select></label>")
    };
    let note = "<label>Примітка <input name=\"note\" size=\"40\"></label>";
    let mut b = format!(
        "<h2>Дії</h2>\
         {open}<label>Продовжити на, місяців <input name=\"months\" size=\"3\" value=\"1\"></label> \
         {} {note} <button name=\"action\" value=\"extend\">Продовжити</button></form>\
         {open}<label>Строк до (РРРР-ММ-ДД) <input name=\"until\" size=\"10\"></label> \
         {} {note} <button name=\"action\" value=\"until\">Встановити дату</button></form>\
         {open}<label>Пільга: місяців <input name=\"months\" size=\"3\"></label> \
         <label>або до (РРРР-ММ-ДД) <input name=\"until\" size=\"10\"></label> \
         {note} <button name=\"action\" value=\"benefit\">Надати пільгу</button></form>\
         {open}{note} <button name=\"action\" value=\"trial\">Надати пробний період ще раз</button></form>",
        basis(&[Basis::Paid, Basis::Manual]),
        basis(&[Basis::OtherProduct, Basis::Manual, Basis::Paid]),
    );
    if let Some(asked) = &r.dealer_asked {
        b.push_str(&format!(
            "{open}<input type=\"hidden\" name=\"dealer\" value=\"{0}\">\
             Дилера {0} назвала перевірка від шлюзу. Це не перевірено: спершу спитайте клієнта. \
             <button name=\"action\" value=\"dealer_confirm\">Підтвердити</button> \
             <button name=\"action\" value=\"dealer_refuse\">Відмовити</button></form>",
            esc(asked)
        ));
    }
    b.push_str(&format!(
        "{open}<label>Податковий номер власника <input name=\"tax_number\" size=\"20\" \
         value=\"{}\"></label> {note} \
         <button name=\"action\" value=\"tax_number\">Виправити</button></form>",
        esc(r.another_tax_number().unwrap_or_default())
    ));
    if r.tax_number.is_some() {
        b.push_str(&format!(
            "{open}<label>Назва клієнта <input name=\"name\" size=\"40\" value=\"{}\"></label> \
             <button name=\"action\" value=\"client_name\">Зберегти</button></form>",
            esc(&r.client)
        ));
    }
    b
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RegisterForm {
    csrf: String,
    action: String,
    months: String,
    until: String,
    basis: String,
    note: String,
    dealer: String,
    name: String,
    tax_number: String,
}

async fn register_post(
    State(st): State<Shared>,
    headers: HeaderMap,
    Path(fiscal_number): Path<String>,
    Form(f): Form<RegisterForm>,
) -> Response {
    // The way back is built from it, and a header holds no line break.
    if !is_fiscal_number(&fiscal_number) {
        return no_such_register();
    }
    let csrf = match session_of_post(&st, &headers, &f.csrf) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let Some(r) = register_action(&st, &fiscal_number, &f).await else {
        return no_such_action();
    };
    // A register that is not there has no page to go back to.
    let path = match &r {
        Err(Fail::NotDone(NotDone::NoSuchRegister)) => "/".to_string(),
        _ => format!("/register/{fiscal_number}"),
    };
    done(&st, &csrf, &path, r)
}

async fn register_action(
    st: &AppState,
    fiscal_number: &str,
    f: &RegisterForm,
) -> Option<Result<(), Fail>> {
    let months = || {
        f.months
            .trim()
            .parse()
            .map(Change::Months)
            .map_err(|_| NotDone::BadMonths)
    };
    let until = || actions::parse_day(&f.until).map(Change::Until);
    let term = match f.action.as_str() {
        "extend" => Some(months().and_then(|c| Ok((c, Basis::of(&f.basis)?)))),
        "until" => Some(until().and_then(|c| Ok((c, Basis::of(&f.basis)?)))),
        "benefit" if f.until.trim().is_empty() => Some(months().map(|c| (c, Basis::Benefit))),
        "benefit" if f.months.trim().is_empty() => Some(until().map(|c| (c, Basis::Benefit))),
        // Both were filled in: which one is meant is not ours to guess.
        "benefit" => Some(Err(NotDone::BadMonths)),
        _ => None,
    };
    if let Some(term) = term {
        return Some(match term {
            Ok((change, basis)) => {
                actions::change_term(st, WHO, fiscal_number, change, basis, &f.note)
                    .await
                    .map(|_| ())
            }
            Err(e) => Err(e.into()),
        });
    }
    Some(match f.action.as_str() {
        "trial" => actions::trial_again(st, WHO, fiscal_number, &f.note).await,
        "dealer_confirm" => actions::answer_dealer(st, WHO, fiscal_number, &f.dealer, true).await,
        "dealer_refuse" => actions::answer_dealer(st, WHO, fiscal_number, &f.dealer, false).await,
        "tax_number" => {
            actions::set_tax_number(st, WHO, fiscal_number, &f.tax_number, &f.note).await
        }
        "client_name" => {
            let tax_number =
                async { one_register(&mut *st.pool.acquire().await?, fiscal_number).await }.await;
            match tax_number {
                Ok(Some(Register {
                    tax_number: Some(t),
                    ..
                })) => actions::name_client(st, WHO, &t, &f.name).await,
                Ok(_) => Err(NotDone::NoSuchClient.into()),
                Err(e) => Err(e.into()),
            }
        }
        _ => return None,
    })
}

// ---------------------------------------------------------------- dealers

async fn dealers_page(State(st): State<Shared>, headers: HeaderMap) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    match dealers_body(&st, &csrf).await {
        Ok(b) => page(&st, "Дилери", Some(&csrf), &b),
        Err(e) => server_error(e),
    }
}

async fn dealers_body(st: &AppState, csrf: &str) -> sqlx::Result<String> {
    let mut conn = st.pool.acquire().await?;
    let list = dealers(&mut conn).await?;
    let registers = all_registers(&mut conn).await?;
    let now = st.now();
    let open = format!(
        "<form class=\"i\" method=\"post\" action=\"{}/dealers\">{}",
        esc(&st.cfg.base_path),
        token(csrf)
    );
    let rows: Vec<Vec<String>> = list
        .iter()
        .map(|d| {
            let own = || {
                registers
                    .iter()
                    .filter(|r| r.dealer.as_ref().is_some_and(|x| x.id == d.id))
            };
            let paid = own()
                .filter(|r| {
                    matches!(
                        standing(r.paid_until, r.trial_started_at, now, st.tz),
                        Standing::Term { .. }
                    )
                })
                .count();
            let act = if d.id == 0 {
                "це ми (назву задає конфігурація)".to_string()
            } else {
                let (action, text) = if d.active {
                    ("suspend", "Призупинити")
                } else {
                    ("resume", "Відновити")
                };
                let e = esc(&d.edrpou);
                format!(
                    "{open}<input type=\"hidden\" name=\"edrpou\" value=\"{e}\">\
                     <input name=\"name\" value=\"{}\"> \
                     <button name=\"action\" value=\"rename\">Перейменувати</button> \
                     <button name=\"action\" value=\"{action}\">{text}</button></form>",
                    esc(&d.name)
                )
            };
            vec![
                esc(&d.edrpou),
                esc(&d.name),
                if d.active {
                    badge("g", "діє")
                } else {
                    badge("n", "призупинено")
                },
                own().count().to_string(),
                paid.to_string(),
                act,
            ]
        })
        .collect();
    Ok(format!(
        "{}<h2>Новий дилер</h2>{open}<label>ЄДРПОУ <input name=\"edrpou\" size=\"10\"></label> \
         <label>Назва <input name=\"name\" size=\"40\"></label> \
         <button name=\"action\" value=\"add\">Додати</button></form>",
        table(&["ЄДРПОУ", "Назва", "Стан", "Кас", "Зі строком", ""], &rows)
    ))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DealerForm {
    csrf: String,
    action: String,
    edrpou: String,
    name: String,
}

async fn dealers_post(
    State(st): State<Shared>,
    headers: HeaderMap,
    Form(f): Form<DealerForm>,
) -> Response {
    let csrf = match session_of_post(&st, &headers, &f.csrf) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let change = match f.action.as_str() {
        "add" => None,
        "rename" => Some(DealerChange::Rename(f.name.clone())),
        "suspend" => Some(DealerChange::Suspend),
        "resume" => Some(DealerChange::Resume),
        _ => return no_such_action(),
    };
    let r = match change {
        None => actions::add_dealer(&st, WHO, &f.edrpou, &f.name).await,
        Some(c) => actions::change_dealer(&st, WHO, &f.edrpou, &c).await,
    };
    done(&st, &csrf, "/dealers", r)
}

// ---------------------------------------------------------------- attention

async fn attention_page(State(st): State<Shared>, headers: HeaderMap) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let a = match attention(&st).await {
        Ok(a) => a,
        Err(e) => return server_error(e),
    };
    let now = st.now();
    let mut b = String::from("<h2>Доручення на видачу ліцензій</h2>");
    b.push_str(&match a.delegation {
        DelegationSays::NoneInForce => format!(
            "<p>{} Ліцензії не видаються: {}.</p>",
            badge("r", "немає чинного доручення"),
            if st.key.is_some() {
                "встановіть доручення для ключа цього сервера"
            } else {
                "на сервері немає ключа видачі"
            }
        ),
        DelegationSays::EndsSoon(t) => format!(
            "<p>{} {} — підготуйте нове.</p>",
            badge("y", "закінчується"),
            when(&st, t)
        ),
        DelegationSays::Fine(t) => format!("<p>{} до {}</p>", badge("g", "діє"), when(&st, t)),
    });
    if let Some(key) = &st.key {
        b.push_str(&format!(
            "<p>Відкритий ключ видачі цього сервера: <code>{}</code></p>",
            esc(key.public_hex())
        ));
    }
    b.push_str(&format!(
        "<form method=\"post\" action=\"{}/attention\">{}\
         <label>Вміст файла доручення<br><textarea name=\"delegation\" rows=\"4\" cols=\"80\">\
         </textarea></label><br><button>Встановити</button></form>",
        esc(&st.cfg.base_path),
        token(&csrf)
    ));
    b.push_str("<h2>Нові пробні періоди (за 7 днів)</h2>");
    let rows: Vec<Vec<String>> = a
        .new_trials
        .iter()
        .map(|(started, by_person, r)| {
            vec![
                register_link(&st, &r.fiscal_number),
                format!("{} {}", opt(r.tax_number.as_deref()), esc(&r.client)),
                when(&st, *started),
                if *by_person {
                    "надано ще раз".into()
                } else {
                    "перша перевірка".into()
                },
                opt(r.install_id.as_deref()),
            ]
        })
        .collect();
    b.push_str(&table(
        &["ФН", "Клієнт", "Почався", "Як", "Установка"],
        &rows,
    ));
    for (title, list) in [
        ("Пробний період закінчується (3 дні)", &a.trials_ending),
        (
            "Строк закінчується (7 днів) або діють пільгові дні",
            &a.terms_ending,
        ),
        (
            "Перевірка від шлюзу назвала дилера: не перевірено, спершу спитайте клієнта",
            &a.dealers_asked,
        ),
        (
            "Остання перевірка назвала інший податковий номер",
            &a.owner_disputed,
        ),
        ("Не було на зв'язку 30 днів, а строк діє", &a.not_seen),
    ] {
        b.push_str(&format!("<h2>{}</h2>", esc(title)));
        b.push_str(&table(&REGISTER_HEAD, &register_rows(&st, list, now)));
    }
    page(&st, "Увага", Some(&csrf), &b)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DelegationForm {
    csrf: String,
    delegation: String,
}

async fn delegation_post(
    State(st): State<Shared>,
    headers: HeaderMap,
    Form(f): Form<DelegationForm>,
) -> Response {
    let csrf = match session_of_post(&st, &headers, &f.csrf) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let r = install_delegation(&st, WHO, &f.delegation).await;
    done(&st, &csrf, "/attention", r)
}

// ---------------------------------------------------------------- journal, export

async fn journal_page(State(st): State<Shared>, headers: HeaderMap) -> Response {
    let csrf = match session(&st, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let rows = sqlx::query(
        "SELECT at, who, action, subject, detail FROM audit ORDER BY id DESC LIMIT 500",
    )
    .fetch_all(&st.pool)
    .await
    .and_then(|rows| {
        rows.iter()
            .map(|r| {
                Ok(vec![
                    when(&st, time_of(r.try_get(0)?)?),
                    esc(r.try_get(1)?),
                    esc(r.try_get(2)?),
                    esc(r.try_get(3)?),
                    esc(r.try_get(4)?),
                ])
            })
            .collect::<sqlx::Result<Vec<_>>>()
    });
    match rows {
        Ok(rows) => page(
            &st,
            "Журнал",
            Some(&csrf),
            &table(&["Коли", "Хто", "Дія", "Про кого", "Деталі"], &rows),
        ),
        Err(e) => server_error(e),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ExportForm {
    csrf: String,
    action: String,
}

async fn export_post(
    State(st): State<Shared>,
    headers: HeaderMap,
    Form(f): Form<ExportForm>,
) -> Response {
    let csrf = match session_of_post(&st, &headers, &f.csrf) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let (name, kind, made) = match f.action.as_str() {
        "json" => (
            "licenses.json",
            "application/json",
            export::everything(&st, WHO).await.map(|v| v.to_string()),
        ),
        "csv" => (
            "registers.csv",
            "text/csv; charset=utf-8",
            export::registers_csv(&st, WHO).await,
        ),
        _ => return no_such_action(),
    };
    let text = match made {
        Ok(t) => t,
        Err(e) => return done(&st, &csrf, "/", Err::<(), _>(e)),
    };
    let mut r = ([(header::CONTENT_TYPE, kind)], text).into_response();
    guard_headers(&mut r);
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        r.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    r
}
