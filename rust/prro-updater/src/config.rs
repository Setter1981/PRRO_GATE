//! The update service's configuration (design §4.4, §9.4): written by the kit's installer,
//! changed only by an administrator.
//!
//! ```json
//! { "config_schema": 1, "channel": "pilot", "protected": ["<absolute folder>", "…"] }
//! ```
//!
//! `channel` — the channel this PC follows; a kit manifest of another channel is refused (D7).
//! `protected` — folders no component's root may equal, contain or lie inside (§4.3): the
//! installer lists the gateway's program, staging and database folders there (data, not code).
//! `config_schema` is required; a higher one than this build reads refuses the file (a
//! restricting field may have been added); unknown fields of a known schema are ignored.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::names::is_token;

/// The configuration schema this build reads.
pub const CONFIG_SCHEMA: u64 = 1;

/// A configuration that parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub channel: String,
    pub protected: Vec<PathBuf>,
}

#[derive(Deserialize)]
struct SchemaOnly {
    config_schema: u64,
}

#[derive(Deserialize)]
struct ConfigIn {
    channel: String,
    #[serde(default)]
    protected: Vec<String>,
}

/// Parse a configuration file's bytes.
pub fn parse_config(bytes: &[u8]) -> Result<Config, String> {
    let schema = serde_json::from_slice::<SchemaOnly>(bytes)
        .map_err(|e| format!("not a configuration: {e}"))?
        .config_schema;
    if schema != CONFIG_SCHEMA {
        return Err(format!(
            "config_schema {schema}: this build reads config_schema {CONFIG_SCHEMA}"
        ));
    }
    let raw: ConfigIn =
        serde_json::from_slice(bytes).map_err(|e| format!("not a configuration: {e}"))?;
    if !is_token(&raw.channel) {
        return Err(format!(
            "the channel {:?} is not a token of a-z, 0-9 and -",
            raw.channel
        ));
    }
    let mut protected = Vec::new();
    for folder in raw.protected {
        let path = PathBuf::from(&folder);
        if !path.is_absolute() {
            return Err(format!(
                "the protected folder {folder:?} is not an absolute path"
            ));
        }
        protected.push(path);
    }
    Ok(Config {
        channel: raw.channel,
        protected,
    })
}

/// Read and parse the configuration file at `path`.
pub fn load_config(path: &Path) -> Result<Config, String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("the configuration {}: {e}", path.display()))?;
    parse_config(&bytes).map_err(|e| format!("the configuration {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn abs(name: &str) -> String {
        std::env::temp_dir().join(name).display().to_string()
    }

    #[test]
    fn a_configuration_names_its_channel_and_protected_folders() {
        let text = serde_json::json!({
            "config_schema": 1, "channel": "pilot", "protected": [abs("gw"), abs("db")],
            "future": "ignored"
        });
        let config = parse_config(text.to_string().as_bytes()).unwrap();
        assert_eq!(config.channel, "pilot");
        assert_eq!(
            config.protected,
            vec![PathBuf::from(abs("gw")), PathBuf::from(abs("db"))]
        );
        let bare = parse_config(br#"{"config_schema":1,"channel":"production"}"#).unwrap();
        assert_eq!(bare.protected, Vec::<PathBuf>::new());
    }

    #[test]
    fn a_configuration_of_another_schema_or_malformed_is_refused() {
        for (text, why) in [
            (
                r#"{"config_schema":2,"channel":"pilot"}"#,
                "config_schema 2: this build reads config_schema 1",
            ),
            (
                r#"{"config_schema":0,"channel":"pilot"}"#,
                "config_schema 0: this build reads config_schema 1",
            ),
            (
                r#"{"channel":"pilot"}"#,
                "not a configuration: missing field `config_schema`",
            ),
            (
                r#"{"config_schema":1}"#,
                "not a configuration: missing field `channel`",
            ),
            (
                r#"{"config_schema":1,"channel":"Pilot"}"#,
                "the channel \"Pilot\" is not a token",
            ),
            (
                r#"{"config_schema":1,"channel":"pilot","protected":["rel/dir"]}"#,
                "the protected folder \"rel/dir\" is not an absolute path",
            ),
            ("not json", "not a configuration"),
        ] {
            let got = parse_config(text.as_bytes()).unwrap_err();
            assert!(got.starts_with(why), "{text}: {got}");
        }
    }

    #[test]
    fn loading_names_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(load_config(&path)
            .unwrap_err()
            .starts_with(&format!("the configuration {}: ", path.display())));
        std::fs::write(&path, br#"{"config_schema":1,"channel":"Bad"}"#).unwrap();
        assert!(load_config(&path).unwrap_err().contains("is not a token"));
        std::fs::write(&path, br#"{"config_schema":1,"channel":"pilot"}"#).unwrap();
        assert_eq!(load_config(&path).unwrap().channel, "pilot");
    }
}
