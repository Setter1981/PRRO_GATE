//! Reading the database: a register with its client and dealer, and its rows of each log.

use chrono::{DateTime, NaiveDate, Utc};
use prro_license_contract::{AttachmentState, SignedLicence};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};

use crate::term::TermRow;

fn decode(e: impl std::fmt::Display) -> sqlx::Error {
    sqlx::Error::Decode(e.to_string().into())
}

pub fn day_of(s: &str) -> sqlx::Result<NaiveDate> {
    s.parse().map_err(decode)
}

pub fn time_of(s: &str) -> sqlx::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .map_err(decode)
}

pub fn attachment_word(a: AttachmentState) -> &'static str {
    match a {
        AttachmentState::Requested => "requested",
        AttachmentState::Confirmed => "confirmed",
        AttachmentState::Refused => "refused",
        AttachmentState::ChangeRequested => "change_requested",
        AttachmentState::Unknown => "unknown",
    }
}

fn attachment_of(s: &str) -> sqlx::Result<AttachmentState> {
    Ok(match s {
        "requested" => AttachmentState::Requested,
        "confirmed" => AttachmentState::Confirmed,
        "refused" => AttachmentState::Refused,
        "change_requested" => AttachmentState::ChangeRequested,
        other => return Err(decode(format!("attachment {other:?}"))),
    })
}

#[derive(Debug, Clone)]
pub struct Dealer {
    pub id: i64,
    pub edrpou: String,
    pub name: String,
    pub active: bool,
}

#[derive(Debug, Clone)]
pub struct Register {
    pub fiscal_number: String,
    pub production: bool,
    /// Whose it is: set by its first check as a production register, changed by a person only.
    pub tax_number: Option<String>,
    /// The number the last check named.
    pub tax_number_asked: Option<String>,
    pub client: String,
    /// The confirmed dealer.
    pub dealer: Option<Dealer>,
    pub attachment: Option<AttachmentState>,
    /// The EDRPOU the client named, while it waits or after it was refused.
    pub dealer_asked: Option<String>,
    pub paid_until: Option<NaiveDate>,
    pub trial_started_at: Option<DateTime<Utc>>,
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub gateway_version: Option<String>,
    pub install_id: Option<String>,
}

impl Register {
    /// The tax number the last check named, when it is not the owner's.
    pub fn another_tax_number(&self) -> Option<&str> {
        self.tax_number_asked
            .as_deref()
            .filter(|asked| self.tax_number.as_deref() != Some(asked))
    }
}

const REGISTERS: &str = "SELECT r.fiscal_number, r.production, r.tax_number, \
    COALESCE(c.name, ''), d.id, d.edrpou, d.name, d.status, r.attachment, r.dealer_asked, \
    r.paid_until, r.trial_started_at, r.first_seen_at, r.last_seen_at, r.gateway_version, \
    r.install_id, r.tax_number_asked FROM registers r LEFT JOIN clients c ON c.tax_number = r.tax_number \
    LEFT JOIN dealers d ON d.id = r.dealer_id";

fn register(r: &SqliteRow) -> sqlx::Result<Register> {
    let text = |i: usize| r.try_get::<Option<String>, _>(i);
    let dealer = match r.try_get::<Option<i64>, _>(4)? {
        Some(id) => Some(Dealer {
            id,
            edrpou: r.try_get(5)?,
            name: r.try_get(6)?,
            active: r.try_get::<String, _>(7)? == "active",
        }),
        None => None,
    };
    Ok(Register {
        fiscal_number: r.try_get(0)?,
        production: r.try_get::<i64, _>(1)? != 0,
        tax_number: text(2)?,
        tax_number_asked: text(16)?,
        client: r.try_get(3)?,
        dealer,
        attachment: text(8)?.as_deref().map(attachment_of).transpose()?,
        dealer_asked: text(9)?,
        paid_until: text(10)?.as_deref().map(day_of).transpose()?,
        trial_started_at: text(11)?.as_deref().map(time_of).transpose()?,
        first_seen_at: time_of(&r.try_get::<String, _>(12)?)?,
        last_seen_at: time_of(&r.try_get::<String, _>(13)?)?,
        gateway_version: text(14)?,
        install_id: text(15)?,
    })
}

