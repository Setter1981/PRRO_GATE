//! The shared state: config, the database, the clock and the disk probe (both replaceable in
//! tests), the write lock and the in-memory limiters / sessions.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::sqlite::{
    SqliteAutoVacuum, SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions,
    SqliteSynchronous,
};

use crate::config::Config;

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

/// Free space on the database's volume.
#[derive(Clone)]
pub enum DiskProbe {
    Real(PathBuf),
    /// The test hook: a figure the test sets.
    Fixed(Arc<AtomicU64>),
}

impl DiskProbe {
    /// `None` when it cannot be read (treated as "no room").
    pub fn free_bytes(&self) -> Option<u64> {
        match self {
            DiskProbe::Real(dir) => fs4::available_space(dir).ok(),
            DiskProbe::Fixed(v) => Some(v.load(Ordering::SeqCst)),
        }
    }
}

pub struct Session {
    pub csrf: String,
    pub expires: DateTime<Utc>,
}

#[derive(Default)]
pub struct LoginFailures {
    pub count: u32,
    pub first_at: Option<DateTime<Utc>>,
    pub locked_until: Option<DateTime<Utc>>,
}

pub struct AppState {
    pub cfg: Config,
    pub pool: SqlitePool,
    pub db_path: PathBuf,
    pub clock: Arc<dyn Clock>,
    pub disk: DiskProbe,
    /// Every write to the database goes under this (SQLite has one writer anyway; this makes
    /// trust-on-first-use and read-modify-write steps race-free).
    pub write_lock: tokio::sync::Mutex<()>,
    pub ip_buckets: Mutex<HashMap<IpAddr, (f64, DateTime<Utc>)>>,
    pub sessions: Mutex<HashMap<String, Session>>,
    pub logins: Mutex<HashMap<Option<IpAddr>, LoginFailures>>,
    pub last_retention: Mutex<Option<DateTime<Utc>>>,
}

pub type Shared = Arc<AppState>;

impl AppState {
    pub fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    /// The shops' time zone (`[alerts] time_zone`): the day every daily figure belongs to.
    pub fn tz(&self) -> chrono_tz::Tz {
        crate::store::tz_of(&self.cfg.alerts.time_zone)
    }

    /// The shops' day of `t` (`YYYY-MM-DD`).
    pub fn local_day(&self, t: DateTime<Utc>) -> String {
        crate::util::local_day(t, self.tz())
    }

    /// The reports-stalled limit ([`crate::config::SilenceCfg::reports_stalled_after_minutes`]).
    pub fn stalled_limit(&self) -> chrono::Duration {
        chrono::Duration::minutes(self.cfg.silence.reports_stalled_after_minutes.max(1))
    }
}

/// Open (creating) the database and apply the migrations.
pub async fn open_db(path: &Path) -> anyhow::Result<SqlitePool> {
    let opts = SqliteConnectOptions::from_str("sqlite://")?
        .filename(path)
        .create_if_missing(true)
        // Incremental: space freed by eviction / retention goes back to the disk.
        .auto_vacuum(SqliteAutoVacuum::Incremental)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(10))
        // The WAL is truncated to this after a checkpoint (it counts against the disk too).
        .pragma("journal_size_limit", "67108864");
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(opts)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

/// Build the state over an open database.
pub fn build(
    cfg: Config,
    pool: SqlitePool,
    db_path: PathBuf,
    clock: Arc<dyn Clock>,
    disk: DiskProbe,
) -> Shared {
    Arc::new(AppState {
        cfg,
        pool,
        db_path,
        clock,
        disk,
        write_lock: tokio::sync::Mutex::new(()),
        ip_buckets: Mutex::new(HashMap::new()),
        sessions: Mutex::new(HashMap::new()),
        logins: Mutex::new(HashMap::new()),
        last_retention: Mutex::new(None),
    })
}

/// The directory holding the database (for the disk probe).
pub fn db_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}
