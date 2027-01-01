//! What a person does. Each action is ONE function; the page and the command call the same one.
//! Each writes its `audit` row in its own transaction; an action that was refused wrote nothing.

use chrono::{DateTime, Duration, NaiveDate, Utc};
use prro_license_contract::{AttachmentState, Refusal};
use sqlx::SqliteConnection;

use crate::state::AppState;
use crate::store::{one_register, Register};
use crate::term::{renew, standing, Standing};
use crate::util::{clean, edrpou_ok, tax_number_ok, ts};

/// The most months one extension or benefit gives.
pub const MAX_MONTHS: u32 = 36;
/// A date further than this from today is a typing error.
const MAX_YEARS: i64 = 10;
/// The longest name, and the longest note, in characters.
const MAX_NAME: usize = 200;
const MAX_NOTE: usize = 500;

/// Why an action was not done. Nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotDone {
    #[error("no such register")]
    NoSuchRegister,
    #[error("a test register needs no licence")]
    TestRegister,
    #[error("the number of months is 1 to {MAX_MONTHS}")]
    BadMonths,
    #[error("not a date, or too far from today (YYYY-MM-DD)")]
    BadDate,
    #[error("the basis is paid, benefit, other_product or manual")]
    BadBasis,
    /// For a term of another product, and for a register's owner.
    #[error("this needs a note: whose the term or the register is, and on what evidence")]
    NoteNeeded,
    #[error("the benefit would end before the term that is in force")]
    WouldShorten,
    #[error("a term is in force: the register needs no trial")]
    TermInForce,
    #[error("the register's trial is not over")]
    TrialNotOver,
    #[error("no check has named a dealer that waits for an answer")]
    NoDealerAsked,
    #[error("the register's check now names another dealer: {0}")]
    AnotherDealerAsked(String),
    #[error("no such dealer: add it first")]
    NoSuchDealer,
    #[error("the dealer is suspended")]
    DealerSuspended,
    #[error("there is a dealer with this EDRPOU")]
    DealerExists,
    #[error("dealer 0 is us: its name is set in the config, and it is not suspended")]
    OurselvesInConfig,
    #[error("an EDRPOU is 8 digits (a sole proprietor's number, 10)")]
    BadEdrpou,
    #[error("the name is empty")]
    EmptyName,
    #[error("no such client")]
    NoSuchClient,
    #[error("a tax number is 1 to 20 letters, digits and `-`")]
    BadTaxNumber,
    #[error("the server has no issuing key (`key new`), or was not restarted after it was made")]
    NoIssuingKey,
    #[error("not a file of `delegation make`")]
    NotADelegation,
    #[error("the delegation is not genuine: {0}")]
    DelegationRefused(Refusal),
    #[error("the delegation is for another issuing key, not this server's")]
    DelegationOfAnotherKey,
    #[error("the delegation's term is over")]
    DelegationOver,
}

#[derive(Debug, thiserror::Error)]
pub enum Fail {
    #[error("{0}")]
    NotDone(#[from] NotDone),
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
}

type Done<T> = Result<T, Fail>;

/// One row about a person's action, in the action's own transaction.
pub async fn audit(
    conn: &mut SqliteConnection,
    now: DateTime<Utc>,
    who: &str,
    action: &str,
    subject: &str,
    detail: &str,
) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO audit (at, who, action, subject, detail) VALUES (?, ?, ?, ?, ?)")
        .bind(ts(now))
        .bind(who)
        .bind(action)
        .bind(subject)
        .bind(detail)
        .execute(conn)
        .await?;
    Ok(())
}

/// The register an action is about: known, and a production one.
async fn production(conn: &mut SqliteConnection, fiscal_number: &str) -> Done<Register> {
    let r = one_register(conn, fiscal_number)
        .await?
        .ok_or(NotDone::NoSuchRegister)?;
    if !r.production {
        return Err(NotDone::TestRegister.into());
    }
    Ok(r)
}

