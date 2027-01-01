//! The configuration (one TOML file). Every key has a default; unknown keys are an error.
//! `deploy/licenses.example.toml` explains each key.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::util::edrpou_ok;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Loopback by default: the server sits behind a web server that holds the certificate.
    pub listen: String,
    /// A sub-path the web server forwards (`/licenses`), or empty for a host name of its own.
    pub base_path: String,
    /// The SQLite file: this program's own.
    pub database: PathBuf,
    /// The ISSUING private key (PKCS#8, as `key new` writes it). No such file — nothing is issued.
    pub issuing_key: PathBuf,
    /// The zone of a "day": the last paid day ends at its midnight.
    pub time_zone: String,
    /// Take the sender's address from the proxy's header — only when the direct peer is loopback.
    /// Off by default; on, `client_ip_header` must be named.
    pub trust_proxy_headers: bool,
    /// The ONE header the local web server puts the address in (Cloudflare's tunnel:
    /// `CF-Connecting-IP`). No other is read.
    pub client_ip_header: Option<String>,
    pub us: UsCfg,
    pub ui: UiCfg,
    pub log: LogCfg,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8480".into(),
            base_path: String::new(),
            database: PathBuf::from("licenses.sqlite"),
            issuing_key: PathBuf::from("issuing.key"),
            time_zone: "Europe/Kyiv".into(),
            trust_proxy_headers: false,
            client_ip_header: None,
            us: UsCfg::default(),
            ui: UiCfg::default(),
            log: LogCfg::default(),
        }
    }
}

/// Dealer 0: we ourselves. A key not given leaves what the database has.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct UsCfg {
    pub edrpou: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct UiCfg {
    /// `prro-licenses hash-password` output. No hash → the pages are closed.
    pub password_hash: Option<String>,
    pub session_hours: i64,
    pub lockout_failures: u32,
    pub lockout_minutes: i64,
    /// `Secure` on the session cookie (the site serves HTTPS).
    pub cookie_secure: bool,
}

