//! Harness of the admin page's SETTINGS tests (slice C): the router with settings — a real
//! config file's worth of settings, the service's own key loader, and a crypto provider that
//! fails the test if anything would go to the network — over real migrated databases in a
//! temp dir; a hand-moved clock; a key container (JKS) built here, opened by the real loader.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use chrono::{DateTime, TimeZone, Utc};
use prro::admin_ui::{self, AdminSettings, AdminUiState};
use prro::config::AppConfig;
use prro::crypto::{
    CertDer, CryptoError, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
    SigningSession,
};
use prro::db::{open_pool, open_secure_pool};
use prro::services::time_budget::Clock;
use prro_crypto::core::point::compress_point;
use prro_crypto::{Curve, FieldEl, Point};
use sqlx::SqlitePool;

use crate::admin_ui_common::{get, post, send, Resp, ORIGIN};

pub use crate::admin_ui_common::HOST;

/// A register the config has a `rest_http` listener for.
pub const FN_A: &str = "4000000001";
/// A register the config has no listener for.
pub const FN_B: &str = "4000000002";
pub const LISTENER_PORT: u16 = 18081;
/// A secret written into the config's tax-service address; it must never reach a page.
pub const ADDRESS_SECRET: &str = "TOPSECRET42";

/// A clock the test sets.
pub struct SetClock(AtomicI64);

impl SetClock {
    pub fn set(&self, t: DateTime<Utc>) {
        self.0.store(t.timestamp(), Ordering::SeqCst);
    }
}

impl Clock for SetClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc.timestamp_opt(self.0.load(Ordering::SeqCst), 0)
            .single()
            .expect("valid instant")
    }
}

/// A provider that is never to be used: a call means the page went to the network.
pub struct NoNetwork;

#[async_trait]
impl CryptoProvider for NoNetwork {
    async fn sign_cms_detached(
        &self,
        _: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        panic!("the admin page must not sign")
    }
    async fn verify_dstu(
        &self,
        _: &[u8],
        _: &[u8],
        _: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        panic!("the admin page must not verify")
    }
    async fn unwrap_envelope(
        &self,
        _: &[u8],
        _: &[u8],
        _: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        panic!("the admin page must not decrypt")
    }
    async fn fetch_cert_by_ski(
        &self,
        _: &[String],
        _: &[u8; 32],
        _: Duration,
    ) -> Result<CertDer, CryptoError> {
        panic!("a key with its certificate must not send the page to the CA")
    }
}

pub struct WUi {
    pub dir: tempfile::TempDir,
    pub main: SqlitePool,
    pub secure: SqlitePool,
    pub clock: Arc<SetClock>,
    pub router: Router,
    pub cfg: AppConfig,
    pub keys_dir: PathBuf,
}

pub fn config_toml(dir: &Path) -> String {
    let p = |name: &str| dir.join(name).display().to_string().replace('\\', "/");
    format!(
        r#"
app_name = "prro"
version = "0.1.0"

[database]
db_path = "{main}"
secure_db_path = "{secure}"

[admin_ui]
enabled = true
listen = "127.0.0.1:18090"

[[listeners]]
type = "rest_http"
port = {port}
driver_id = "pos-1"
fn = "{fn_a}"

[supervisor]
enabled = true

[supervisor.dps]
endpoint = "https://operator:{secret}@dps.example.invalid:9443"
test_endpoint = "https://cabinet.tax.gov.ua:9443"

[offline]
auto_enter_on_unreachable = false
auto_replenish_codes = true
auto_replenish_min_free = 77

[backup]
dir = "{backups}"
"#,
        main = p("main.db"),
        secure = p("secure.db"),
        backups = p("backups"),
        port = LISTENER_PORT,
        fn_a = FN_A,
        secret = ADDRESS_SECRET,
    )
}

/// The page with settings, its clock at `now`.
pub async fn wui_at(now: DateTime<Utc>) -> WUi {
    wui_with(now, |_| {}).await
}

