//! «Доступ з мережі» on a register's settings page: what the card says of a listener is what the
//! listener does; each action leaves what the command line's leaves, with the page's name in the audit
//! row; a refusal is said in words and changes nothing; a caller's key is on one page once and nowhere
//! else; and no route of the site gives a trace of the private key.

mod admin_ui_common;
#[allow(dead_code)]
mod caller_stand;
mod common;
mod console_stand;
#[allow(dead_code)]
mod firewall_stand;
mod listener_stand;

use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use admin_ui_common::{get, post, send, visible_text, Resp, BOUND};
use axum::http::StatusCode;
use axum::Router;
use caller_stand::{another_address, audited};
use chrono::Utc;
use console_stand::{sign_in, FixtureLoader, Stand, FN};
use firewall_stand::{FakeNetsh, Way, PROGRAM};
use listener_stand::{config, free_port, here, served, stand_on};
use prro::admin_tls::{public_cert, run_tls_command, tls_on_by, TlsCommand};
use prro::admin_ui::{AdminSettings, AdminUiState};
use prro::admin_w4_z0::{
    add_caller_key_by, run_caller_command, set_network_by, CallerCommand,
    CALLER_KEY_ADDED_AUDIT_EVENT, FIREWALL_RULE_NOT_SET_EVENT, FIREWALL_RULE_SET_AUDIT_EVENT,
    MAX_ORIGINS,
};
use prro::config::AppConfig;
use prro::db::repositories::ingress_callers::{settings, MAX_LIVE_KEYS};
use prro::runtime::ingress::callers::key_sha256;
use prro::runtime::ingress::firewall::{allow, command_line, forget};
use prro::runtime::ingress::fronts::ListenerFronts;
use prro::runtime::ingress::tls::{make, names, Files};
use prro::runtime::page_listeners::{Cause, PageListeners};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::PrivateKeyDer;
use serde_json::json;
use sqlx::SqlitePool;

/// A register whose listener is served, and the site beside it, signed in.
struct Site {
    s: Stand,
    fronts: Arc<ListenerFronts>,
    listeners: PageListeners,
    netsh: Arc<FakeNetsh>,
    router: Router,
    cookie: String,
    csrf: String,
}

async fn site_over(s: Stand) -> Site {
    let (fronts, listeners) = served(&s).await;
    let netsh = FakeNetsh::new(Way::Obeys);
    let listeners = listeners.with_firewall(netsh.firewall());
    let settings = AdminSettings {
        config: s.cfg.clone(),
        keys_dir: s.dir.path().join("keys"),
        loader: Arc::new(FixtureLoader),
        provider: Arc::new(prro::crypto::InProcessProvider::new()),
    };
    let state = AdminUiState::with_clock(
        s.app.db().clone(),
        s.app.db_secure().clone(),
        None,
        BOUND.parse().unwrap(),
        Arc::new(prro::services::time_budget::SystemClock),
        10,
    )
    .with_settings(settings)
    .with_page_listeners(listeners.clone());
    let router = prro::admin_ui::router(state);
    let (cookie, csrf) = sign_in(&router).await;
    Site {
        s,
        fronts,
        listeners,
        netsh,
        router,
        cookie,
        csrf,
    }
}

async fn site(port: u16) -> Site {
    site_over(stand_on(port, false).await).await
}

fn page_of(rest: &str) -> String {
    format!("/kasa/{FN}/nalashtuvannia{rest}")
}

/// The page's card, tags left out; the message above it is not in it.
fn card(r: &Resp) -> String {
    let from = r.body.find("id=\"dostup\"").expect("the card");
    let card = &r.body[from..];
    let card = &card[..card.find("</section>").unwrap()];
    visible_text(&format!("<{card}"))
}

impl Site {
    async fn get(&self, path: &str) -> Resp {
        send(&self.router, get(path, Some(&self.cookie))).await
    }

    async fn page(&self) -> Resp {
        let r = self.get(&page_of("")).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        r
    }

    async fn act(&self, action: &str, fields: &[(&str, &str)]) -> Resp {
        let mut form = vec![("csrf", self.csrf.as_str())];
        form.extend_from_slice(fields);
        let path = page_of(&format!("/dostup/{action}"));
        send(&self.router, post(&path, Some(&self.cookie), &form)).await
    }

