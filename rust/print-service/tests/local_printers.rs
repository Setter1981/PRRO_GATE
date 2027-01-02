//! A request may describe a network printer by its address, and the service sends it the bytes: never
//! to this computer itself, where other programs listen for this computer only. The address is judged
//! after its name is resolved. A printer the settings name is the installer's word and may be here.

mod support;

use std::net::IpAddr;

use print_service::device::is_here;
use print_service::Settings;
use serde_json::{json, Value};
use support::{described_job, job, tcp, Service, StubPrinter};

/// The service as it is installed: nothing added to the `toml`.
async fn installed(toml: &str) -> Service {
    Service::start_as_is(Settings::from_toml(toml).unwrap()).await
}

/// This computer's address as others know it; `None`: it has no network.
fn own_address() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().unwrap().ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// Every way to write the port `port` of this computer.
fn here(port: u16) -> Vec<String> {
    let mut hosts: Vec<String> = [
        "127.0.0.1",
        "127.7.7.7",
        "localhost",
        "LocalHost",
        "[::1]",
        "0.0.0.0",
        "[::]",
        "[::ffff:127.0.0.1]",
        "[::ffff:0.0.0.0]",
        // No IP address as it is written; the system's resolver makes 127.0.0.1 of it.
        "127.1",
        "2130706433",
        // Link-local.
        "169.254.169.254",
        "[fe80::1]",
    ]
    .map(String::from)
    .to_vec();
    hosts.extend(own_address().map(|ip| ip.to_string()));
    let with_port = hosts.iter().map(|h| format!("{h}:{port}"));
    with_port.collect()
}

/// The spellings of [`here`] that are an address only by the system's resolver.
fn by_the_resolver(address: &str) -> bool {
    address.starts_with("127.1:") || address.starts_with("2130706433:")
}

fn items() -> Value {
    json!([{"kind": "text", "text": "x"}])
}

fn inline_job(address: &str) -> Value {
    json!({
        "schema_version": 1,
        "printer": {"method": "escpos_tcp", "address": address, "base": "58mm"},
        "mode": "wait",
        "items": items()
    })
}

#[tokio::test]
async fn a_described_printer_is_never_this_computer() {
    let stub = StubPrinter::recording().await;
    let svc = installed("allow_inline_printer = true\nwrite_timeout_ms = 3000\n").await;
    for address in here(stub.addr.port()) {
        let plain = json!({"base": "58mm"});
        let asked_first = json!({"base": "58mm", "status": "dle_eot", "check_before_print": true});
        let raw = json!({
            "schema_version": 2,
            "connection": {"kind": "tcp", "address": address},
            "mode": "wait",
            "data": "G0BYCg=="
        });
        for (path, body) in [
            ("/v1/print", inline_job(&address)),
            ("/v2/print", described_job(&address, &plain, &items())),
            ("/v2/print", described_job(&address, &asked_first, &items())),
            ("/v2/raw", raw),
        ] {
            let (code, a) = svc.post_raw(path, &body.to_string()).await;
            // A spelling only the system's resolver makes an address of: where the resolver makes
            // none (Windows), there is no address to judge. The answer is the resolver's, in each
            // route's own shape, and nothing is connected to (the last line of the test).
            let unresolved = by_the_resolver(&address)
                && a["reason_text"]
                    .as_str()
                    .is_some_and(|t| t.starts_with("cannot resolve"));
            if !unresolved {
                assert_eq!(code, 502, "{path} {address}: {a}");
                assert_eq!(a["outcome"], "failed", "{path} {address}: {a}");
                assert_eq!(
                    a["reason_code"], "address_not_allowed",
                    "{path} {address}: {a}"
                );
            }
        }
        let look = json!({
            "schema_version": 2,
            "printer": {"connection": {"kind": "tcp", "address": address}, "profile": plain}
        });
        let (_, a) = svc.post_raw("/v2/look", &look.to_string()).await;
        if by_the_resolver(&address) {
            assert_ne!(a["state"], "ready", "{address}: {a}");
        } else {
            assert_eq!(a["state"], "unreachable", "{address}: {a}");
        }
    }
    assert_eq!(stub.connections(), 0, "nobody was connected to");
}

