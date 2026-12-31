//! A register's listener answers calling programs on other computers when its setting says so
//! (`runtime::page_listeners`, `ListenerFronts::answer_as`): the socket is replaced on the same port
//! while the gateway runs — for a listener of the config file and for a page-made one alike — and
//! back; without the setting nobody but this computer reaches it. "Another computer" here is another
//! address of this one (`caller_stand::another_address`): a listener bound to 127.0.0.1 does not
//! answer at it, one bound to every address does.

mod admin_ui_common;
#[allow(dead_code)]
mod caller_stand;
mod common;
mod console_stand;

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use caller_stand::*;
use console_stand::{stand_from, Stand, FN, OPENER};
use prro::admin_w4_z0::{add_caller_key_by, set_listener_by, set_network_by};
use prro::runtime::bindings::registry_channel;
use prro::runtime::ingress::fronts::ListenerFronts;
use prro::runtime::page_listeners::{PageListeners, NOT_SERVING_EVENT, RECOVERED_EVENT};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const STATUS: &str = "GET /v1/status/4000000055";
const POST: &str = "POST /v1/ingress/webcheck";

/// A loopback port nobody else is given while this process lives.
fn free_port() -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    std::mem::forget(socket);
    port
}

fn config(dir: &Path, listener: Option<u16>) -> String {
    let p = |name: &str| dir.join(name).display().to_string().replace('\\', "/");
    let listener = listener
        .map(|port| {
            format!("[[listeners]]\ntype = \"rest_http\"\nport = {port}\ndriver_id = \"drv\"\nfn = \"{FN}\"\n")
        })
        .unwrap_or_default();
    format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{}\"\n\
         secure_db_path = \"{}\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8443\"\n\n[offline]\nauto_enter_on_unreachable = false\n\
         auto_replenish_codes = false\n\n{listener}",
        p("main.db"),
        p("secure.db"),
    )
}

/// The register's listener on `port`: an entry of the config file, or one made on the page.
async fn stand_on(port: u16, page_made: bool) -> Stand {
    let s = stand_from(false, |dir| config(dir, (!page_made).then_some(port))).await;
    if page_made {
        let (main, secure) = (s.db(), s.app.db_secure());
        set_listener_by(&s.cfg, main, secure, FN, Some(port), None, None)
            .await
            .expect("the listener is saved");
    }
    s
}

/// The register's listener served as the supervisor serves it, without the rest of the service.
async fn served(s: &Stand) -> (Arc<ListenerFronts>, PageListeners) {
    let fronts = ListenerFronts::bind(&s.cfg.listeners, None, None)
        .await
        .unwrap();
    let fronts = Arc::new(fronts);
    if let Some(port) = fronts.port_for(FN) {
        port.activator(&s.cfg.ingress).activate(state(s, FN));
    }
    let (_, live) = registry_channel(Arc::clone(&s.registry));
    let known = HashSet::from([FN.to_string()]);
    let listeners = PageListeners::new(
        s.app.clone(),
        Arc::clone(&fronts),
        Arc::clone(&s.write_path),
        live,
        known.clone(),
    );
    listeners.sync(&known).await;
    fronts.open();
    (fronts, listeners)
}