    /// [`Self::act`], done.
    async fn done(&self, action: &str, fields: &[(&str, &str)]) -> Resp {
        let r = self.act(action, fields).await;
        let text = visible_text(&r.body);
        assert_eq!(r.status, StatusCode::OK, "{action}: {text}");
        r
    }

    fn files(&self) -> Files {
        Files::of(self.s.db(), FN)
    }
}

/// Everything an action of the card may change: the settings, the keys, the certificate's folder, the
/// number of audit rows.
async fn all(s: &Stand) -> String {
    let settings: Vec<(String, bool, bool, String, bool, String)> = sqlx::query_as(
        "SELECT fiscal_number, accept_network, key_required, allowed_origins, tls, updated_at \
         FROM ingress_caller_settings",
    )
    .fetch_all(s.db())
    .await
    .unwrap();
    let keys: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT key_id, key_sha256, revoked_at FROM caller_keys ORDER BY rowid")
            .fetch_all(s.db())
            .await
            .unwrap();
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
        .fetch_one(s.db())
        .await
        .unwrap();
    let mut files: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(s.dir.path().join("tls"))
        .into_iter()
        .flatten()
        .map(|f| f.unwrap().path())
        .map(|f| (f.clone(), std::fs::read(&f).unwrap()))
        .collect();
    files.sort();
    format!("{settings:?} {keys:?} {rows} {files:?}")
}

#[tokio::test]
async fn the_card_says_who_is_answered_and_what_is_asked_of_them() {
    let port = free_port();
    let site = site(port).await;
    let off = card(&site.page().await);
    for part in [
        "лише цей комп",
        &format!("http://127.0.0.1:{port}"),
        "Ключ не потрібен",
        "Жодній сторінці",
        "Сертифіката ще немає",
    ] {
        assert!(off.contains(part), "{part}: {off}");
    }

    let on = card(&site.done("merezha", &[("on", "1")]).await);
    for part in [
        "мережа, HTTP",
        &format!("порт {port}, HTTP"),
        "Діючого ключа немає",
        "звичайний HTTP",
    ] {
        assert!(on.contains(part), "{part}: {on}");
    }
    assert!(!on.contains("лише цей комп"), "{on}");
    let answers = site.fronts.port_for(FN).unwrap().answers_at().unwrap();
    assert_eq!(answers, SocketAddr::from(([0, 0, 0, 0], port)));

    site.done("kliuch", &[("label", "Каса <2>")]).await;
    site.done("kliuch", &[("label", "стара")]).await;
    let revoked = site.done("kliuch/k2/vidklykaty", &[]).await;
    assert!(revoked.body.contains("Каса &lt;2&gt;"), "escaped");
    let keys = card(&revoked);
    assert!(!keys.contains("Діючого ключа немає"), "{keys}");
    assert!(keys.contains("відкликано") && keys.contains("k1"), "{keys}");
    assert_eq!(revoked.body.matches("/vidklykaty\"").count(), 1, "k1 only");

    let https = site
        .done("https", &[("on", "1"), ("names", "till.shop.example")])
        .await;
    let about = site.files().about().unwrap();
    let https = card(&https);
    for part in [
        "мережа, HTTPS",
        "till.shop.example",
        "створений шлюзом",
        &about.fingerprint,
        &about.valid_until.format("%Y-%m-%d").to_string(),
    ] {
        assert!(https.contains(part), "{part}: {https}");
    }
    assert!(!https.contains("скоро скінчиться"), "{https}");
}

/// The page asked, and another program holds the port on the network's address: the card goes on saying
/// where the listener answers, and that what was asked is not in force.
#[tokio::test]
async fn the_card_says_what_is_in_force_and_not_what_was_asked() {
    let port = free_port();
    let site = site(port).await;
    let other = SocketAddr::new(another_address(), port);
    let busy = std::net::TcpListener::bind(other).expect("the port is free there");
    let asked = site.done("merezha", &[("on", "1")]).await;
    assert!(settings(site.s.db(), FN).await.unwrap().accept_network);
    let text = visible_text(&asked.body);
    assert!(text.contains("Збережено, але ще не діє"), "{text}");
    assert!(
        text.contains("Слухач каси відповідає не так, як задано"),
        "{text}"
    );
    let said = card(&asked);
    assert!(said.contains("лише цей комп"), "{said}");
    assert!(!said.contains("мережа, HTTP"), "{said}");
    assert!(!said.contains("програмам інших"), "{said}");
    let still = format!("still served at {}", here(port));
    assert!(said.contains(&still), "{said}");

    // The port is free again, and the same button is there to try at once.
    drop(busy);
    let again = card(&site.done("merezha", &[("on", "1")]).await);
    assert!(again.contains("мережа, HTTP"), "{again}");
}

