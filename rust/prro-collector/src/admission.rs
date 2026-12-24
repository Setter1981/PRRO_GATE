//! Admission at the first exchange: a new installation WITHOUT an enrollment key.
//!
//! Its secret is bound at the first request and ONE small card is kept (`admission_cards`: who
//! it says it is, its registers and businesses, when it was seen) — nothing else of any body it
//! sends. It is let in by the operator's list of clients ([`client_add`]: a business's tax
//! number, how many PCs, until when) in the very request that shows a register of that
//! business, or by a person ([`admit`]). A person may refuse it ([`refuse`]): then only a live
//! enrollment key lets it in, never the list, never a person.
//!
//! The commands of `prro-collector` and the page «Допуск» ([`crate::admission_page`]) call the
//! same functions here.
//!
//! Anybody can reach this road, so it is bounded: the card is cut to size, the waiting cards
//! are counted, new cards are limited per hour — altogether and per address ([`crate::config::
//! AdmissionCfg`]) — and a card not seen for `[retention] waiting_days` goes.

use std::collections::BTreeMap;
use std::net::IpAddr;

use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};
use prro_telemetry_contract::{Register, ADMISSION_CARD, ADMISSION_HEADER};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqliteConnection, SqlitePool};

use crate::auth::{RESERVED_HAND, RESERVED_LIST};
use crate::config::SilenceCfg;
use crate::state::AppState;
use crate::store::{insert_installation, tax_number_ok, NewInstallation};
use crate::util::{parse_day, truncate, ts};

/// The largest `client add --count`.
pub const MAX_COUNT: u32 = 1000;
/// The shortest beginning of an install id [`admit`] and [`refuse`] take.
pub const MIN_PREFIX: usize = 4;

/// What a request says about admission by its [`ADMISSION_HEADER`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Understands {
    /// No header: a gateway from before admission.
    No,
    Yes,
    /// Yes, and this report is shown for the card only: never stored, whoever sent it.
    CardOnly,
}

impl Understands {
    pub fn of(headers: &HeaderMap) -> Self {
        match headers.get(ADMISSION_HEADER) {
            None => Self::No,
            Some(v) if v.as_bytes() == ADMISSION_CARD.as_bytes() => Self::CardOnly,
            Some(_) => Self::Yes,
        }
    }
}

/// A register as a card keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardRegister {
    pub fiscal_number: String,
    pub tax_number: String,
}

/// A business as a card keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardBusiness {
    pub tax_number: String,
    pub name: String,
}

/// What a request of a stranger shows.
pub struct Seen<'a> {
    pub version: &'a str,
    pub platform: Option<&'a str>,
    /// `None` — a pulse: it carries no registers.
    pub registers: Option<&'a [Register]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Waiting,
    /// The list let it in: it is in `installations` now.
    Admitted,
    Refused,
    /// The waiting list is full, or too many new cards this hour: later. No row was made.
    Later,
    /// More registers than a card takes. No row was made or changed.
    TooManyRegisters,
}

/// Cut to `max` bytes, without control characters.
fn cut(s: &str, max: usize) -> String {
    let clean: String = s.trim().chars().filter(|c| !c.is_control()).collect();
    truncate(&clean, max).trim_end().to_string()
}

fn card_of(registers: &[Register]) -> (Vec<CardRegister>, Vec<CardBusiness>) {
    let mut regs = Vec::new();
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    for r in registers {
        let tax_number = cut(r.tax_number.as_deref().unwrap_or(""), 32);
        if !tax_number.is_empty() {
            let name = names.entry(tax_number.clone()).or_default();
            if name.is_empty() {
                *name = cut(r.org_name.as_deref().unwrap_or(""), 100);
            }
        }
        regs.push(CardRegister {
            fiscal_number: cut(&r.fiscal_number, 32),
            tax_number,
        });
    }
    let businesses = names
        .into_iter()
        .map(|(tax_number, name)| CardBusiness { tax_number, name })
        .collect();
    (regs, businesses)
}

