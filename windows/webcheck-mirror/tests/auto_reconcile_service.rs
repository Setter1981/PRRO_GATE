//! The service compares each shift it closes by itself — on unless `--no-reconcile` — with the
//! real HTTP client, against a gateway on the loopback. A file of its own: with a heartbeat
//! folder the service installs the heartbeat's panic hook, which is process-wide.
//!
//! All data is invented.

mod common;

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use common::*;
use prro_webcheck_mirror::heartbeat::Detail;
use prro_webcheck_mirror::run::{FollowOptions, Retry, Settings};
use prro_webcheck_mirror::service::{self, StopSignal, Timing};
use prro_webcheck_mirror::translate::Config;
use serde_json::{json, Value};

fn settings(dir: &Path, gateway: &str) -> Settings {
    let mut config = Config::new();
    config.fn_map.insert(WC_FN.to_owned(), GW_FN.to_owned());
    Settings {
        gateway: gateway.to_owned(),
        gateway_by_register: Default::default(),
        config,
        folder: dir.join("spool"),
        state: dir.join("state.json"),
        journal: dir.join("journal.jsonl"),
        heartbeat_dir: Some(dir.join("companions")),
    }
}

fn timing() -> Timing {
    Timing {
        retry: Retry {
            attempts: 1,
            pause: Duration::ZERO,
        },
        http_timeout: Duration::from_secs(5),
        between_passes: Duration::from_millis(10),
        after_failure: Duration::from_secs(20),
    }
}

fn heartbeat_of(dir: &Path) -> Value {
    let file = dir
        .join("companions")
        .join("webcheck-mirror.heartbeat.json");
    serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
}

#[test]
fn the_service_compares_each_shift_it_closes_unless_told_not_to() {
    let (gateway, _sent) = loopback_gateway(gateway_standard());

    // On, as `serve` is: stopped once the verdict is said.
    let dir = tempfile::tempdir().unwrap();
    write_spool(
        &dir.path().join("spool"),
        &shift(Some(&webcheck_standard())),
    );
    let stop = StopSignal::new();
    let log = Mutex::new(Vec::new());
    let code = service::serve(
        "M",
        Ok(settings(dir.path(), &gateway)),
        &timing(),
        &stop,
        &|line: &str| {
            log.lock().unwrap().push(line.to_owned());
            if line.starts_with("{\"reconcile\"") {
                stop.request();
            }
        },
    );
    let log = log.into_inner().unwrap();
    let results = dir.path().join("reconcile.jsonl");

    assert_eq!(code, 0);
    assert!(
        log[0].contains(&format!(
            ", journal {}, closed shifts compared into {}, heartbeat detail full",
            dir.path().join("journal.jsonl").display(),
            results.display()
        )),
        "{}",
        log[0]
    );
    let verdict = log
        .iter()
        .find(|l| l.starts_with("{\"reconcile\""))
        .expect("a verdict line");
    assert_eq!(
        serde_json::from_str::<Value>(verdict).unwrap(),
        json!({"reconcile": {"webcheck": WC_FN, "gateway": GW_FN, "z_at": z_ts(), "verdict": "EQUAL"}})
    );
    assert_eq!(json_lines(&results)[0]["verdict"], "EQUAL");
    let beat = heartbeat_of(dir.path());
    for (name, value) in [
        ("shifts_equal", 1),
        ("shifts_differ", 0),
        ("shifts_not_compared", 0),
        ("reconcile_failed", 0),
        ("stopped", 1),
    ] {
        assert_eq!(beat["counters"][name], value, "{name}: {beat}");
    }

    // Off: passes go on, nothing is compared.
    let dir = tempfile::tempdir().unwrap();
    write_spool(
        &dir.path().join("spool"),
        &shift(Some(&webcheck_standard())),
    );
    let stop = StopSignal::new();
    let stopper = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            stop.request();
        })
    };
    let log = Mutex::new(Vec::new());
    let code = service::serve_with(
        "M",
        Ok(settings(dir.path(), &gateway)),
        FollowOptions {
            reconcile_shifts: false,
            detail: Detail::Names,
        },
        &timing(),
        &stop,
        &|line: &str| log.lock().unwrap().push(line.to_owned()),
    );
    stopper.join().unwrap();
    let log = log.into_inner().unwrap();

    assert_eq!(code, 0);
    assert!(
        log[0].contains(", closed shifts not compared (--no-reconcile), heartbeat detail names"),
        "{}",
        log[0]
    );
    assert!(log.iter().any(|l| l.starts_with("{\"pass\"")), "{log:?}");
    assert!(!log.iter().any(|l| l.contains("reconcile\"")), "{log:?}");
    assert!(!dir.path().join("reconcile.jsonl").exists());
    assert_eq!(json_lines(&dir.path().join("journal.jsonl")).len(), 4);
    let beat = heartbeat_of(dir.path());
    assert!(beat["counters"]["shifts_equal"].is_null(), "{beat}");
    assert_eq!(beat["counters"]["stopped"], 1, "{beat}");
}