/// [`wui_at`] with its config changed by `change` first.
pub async fn wui_with(now: DateTime<Utc>, change: impl FnOnce(&mut AppConfig)) -> WUi {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cfg = AppConfig::from_toml(&config_toml(dir.path())).expect("config");
    change(&mut cfg);
    let main = open_pool(&cfg.database.db_path).await.expect("main");
    let secure = open_secure_pool(&cfg.database.secure_db_path)
        .await
        .expect("secure");
    let clock = Arc::new(SetClock(AtomicI64::new(now.timestamp())));
    let keys_dir = admin_ui::keys_dir_for(&cfg);
    let settings = AdminSettings {
        config: cfg.clone(),
        keys_dir: keys_dir.clone(),
        loader: Arc::new(prro::runtime::key_loader::JksOperatorKeyLoader),
        provider: Arc::new(NoNetwork),
    };
    let state = AdminUiState::with_clock(
        main.clone(),
        secure.clone(),
        None,
        crate::admin_ui_common::BOUND.parse().unwrap(),
        clock.clone(),
        10,
    )
    .with_settings(settings);
    WUi {
        dir,
        main,
        secure,
        clock,
        router: admin_ui::router(state),
        cfg,
        keys_dir,
    }
}

pub async fn wui() -> WUi {
    wui_at(Utc::now()).await
}

/// Sign in with the factory PIN; the session's `Cookie` value and its CSRF token.
pub async fn sign_in(router: &Router) -> (String, String) {
    let page = send(router, get("/login", None)).await;
    let token = page.cookie_value("prro_login_csrf").expect("login csrf");
    let r = send(
        router,
        post(
            "/login",
            Some(&format!("prro_login_csrf={token}")),
            &[("csrf", &token), ("pin", "2101")],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let cookie = format!("prro_admin={}", r.cookie_value("prro_admin").unwrap());
    let csrf = send(router, get("/pin", Some(&cookie))).await.csrf();
    (cookie, csrf)
}

pub const BOUNDARY: &str = "----prroTestBoundary7MA4YWxk";

/// A same-origin `multipart/form-data` POST: text fields and, optionally, one file field.
pub fn multipart(
    path: &str,
    cookie: Option<&str>,
    fields: &[(&str, &str)],
    file: Option<(&str, &str, &[u8])>,
) -> Request<Body> {
    let mut b = Vec::new();
    for (k, v) in fields {
        b.extend_from_slice(
            format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    }
    if let Some((field, name, data)) = file {
        b.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{field}\"; \
                 filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        b.extend_from_slice(data);
        b.extend_from_slice(b"\r\n");
    }
    b.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    let mut r = Request::post(path)
        .header(header::HOST, HOST)
        .header(header::ORIGIN, ORIGIN)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        );
    if let Some(c) = cookie {
        r = r.header(header::COOKIE, c);
    }
    r.body(Body::from(b)).unwrap()
}

/// Every audit row: (entity_type, entity_id, event_type, severity, actor, payload).
pub type AuditRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
);

pub async fn audit_rows(main: &SqlitePool) -> Vec<AuditRow> {
    sqlx::query_as(
        "SELECT entity_type, entity_id, event_type, severity, actor, event_payload_json \
         FROM audit_log ORDER BY audit_id",
    )
    .fetch_all(main)
    .await
    .unwrap()
}

/// The audit rows written after the first `skip`, without the sign-in rows.
pub async fn audit_after(main: &SqlitePool, skip: usize) -> Vec<AuditRow> {
    audit_rows(main)
        .await
        .into_iter()
        .skip(skip)
        .filter(|r| r.0 != "admin_ui")
        .collect()
}

// ───────────────────────────── a key container ─────────────────────────────

/// A real signing certificate (KeyUsage digitalSignature) of some other key, valid
/// 14.07.2017 – 14.11.2023; [`certificate_for`] re-issues it, as it were, to our key.
pub const TEMPLATE_CERT: &[u8] =
    include_bytes!("../../../prro_crypto/tests/fixtures/SELF_SIGNED1.cer");

/// While the template certificate is valid.
pub fn while_valid() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2020, 6, 1, 9, 0, 0).unwrap()
}

pub fn param_d() -> [u8; 32] {
    let mut d = [0u8; 32];
    for (i, byte) in d.iter_mut().enumerate() {
        *byte = 0x21 + u8::try_from(i).unwrap();
    }
    d[31] = 0x01; // well below the curve order
    d
}

