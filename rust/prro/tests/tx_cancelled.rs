//! A write transaction whose future is dropped (`db::tx::with_immediate`; bd `PRRO_GATE-lkqx`):
//! at whatever await it is dropped, no open transaction goes back to the pool and no connection
//! is lost. One test per await point, then every await in turn; and what an ended transaction
//! does with its connection.

use std::future::{pending, poll_fn, Future};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use prro::db::ledger_signal;
use prro::db::tx::{with_immediate, WriteTxConn};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{ConnectOptions, SqliteConnection, SqlitePool};
use tokio::time::timeout;

/// The main database's pool size.
const POOL: usize = 8;
/// "Without waiting": well under the 5 s a writer waits for the write lock.
const SOON: Duration = Duration::from_secs(3);

struct Ledger {
    _dir: tempfile::TempDir,
    pool: SqlitePool,
    /// A connection the pool knows nothing of.
    outside: SqliteConnection,
}

const TABLES: &str = "CREATE TABLE note (n INTEGER NOT NULL); \
     CREATE TABLE owner (id INTEGER PRIMARY KEY); \
     CREATE TABLE owned (id INTEGER REFERENCES owner(id) DEFERRABLE INITIALLY DEFERRED);";

async fn ledger() -> Ledger {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.db");
    let pool = prro::db::open_pool(&path).await.unwrap();
    assert_eq!(pool.options().get_max_connections() as usize, POOL);
    let mut outside = SqliteConnectOptions::new()
        .filename(&path)
        .busy_timeout(SOON)
        .connect()
        .await
        .unwrap();
    sqlx::raw_sql(TABLES).execute(&mut outside).await.unwrap();
    Ledger {
        _dir: dir,
        pool,
        outside,
    }
}

