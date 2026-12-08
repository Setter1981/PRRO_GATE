//! Which of two offline-code requests is the newest must not depend on the wall clock.
//!
//! A request for offline codes moves the chain seed and leaves a witness row
//! (`chain_seed_transitions`). Two requests with no document between them carry the SAME
//! ordinal, and the newest one — the seed the register actually holds — was picked by the
//! time written into the row. A clock that steps BACKWARDS between the two (time sync
//! corrections do exactly that; this development machine's journal is full of them, and
//! that is how the defect showed, once, in a fuzzer test) made the OLDER request look
//! newer: at the next start the register would rebuild a seed the tax service has already
//! moved past.
//!
//! The order of writing is what counts: within one ordinal, the row inserted last.

use prro::config::AppConfig;
use prro::db::repositories::{chain_seed_transitions, fiscal_documents};
use prro::App;

const FN: &str = "4000000001";

async fn boot() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir
        .path()
        .join("w.db")
        .display()
        .to_string()
        .replace('\\', "/");
    let app = App::boot(
        AppConfig::from_toml(&format!(
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db}\"\n\
             secure_db_path = \"{db}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n"
        ))
        .unwrap(),
    )
    .await
    .unwrap();
    (dir, app)
}

/// A witness row, written now, whose clock reading is `written_at`.
async fn witness(app: &App, lnd_at_write: i64, seed: u8, written_at: &str) {
    sqlx::query(
        "INSERT INTO chain_seed_transitions (fiscal_number, lnd_at_write, new_seed, source, created_at) \
         VALUES (?, ?, ?, 'T112', ?)",
    )
    .bind(FN)
    .bind(lnd_at_write)
    .bind(&[seed; 32][..])
    .bind(written_at)
    .execute(app.db())
    .await
    .unwrap();
}

async fn tip(app: &App) -> Option<Vec<u8>> {
    fiscal_documents::active_chain_tip_unsigned_xml_sha256(app.db(), FN)
        .await
        .unwrap()
}

async fn latest(app: &App) -> Option<(Vec<u8>, i64)> {
    chain_seed_transitions::latest_seed_transition(app.db(), FN)
        .await
        .unwrap()
}

#[tokio::test]
async fn of_two_requests_at_one_ordinal_the_one_written_last_wins_even_if_the_clock_went_back() {
    let (_dir, app) = boot().await;
    // The first request, then the clock steps back two seconds, then the second.
    witness(&app, 5, 0xAA, "2026-12-09 10:00:05").await;
    witness(&app, 5, 0xBB, "2026-12-09 10:00:03").await;

    assert_eq!(tip(&app).await, Some(vec![0xBB; 32]));
    assert_eq!(latest(&app).await, Some((vec![0xBB; 32], 5)));
}

#[tokio::test]
async fn the_order_of_writing_also_decides_within_one_second_and_with_an_honest_clock() {
    let (_dir, app) = boot().await;
    witness(&app, 5, 0xAA, "2026-12-09 10:00:05").await;
    witness(&app, 5, 0xBB, "2026-12-09 10:00:05").await;
    assert_eq!(tip(&app).await, Some(vec![0xBB; 32]));

    witness(&app, 5, 0xCC, "2026-12-09 10:00:09").await;
    assert_eq!(tip(&app).await, Some(vec![0xCC; 32]));
    assert_eq!(latest(&app).await, Some((vec![0xCC; 32], 5)));
}

#[tokio::test]
async fn a_later_ordinal_still_wins_over_everything_written_at_an_earlier_one() {
    let (_dir, app) = boot().await;
    witness(&app, 5, 0xAA, "2026-12-09 10:00:05").await;
    // A document was issued in between, so this request carries a later ordinal - and the
    // clock went back before it.
    witness(&app, 6, 0xBB, "2026-12-09 09:00:00").await;

    assert_eq!(tip(&app).await, Some(vec![0xBB; 32]));
    assert_eq!(latest(&app).await, Some((vec![0xBB; 32], 6)));
}