/// What to put right is what is wrong: the certificate, or the port.
#[tokio::test]
async fn the_banner_names_the_cause_it_was_given() {
    let port = free_port();
    let one = site(port).await;
    one.done("https", &[("on", "1")]).await;
    std::fs::write(one.files().cert, "no certificate").unwrap();
    one.listeners.look_now().await;
    let trouble = one.listeners.trouble(FN).unwrap();
    assert_eq!(trouble.cause, Cause::Certificate);
    for path in [page_of(""), format!("/kasa/{FN}")] {
        let text = visible_text(&one.get(&path).await.body);
        assert!(text.contains("Слухач каси не приймає запитів"), "{text}");
        assert!(text.contains("Причина — сертифікат HTTPS"), "{text}");
        assert!(!text.contains("Звільніть порт"), "{text}");
    }
    let said = card(&one.page().await);
    assert!(said.contains("слухач не відповідає"), "{said}");
    assert!(
        said.contains("Сертифікат каси використати не можна"),
        "{said}"
    );

    // Put right from the card.
    let renewed = one.done("https/onovyty", &[]).await;
    let text = visible_text(&renewed.body);
    assert!(!text.contains("не приймає запитів"), "{text}");
    assert_eq!(one.listeners.trouble(FN), None);

    let port = free_port();
    let taken = std::net::TcpListener::bind(here(port)).unwrap();
    // The page-made listener's port is somebody's by the time the service looks.
    let s = stand_on(free_port(), true).await;
    sqlx::query("UPDATE register_listeners SET port = ?")
        .bind(port)
        .execute(s.db())
        .await
        .unwrap();
    let two = site_over(s).await;
    assert_eq!(two.listeners.trouble(FN).unwrap().cause, Cause::Port);
    let text = visible_text(&two.page().await.body);
    assert!(text.contains("Звільніть порт"), "{text}");
    assert!(!text.contains("Причина — сертифікат"), "{text}");
    drop(taken);
}

/// `text` with every fingerprint replaced: two certificates made for the same names differ in it.
fn neutral(text: &str) -> String {
    let word = |w: &str| match w.len() == 64 && w.bytes().all(|b| b.is_ascii_hexdigit()) {
        true => "<hex>".to_string(),
        false => w.to_string(),
    };
    text.split('"').map(word).collect::<Vec<_>>().join("\"")
}

/// What the actions left: the settings, the keys, the audit rows but those of the firewall — and who
/// the rows name.
async fn left_by(db: &SqlitePool) -> (String, Vec<String>, Vec<Option<String>>) {
    let now = settings(db, FN).await.unwrap();
    let keys: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT key_id, label, revoked_at IS NOT NULL FROM caller_keys ORDER BY rowid",
    )
    .fetch_all(db)
    .await
    .unwrap();
    let rows: Vec<(String, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT event_type, severity, entity_type || entity_id, actor, event_payload_json \
         FROM audit_log WHERE event_type LIKE 'ADMIN_FN_%' AND event_type NOT LIKE '%FIREWALL%' \
         ORDER BY audit_id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    let actors = rows.iter().map(|r| r.3.clone()).collect();
    let rows = rows
        .iter()
        .map(|r| neutral(&format!("{} {} {} {}", r.0, r.1, r.2, r.4)))
        .collect();
    (format!("{now:?} {keys:?}"), rows, actors)
}

/// A person's own certificate and key, as files of this computer.
fn own_files(s: &Stand) -> (String, String) {
    let theirs = Files::of(s.db(), "4000000099");
    let pair = make("4000000099", &names(&[]), Utc::now()).unwrap();
    theirs.put(&pair).unwrap();
    let path = |p: &Path| p.display().to_string();
    (path(&theirs.cert), path(&theirs.key))
}

/// The gateway let go: its database is the command line's now.
fn stopped(s: Stand) -> (tempfile::TempDir, AppConfig) {
    (s.dir, s.cfg)
}