async fn note(tx: &mut WriteTxConn<'_>, n: i64) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO note (n) VALUES (?)")
        .bind(n)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

impl Ledger {
    async fn notes(&self, n: i64) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM note WHERE n = ?")
            .bind(n)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// The next write goes through at once, another program can write, and every connection the
    /// pool may hand out — all of them, none lost — begins a write transaction of its own.
    async fn assert_writers_are_free(&mut self, after: &str) {
        let next = with_immediate(&self.pool, |tx| Box::pin(note(tx, -1)));
        timeout(SOON, next)
            .await
            .unwrap_or_else(|_| panic!("{after}: the next write waits"))
            .unwrap_or_else(|e| panic!("{after}: the next write: {e}"));
        for sql in ["BEGIN IMMEDIATE", "INSERT INTO note VALUES (-2)", "COMMIT"] {
            sqlx::query(sql)
                .execute(&mut self.outside)
                .await
                .unwrap_or_else(|e| panic!("{after}: another program's {sql}: {e}"));
        }
        let mut all = Vec::new();
        for i in 0..POOL {
            let conn = timeout(SOON, self.pool.acquire())
                .await
                .unwrap_or_else(|_| panic!("{after}: the pool has only {i} connections left"))
                .unwrap();
            all.push(conn);
        }
        for conn in &mut all {
            for sql in ["BEGIN IMMEDIATE", "ROLLBACK"] {
                sqlx::query(sql)
                    .execute(&mut **conn)
                    .await
                    .unwrap_or_else(|e| panic!("{after}: a pooled connection's {sql}: {e}"));
            }
        }
    }
}

/// Run `fut`, but drop it as soon as it is waiting and `stop` says so. `None` — dropped.
async fn drop_when<F: Future>(fut: F, mut stop: impl FnMut() -> bool) -> Option<F::Output> {
    let mut fut = Box::pin(fut);
    poll_fn(|cx| match fut.as_mut().poll(cx) {
        Poll::Ready(output) => Poll::Ready(Some(output)),
        Poll::Pending if stop() => Poll::Ready(None),
        Poll::Pending => Poll::Pending,
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_while_waiting_for_a_connection_of_the_pool() {
    let mut l = ledger().await;
    let mut all = Vec::new();
    for _ in 0..POOL {
        all.push(l.pool.acquire().await.unwrap());
    }
    for _ in 0..2 * POOL {
        let write = with_immediate(&l.pool, |tx| Box::pin(note(tx, 1)));
        assert!(timeout(Duration::from_millis(10), write).await.is_err());
    }
    drop(all);
    l.assert_writers_are_free("no connection yet").await;
    assert_eq!(l.notes(1).await, 0);
}

/// The BEGIN is with SQLite, waiting for another writer: it is carried out after its future is
/// gone, with nobody to end the transaction it opens.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_while_the_begin_waits_for_the_write_lock() {
    let mut l = ledger().await;
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut l.outside)
        .await
        .unwrap();
    let entered = Arc::new(AtomicBool::new(false));
    // As many again as the pool has connections: the second half waits for a connection.
    let mut writes = tokio::task::JoinSet::new();
    for _ in 0..2 * POOL {
        let (pool, entered) = (l.pool.clone(), Arc::clone(&entered));
        writes.spawn(async move {
            with_immediate(&pool, move |tx| {
                entered.store(true, Ordering::SeqCst);
                Box::pin(note(tx, 1))
            })
            .await
        });
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    writes.shutdown().await;
    assert!(!entered.load(Ordering::SeqCst), "the lock was held");
    sqlx::query("COMMIT").execute(&mut l.outside).await.unwrap();
    l.assert_writers_are_free("the BEGIN in flight").await;
    assert_eq!(l.notes(1).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_inside_the_body() {
    let mut l = ledger().await;
    for _ in 0..2 * POOL {
        let inside = Arc::new(AtomicBool::new(false));
        let parked = Arc::clone(&inside);
        let write = with_immediate(&l.pool, move |tx| {
            Box::pin(async move {
                note(tx, 1).await?;
                parked.store(true, Ordering::SeqCst);
                pending::<()>().await;
                Ok(())
            })
        });
        let dropped = drop_when(write, || inside.load(Ordering::SeqCst)).await;
        assert!(dropped.is_none());
        l.assert_writers_are_free("inside the body").await;
    }
    assert_eq!(l.notes(1).await, 0, "nothing of a cancelled body is stored");
}

/// The body is over and the COMMIT is with SQLite: stored whole or not at all — which of the
/// two is not known, and not asked here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_with_the_commit_in_flight() {
    let mut l = ledger().await;
    let mut in_flight = 0;
    for n in 1..=2 * POOL as i64 {
        let done = Arc::new(AtomicBool::new(false));
        let over = Arc::clone(&done);
        let write = with_immediate(&l.pool, move |tx| {
            Box::pin(async move {
                note(tx, n).await?;
                note(tx, n).await?;
                over.store(true, Ordering::SeqCst);
                Ok(())
            })
        });
        let dropped = drop_when(write, || done.load(Ordering::SeqCst)).await;
        in_flight += usize::from(dropped.is_none());
        l.assert_writers_are_free("the COMMIT in flight").await;
        let stored = l.notes(n).await;
        assert!(
            stored == 2 || (stored == 0 && dropped.is_none()),
            "{stored}"
        );
    }
    assert!(in_flight > 0, "no COMMIT was caught in flight");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_with_the_rollback_in_flight() {
    let mut l = ledger().await;
    let mut in_flight = 0;
    for _ in 0..2 * POOL {
        let done = Arc::new(AtomicBool::new(false));
        let over = Arc::clone(&done);
        let write = with_immediate(&l.pool, move |tx| {
            Box::pin(async move {
                note(tx, 1).await?;
                over.store(true, Ordering::SeqCst);
                Err::<(), _>(anyhow::anyhow!("the body failed"))
            })
        });
        let dropped = drop_when(write, || done.load(Ordering::SeqCst)).await;
        in_flight += usize::from(dropped.is_none());
        l.assert_writers_are_free("the ROLLBACK in flight").await;
    }
    assert_eq!(l.notes(1).await, 0);
    assert!(in_flight > 0, "no ROLLBACK was caught in flight");
}

/// No contention: the future dropped at its first wait, its second, and so on past the last. How
/// many waits a run has varies (an answer may be there already), hence the rounds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_at_every_await_in_turn() {
    let mut l = ledger().await;
    let mut deepest = 0;
    for round in 0..10 {
        for cut in 0..6 {
            let mut waits = 0;
            let write = with_immediate(&l.pool, |tx| {
                Box::pin(async move {
                    note(tx, 1).await?;
                    note(tx, 1).await
                })
            });
            let ended = drop_when(write, || {
                waits += 1;
                waits > cut
            })
            .await;
            l.assert_writers_are_free(&format!("round {round}, wait {cut}"))
                .await;
            match ended {
                Some(ended) => ended.unwrap(),
                None => deepest = deepest.max(cut),
            }
        }
    }
    assert!(deepest >= 2, "never dropped past wait {deepest}");
}

/// A pool of ONE connection, marked by a temporary table: the mark is there while the pool still
/// has the same connection.
async fn marked_pool() -> (tempfile::TempDir, SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(dir.path().join("one.db"))
                .create_if_missing(true),
        )
        .await
        .unwrap();
    sqlx::raw_sql(TABLES).execute(&pool).await.unwrap();
    sqlx::query("CREATE TEMP TABLE mark (n INTEGER)")
        .execute(&pool)
        .await
        .unwrap();
    (dir, pool)
}

async fn same_connection(pool: &SqlitePool) -> bool {
    sqlx::query("SELECT n FROM mark")
        .fetch_all(pool)
        .await
        .is_ok()
}

/// A transaction that ended — committed, its COMMIT refused, its body failed — gives its
/// connection back, rolled back where it failed; one that was dropped has it closed.
#[tokio::test]
async fn an_ended_transaction_keeps_its_connection_and_a_dropped_one_closes_it() {
    let (_dir, pool) = marked_pool().await;
    let stored = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM note")
            .fetch_one(&pool)
            .await
            .unwrap()
    };

    with_immediate(&pool, |tx| Box::pin(note(tx, 1)))
        .await
        .unwrap();
    assert!(same_connection(&pool).await, "after a commit");
    assert_eq!(stored().await, 1);

    let refused = with_immediate(&pool, |tx| {
        Box::pin(async move {
            note(tx, 2).await?;
            // No such owner: a deferred key, checked by the COMMIT.
            sqlx::query("INSERT INTO owned (id) VALUES (7)")
                .execute(&mut **tx)
                .await?;
            Ok(())
        })
    })
    .await;
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("FOREIGN KEY"), "{refused}");
    assert!(same_connection(&pool).await, "after a refused commit");
    assert_eq!(stored().await, 1);

    let failed = with_immediate(&pool, |tx| {
        Box::pin(async move {
            note(tx, 3).await?;
            Err::<(), _>(anyhow::anyhow!("the body failed"))
        })
    })
    .await;
    assert_eq!(failed.unwrap_err().to_string(), "the body failed");
    assert!(same_connection(&pool).await, "after a failed body");
    assert_eq!(stored().await, 1);

    let dropped = timeout(
        Duration::from_millis(100),
        with_immediate(&pool, |tx| {
            Box::pin(async move {
                note(tx, 4).await?;
                pending::<()>().await;
                Ok(())
            })
        }),
    )
    .await;
    assert!(dropped.is_err());
    assert!(!same_connection(&pool).await, "after a dropped transaction");
    assert_eq!(stored().await, 1);
}

/// "The ledger became quiet" is said of a committed close only — never of a cancelled one.
#[tokio::test]
async fn a_cancelled_close_pulses_nothing() {
    let l = ledger().await;
    let mut quiet = ledger_signal::subscribe();
    let dropped = timeout(
        Duration::from_millis(100),
        with_immediate(&l.pool, |tx| {
            Box::pin(async move {
                note(tx, 1).await?;
                ledger_signal::note_shift_closed();
                pending::<()>().await;
                Ok(())
            })
        }),
    )
    .await;
    assert!(dropped.is_err());
    assert!(
        timeout(Duration::from_millis(300), quiet.changed())
            .await
            .is_err(),
        "a cancelled close is no pulse"
    );
    with_immediate(&l.pool, |tx| {
        Box::pin(async move {
            note(tx, 1).await?;
            ledger_signal::note_shift_closed();
            Ok(())
        })
    })
    .await
    .unwrap();
    assert!(
        timeout(SOON, quiet.changed()).await.is_ok(),
        "a committed close is"
    );
}