/// Remove the installation's card; when it was first seen (`None` — it had none).
pub async fn drop_card(
    conn: &mut SqliteConnection,
    install_id: &str,
) -> sqlx::Result<Option<String>> {
    let first: Option<String> =
        sqlx::query_scalar("SELECT first_seen_at FROM admission_cards WHERE install_id = ?")
            .bind(install_id)
            .fetch_optional(&mut *conn)
            .await?;
    if first.is_some() {
        sqlx::query("DELETE FROM admission_cards WHERE install_id = ?")
            .bind(install_id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(first)
}

async fn reserved_id(conn: &mut SqliteConnection, which: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT id FROM enrollment_keys WHERE key_sha256 = ?")
        .bind(which)
        .fetch_one(conn)
        .await
}

/// Take one place of a client whose business has a register here — `None` when no entry covers
/// one (not listed, its count ran out, its last day has passed).
async fn take_from_list(
    conn: &mut SqliteConnection,
    registers: &[Register],
    today: &str,
) -> sqlx::Result<Option<String>> {
    for r in registers {
        let tax_number = r.tax_number.as_deref().unwrap_or("").trim();
        if tax_number.is_empty() {
            continue;
        }
        let taken = sqlx::query(
            "UPDATE expected_clients SET left_to_admit = left_to_admit - 1 \
             WHERE tax_number = ? AND left_to_admit > 0 AND (until IS NULL OR until >= ?)",
        )
        .bind(tax_number)
        .bind(today)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if taken > 0 {
            return Ok(Some(tax_number.to_string()));
        }
    }
    Ok(None)
}

/// A request of an installation that is not in `installations` and has no key; its secret was
/// checked against its card, if it has one. Runs under the write lock, in the caller's
/// transaction. Writes the card, or the admission by the list — nothing else.
pub async fn stranger(
    conn: &mut SqliteConnection,
    st: &AppState,
    install_id: &str,
    secret_sha256: &str,
    seen: Seen<'_>,
    address: Option<IpAddr>,
    now: DateTime<Utc>,
) -> sqlx::Result<Verdict> {
    let cfg = &st.cfg.admission;
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM admission_cards WHERE install_id = ?")
            .bind(install_id)
            .fetch_optional(&mut *conn)
            .await?;
    if state.as_deref() == Some("refused") {
        touch(conn, install_id, now).await?;
        return Ok(Verdict::Refused);
    }
    if let Some(registers) = seen.registers {
        // Before any limit: a listed client takes no waiting place.
        if let Some(tax_number) = take_from_list(conn, registers, &st.local_day(now)).await? {
            let first_seen = drop_card(conn, install_id).await?;
            let key_id = reserved_id(conn, RESERVED_LIST).await?;
            insert_installation(
                conn,
                &st.cfg.silence,
                NewInstallation {
                    install_id,
                    secret_sha256,
                    key_id,
                    admitted_by: "list",
                    first_seen_at: &first_seen.unwrap_or_else(|| ts(now)),
                    last_seen_at: &ts(now),
                },
            )
            .await?;
            tracing::info!(install_id, tax_number, "installation admitted by the list");
            return Ok(Verdict::Admitted);
        }
        if registers.len() > cfg.max_registers as usize {
            return Ok(Verdict::TooManyRegisters);
        }
    }
    if state.is_some() {
        touch(conn, install_id, now).await?;
    } else {
        if !room_for_a_card(conn, cfg, address, now).await? {
            return Ok(Verdict::Later);
        }
        sqlx::query(
            "INSERT INTO admission_cards (install_id, secret_sha256, address, first_seen_at, \
             last_seen_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(install_id)
        .bind(secret_sha256)
        .bind(address.map(|a| a.to_string()))
        .bind(ts(now))
        .bind(ts(now))
        .execute(&mut *conn)
        .await?;
        tracing::info!(install_id, "a new installation waits for admission");
    }
    sqlx::query("UPDATE admission_cards SET version = ?, platform = ? WHERE install_id = ?")
        .bind(cut(seen.version, 40))
        .bind(seen.platform.map(|p| cut(p, 64)))
        .bind(install_id)
        .execute(&mut *conn)
        .await?;
    if let Some(registers) = seen.registers {
        let (regs, businesses) = card_of(registers);
        sqlx::query(
            "UPDATE admission_cards SET registers_json = ?, businesses_json = ? \
             WHERE install_id = ?",
        )
        .bind(serde_json::to_string(&regs).unwrap_or_else(|_| "[]".into()))
        .bind(serde_json::to_string(&businesses).unwrap_or_else(|_| "[]".into()))
        .bind(install_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(Verdict::Waiting)
}

async fn touch(
    conn: &mut SqliteConnection,
    install_id: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE admission_cards SET last_seen_at = ?, times_asked = times_asked + 1 \
         WHERE install_id = ?",
    )
    .bind(ts(now))
    .bind(install_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Whether one more card may be made now.
async fn room_for_a_card(
    conn: &mut SqliteConnection,
    cfg: &crate::config::AdmissionCfg,
    address: Option<IpAddr>,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let waiting: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM admission_cards WHERE state = 'waiting'")
            .fetch_one(&mut *conn)
            .await?;
    let hour_ago = ts(now - Duration::hours(1));
    let row = sqlx::query(
        "SELECT COUNT(*), COALESCE(SUM(address = ?), 0) FROM admission_cards \
         WHERE first_seen_at > ?",
    )
    .bind(address.map(|a| a.to_string()))
    .bind(hour_ago)
    .fetch_one(&mut *conn)
    .await?;
    let (all, from_it): (i64, i64) = (row.get(0), row.get(1));
    // An address that is not known is held by the limit of all together only.
    Ok(waiting < i64::from(cfg.max_waiting)
        && all < i64::from(cfg.new_per_hour)
        && (address.is_none() || from_it < i64::from(cfg.new_per_address_per_hour)))
}

// ---------------------------------------------------------------- the operator's side

/// Why a person's action was not done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotDone {
    /// Fewer than [`MIN_PREFIX`] characters.
    PrefixTooShort,
    /// No card begins with it.
    NoSuchCard,
    /// More than one card begins with it.
    Ambiguous(usize),
    /// Refused before: only an enrollment key lets it in.
    RefusedBefore,
    BadTaxNumber,
    BadCount,
    BadUntil,
    NoSuchClient,
}

impl std::fmt::Display for NotDone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PrefixTooShort => write!(f, "at least {MIN_PREFIX} characters of the install id"),
            Self::NoSuchCard => write!(f, "no waiting installation begins with it"),
            Self::Ambiguous(n) => write!(f, "{n} installations begin with it: give more of the id"),
            Self::RefusedBefore => write!(
                f,
                "the installation was refused: only an enrollment key (issue-key) lets it in"
            ),
            Self::BadTaxNumber => write!(f, "not a tax number"),
            Self::BadCount => write!(f, "the count is 1 to {MAX_COUNT}"),
            Self::BadUntil => write!(f, "the last day is YYYY-MM-DD"),
            Self::NoSuchClient => write!(f, "no such client on the list"),
        }
    }
}

type Done<T> = sqlx::Result<Result<T, NotDone>>;

/// The one card whose install id is, or begins with, `prefix`.
async fn find(pool: &SqlitePool, prefix: &str) -> Done<String> {
    let prefix = prefix.trim();
    if prefix.len() < MIN_PREFIX {
        return Ok(Err(NotDone::PrefixTooShort));
    }
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT install_id FROM admission_cards WHERE substr(install_id, 1, length(?1)) = ?1 \
         ORDER BY install_id",
    )
    .bind(prefix)
    .fetch_all(pool)
    .await?;
    Ok(match ids.as_slice() {
        [] => Err(NotDone::NoSuchCard),
        [one] => Ok(one.clone()),
        many if many.iter().any(|i| i == prefix) => Ok(prefix.to_string()),
        many => Err(NotDone::Ambiguous(many.len())),
    })
}

/// Let a waiting installation in by hand; its full id. Its gateway learns it, and sends its
/// queue, with its next report (within its report interval).
pub async fn admit(pool: &SqlitePool, silence: &SilenceCfg, prefix: &str) -> Done<String> {
    let id = match find(pool, prefix).await? {
        Ok(id) => id,
        Err(e) => return Ok(Err(e)),
    };
    let mut tx = pool.begin().await?;
    // A write first: the serving process writes to the same card.
    let card = sqlx::query(
        "DELETE FROM admission_cards WHERE install_id = ? AND state = 'waiting' \
         RETURNING secret_sha256, first_seen_at, last_seen_at",
    )
    .bind(&id)
    .fetch_all(&mut *tx)
    .await?;
    let Some(card) = card.first() else {
        let refused: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM admission_cards WHERE install_id = ?")
                .bind(&id)
                .fetch_one(&mut *tx)
                .await?;
        return Ok(Err(if refused > 0 {
            NotDone::RefusedBefore
        } else {
            NotDone::NoSuchCard
        }));
    };
    let key_id = reserved_id(&mut tx, RESERVED_HAND).await?;
    insert_installation(
        &mut tx,
        silence,
        NewInstallation {
            install_id: &id,
            secret_sha256: card.get(0),
            key_id,
            admitted_by: "hand",
            first_seen_at: card.get(1),
            last_seen_at: card.get(2),
        },
    )
    .await?;
    tx.commit().await?;
    tracing::info!(install_id = id, "installation admitted by hand");
    Ok(Ok(id))
}

/// Refuse a waiting installation for good; its full id. Its gateway stops sending and empties
/// its queue. Refusing it again changes nothing.
pub async fn refuse(pool: &SqlitePool, prefix: &str, now: DateTime<Utc>) -> Done<String> {
    let id = match find(pool, prefix).await? {
        Ok(id) => id,
        Err(e) => return Ok(Err(e)),
    };
    let n = sqlx::query(
        "UPDATE admission_cards SET state = 'refused', refused_at = COALESCE(refused_at, ?) \
         WHERE install_id = ?",
    )
    .bind(ts(now))
    .bind(&id)
    .execute(pool)
    .await?
    .rows_affected();
    if n == 0 {
        // Admitted by the list, or its card aged out, since it was found.
        return Ok(Err(NotDone::NoSuchCard));
    }
    tracing::info!(install_id = id, "installation refused");
    Ok(Ok(id))
}

/// A client of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub tax_number: String,
    pub label: String,
    pub may_admit: i64,
    pub left: i64,
    pub until: Option<String>,
}