impl Default for UiCfg {
    fn default() -> Self {
        Self {
            password_hash: None,
            session_hours: 12,
            lockout_failures: 5,
            lockout_minutes: 15,
            cookie_secure: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LogCfg {
    /// `error`, `warn`, `info`, `debug`; to standard error (journald under systemd).
    pub level: String,
}

impl Default for LogCfg {
    fn default() -> Self {
        Self {
            level: "info".into(),
        }
    }
}

/// What is wrong with the text and where, without a word of its values: one of them is the
/// password's hash, and this goes to the journal. (The library's own message shows the line.)
fn wrong(e: &toml::de::Error, text: &str) -> String {
    let message = e.message();
    let about_a_value = ["invalid type", "invalid value", "invalid length"]
        .into_iter()
        .find(|kind| message.starts_with(kind));
    let about_a_key = ["unknown field", "missing field", "duplicate key"]
        .iter()
        .any(|kind| message.starts_with(kind));
    let what = match about_a_value {
        // "invalid type: string "the value", expected u32".
        Some(kind) => match message.rsplit_once(", expected ") {
            Some((_, wanted)) => format!("{kind}, expected {wanted}"),
            None => kind.to_string(),
        },
        None if about_a_key => message.to_string(),
        None => "not TOML".to_string(),
    };
    match e.span().and_then(|s| text.get(..s.start)) {
        Some(before) => {
            let line = before.matches('\n').count() + 1;
            let column = before.chars().rev().take_while(|c| *c != '\n').count() + 1;
            format!("line {line}, column {column}: {what}")
        }
        None => what,
    }
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("config {}: {e}", path.display()))?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let mut cfg: Config =
            toml::from_str(text).map_err(|e| anyhow::anyhow!("config: {}", wrong(&e, text)))?;
        cfg.base_path = match cfg.base_path.trim().trim_matches('/') {
            "" => String::new(),
            t => format!("/{t}"),
        };
        cfg.tz()?;
        if let Some(h) = &cfg.client_ip_header {
            anyhow::ensure!(
                axum::http::HeaderName::from_bytes(h.as_bytes()).is_ok(),
                "config: client_ip_header is not a header name"
            );
        }
        anyhow::ensure!(
            !cfg.trust_proxy_headers || cfg.client_ip_header.is_some(),
            "config: trust_proxy_headers is on, so client_ip_header must name the one header in \
             which the web server puts the sender's address (Cloudflare: \"CF-Connecting-IP\")"
        );
        if let Some(e) = &cfg.us.edrpou {
            anyhow::ensure!(edrpou_ok(e), "config: us.edrpou is not 8 or 10 digits");
        }
        if let Some(n) = &cfg.us.name {
            anyhow::ensure!(!n.trim().is_empty(), "config: us.name is empty");
        }
        Ok(cfg)
    }

    pub fn tz(&self) -> anyhow::Result<chrono_tz::Tz> {
        self.time_zone
            .parse()
            .map_err(|_| anyhow::anyhow!("config: time_zone is not a known time zone"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_config_parses_with_the_defaults() {
        let c = Config::parse(include_str!("../deploy/licenses.example.toml")).unwrap();
        let d = Config::default();
        assert_eq!(c.listen, d.listen);
        assert_eq!(c.time_zone, "Europe/Kyiv");
        assert_eq!(c.trust_proxy_headers, d.trust_proxy_headers);
        assert_eq!(c.ui.lockout_failures, d.ui.lockout_failures);
        assert!(c.ui.password_hash.is_none(), "no password in the example");
    }

    #[test]
    fn typos_and_wrong_values_are_errors() {
        for bad in [
            "lisen = \"x\"",
            "time_zone = \"Mars/Base\"",
            "client_ip_header = \"X Y\"",
            "[us]\nedrpou = \"123\"",
            "[us]\nname = \" \"",
            "[ui]\npassword = \"x\"",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
        let c = Config::parse("base_path = \"licenses/\"").unwrap();
        assert_eq!(c.base_path, "/licenses");
    }

    #[test]
    fn proxy_headers_are_believed_only_by_name() {
        let plain = Config::parse("").unwrap();
        assert!(!plain.trust_proxy_headers);
        let e = Config::parse("trust_proxy_headers = true").unwrap_err();
        assert!(
            e.to_string().contains("client_ip_header must name"),
            "assertion failed: {e}"
        );
        let on = "trust_proxy_headers = true\nclient_ip_header = \"CF-Connecting-IP\"";
        assert!(Config::parse(on).unwrap().trust_proxy_headers);
    }

    /// However the line is mistyped, the error says where and what kind, and not the hash.
    #[test]
    fn an_error_does_not_show_the_password_hash() {
        const HASH: &str = "pbkdf2-sha256$310000$00ff$11ee";
        for (line, said) in [
            (format!("password_hash = {HASH}"), "line 3, column"),
            (format!("password_hash = \"{HASH}"), "line 3, column"),
            (format!("password_hash \"{HASH}\""), "line 3, column"),
            (format!("password_hash = [\"{HASH}\"]"), "invalid type"),
            (format!("session_hours = \"{HASH}\""), "expected i64"),
            (
                format!("pasword_hash = \"{HASH}\""),
                "unknown field `pasword_hash`",
            ),
            (
                format!("password_hash = \"{HASH}\"\npassword_hash = \"{HASH}\""),
                "duplicate key",
            ),
        ] {
            let e = Config::parse(&format!("base_path = \"\"\n[ui]\n{line}\n")).unwrap_err();
            let e = format!("{e:#}");
            assert!(e.contains(said), "assertion failed: {line}: {e}");
            for part in ["pbkdf2", "310000", "00ff", "11ee"] {
                assert!(!e.contains(part), "assertion failed: {line}: {e}");
            }
        }
    }
}