// ---------------------------------------------------------------- terms

/// Why a term changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    Paid,
    Benefit,
    /// A term paid to another product that we honour.
    OtherProduct,
    Manual,
}

impl Basis {
    pub const ALL: [Basis; 4] = [
        Basis::Paid,
        Basis::Benefit,
        Basis::OtherProduct,
        Basis::Manual,
    ];

    pub fn word(self) -> &'static str {
        match self {
            Basis::Paid => "paid",
            Basis::Benefit => "benefit",
            Basis::OtherProduct => "other_product",
            Basis::Manual => "manual",
        }
    }

    pub fn of(word: &str) -> Result<Self, NotDone> {
        Self::ALL
            .into_iter()
            .find(|b| b.word() == word.trim())
            .ok_or(NotDone::BadBasis)
    }
}

/// How `paid_until` changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// By the month rule ([`renew`]).
    Months(u32),
    /// To this day, which may cut the term short.
    Until(NaiveDate),
}

/// Change a register's term: the ONE place that writes `paid_until`, with its row of `terms`.
/// The new last paid day.
pub async fn change_term(
    st: &AppState,
    who: &str,
    fiscal_number: &str,
    change: Change,
    basis: Basis,
    note: &str,
) -> Done<NaiveDate> {
    let now = st.now();
    let day = st.day(now);
    let note = clean(note, MAX_NOTE);
    if basis == Basis::OtherProduct && note.is_empty() {
        return Err(NotDone::NoteNeeded.into());
    }
    let mut tx = st.write().await?;
    let reg = production(&mut tx, fiscal_number).await?;
    let from = reg.paid_until;
    let (to, months) = match change {
        Change::Months(m) => {
            if !(1..=MAX_MONTHS).contains(&m) {
                return Err(NotDone::BadMonths.into());
            }
            (renew(from, day, m).ok_or(NotDone::BadDate)?, Some(m))
        }
        Change::Until(to) => {
            if basis == Basis::Benefit && from.is_some_and(|f| f > to) {
                return Err(NotDone::WouldShorten.into());
            }
            (to, None)
        }
    };
    if (to - day).num_days().abs() > MAX_YEARS * 366 {
        return Err(NotDone::BadDate.into());
    }
    sqlx::query(
        "INSERT INTO terms (fiscal_number, at, day, who, from_date, to_date, months, basis, note) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&reg.fiscal_number)
    .bind(ts(now))
    .bind(day.to_string())
    .bind(who)
    .bind(from.map(|d| d.to_string()))
    .bind(to.to_string())
    .bind(months)
    .bind(basis.word())
    .bind(&note)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE registers SET paid_until = ? WHERE fiscal_number = ?")
        .bind(to.to_string())
        .bind(&reg.fiscal_number)
        .execute(&mut *tx)
        .await?;
    let detail = format!(
        "{} -> {to}; {}; {note}",
        from.map_or("-".to_string(), |d| d.to_string()),
        basis.word()
    );
    audit(&mut tx, now, who, "term", &reg.fiscal_number, &detail).await?;
    tx.commit().await?;
    Ok(to)
}

/// Give the trial again: it begins with the register's next check.
pub async fn trial_again(st: &AppState, who: &str, fiscal_number: &str, note: &str) -> Done<()> {
    let now = st.now();
    let note = clean(note, MAX_NOTE);
    let mut tx = st.write().await?;
    let reg = production(&mut tx, fiscal_number).await?;
    match standing(reg.paid_until, reg.trial_started_at, now, st.tz) {
        Standing::Term { .. } => return Err(NotDone::TermInForce.into()),
        Standing::Trial { .. } => return Err(NotDone::TrialNotOver.into()),
        Standing::Nothing => {}
    }
    let waits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM trials WHERE fiscal_number = ? AND started_at IS NULL",
    )
    .bind(&reg.fiscal_number)
    .fetch_one(&mut *tx)
    .await?;
    if waits > 0 {
        return Err(NotDone::TrialNotOver.into());
    }
    sqlx::query("INSERT INTO trials (fiscal_number, given_at, given_by, note) VALUES (?, ?, ?, ?)")
        .bind(&reg.fiscal_number)
        .bind(ts(now))
        .bind(who)
        .bind(&note)
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, now, who, "trial_again", &reg.fiscal_number, &note).await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------- dealers