/// The settings' word: a printer they name is printed to wherever it is, whichever version asks for it,
/// and the switch allows every one.
#[tokio::test]
async fn the_settings_may_name_a_printer_on_this_computer() {
    let stub = StubPrinter::recording().await;
    let address = stub.address();
    let label = format!(
        "[[label_printer]]\nname = \"shelf\"\nlabel_profile = {{ language = \"zpl\" }}\n\
         connection = {{ kind = \"tcp\", address = \"{address}\" }}\n"
    );
    let described = described_job(&address, &json!({"base": "58mm"}), &items());
    for toml in [
        tcp("front", &address, ""),
        label.clone(),
        "allow_local_described_printers = true\n".to_string(),
    ] {
        let svc = installed(&format!("allow_inline_printer = true\n{toml}")).await;
        let before = stub.connections();
        for (path, body) in [
            ("/v2/print", &described),
            ("/v1/print", &inline_job(&address)),
        ] {
            let (code, a) = svc.post_raw(path, &body.to_string()).await;
            assert_eq!(
                (code, &a["outcome"]),
                (200, &json!("printed")),
                "{path} {toml}: {a}"
            );
        }
        if toml.contains("front") {
            let (_, a) = svc.print(job("front", "wait", items())).await;
            assert_eq!(a["outcome"], "printed", "{a}");
        }
        assert!(stub.connections() >= before + 2);
        // The word is about that printer only: the name of the same place is another one.
        if !toml.contains("allow_local") {
            let named = format!("localhost:{}", stub.addr.port());
            let (_, a) = svc.print(inline_job(&named)).await;
            assert_eq!(a["reason_code"], "address_not_allowed", "{a}");
        }
    }
}

#[test]
fn an_address_of_another_computer_is_not_here() {
    let elsewhere = "192.0.2.10 10.255.255.1 2001:db8::1 ::ffff:192.0.2.10";
    for ip in elsewhere.split(' ') {
        assert!(!is_here(ip.parse().unwrap()), "{ip}");
    }
    let here = "127.0.0.1 ::1 0.0.0.0 :: 169.254.0.9 fe80::9 febf::9";
    for ip in here.split(' ') {
        assert!(is_here(ip.parse().unwrap()), "{ip}");
    }
}

/// One job may have megabytes and a queue is held to their number: all the queued jobs together have so
/// many bytes and no more, whatever printers they are for.
#[tokio::test]
async fn the_queued_jobs_of_all_printers_are_held_to_so_many_bytes() {
    let (front, back) = (StubPrinter::paused().await, StubPrinter::paused().await);
    let svc = installed(&format!(
        "max_queued_bytes = 1048576\nwrite_timeout_ms = 30000\n{}{}",
        tcp("front", &front.address(), ""),
        tcp("back", &back.address(), "")
    ))
    .await;
    let big = support::big_items(400_000);
    for _ in 0..2 {
        let (_, a) = svc.print(job("front", "queue", big.clone())).await;
        assert_eq!(a["outcome"], "queued", "{a}");
    }
    let mut third = job("back", "queue", big);
    third["job_id"] = json!("third");
    for _ in 0..2 {
        let (code, a) = svc.print(third.clone()).await;
        assert_eq!(code, 503, "{a}");
        assert_eq!(a["outcome"], "refused", "{a}");
        assert_eq!(a["reason_code"], "queue_bytes_full", "{a}");
    }
    let (_, a) = svc.print(job("back", "queue", items())).await;
    assert_eq!(a["outcome"], "queued", "a small one fits: {a}");

    // What is printed has given its place back, and the refused job is nobody's repeat.
    front.release();
    back.release();
    let (_, a) = svc.print(job("front", "wait", items())).await;
    assert_eq!(a["outcome"], "printed", "{a}");
    third["mode"] = json!("wait");
    let (_, a) = svc.print(third).await;
    assert_eq!(a["outcome"], "printed", "{a}");
    assert!(a["duplicate"].is_null(), "{a}");
}