/// What a client's entry does now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientState {
    Open,
    /// Its count ran out: the next PC of this business waits for a person.
    Spent,
    /// Its last day has passed.
    Over,
}

impl Client {
    /// `today`: the shops' day.
    pub fn state(&self, today: &str) -> ClientState {
        if self.left == 0 {
            ClientState::Spent
        } else if self.until.as_deref().is_some_and(|u| u < today) {
            ClientState::Over
        } else {
            ClientState::Open
        }
    }
}

/// Put a client on the list, or set his entry anew: `count` more PCs from now on. A PC of his
/// that waits already is admitted when it next shows its registers.
pub async fn client_add(
    pool: &SqlitePool,
    tax_number: &str,
    label: &str,
    count: u32,
    until: Option<&str>,
    now: DateTime<Utc>,
) -> Done<()> {
    let tax_number = tax_number.trim();
    if !tax_number_ok(tax_number) {
        return Ok(Err(NotDone::BadTaxNumber));
    }
    if !(1..=MAX_COUNT).contains(&count) {
        return Ok(Err(NotDone::BadCount));
    }
    let until = match until.map(str::trim).filter(|u| !u.is_empty()) {
        None => None,
        // Written back from the date: compared as text.
        Some(u) => match parse_day(u) {
            Some(d) => Some(d.format("%Y-%m-%d").to_string()),
            None => return Ok(Err(NotDone::BadUntil)),
        },
    };
    sqlx::query(
        "INSERT INTO expected_clients (tax_number, label, may_admit, left_to_admit, until, \
         updated_at) VALUES (?1, ?2, ?3, ?3, ?4, ?5) \
         ON CONFLICT(tax_number) DO UPDATE SET label = excluded.label, \
         may_admit = excluded.may_admit, left_to_admit = excluded.left_to_admit, \
         until = excluded.until, updated_at = excluded.updated_at",
    )
    .bind(tax_number)
    .bind(cut(label, 200))
    .bind(i64::from(count))
    .bind(until)
    .bind(ts(now))
    .execute(pool)
    .await?;
    Ok(Ok(()))
}