/// Each step by the page on one gateway and by the command line on another.
#[tokio::test]
async fn an_action_of_the_page_is_the_command_lines_with_its_own_name() {
    let site = site(free_port()).await;
    let (cert, key) = own_files(&site.s);
    let s = stand_on(free_port(), false).await;
    let (own_cert, own_key) = own_files(&s);
    let (dir, cfg) = stopped(s);
    let toml = dir.path().join("prro.toml");
    std::fs::write(&toml, config(dir.path(), Some(cfg.listeners[0].port))).unwrap();
    let callers = |command| run_caller_command(&toml, FN, command);
    let tls = |command| run_tls_command(&toml, FN, command);

    site.done("merezha", &[("on", "1")]).await;
    callers(CallerCommand::SetNetwork(true)).await.unwrap();
    for label in ["  Каса 2, 1С ", "стара"] {
        site.done("kliuch", &[("label", label)]).await;
        let label = label.to_string();
        callers(CallerCommand::AddKey { label }).await.unwrap();
    }
    site.done("kliuch/k2/vidklykaty", &[]).await;
    let key_id = "k2".to_string();
    callers(CallerCommand::RevokeKey { key_id }).await.unwrap();
    site.done("kliuch-oboviazkovyi", &[("on", "1")]).await;
    callers(CallerCommand::SetKeyRequired(true)).await.unwrap();
    let origins = "https://Shop.example\r\nhttp://10.0.0.7:8080\r\n";
    site.done("storinky", &[("origins", origins)]).await;
    let origins = origins.split_whitespace().map(String::from).collect();
    callers(CallerCommand::SetOrigins(origins)).await.unwrap();
    site.done("merezha", &[("on", "0")]).await;
    callers(CallerCommand::SetNetwork(false)).await.unwrap();
    site.done("kliuch-oboviazkovyi", &[("on", "0")]).await;
    callers(CallerCommand::SetKeyRequired(false)).await.unwrap();

    let name = || vec!["till.shop.example".to_string()];
    site.done("https", &[("on", "1"), ("names", "till.shop.example")])
        .await;
    tls(TlsCommand::On { names: name() }).await.unwrap();
    site.done("https/onovyty", &[("names", "")]).await;
    tls(TlsCommand::Renew { names: vec![] }).await.unwrap();
    site.done("https/svii", &[("cert", &cert), ("key", &key)])
        .await;
    let (cert, key) = (own_cert.into(), own_key.into());
    tls(TlsCommand::UseFiles { cert, key }).await.unwrap();
    site.done("https", &[("on", "0")]).await;
    tls(TlsCommand::Off).await.unwrap();

    let db = prro::db::open_pool(&cfg.database.db_path).await.unwrap();
    let (page, line) = (left_by(site.s.db()).await, left_by(&db).await);
    assert_eq!(page.0, line.0);
    assert_eq!(page.1, line.1);
    assert_eq!(page.1.len(), 13, "{:#?}", page.1);
    assert_eq!(page.2, vec![Some("admin_ui".to_string()); 13]);
    assert_eq!(line.2, vec![None; 13]);
}

