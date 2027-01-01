//! One register's listener on a port of its own — an entry of the config file or one made on the page —
//! served as the supervisor serves it, without the rest of the service.
#![allow(dead_code)]

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use prro::admin_w4_z0::{add_caller_key_by, set_listener_by};
use prro::runtime::bindings::registry_channel;
use prro::runtime::ingress::fronts::ListenerFronts;
use prro::runtime::page_listeners::PageListeners;

use crate::caller_stand::state;
use crate::console_stand::{stand_from, Stand, FN};

pub const STATUS: &str = "GET /v1/status/4000000055";
pub const POST: &str = "POST /v1/ingress/webcheck";

/// A loopback port nobody else is given while this process lives.
pub fn free_port() -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    std::mem::forget(socket);
    port
}

pub fn config(dir: &Path, listener: Option<u16>) -> String {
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
pub async fn stand_on(port: u16, page_made: bool) -> Stand {
    let s = stand_from(false, |dir| config(dir, (!page_made).then_some(port))).await;
    if page_made {
        let (main, secure) = (s.db(), s.app.db_secure());
        set_listener_by(&s.cfg, main, secure, FN, Some(port), None, None)
            .await
            .expect("the listener is saved");
    }
    s
}

pub fn known() -> HashSet<String> {
    HashSet::from([FN.to_string()])
}

pub async fn served(s: &Stand) -> (Arc<ListenerFronts>, PageListeners) {
    let fronts = ListenerFronts::bind(&s.cfg.listeners, None, None)
        .await
        .unwrap();
    let fronts = Arc::new(fronts);
    if let Some(port) = fronts.port_for(FN) {
        port.activator(&s.cfg.ingress).activate(state(s, FN));
    }
    let (_, live) = registry_channel(Arc::clone(&s.registry));
    let listeners = PageListeners::new(
        s.app.clone(),
        Arc::clone(&fronts),
        Arc::clone(&s.write_path),
        live,
        known(),
    );
    listeners.sync(&known()).await;
    fronts.open();
    (fronts, listeners)
}

pub fn here(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

pub async fn unreachable(addr: SocketAddr) {
    let refused = tokio::net::TcpStream::connect(addr).await;
    assert!(refused.is_err(), "{addr} must not be answered");
}

/// A caller's key just made, as the header carries it.
pub async fn key(s: &Stand) -> String {
    let made = add_caller_key_by(s.db(), FN, "till 2", None).await.unwrap();
    format!("Bearer {}", made.key)
}