pub async fn one_register(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
) -> sqlx::Result<Option<Register>> {
    sqlx::query(&format!("{REGISTERS} WHERE r.fiscal_number = ?"))
        .bind(fiscal_number)
        .fetch_optional(conn)
        .await?
        .as_ref()
        .map(register)
        .transpose()
}

/// Every register, production first, by client and fiscal number.
pub async fn all_registers(conn: &mut SqliteConnection) -> sqlx::Result<Vec<Register>> {
    sqlx::query(&format!(
        "{REGISTERS} ORDER BY r.production DESC, r.tax_number, r.fiscal_number"
    ))
    .fetch_all(conn)
    .await?
    .iter()
    .map(register)
    .collect()
}

pub async fn dealers(conn: &mut SqliteConnection) -> sqlx::Result<Vec<Dealer>> {
    sqlx::query("SELECT id, edrpou, name, status FROM dealers ORDER BY id")
        .fetch_all(conn)
        .await?
        .iter()
        .map(|r| {
            Ok(Dealer {
                id: r.try_get(0)?,
                edrpou: r.try_get(1)?,
                name: r.try_get(2)?,
                active: r.try_get::<String, _>(3)? == "active",
            })
        })
        .collect()
}

/// A row of `terms` with what the pages show of it.
#[derive(Debug, Clone)]
pub struct Term {
    pub row: TermRow,
    pub at: String,
    pub who: String,
    pub basis: String,
    pub note: String,
}

/// The register's log of terms, oldest first.
pub async fn terms(conn: &mut SqliteConnection, fiscal_number: &str) -> sqlx::Result<Vec<Term>> {
    sqlx::query(
        "SELECT day, from_date, to_date, months, at, who, basis, note FROM terms \
         WHERE fiscal_number = ? ORDER BY id",
    )
    .bind(fiscal_number)
    .fetch_all(conn)
    .await?
    .iter()
    .map(|r| {
        Ok(Term {
            row: TermRow {
                day: day_of(r.try_get(0)?)?,
                from: r
                    .try_get::<Option<String>, _>(1)?
                    .as_deref()
                    .map(day_of)
                    .transpose()?,
                to: day_of(r.try_get(2)?)?,
                months: r.try_get(3)?,
            },
            at: r.try_get(4)?,
            who: r.try_get(5)?,
            basis: r.try_get(6)?,
            note: r.try_get(7)?,
        })
    })
    .collect()
}

/// A licence as it was issued.
#[derive(Debug, Clone)]
pub struct Issued {
    pub serial: i64,
    pub kind: String,
    pub tax_number: String,
    pub dealer: String,
    pub issued_at: DateTime<Utc>,
    pub valid_to: DateTime<Utc>,
    pub signed: SignedLicence,
}

/// The register's licences, newest first.
pub async fn licences(
    conn: &mut SqliteConnection,
    fiscal_number: &str,
    limit: i64,
) -> sqlx::Result<Vec<Issued>> {
    sqlx::query(
        "SELECT l.serial, l.kind, l.tax_number, l.dealer, l.issued_at, l.valid_to, l.licence, \
         l.signature, d.delegation, d.signature FROM licences l \
         JOIN delegations d ON d.id = l.delegation_id \
         WHERE l.fiscal_number = ? ORDER BY l.serial DESC LIMIT ?",
    )
    .bind(fiscal_number)
    .bind(limit)
    .fetch_all(conn)
    .await?
    .iter()
    .map(|r| {
        Ok(Issued {
            serial: r.try_get(0)?,
            kind: r.try_get(1)?,
            tax_number: r.try_get(2)?,
            dealer: r.try_get(3)?,
            issued_at: time_of(r.try_get(4)?)?,
            valid_to: time_of(r.try_get(5)?)?,
            signed: SignedLicence {
                licence: r.try_get(6)?,
                signature: r.try_get(7)?,
                delegation: r.try_get(8)?,
                delegation_signature: r.try_get(9)?,
            },
        })
    })
    .collect()
}