#[tokio::test]
async fn a_refusal_is_said_in_words_and_changes_nothing() {
    let site = site(free_port()).await;
    let db = site.s.db();
    let (cert, key) = own_files(&site.s);
    let refused = |action: &'static str,
                   fields: Vec<(&'static str, String)>,
                   words: &'static str| {
        let site = &site;
        async move {
            let before = all(&site.s).await;
            let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let r = site.act(action, &fields).await;
            let text = visible_text(&r.body);
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{action}: {text}");
            assert!(text.contains(words), "{action}: {words}: {text}");
            assert_eq!(all(&site.s).await, before, "{action}: {words}");
        }
    };
    let on = |on: &str| vec![("on", on.to_string())];

    refused("merezha", vec![], "Незрозуміло, увімкнути чи вимкнути").await;
    refused(
        "kliuch",
        vec![("label", " ".into())],
        "для якої програми ключ",
    )
    .await;
    refused(
        "kliuch/k9/vidklykaty",
        vec![],
        "Діючого ключа k9 у каси немає",
    )
    .await;
    let page = "https://shop.example/till".to_string();
    refused("storinky", vec![("origins", page)], "не адреса сторінки").await;
    let many: Vec<String> = (0..=MAX_ORIGINS)
        .map(|n| format!("https://s{n}.example"))
        .collect();
    refused(
        "storinky",
        vec![("origins", many.join("\n"))],
        "не більше 16",
    )
    .await;

    // On the network the key is always asked for: the core's own rule.
    set_network_by(&site.s.cfg, db, FN, true, None, Some(&site.listeners))
        .await
        .unwrap();
    refused(
        "kliuch-oboviazkovyi",
        on("0"),
        "ключ обов&#39;язковий завжди",
    )
    .await;
    for _ in 0..MAX_LIVE_KEYS {
        add_caller_key_by(db, FN, "till", None).await.unwrap();
    }
    refused(
        "kliuch",
        vec![("label", "ще".into())],
        "Діючих ключів уже 8",
    )
    .await;

    let mut named = on("1");
    named.push(("names", "каса".into()));
    refused("https", named, "DNS латиницею").await;
    let files = |cert: &str, key: &str| vec![("cert", cert.to_string()), ("key", key.to_string())];
    refused("https/svii", files("", &key), "Вкажіть обидва файли").await;
    refused(
        "https/svii",
        files("/nowhere/a.crt", &key),
        "файлу /nowhere/a.crt немає",
    )
    .await;
    refused("https/svii", files(&key, &key), "немає сертифіката").await;
    refused("https/svii", files(&cert, &cert), "немає закритого ключа").await;

    tls_on_by(db, FN, &[], None, Some(&site.listeners))
        .await
        .unwrap();
    let registers = site.files().key.display().to_string();
    refused(
        "https/svii",
        files(&cert, &registers),
        "не від цього сертифіката",
    )
    .await;
    let mut named = on("1");
    named.push(("names", "till.shop.example".into()));
    refused("https", named, "не для till.shop.example").await;
    std::fs::write(site.files().cert, "nothing").unwrap();
    refused("https", on("1"), "використати не можна").await;
}

/// A register taken off the tax service's record: what lets somebody in is neither offered nor done,
/// what keeps somebody out is.
#[tokio::test]
async fn a_deregistered_register_is_offered_only_what_takes_access_away() {
    let site = site(free_port()).await;
    let action = |action: &str| format!("action=\"{}\"", page_of(&format!("/dostup/{action}")));
    site.done("merezha", &[("on", "1")]).await;
    site.done("kliuch", &[("label", "till")]).await;
    site.done(
        "storinky",
        &[("origins", "https://a.example https://b.example")],
    )
    .await;
    let before = site.page().await.body;
    assert!(before.contains(&action("kliuch")));
    sqlx::query("UPDATE node_state SET mode = 'DEREGISTERED' WHERE fiscal_number = ?")
        .bind(FN)
        .execute(site.s.db())
        .await
        .unwrap();

    let page = site.page().await;
    assert!(card(&page).contains("можна лише зменшувати"));
    assert!(page.body.contains(&action("kliuch/k1/vidklykaty")));
    assert!(page.body.contains(&action("merezha")) && page.body.contains(&action("storinky")));
    assert!(!page.body.contains(&action("kliuch")), "no new key");

    let state = all(&site.s).await;
    let more = "https://a.example https://c.example";
    for (action, fields) in [
        ("merezha", [("on", "1")]),
        ("kliuch", [("label", "new")]),
        ("storinky", [("origins", more)]),
    ] {
        let r = site.act(action, &fields).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{action}");
        let text = visible_text(&r.body);
        assert!(
            text.contains("знято з обліку в ДПС, і це остаточно"),
            "{text}"
        );
    }
    assert_eq!(all(&site.s).await, state);

    site.done("storinky", &[("origins", "https://a.example")])
        .await;
    site.done("kliuch/k1/vidklykaty", &[]).await;
    let off = site.done("merezha", &[("on", "0")]).await;
    assert!(card(&off).contains("лише цей комп"));
    assert!(before.contains("Відповідати лише"));
    assert!(!off.body.contains("Приймати запити з мережі"));
    let required = site.done("kliuch-oboviazkovyi", &[("on", "1")]).await;
    let offered = required.body.contains(&action("kliuch-oboviazkovyi"));
    assert!(!offered, "it may not be taken back");
}