async fn dealer_id(
    conn: &mut SqliteConnection,
    edrpou: &str,
) -> sqlx::Result<Option<(i64, String)>> {
    sqlx::query_as("SELECT id, status FROM dealers WHERE edrpou = ?")
        .bind(edrpou)
        .fetch_optional(conn)
        .await
}

/// Confirm or refuse the dealer the client named — a first attachment and a change alike.
/// `edrpou` is the one the person has seen: if the client names another by now, nothing is done.
pub async fn answer_dealer(
    st: &AppState,
    who: &str,
    fiscal_number: &str,
    edrpou: &str,
    confirm: bool,
) -> Done<()> {
    let now = st.now();
    let mut tx = st.write().await?;
    let reg = production(&mut tx, fiscal_number).await?;
    let asked = reg.dealer_asked.ok_or(NotDone::NoDealerAsked)?;
    if asked != edrpou.trim() {
        return Err(NotDone::AnotherDealerAsked(asked).into());
    }
    if confirm {
        let (id, status) = dealer_id(&mut tx, &asked)
            .await?
            .ok_or(NotDone::NoSuchDealer)?;
        if status != "active" {
            return Err(NotDone::DealerSuspended.into());
        }
        sqlx::query(
            "UPDATE registers SET dealer_id = ?, attachment = 'confirmed', dealer_asked = NULL \
             WHERE fiscal_number = ?",
        )
        .bind(id)
        .bind(&reg.fiscal_number)
        .execute(&mut *tx)
        .await?;
    } else {
        // The name stays: the gateway goes on naming it, and is answered "refused".
        sqlx::query("UPDATE registers SET attachment = 'refused' WHERE fiscal_number = ?")
            .bind(&reg.fiscal_number)
            .execute(&mut *tx)
            .await?;
    }
    let was = reg.dealer.map_or("-".to_string(), |d| d.edrpou);
    let change = reg.attachment == Some(AttachmentState::ChangeRequested);
    let action = match (confirm, change) {
        (true, false) => "dealer_confirm",
        (false, false) => "dealer_refuse",
        (true, true) => "dealer_change_approve",
        (false, true) => "dealer_change_refuse",
    };
    let detail = format!("{asked} (confirmed before: {was})");
    audit(&mut tx, now, who, action, &reg.fiscal_number, &detail).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn add_dealer(st: &AppState, who: &str, edrpou: &str, name: &str) -> Done<()> {
    let (edrpou, name, now) = (edrpou.trim(), clean(name, MAX_NAME), st.now());
    if !edrpou_ok(edrpou) {
        return Err(NotDone::BadEdrpou.into());
    }
    if name.is_empty() {
        return Err(NotDone::EmptyName.into());
    }
    let mut tx = st.write().await?;
    if dealer_id(&mut tx, edrpou).await?.is_some() {
        return Err(NotDone::DealerExists.into());
    }
    sqlx::query("INSERT INTO dealers (edrpou, name, created_at) VALUES (?, ?, ?)")
        .bind(edrpou)
        .bind(&name)
        .bind(ts(now))
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, now, who, "dealer_add", edrpou, &name).await?;
    tx.commit().await?;
    Ok(())
}

/// What is changed about a dealer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DealerChange {
    Rename(String),
    /// A suspended dealer is confirmed for no register; the ones it has stay with it.
    Suspend,
    Resume,
}

