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
    pub trust_proxy_headers: bool,
    /// The ONE header that carries the address (Cloudflare's tunnel: `CF-Connecting-IP`). Set:
    /// only it is read. Not set: `X-Real-IP`, then the last `X-Forwarded-For`.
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
            trust_proxy_headers: true,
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

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("config {}: {e}", path.display()))?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let mut cfg: Config = toml::from_str(text).map_err(|e| anyhow::anyhow!("config: {e}"))?;
        cfg.base_path = match cfg.base_path.trim().trim_matches('/') {
            "" => String::new(),
            t => format!("/{t}"),
        };
        cfg.tz()?;
        if let Some(h) = &cfg.client_ip_header {
            anyhow::ensure!(
                axum::http::HeaderName::from_bytes(h.as_bytes()).is_ok(),
                "config: client_ip_header {h:?} is not a header name"
            );
        }
        if let Some(e) = &cfg.us.edrpou {
            anyhow::ensure!(
                edrpou_ok(e),
                "config: us.edrpou {e:?} is not 8 or 10 digits"
            );
        }
        if let Some(n) = &cfg.us.name {
            anyhow::ensure!(!n.trim().is_empty(), "config: us.name is empty");
        }
        Ok(cfg)
    }

    pub fn tz(&self) -> anyhow::Result<chrono_tz::Tz> {
        self.time_zone
            .parse()
            .map_err(|_| anyhow::anyhow!("config: unknown time zone {:?}", self.time_zone))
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
}