/// Everything the process logs, TRACE and up — the database's own thread too, which a subscriber of
/// one thread would not hear.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_new_key_is_on_one_page_once_and_nowhere_else() {
    let log = Captured::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("nobody else sets it");
    let site = site(free_port()).await;
    let r = site.done("kliuch", &[("label", "till 2")]).await;

    let from = r.body.find("prro_").expect("the key is shown");
    let key = r.body[from..].split_whitespace().next().unwrap();
    let key = key.to_string();
    assert_eq!(key.len(), "prro_".len() + 64, "{key}");
    let live = prro::db::repositories::ingress_callers::live_key_hashes(site.s.db(), FN).await;
    assert_eq!(live.unwrap(), [key_sha256(&key)], "it is the key");
    assert_eq!(r.body.matches(&key).count(), 1);
    assert!(!r.body.contains(&key_sha256(&key)), "nor its hash");
    assert_eq!(r.headers["cache-control"], "no-store");
    assert_eq!(r.location(), None);
    for (name, value) in &r.headers {
        let value = String::from_utf8_lossy(value.as_bytes());
        assert!(!value.contains(&key), "{name}");
    }

    let log = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    assert!(log.contains("INSERT INTO caller_keys"), "nothing captured");
    assert!(!log.contains(&key));
    let rows = audited(site.s.db(), FN, CALLER_KEY_ADDED_AUDIT_EVENT).await;
    assert_eq!(rows, [json!({"fn": FN, "key_id": "k1", "label": "till 2"})]);
    // Not in a row of any table: the database's own files do not hold it.
    for file in std::fs::read_dir(site.s.dir.path()).unwrap() {
        let file = file.unwrap().path();
        if file.is_file() {
            let bytes = std::fs::read(&file).unwrap();
            let found = bytes.windows(key.len()).any(|w| w == key.as_bytes());
            assert!(!found, "{}", file.display());
        }
    }

    let later = site.page().await.body;
    assert!(later.contains("till 2"));
    assert!(!later.contains(&key) && !later.contains(&key_sha256(&key)));
}

/// The paths of the site's routes as `admin_ui::router` lists them.
fn routes() -> Vec<String> {
    let source = include_str!("../src/admin_ui/mod.rs");
    let from = source.find("pub fn router(").unwrap();
    let router = &source[from..];
    let router = &router[..router.find(".fallback(").unwrap()];
    let paths = router.split('"').skip(1).step_by(2);
    let paths = paths.filter(|p| p.starts_with('/')).map(String::from);
    let paths: Vec<String> = paths.collect();
    assert!(paths.len() > 50, "{}", paths.len());
    assert!(paths.iter().any(|p| p.ends_with("/dostup/sertyfikat")));
    paths
}

/// The private key lies beside the database the site reads, and one route serves the file next to it.
/// Whatever is asked of any route, not a line of the key's file comes back, nor the key itself.
#[tokio::test]
async fn no_route_gives_a_trace_of_the_private_key() {
    let site = site(free_port()).await;
    site.done("https", &[("on", "1")]).await;
    let files = site.files();
    let pem = std::fs::read_to_string(&files.key).unwrap();
    let lines: Vec<&str> = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    assert!(lines.len() >= 3, "{}", lines.len());
    let der = PrivateKeyDer::from_pem_slice(pem.as_bytes()).unwrap();
    let der = der.secret_der();
    // The secret number of an ECDSA P-256 key: the 32 bytes after these.
    let before = [0x02, 0x01, 0x01, 0x04, 0x20];
    let at = der.windows(5).position(|w| w == before).expect("P-256") + 5;
    let secret = &der[at..at + 32];
    let hex: String = secret.iter().map(|b| format!("{b:02x}")).collect();
    let clean = |path: &str, body: &str| {
        assert!(!body.contains("PRIVATE KEY"), "{path}");
        assert!(lines.iter().all(|line| !body.contains(line)), "{path}");
        assert!(!body.contains(&hex), "{path}");
    };

    let of_a_key = format!("..%2Ftls%2F{FN}.key");
    let registers = [FN.to_string(), format!("..%2Ftls%2F{FN}"), of_a_key.clone()];
    let mut asked = 0;
    for route in routes() {
        for register in &registers {
            for other in [of_a_key.as_str(), "k1", "klyuch"] {
                let path: Vec<&str> = route
                    .split('/')
                    .map(|part| match part.strip_prefix(':') {
                        Some("fn") => register.as_str(),
                        Some(_) => other,
                        None => part,
                    })
                    .collect();
                let path = path.join("/");
                clean(&path, &site.get(&path).await.body);
                asked += 1;
            }
        }
    }
    assert!(asked > 400, "{asked}");

    // The file that is served: the certificate, and nothing else.
    let r = site.get(&page_of("/dostup/sertyfikat")).await;
    assert_eq!(r.status, StatusCode::OK);
    let (certificate, _) = public_cert(site.s.db(), FN).await.unwrap();
    assert_eq!(r.body, certificate);
    assert!(r.body.starts_with("-----BEGIN CERTIFICATE-----"));
    assert_eq!(r.body.matches("-----BEGIN ").count(), 1);
    let name = format!("attachment; filename=\"prro-{FN}.pem\"");
    assert_eq!(r.headers["content-disposition"], name.as_str());
}

