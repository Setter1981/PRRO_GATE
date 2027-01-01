//! Test scaffolding: a server over a temp-folder database with a hand-moved clock and throwaway
//! keys (a "root" in memory, an issuing key in the test's folder), requests driven through the
//! router, and the commands run over the same database.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use clap::Parser;
use prro_license_contract::*;
use prro_license_server::cli::{run, Cli, Env};
use prro_license_server::config::Config;
use prro_license_server::keys;
use prro_license_server::state::{open, Shared, TestClock};
use prro_release_trust::generate_key_pair;
use tower::ServiceExt;

pub const PASSWORD: &str = "correct horse battery";
/// Wednesday 2027-03-10, 10:00 in Kyiv.
pub const START: &str = "2027-03-10T08:00:00Z";
pub const REG: &str = "4000000001";
pub const REG2: &str = "4000000002";
pub const TAX: &str = "12345678";

pub struct H {
    pub st: Shared,
    pub app: Router,
    pub clock: Arc<TestClock>,
    pub root_pkcs8: Vec<u8>,
    pub root: [u8; 32],
    pub config: PathBuf,
    pub dir: tempfile::TempDir,
    pub ip: Mutex<[u8; 4]>,
    asked: AtomicU32,
}

pub fn t(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

/// A server with its issuing key and a delegation of a year.
pub async fn harness() -> H {
    let h = harness_without_delegation("").await;
    h.delegate(365).await;
    h
}

/// The issuing key is there, no delegation. `extra`: more lines of the config (before its tables).
pub async fn harness_without_delegation(extra: &str) -> H {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).display().to_string();
    let text = format!(
        "{extra}\ndatabase = {:?}\nissuing_key = {:?}\n[us]\nedrpou = \"10000000\"\n\
         name = \"Ми\"\n[ui]\npassword_hash = \"{}\"\n",
        path("licenses.sqlite"),
        path("issuing.key"),
        prro_license_server::web::hash_password(PASSWORD, 1000)
    );
    let config = dir.path().join("licenses.toml");
    std::fs::write(&config, &text).unwrap();
    let cfg = Config::parse(&text).unwrap();
    keys::make_key_file(&cfg.issuing_key).unwrap();
    let (root_pkcs8, root) = generate_key_pair().unwrap();
    let clock = TestClock::new(t(START));
    let st = open(cfg, clock.clone(), vec![root]).await.unwrap();
    H {
        app: prro_license_server::router(st.clone()),
        st,
        clock,
        root_pkcs8,
        root,
        config,
        dir,
        ip: Mutex::new([192, 0, 2, 1]),
        asked: AtomicU32::new(0),
    }
}

pub struct Resp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

/// A production register of [`TAX`].
pub fn reg(fiscal_number: &str) -> CheckRegister {
    CheckRegister {
        fiscal_number: fiscal_number.into(),
        tax_number: TAX.into(),
        production: true,
        dealer_named: None,
    }
}

impl H {
    pub fn now(&self) -> DateTime<Utc> {
        self.st.now()
    }

    /// Install a delegation from now, for `days`.
    pub async fn delegate(&self, days: u32) {
        let key = self.st.key.as_ref().unwrap().public_hex().to_string();
        let d = keys::make_delegation(&self.root_pkcs8, &key, self.now(), days).unwrap();
        keys::install_delegation(&self.st, "test", &serde_json::to_string(&d).unwrap())
            .await
            .unwrap();
    }