/// Take a client off the list. His admitted installations stay.
pub async fn client_remove(pool: &SqlitePool, tax_number: &str) -> Done<()> {
    let n = sqlx::query("DELETE FROM expected_clients WHERE tax_number = ?")
        .bind(tax_number.trim())
        .execute(pool)
        .await?
        .rows_affected();
    Ok(if n > 0 {
        Ok(())
    } else {
        Err(NotDone::NoSuchClient)
    })
}

/// The list, by label.
pub async fn clients(pool: &SqlitePool) -> sqlx::Result<Vec<Client>> {
    let rows = sqlx::query(
        "SELECT tax_number, label, may_admit, left_to_admit, until FROM expected_clients \
         ORDER BY label, tax_number",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| Client {
            tax_number: r.get(0),
            label: r.get(1),
            may_admit: r.get(2),
            left: r.get(3),
            until: r.get(4),
        })
        .collect())
}

/// A card, as the page and the command show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    pub install_id: String,
    pub refused_at: Option<String>,
    pub version: Option<String>,
    pub platform: Option<String>,
    pub registers: Vec<CardRegister>,
    pub businesses: Vec<CardBusiness>,
    pub address: Option<String>,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub times_asked: i64,
}

/// The cards in `state` (`waiting` or `refused`), the last seen first.
pub async fn cards(pool: &SqlitePool, state: &str) -> sqlx::Result<Vec<Card>> {
    let rows = sqlx::query(
        "SELECT install_id, refused_at, version, platform, registers_json, businesses_json, \
         address, first_seen_at, last_seen_at, times_asked FROM admission_cards \
         WHERE state = ? ORDER BY last_seen_at DESC, install_id",
    )
    .bind(state)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| Card {
            install_id: r.get(0),
            refused_at: r.get(1),
            version: r.get(2),
            platform: r.get(3),
            registers: serde_json::from_str(r.get(4)).unwrap_or_default(),
            businesses: serde_json::from_str(r.get(5)).unwrap_or_default(),
            address: r.get(6),
            first_seen_at: r.get(7),
            last_seen_at: r.get(8),
            times_asked: r.get(9),
        })
        .collect())
}
