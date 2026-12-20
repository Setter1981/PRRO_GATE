//! The counters survive a restart: kept in the state folder, loaded at start, written whole
//! with every heartbeat — so the heartbeat counts since the installation and says so
//! (`"counters_since": "install"`). A missing or unreadable file is a start from zero, said in
//! words for the log; the current values (`spool_lines_pending`, `stopped`) are not carried.
//!
//! All data is invented.

use prro_webcheck_mirror::heartbeat::{self, counter, CountersFrom, Heartbeat};
use serde_json::Value;

fn beat_of(h: &Heartbeat) -> Value {
    serde_json::from_slice(&std::fs::read(h.path()).unwrap()).unwrap()
}

#[test]
fn the_counters_go_on_across_a_restart_and_the_heartbeat_says_since_the_installation() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state").join("mirror.state.json");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    let kept = heartbeat::counters_path(&state);
    assert_eq!(
        kept,
        dir.path().join("state").join(heartbeat::COUNTERS_FILE)
    );

    // The first start since the installation: nothing kept yet.
    let first = Heartbeat::new(&dir.path().join("companions")).unwrap();
    assert_eq!(first.keep_counters_in(&kept), CountersFrom::NoFile);
    assert!(CountersFrom::NoFile
        .words(&kept)
        .ends_with("yet, they start from zero"));
    first.add(counter::MATCH, 3);
    first.set(counter::SPOOL_LINES_PENDING, 7);
    first.write().unwrap();
    assert_eq!(beat_of(&first)["counters_since"], "install");
    assert_eq!(beat_of(&first)["counters"]["match"], 3);
    // After its last heartbeat it did a little more, then stopped cleanly: kept too.
    first.add(counter::MATCH, 1);
    first.add(counter::DIVERGED, 1);
    first.stop();
    drop(first);

    // The next start (the PC switched on again) carries all of it on.
    let second = Heartbeat::new(&dir.path().join("companions")).unwrap();
    assert_eq!(second.keep_counters_in(&kept), CountersFrom::Kept(2));
    second.add(counter::MATCH, 2);
    second.write().unwrap();
    let counters = beat_of(&second)["counters"].clone();
    assert_eq!(counters["match"], 6, "{counters}");
    assert_eq!(counters["diverged"], 1, "{counters}");
    assert_eq!(counters["stopped"], 0, "a current value: not carried");
    assert!(
        counters.get("spool_lines_pending").is_none(),
        "a current value: set by the run, not carried: {counters}"
    );
    // Nothing half-done is left in the state folder.
    let names: Vec<String> = std::fs::read_dir(dir.path().join("state"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, [heartbeat::COUNTERS_FILE]);
}

#[test]
fn an_unreadable_counters_file_is_a_start_from_zero_said_in_words() {
    let dir = tempfile::tempdir().unwrap();
    let kept = dir.path().join(heartbeat::COUNTERS_FILE);
    std::fs::write(&kept, b"{ this is not the counters").unwrap();
    let h = Heartbeat::new(&dir.path().join("companions")).unwrap();
    let from = h.keep_counters_in(&kept);
    assert!(matches!(&from, CountersFrom::Unreadable(_)), "{from:?}");
    let words = from.words(&kept);
    assert!(
        words.contains("could not be read") && words.ends_with("they start from zero"),
        "{words}"
    );
    h.add(counter::MATCH, 1);
    h.write().unwrap();
    assert_eq!(beat_of(&h)["counters"]["match"], 1);
    // It is written anew, readable at the next start.
    let next = Heartbeat::new(&dir.path().join("companions")).unwrap();
    assert_eq!(next.keep_counters_in(&kept), CountersFrom::Kept(1));
}

#[test]
fn a_counters_file_that_cannot_be_written_is_counted_and_the_heartbeat_still_goes() {
    let dir = tempfile::tempdir().unwrap();
    // The "state folder" is a file: the counters cannot be written there.
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "a file").unwrap();
    let h = Heartbeat::new(&dir.path().join("companions")).unwrap();
    // Read: an error (not a directory) or "not found", by the system — from zero either way.
    let from = h.keep_counters_in(&blocker.join(heartbeat::COUNTERS_FILE));
    assert!(!matches!(from, CountersFrom::Kept(_)), "{from:?}");
    h.write().unwrap();
    h.write().unwrap();
    assert_eq!(beat_of(&h)["counters"][counter::COUNTERS_WRITES_FAILED], 1);
    assert_eq!(h.counters()[counter::COUNTERS_WRITES_FAILED], 2);
}

#[test]
fn without_kept_counters_the_heartbeat_counts_since_its_start_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let h = Heartbeat::new(&dir.path().join("companions")).unwrap();
    h.add(counter::MATCH, 1);
    h.write().unwrap();
    let beat = beat_of(&h);
    assert!(beat.get("counters_since").is_none(), "{beat}");
}