    pub async fn send(&self, mut req: Request<Body>) -> Resp {
        let ip = *self.ip.lock().unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from((ip, 40000))));
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let (status, headers) = (resp.status(), resp.headers().clone());
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        Resp {
            status,
            headers,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    pub async fn post_check(&self, body: impl Into<Body>) -> Resp {
        let req = Request::post(format!("{}{CHECK_PATH}", self.st.cfg.base_path))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.into())
            .unwrap();
        self.send(req).await
    }

    pub fn request(&self, registers: &[CheckRegister]) -> CheckRequest {
        // Another installation every time: the limit per installation has its own test.
        let n = self.asked.fetch_add(1, Ordering::SeqCst);
        CheckRequest {
            schema: CHECK_SCHEMA,
            install_id: format!("install-{n}"),
            gateway_version: "0.2.6".into(),
            registers: registers.to_vec(),
        }
    }

    pub async fn check(&self, registers: &[CheckRegister]) -> CheckAnswer {
        self.answer_to(&self.request(registers)).await
    }

    /// The check of one named installation.
    pub async fn check_of(&self, install_id: &str, registers: &[CheckRegister]) -> CheckAnswer {
        let mut request = self.request(registers);
        request.install_id = install_id.into();
        self.answer_to(&request).await
    }

    async fn answer_to(&self, request: &CheckRequest) -> CheckAnswer {
        let r = self
            .post_check(serde_json::to_string(request).unwrap())
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        serde_json::from_str(&r.body).unwrap()
    }

    pub async fn ask(&self, register: CheckRegister) -> RegisterAnswer {
        self.check(&[register]).await.registers.remove(0)
    }

    /// The answer's licence, genuine by the contract under the test's root, and in force.
    pub fn licence(&self, a: &RegisterAnswer) -> Licence {
        let signed = a.licence.as_ref().expect("a licence");
        let l = verify(signed, &[self.root], self.now()).unwrap();
        assert!(in_force(&l, self.now()), "{l:?} at {}", self.now());
        assert_eq!(l.fiscal_number, a.fiscal_number);
        l
    }

    pub async fn get(&self, path: &str, cookie: Option<&str>) -> Resp {
        let mut b = Request::get(format!("{}{path}", self.st.cfg.base_path));
        if let Some(c) = cookie {
            b = b.header(header::COOKIE, c);
        }
        self.send(b.body(Body::empty()).unwrap()).await
    }

    pub async fn post_form(&self, path: &str, form: &str, cookie: Option<&str>) -> Resp {
        let mut b = Request::post(format!("{}{path}", self.st.cfg.base_path))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some(c) = cookie {
            b = b.header(header::COOKIE, c);
        }
        self.send(b.body(Body::from(form.to_string())).unwrap())
            .await
    }

    /// Log in → (cookie, csrf).
    pub async fn login(&self) -> (String, String) {
        let form = format!("password={}", PASSWORD.replace(' ', "+"));
        let r = self.post_form("/login", &form, None).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        let set = r.headers[header::SET_COOKIE].to_str().unwrap();
        let cookie = set.split(';').next().unwrap().to_string();
        let page = self.get("/", Some(&cookie)).await;
        let csrf = page
            .body
            .split("name=\"csrf\" value=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_string();
        (cookie, csrf)
    }

    /// A person's action on a page: signed in, with the token.
    pub async fn act(&self, path: &str, form: &str) -> Resp {
        let (cookie, csrf) = self.login().await;
        self.post_form(path, &format!("csrf={csrf}&{form}"), Some(&cookie))
            .await
    }

    /// The same that must succeed.
    pub async fn done(&self, path: &str, form: &str) {
        let r = self.act(path, form).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{path} {form}: {}", r.body);
    }

    /// A page, signed in.
    pub async fn page(&self, path: &str) -> String {
        let (cookie, _) = self.login().await;
        let r = self.get(path, Some(&cookie)).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        r.body
    }

    /// A command as it is typed; what it printed.
    pub async fn cli_raw(&self, args: &[&str]) -> anyhow::Result<String> {
        let cli =
            Cli::try_parse_from(std::iter::once("prro-licenses").chain(args.iter().copied()))?;
        let env = Env {
            clock: self.clock.clone(),
            roots: self.st.roots.clone(),
        };
        let mut out = Vec::new();
        run(cli, &env, &mut out).await?;
        Ok(String::from_utf8(out).unwrap())
    }

    /// The same with this server's `--config`.
    pub async fn cli(&self, args: &[&str]) -> anyhow::Result<String> {
        let config = self.config.display().to_string();
        let mut all = args.to_vec();
        all.extend(["--config", &config]);
        self.cli_raw(&all).await
    }

    pub async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&self.st.pool)
            .await
            .unwrap()
    }

    /// (who, action, subject) of every audit row, oldest first.
    pub async fn audit(&self) -> Vec<(String, String, String)> {
        sqlx::query_as("SELECT who, action, subject FROM audit ORDER BY id")
            .fetch_all(&self.st.pool)
            .await
            .unwrap()
    }

    pub async fn paid_until(&self, fiscal_number: &str) -> Option<String> {
        sqlx::query_scalar("SELECT paid_until FROM registers WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_one(&self.st.pool)
            .await
            .unwrap()
    }
}