pub async fn change_dealer(
    st: &AppState,
    who: &str,
    edrpou: &str,
    change: &DealerChange,
) -> Done<()> {
    let (edrpou, now) = (edrpou.trim(), st.now());
    let mut tx = st.write().await?;
    let (id, _) = dealer_id(&mut tx, edrpou)
        .await?
        .ok_or(NotDone::NoSuchDealer)?;
    if id == 0 {
        return Err(NotDone::OurselvesInConfig.into());
    }
    let (sql, value, action) = match change {
        DealerChange::Rename(name) => (
            "UPDATE dealers SET name = ? WHERE id = ?",
            clean(name, MAX_NAME),
            "dealer_rename",
        ),
        DealerChange::Suspend => (
            "UPDATE dealers SET status = ? WHERE id = ?",
            "suspended".to_string(),
            "dealer_suspend",
        ),
        DealerChange::Resume => (
            "UPDATE dealers SET status = ? WHERE id = ?",
            "active".to_string(),
            "dealer_resume",
        ),
    };
    if value.is_empty() {
        return Err(NotDone::EmptyName.into());
    }
    sqlx::query(sql)
        .bind(&value)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, now, who, action, edrpou, &value).await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------- clients

/// The client of this tax number has a row.
pub async fn add_client(
    conn: &mut SqliteConnection,
    tax_number: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query("INSERT OR IGNORE INTO clients (tax_number, first_seen_at) VALUES (?, ?)")
        .bind(tax_number)
        .bind(ts(now))
        .execute(conn)
        .await?;
    Ok(())
}

/// Correct whose a register is: the ONE way its tax number changes after its first check. Its term
/// and trial stay; the next check gets a licence with this number.
pub async fn set_tax_number(
    st: &AppState,
    who: &str,
    fiscal_number: &str,
    tax_number: &str,
    note: &str,
) -> Done<()> {
    let (tax_number, note, now) = (tax_number.trim(), clean(note, MAX_NOTE), st.now());
    if !tax_number_ok(tax_number) {
        return Err(NotDone::BadTaxNumber.into());
    }
    // The page offers the number a check named, and a stranger may have named it.
    if note.is_empty() {
        return Err(NotDone::NoteNeeded.into());
    }
    let mut tx = st.write().await?;
    let reg = production(&mut tx, fiscal_number).await?;
    add_client(&mut tx, tax_number, now).await?;
    sqlx::query("UPDATE registers SET tax_number = ? WHERE fiscal_number = ?")
        .bind(tax_number)
        .bind(&reg.fiscal_number)
        .execute(&mut *tx)
        .await?;
    let was = reg.tax_number.unwrap_or_default();
    let detail = format!("{was} -> {tax_number}; {note}");
    audit(&mut tx, now, who, "tax_number", &reg.fiscal_number, &detail).await?;
    tx.commit().await?;
    Ok(())
}

/// Name a client (by the tax number), or clear the name with an empty one.
pub async fn name_client(st: &AppState, who: &str, tax_number: &str, name: &str) -> Done<()> {
    let (tax_number, name, now) = (tax_number.trim(), clean(name, MAX_NAME), st.now());
    let mut tx = st.write().await?;
    let n = sqlx::query("UPDATE clients SET name = ? WHERE tax_number = ?")
        .bind(&name)
        .bind(tax_number)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(NotDone::NoSuchClient.into());
    }
    audit(&mut tx, now, who, "client_name", tax_number, &name).await?;
    tx.commit().await?;
    Ok(())
}

/// A day as a person types it, YYYY-MM-DD.
pub fn parse_day(s: &str) -> Result<NaiveDate, NotDone> {
    NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").map_err(|_| NotDone::BadDate)
}

/// Days from `now` to the end of something.
pub fn days_left(ends: DateTime<Utc>, now: DateTime<Utc>) -> i64 {
    (ends - now).num_seconds().max(0) / Duration::days(1).num_seconds()
}
