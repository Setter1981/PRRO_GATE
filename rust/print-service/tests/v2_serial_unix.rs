//! A serial printer through the system's own calls (Unix): a pseudo-terminal instead of a port. The
//! service opens its slave by the path; the test reads what comes out of its master. A
//! pseudo-terminal has no CTS and DSR lines and no real speed: those need a real port.
#![cfg(unix)]

use std::ffi::CStr;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use print_contract::{Base, Item};
use print_service::caps::Capabilities;
use print_service::printers::Registry;
use print_service::render::render;
use print_service::Settings;
use serde_json::{json, Value};
use tower::ServiceExt;

/// A new pseudo-terminal: its master, not blocking, and the path of its slave, which nobody has
/// open.
fn terminal() -> (File, String) {
    let (mut master, mut slave) = (-1, -1);
    let mut name = [0 as libc::c_char; 128];
    // SAFETY: the two descriptors and the name are valid places during the call (a slave's path is
    // some 10 characters); the last two arguments may be null.
    let r = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            name.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: openpty succeeded: both descriptors are open and nobody else's.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    drop(slave);
    // SAFETY: only the descriptor and constants are given.
    let r = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: openpty wrote a string with a NUL at its end.
    let path = unsafe { CStr::from_ptr(name.as_ptr()) };
    (File::from(master), path.to_str().unwrap().to_string())
}

/// What a read of the master says when no data waits: `None` while somebody has the slave open, an
/// error of the system when nobody has.
fn slave_is_closed(master: &mut File) -> bool {
    let e = master.read(&mut [0; 1]).unwrap_err();
    e.kind() != ErrorKind::WouldBlock
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_goes_through_the_systems_own_calls() {
    let (mut master, port) = terminal();
    let reg = Registry::start(&Settings::default());
    let app = print_service::api::router(reg);
    let items = json!([{"kind": "text", "text": "Хліб"}, {"kind": "feed", "lines": 10}]);
    let caps = Capabilities::base_defaults(Base::Mm80);
    let of: Vec<Item> = serde_json::from_value(items.clone()).unwrap();
    // Among them the bytes a terminal that is not raw would change (a line feed: 0x0A).
    let want = render(&of, &caps).unwrap().bytes;
    assert!(want.contains(&b'\n'));

    for (hold, closed_after) in [("per_job", true), ("keep_open", false), ("per_job", true)] {
        let connection = json!({"kind": "serial", "port": port, "baud": 9600, "hold": hold});
        let body = json!({
            "schema_version": 2,
            "printer": {"connection": connection, "profile": {"base": "80mm"}},
            "mode": "wait",
            "items": items,
        });
        let request = Request::post("/v2/print")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        // The output queue of a terminal is empty when its master has read it: read meanwhile.
        let answer = tokio::spawn(app.clone().oneshot(request));
        let mut got = Vec::new();
        let until = Instant::now() + Duration::from_secs(20);
        while got.len() < want.len() && Instant::now() < until {
            let mut buf = [0; 256];
            match master.read(&mut buf) {
                Ok(n) => got.extend_from_slice(&buf[..n]),
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
        let resp = answer.await.unwrap().unwrap();
        let answer = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let answer: Value = serde_json::from_slice(&answer).unwrap();
        assert_eq!(answer["outcome"], "printed", "{hold}: {answer}");
        assert_eq!(got, want, "{hold}");
        assert_eq!(slave_is_closed(&mut master), closed_after, "{hold}");
    }
}
