//! The shared state: config, the database, the clock, the issuing key and the roots, and the
//! in-memory limits and sessions. The server and every command work over the same one.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{Sqlite, Transaction};

use crate::config::Config;
use crate::keys::{write_new_file, IssuingKey};
use crate::limits::Limits;
use crate::util::whole_second;

pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// A clock a test moves by hand.
pub struct TestClock(Mutex<DateTime<Utc>>);

impl TestClock {
    pub fn new(at: DateTime<Utc>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(at)))
    }
    pub fn set(&self, at: DateTime<Utc>) {
        *self.0.lock().unwrap() = at;
    }
    pub fn advance(&self, by: chrono::Duration) {
        let mut t = self.0.lock().unwrap();
        *t += by;
    }
}

impl Clock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        *self.0.lock().unwrap()
    }
}

pub struct Session {
    pub csrf: String,
    pub expires: DateTime<Utc>,
}

/// Whose password attempts are counted together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoginsOf {
    Everyone,
    /// One address; every sender whose address is not known is one.
    Sender(Option<IpAddr>),
}

/// The attempts that failed or are being judged now.
pub struct LoginAttempts {
    pub count: u32,
    pub first_at: DateTime<Utc>,
    pub locked_until: Option<DateTime<Utc>>,
}

pub struct AppState {
    pub cfg: Config,
    pub tz: chrono_tz::Tz,
    pub pool: SqlitePool,
    pub clock: Arc<dyn Clock>,
    /// `None` — no key file: nothing is issued.
    pub key: Option<IssuingKey>,
    /// Whose delegations are believed (`prro_license_contract::licence_roots()`; a test's own).
    pub roots: Vec<[u8; 32]>,
    pub limits: Limits,
    pub sessions: Mutex<HashMap<String, Session>>,
    pub logins: Mutex<HashMap<LoginsOf, LoginAttempts>>,
}

pub type Shared = Arc<AppState>;

impl AppState {
    /// Now, down to the whole second (the precision of everything stored and signed).
    pub fn now(&self) -> DateTime<Utc> {
        whole_second(self.clock.now())
    }

    pub fn day(&self, t: DateTime<Utc>) -> NaiveDate {
        crate::term::local_day(t, self.tz)
    }

    /// A write transaction: it holds SQLite's one writer from its first statement, so what it
    /// reads is still true when it writes (a command beside the running server included).
    pub async fn write(&self) -> sqlx::Result<Transaction<'static, Sqlite>> {
        self.pool.begin_with("BEGIN IMMEDIATE").await
    }
}

async fn open_db(path: &Path) -> anyhow::Result<SqlitePool> {
    // A new file is its owner's alone to read; SQLite gives the `-wal` and the `-shm` the file's
    // own mode. One that is there is left as it is.
    match write_new_file(path, b"", true) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            anyhow::bail!("the database {}: {e}", path.display())
        }
        _ => {}
    }
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        // Every commit reaches the disk: who paid must survive a power cut.
        .synchronous(SqliteSynchronous::Full)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(10));
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(opts)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

/// Dealer 0 as the config names it.
async fn name_us(pool: &SqlitePool, cfg: &Config) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE dealers SET edrpou = COALESCE(?1, edrpou), name = COALESCE(?2, name) \
         WHERE id = 0 AND (edrpou <> COALESCE(?1, edrpou) OR name <> COALESCE(?2, name))",
    )
    .bind(&cfg.us.edrpou)
    .bind(cfg.us.name.as_deref().map(str::trim))
    .execute(pool)
    .await?;
    Ok(())
}

/// Open (creating) the database, apply the migrations, read the issuing key.
pub async fn open(
    cfg: Config,
    clock: Arc<dyn Clock>,
    roots: Vec<[u8; 32]>,
) -> anyhow::Result<Shared> {
    let tz = cfg.tz()?;
    let key = IssuingKey::load(&cfg.issuing_key)?;
    let pool = open_db(&cfg.database).await?;
    name_us(&pool, &cfg)
        .await
        .map_err(|e| anyhow::anyhow!("[us] of the config: {e}"))?;
    Ok(Arc::new(AppState {
        cfg,
        tz,
        pool,
        clock,
        key,
        roots,
        limits: Limits::default(),
        sessions: Mutex::new(HashMap::new()),
        logins: Mutex::new(HashMap::new()),
    }))
}