fn public_key(d: &[u8; 32]) -> Vec<u8> {
    let curve = Curve::dstu_pb_257();
    let d = FieldEl::from_le_bytes(&d[..], curve.mod_words);
    let g = Point::new(curve.base_x.clone(), curve.base_y.clone());
    compress_point(&g.mul(&d, &curve).negate(), &curve)
}

/// [`TEMPLATE_CERT`] with its public key replaced by `d`'s.
pub fn certificate_for(d: &[u8; 32]) -> Vec<u8> {
    let mut cert = TEMPLATE_CERT.to_vec();
    let theirs = prro_crypto::cms::envelope::extract_cert_pubkey_bytes(&cert).unwrap();
    let ours = public_key(d);
    let at = cert
        .windows(theirs.len())
        .position(|w| w == theirs.as_slice())
        .expect("public key inside the certificate");
    cert[at..at + ours.len()].copy_from_slice(&ours);
    cert
}

/// SHA-1 (FIPS 180-4) — the JKS key-protection hash; written out here because the test
/// crate has no SHA-1 dependency. The real `read_jks` checks it: a wrong one fails as a
/// wrong password.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (hv, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *hv = hv.wrapping_add(v);
        }
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

/// A JKS keystore holding private key `d` (protected with `password`) and `certs`, in the
/// layout `prro_crypto::interop::prro::jks::read_jks` reads.
pub fn jks(d: &[u8; 32], password: &str, certs: &[Vec<u8>]) -> Vec<u8> {
    // The DSTU private key: SEQUENCE { INTEGER 0, SEQUENCE {}, OCTET STRING d }.
    let mut key_der = vec![0x30, 39, 0x02, 0x01, 0x00, 0x30, 0x00, 0x04, 0x20];
    key_der.extend_from_slice(d);
    let pwd: Vec<u8> = password
        .encode_utf16()
        .flat_map(|c| c.to_be_bytes())
        .collect();
    let salt = [0x5Cu8; 20];
    let mut enc = vec![0u8; key_der.len()];
    let mut counter = salt.to_vec();
    let mut at = 0;
    while at < key_der.len() {
        let ks = sha1(&[pwd.as_slice(), counter.as_slice()].concat());
        for k in ks {
            if at == key_der.len() {
                break;
            }
            enc[at] = key_der[at] ^ k;
            at += 1;
        }
        counter = ks.to_vec();
    }
    let check = sha1(&[pwd.as_slice(), key_der.as_slice()].concat());
    let encrypted: Vec<u8> = [&salt[..], &enc[..], &check[..]].concat();
    let mut pk_blob = vec![0u8; 22];
    pk_blob.extend_from_slice(&u16::try_from(encrypted.len()).unwrap().to_be_bytes());
    pk_blob.extend_from_slice(&encrypted);

    let mut out = vec![0xFE, 0xED, 0xFE, 0xED];
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes()); // a private key entry
    let alias = b"cashier";
    out.extend_from_slice(&u16::try_from(alias.len()).unwrap().to_be_bytes());
    out.extend_from_slice(alias);
    out.extend_from_slice(&[0u8; 8]);
    out.extend_from_slice(&u32::try_from(pk_blob.len()).unwrap().to_be_bytes());
    out.extend_from_slice(&pk_blob);
    out.extend_from_slice(&u32::try_from(certs.len()).unwrap().to_be_bytes());
    for c in certs {
        out.extend_from_slice(&5u16.to_be_bytes());
        out.extend_from_slice(b"X.509");
        out.extend_from_slice(&u32::try_from(c.len()).unwrap().to_be_bytes());
        out.extend_from_slice(c);
    }
    out
}

/// The cashier's key: a JKS with its own signing certificate.
pub fn cashier_jks(password: &str) -> Vec<u8> {
    let d = param_d();
    jks(&d, password, &[certificate_for(&d)])
}

/// Every file under `dir`, recursively (an absent folder has none).
pub fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(files_under(&p));
        } else {
            out.push(p);
        }
    }
    out
}

pub fn ok_page(r: &Resp) {
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[test]
fn sha1_known_answers() {
    let hex = |b: [u8; 20]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    assert_eq!(hex(sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
    assert_eq!(
        hex(sha1(b"abc")),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );
    assert_eq!(
        hex(sha1(
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
        )),
        "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
    );
}