fn here(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

async fn unreachable(addr: SocketAddr) {
    let refused = tokio::net::TcpStream::connect(addr).await;
    assert!(refused.is_err(), "{addr} must not be answered");
}

async fn key(s: &Stand) -> String {
    let made = add_caller_key_by(s.db(), FN, "till 2", None).await.unwrap();
    format!("Bearer {}", made.key)
}

/// Turned on: another computer reaches the register, with a key; turned off: it does not, and this
/// computer's programs are asked for nothing again. All of it on a running gateway.
async fn on_and_off(page_made: bool) {
    let port = free_port();
    let other = SocketAddr::new(another_address(), port);
    let s = stand_on(port, page_made).await;
    let (_fronts, listeners) = served(&s).await;
    unreachable(other).await;
    assert_eq!(ask(here(port), STATUS, &[], "").await.unwrap().status, 200);

    let key = key(&s).await;
    let on = set_network_by(&s.cfg, s.db(), FN, true, None, Some(&listeners))
        .await
        .unwrap();
    assert_eq!(on.answers_at, Some(SocketAddr::from(([0, 0, 0, 0], port))));
    assert_eq!(listeners.why_not_serving(FN), None);
    // In force when the action has answered, for callers from there and from here.
    for addr in [other, here(port)] {
        ask(addr, STATUS, &[], "")
            .await
            .expect("answered")
            .refused(401, "CALLER_KEY_REQUIRED");
    }
    let body = shift_open(FN, "till2-000001", OPENER);
    let issued = ask(other, POST, &[JSON, ("Authorization", &key)], &body)
        .await
        .unwrap();
    assert_eq!(issued.status, 200, "{}", issued.body);
    assert_eq!(s.dps.sent(), 1, "a document issued for another computer");

    let off = set_network_by(&s.cfg, s.db(), FN, false, None, Some(&listeners))
        .await
        .unwrap();
    assert_eq!(off.answers_at, Some(here(port)));
    unreachable(other).await;
    assert_eq!(ask(here(port), STATUS, &[], "").await.unwrap().status, 200);
    assert!(audited(s.db(), FN, NOT_SERVING_EVENT).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listener_of_the_config_file_is_opened_to_the_network_and_closed_again() {
    on_and_off(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_made_listener_is_opened_to_the_network_and_closed_again() {
    on_and_off(true).await;
}

/// A request already on its way when the socket is replaced is answered, both ways.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_in_flight_survives_the_change_of_the_address() {
    let port = free_port();
    let s = stand_on(port, false).await;
    let (_fronts, listeners) = served(&s).await;
    let body = shift_open(FN, "till1-000001", OPENER);
    let (sent, kept) = body.split_at(20);
    let mut slow = tokio::net::TcpStream::connect(here(port)).await.unwrap();
    let head = format!(
        "{POST} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{sent}",
        body.len()
    );
    slow.write_all(head.as_bytes()).await.unwrap();
    // Its headers are judged by the settings of that moment: no key asked for.
    let status = ask(here(port), STATUS, &[], "").await.unwrap();
    assert_eq!(status.status, 200);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    for on in [true, false] {
        set_network_by(&s.cfg, s.db(), FN, on, None, Some(&listeners))
            .await
            .unwrap();
    }
    slow.write_all(kept.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    slow.read_to_end(&mut out).await.unwrap();
    let answer = read(&out);
    assert_eq!(answer.status, 200, "{}", answer.body);
}

/// Another program holds the port on the network's address: the listener goes on answering on this
/// computer, that is said once, and the change is made by itself when the port is free.
#[tokio::test(flavor = "multi_thread")]
async fn an_address_that_cannot_be_taken_leaves_the_listener_where_it_is() {
    let port = free_port();
    let other = SocketAddr::new(another_address(), port);
    let s = stand_on(port, false).await;
    let (_fronts, listeners) = served(&s).await;
    let busy = std::net::TcpListener::bind(other).expect("the port is free there");
    let key = key(&s).await;
    set_network_by(&s.cfg, s.db(), FN, true, None, Some(&listeners))
        .await
        .unwrap();
    let why = listeners.why_not_serving(FN).expect("said");
    assert!(
        why.contains(&format!("still served at {}", here(port))),
        "{why}"
    );
    // Served where it was; a key is asked for by the setting already.
    let answer = ask(here(port), STATUS, &[("Authorization", &key)], "")
        .await
        .unwrap();
    assert_eq!(answer.status, 200, "{}", answer.body);
    for _look in 0..3 {
        listeners.look_now().await;
    }
    assert_eq!(audited(s.db(), FN, NOT_SERVING_EVENT).await.len(), 1);

    drop(busy);
    listeners.look_now().await;
    assert_eq!(listeners.why_not_serving(FN), None);
    ask(other, STATUS, &[], "")
        .await
        .expect("answered at the other address")
        .refused(401, "CALLER_KEY_REQUIRED");
    assert_eq!(audited(s.db(), FN, RECOVERED_EVENT).await.len(), 1);
}

/// A try closes the socket this computer's program calls, so an address another program keeps is tried
/// less and less often: after 5 s, after 30 s more, then every 5 minutes. A person's `set-network` —
/// also one that says what is already said, from the command line — begins again from the first.
#[tokio::test(flavor = "multi_thread")]
async fn an_address_somebody_keeps_is_tried_less_and_less_often() {
    let port = free_port();
    let other = SocketAddr::new(another_address(), port);
    let s = stand_on(port, false).await;
    let (_fronts, listeners) = served(&s).await;
    let known = HashSet::from([FN.to_string()]);
    let busy = std::net::TcpListener::bind(other).expect("the port is free there");
    let from_the_command_line = || async {
        set_network_by(&s.cfg, s.db(), FN, true, None, None)
            .await
            .unwrap();
    };
    // What the register's page says after a look at `at` ms.
    let start = Instant::now();
    let look = |at: u64| {
        let (listeners, known) = (&listeners, &known);
        async move {
            let now = start + Duration::from_millis(at);
            listeners.sync_at(known, now, chrono::Utc::now()).await;
            listeners.why_not_serving(FN).unwrap_or_default()
        }
    };
    from_the_command_line().await;
    for (at, next_try) in [
        (0, "the next try in 5 s"),
        (4_999, "the next try in 5 s"),
        (5_000, "the next try in 30 s"),
        (34_999, "the next try in 30 s"),
        (35_000, "the next try in 300 s"),
        (334_999, "the next try in 300 s"),
        (335_000, "the next try in 300 s"),
    ] {
        let why = look(at).await;
        assert!(why.contains(next_try), "{at}: {why}");
        assert!(why.contains(&format!("still served at {}", here(port))));
    }
    assert_eq!(audited(s.db(), FN, NOT_SERVING_EVENT).await.len(), 3);

    // The settings' time is kept in seconds.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    from_the_command_line().await;
    let why = look(335_001).await;
    assert!(why.contains("the next try in 5 s"), "started over: {why}");

    // Free now, and taken when its time comes: until then no try was made.
    look(340_001).await;
    drop(busy);
    let why = look(370_000).await;
    assert!(why.contains("the next try in 30 s"), "{why}");
    unreachable(other).await;
    assert_eq!(look(370_001).await, "");
    ask(other, STATUS, &[], "")
        .await
        .expect("answered at the other address")
        .refused(401, "CALLER_KEY_REQUIRED");
    assert_eq!(audited(s.db(), FN, RECOVERED_EVENT).await.len(), 1);
}

/// Other programs take the port in the very moment the address is changed, the listener's old address
/// too: the register is not served, which is said once — the gateway and the open connections go on —
/// and a look after the port is free brings the listener back, where the setting says.
#[tokio::test(flavor = "multi_thread")]
async fn a_port_lost_in_the_change_is_taken_back_by_a_later_look() {
    for page_made in [false, true] {
        // The other program: it holds the port beside the gateway's listener, and shares it no more
        // from the moment `set_reuseaddr(false)` says so.
        let holder = tokio::net::TcpSocket::new_v4().unwrap();
        holder.set_reuseaddr(true).unwrap();
        holder.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = holder.local_addr().unwrap().port();
        let other = SocketAddr::new(another_address(), port);
        let s = stand_on(port, page_made).await;
        let (fronts, listeners) = served(&s).await;
        let key = key(&s).await;
        let open = tokio::net::TcpStream::connect(here(port)).await.unwrap();
        assert_eq!(ask(here(port), STATUS, &[], "").await.unwrap().status, 200);

        holder.set_reuseaddr(false).unwrap();
        set_network_by(&s.cfg, s.db(), FN, true, None, Some(&listeners))
            .await
            .unwrap();
        let why = listeners.why_not_serving(FN).expect("said");
        assert!(why.contains("not served at all"), "{why}");
        let known = HashSet::from([FN.to_string()]);
        for _look in 0..3 {
            listeners.sync(&known).await;
        }
        for addr in [other, here(port)] {
            unreachable(addr).await;
        }
        assert_eq!(audited(s.db(), FN, NOT_SERVING_EVENT).await.len(), 1);
        let answer = ask_over(open, STATUS, &[("Authorization", &key)], "")
            .await
            .unwrap();
        assert_eq!(answer.status, 200, "{}", answer.body);
        let died = tokio::time::timeout(std::time::Duration::from_millis(100), fronts.died());
        assert!(died.await.is_err(), "the gateway must not stop for it");

        holder.set_reuseaddr(true).unwrap();
        listeners.sync(&known).await;
        assert_eq!(listeners.why_not_serving(FN), None);
        for addr in [other, here(port)] {
            let answer = ask(addr, STATUS, &[("Authorization", &key)], "")
                .await
                .unwrap();
            assert_eq!(answer.status, 200, "{}", answer.body);
        }
        assert_eq!(audited(s.db(), FN, RECOVERED_EVENT).await.len(), 1);
    }
}

/// The real start of the service with the network on and no key: it starts, the listener answers at
/// the other address from its first moment — and lets nobody in.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_on_the_network_with_no_key_serves_and_refuses_everybody() {
    for page_made in [false, true] {
        let port = free_port();
        let other = SocketAddr::new(another_address(), port);
        let s = stand_on(port, page_made).await;
        set_network_by(&s.cfg, s.db(), FN, true, None, None)
            .await
            .unwrap();
        let (_, live) = registry_channel(Arc::clone(&s.registry));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let service = tokio::spawn(prro::runtime::supervisor::run_with_registry_handle(
            s.app.clone(),
            live,
            async move {
                let _ = stopped.await;
            },
        ));
        until("the listener answers at the other address", || async {
            assert!(!service.is_finished(), "the service must not stop");
            tokio::net::TcpStream::connect(other).await.is_ok()
        })
        .await;
        let before = minted(s.db()).await;
        let body = shift_open(FN, "till2-000001", OPENER);
        for addr in [other, here(port)] {
            ask(addr, POST, &[JSON], &body)
                .await
                .unwrap()
                .refused(401, "CALLER_KEY_REQUIRED");
            ask(addr, POST, &[JSON, ("Authorization", "Bearer x")], &body)
                .await
                .unwrap()
                .refused(401, "CALLER_KEY_INVALID");
        }
        assert_eq!(minted(s.db()).await, before, "nothing was minted");
        // A key made now is enough: no restart.
        let key = key(&s).await;
        let answer = ask(other, STATUS, &[("Authorization", &key)], "")
            .await
            .unwrap();
        assert_eq!(answer.status, 200, "{}", answer.body);
        stop.send(()).unwrap();
        service.await.unwrap().expect("a clean stop");
        unreachable(other).await;
    }
}