/// Each post of the card needs the session and its form's own token, as every post of the site does;
/// the certificate's file needs the session.
#[tokio::test]
async fn nothing_is_done_without_the_session_and_the_forms_token() {
    let site = site(free_port()).await;
    site.done("kliuch", &[("label", "till")]).await;
    let before = all(&site.s).await;
    let posts = [
        "merezha",
        "kliuch",
        "kliuch/k1/vidklykaty",
        "kliuch-oboviazkovyi",
        "storinky",
        "https",
        "https/onovyty",
        "https/svii",
    ];
    let fields = [
        ("on", "1"),
        ("label", "x"),
        ("origins", "https://a.example"),
    ];
    for action in posts {
        let path = page_of(&format!("/dostup/{action}"));
        let mut form = fields.to_vec();
        let without = send(&site.router, post(&path, Some(&site.cookie), &form)).await;
        assert_eq!(without.status, StatusCode::FORBIDDEN, "{action}");
        form.push(("csrf", &site.csrf));
        let nobody = send(&site.router, post(&path, None, &form)).await;
        assert_eq!(nobody.status, StatusCode::SEE_OTHER, "{action}");
    }
    let listed = routes();
    let of_the_card = listed.iter().filter(|p| p.contains("/dostup/")).count();
    assert_eq!(of_the_card, posts.len() + 1, "every one of them is here");
    let file = send(&site.router, get(&page_of("/dostup/sertyfikat"), None)).await;
    assert_eq!(file.status, StatusCode::SEE_OTHER);
    assert_eq!(all(&site.s).await, before);

    let none_yet = site.get(&page_of("/dostup/sertyfikat")).await;
    assert_eq!(none_yet.status, StatusCode::BAD_REQUEST);
    assert!(visible_text(&none_yet.body).contains("Сертифіката не завантажено"));
}

/// The page's switch makes the firewall's rule, and says the command when Windows refuses it. The
/// setting stands either way.
#[tokio::test]
async fn the_page_makes_the_firewalls_rule_or_shows_the_command() {
    let port = free_port();
    let site = site(port).await;
    let on = site.done("merezha", &[("on", "1")]).await;
    assert_eq!(site.netsh.changes(), [forget(port), allow(port, PROGRAM)]);
    assert!(!on.body.contains("netsh"), "nothing is left to do");
    let actor: Option<String> =
        sqlx::query_scalar("SELECT actor FROM audit_log WHERE event_type = ?")
            .bind(FIREWALL_RULE_SET_AUDIT_EVENT)
            .fetch_one(site.s.db())
            .await
            .unwrap();
    assert_eq!(actor.as_deref(), Some("admin_ui"));
    site.done("merezha", &[("on", "0")]).await;
    assert!(site.netsh.rules().is_empty());

    site.netsh.now(Way::NoRights);
    let on = site.done("merezha", &[("on", "1")]).await;
    assert!(settings(site.s.db(), FN).await.unwrap().accept_network);
    let said = card(&on).replace("&quot;", "\"").replace("&#61;", "=");
    let command = command_line(&allow(port, PROGRAM));
    assert!(said.contains(&command), "{said}");
    assert!(said.contains("мережа, HTTP"), "{said}");
    let rows = audited(site.s.db(), FN, FIREWALL_RULE_NOT_SET_EVENT).await;
    assert_eq!(rows.len(), 1);
}
