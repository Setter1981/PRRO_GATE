//! `--heartbeat-dir`: the heartbeat ALSO in the companions folder the gateway reads — the same
//! bytes, written the same way — and a second folder that cannot be written changes nothing
//! else: not forwarding, not the spool folder's copy.

mod common;

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use common::*;
use maria304_tap::heartbeat::FILE_NAME;
use maria304_tap::tap::{Config, Hooks, Tap};

fn tap_with_copy(
    device: &str,
    spool: &Path,
    copy: &Path,
    hooks: Hooks,
) -> (Tap, std::net::SocketAddr) {
    let mut config: Config = config(device, spool, hooks);
    config.heartbeat_dir = Some(copy.to_path_buf());
    let tap = Tap::start(config).expect("start the tap");
    let addr = tap.local_addr(DEADLINE).expect("the tap listens");
    (tap, addr)
}

/// Bytes both ways, each arriving whole and unchanged.
fn round_trips(addr: std::net::SocketAddr, device: &FakeDevice, rounds: u8) {
    let mut one_c = client(addr);
    let mut dev = device.accept();
    for i in 0..rounds {
        one_c.write_all(&[b'Q', i, i]).unwrap();
        assert_eq!(read_exact(&mut dev, 3), [b'Q', i, i]);
        dev.write_all(&[b'A', i]).unwrap();
        assert_eq!(read_exact(&mut one_c, 2), [b'A', i]);
    }
}

fn temporary_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".tmp"))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn the_heartbeat_is_also_in_the_companions_folder_made_if_missing() {
    let spool = tempfile::tempdir().unwrap();
    let pc = tempfile::tempdir().unwrap();
    // Not there yet: the tap makes it.
    let companions = pc.path().join("PrroWebCheckTee").join("companions");
    let device = FakeDevice::start();
    let (tap, addr) = tap_with_copy(
        &device.addr.to_string(),
        spool.path(),
        &companions,
        Hooks::default(),
    );
    wait_until("the copy shows the listener", DEADLINE, || {
        heartbeat(&companions).is_some_and(|h| h["listening"] == addr.to_string())
    });
    round_trips(addr, &device, 5);
    assert!(tap.wait_idle(DEADLINE));
    wait_until("the copy shows the client gone", DEADLINE, || {
        heartbeat(&companions)
            .is_some_and(|h| h["connected"] == false && h["counters"]["connections"] == 1)
    });
    let report = tap.stop();
    assert!(report.session_closed && report.spool_flushed);

    // The last beat: the same bytes in both folders, the shape the gateway reads.
    let first = std::fs::read(maria304_tap::heartbeat::path(spool.path())).unwrap();
    let copy = std::fs::read(companions.join(FILE_NAME)).unwrap();
    assert_eq!(first, copy, "the same content in both folders");
    let beat: serde_json::Value = serde_json::from_slice(&copy).unwrap();
    assert_eq!(beat["component"], "maria304-tap");
    assert_eq!(beat["version"], maria304_tap::BUILD_IDENTITY);
    assert_eq!(beat["counters"]["stopped"], 1);
    assert_eq!(beat["counters"]["heartbeat_copy_writes_failed"], 0);
    assert_eq!(beat["heartbeat_copy"], companions.display().to_string());
    assert_eq!(beat["last_errors"], serde_json::json!([]));
    // Only the file itself is left there: the contract's `<component>.heartbeat.json`.
    let names: Vec<String> = std::fs::read_dir(&companions)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec![FILE_NAME.to_owned()]);
    assert!(temporary_files(spool.path()).is_empty());
}

#[test]
fn without_the_option_there_is_no_second_copy() {
    let spool = tempfile::tempdir().unwrap();
    let device = FakeDevice::start();
    let (tap, addr) = start_tap(&device.addr.to_string(), spool.path(), Hooks::default());
    round_trips(addr, &device, 1);
    assert!(tap.wait_idle(DEADLINE));
    tap.stop();
    let beat = heartbeat(spool.path()).unwrap();
    assert_eq!(beat["heartbeat_copy"], serde_json::Value::Null);
    assert_eq!(beat["counters"]["heartbeat_copy_writes_failed"], 0);
}

/// A second folder that cannot be made (a file stands where a folder of its path should be),
/// or that is a file itself: every write of the copy fails — and nothing else does.
#[test]
fn a_companions_folder_that_cannot_be_written_changes_nothing_else() {
    let pc = tempfile::tempdir().unwrap();
    let in_the_way = pc.path().join("a-file");
    std::fs::write(&in_the_way, b"not a folder").unwrap();
    for copy in [in_the_way.join("companions"), in_the_way.clone()] {
        let spool = tempfile::tempdir().unwrap();
        let device = FakeDevice::start();
        let hooks = Hooks {
            heartbeat_every: Some(Duration::from_millis(20)),
            ..Hooks::default()
        };
        let (tap, addr) = tap_with_copy(&device.addr.to_string(), spool.path(), &copy, hooks);
        // The copy keeps failing; the spool folder's copy keeps being written.
        wait_until("several failed copies", DEADLINE, || {
            heartbeat(spool.path())
                .is_some_and(|h| h["counters"]["heartbeat_copy_writes_failed"].as_u64() >= Some(3))
        });
        round_trips(addr, &device, 20);
        assert!(tap.wait_idle(DEADLINE));
        let stats = tap.stats();
        assert_eq!(stats.connections, 1);
        assert_eq!(stats.bytes_c2d, 60);
        assert_eq!(stats.bytes_d2c, 40);
        assert_eq!(stats.records_dropped, 0);
        assert_eq!(
            stats.heartbeat_writes_failed, 0,
            "the first copy is unaffected"
        );
        let report = tap.stop();
        assert!(
            report.session_closed && report.accept_ended && report.spool_flushed,
            "{report:?}"
        );

        let beat = heartbeat(spool.path()).unwrap();
        assert_eq!(
            beat["counters"]["stopped"], 1,
            "the last beat reached the spool folder"
        );
        assert_eq!(beat["counters"]["connections"], 1);
        // Recorded once for the run of failures, counted every time.
        let copy_errors: Vec<&serde_json::Value> = beat["last_errors"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "heartbeat_copy_failed")
            .collect();
        assert_eq!(copy_errors.len(), 1, "{beat}");
        assert!(beat["counters"]["heartbeat_copy_writes_failed"].as_u64() >= Some(3));
        // The spool recorded every byte that crossed.
        let lines = spool_lines(spool.path());
        let conn = byte_conns(&lines)[0];
        assert_eq!(reassemble(&lines, conn, "c2d").len(), 60);
        assert_eq!(reassemble(&lines, conn, "d2c").len(), 40);
        // The file in the way is untouched; no temporary file anywhere.
        assert_eq!(std::fs::read(&in_the_way).unwrap(), b"not a folder");
        assert!(temporary_files(pc.path()).is_empty());
        assert!(temporary_files(spool.path()).is_empty());
    }
}
