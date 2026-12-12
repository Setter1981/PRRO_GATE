//! `prro update-preflight` — the NEW program, run by the OLD one as a child process, against
//! COPIES of the pre-update backups, before anything is swapped.
//!
//! **FROZEN CONTRACT (from U1 on).** Every later version must keep it, because the version
//! that runs it is the one being installed, and the version that reads the answer is the one
//! running now:
//!
//! ```text
//! prro update-preflight --config <path> --db <main copy> --secure-db <secure copy>
//! ```
//!
//! * It parses the config at `<path>` (as the new version reads it), replaces the two
//!   database paths with the copies, and starts the application core on them exactly as
//!   `serve` does before it serves: the process lock (beside the copy), `PRAGMA quick_check`,
//!   the migrations of both databases, `quick_check` again; then a full
//!   `PRAGMA integrity_check` of both. It touches no other file, opens no listener and
//!   contacts nothing.
//! * It prints ONE line to stdout: [`VERDICT_PREFIX`] followed by a JSON [`Verdict`]
//!   (`contract`, `ok`, `version`, `stage`, `error`, `main_schema`, `secure_schema`).
//! * Exit code `0` — passed (`ok: true`); anything else — failed.
//!
//! The parent ([`super::apply`]) accepts the package only on exit `0` AND a verdict line with
//! `ok: true` AND `version` equal to the release's version, within its timeout.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// The verdict line starts with this.
pub const VERDICT_PREFIX: &str = "PRRO_UPDATE_PREFLIGHT ";
/// The contract's version.
pub const CONTRACT_VERSION: u32 = 1;

/// The machine-readable verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub contract: u32,
    pub ok: bool,
    /// The version of the program that ran the pre-flight.
    pub version: String,
    /// The last stage reached: `config`, `boot`, `integrity`, `done`.
    pub stage: String,
    pub error: Option<String>,
    pub main_schema: Option<i64>,
    pub secure_schema: Option<i64>,
}

impl Verdict {
    fn failed(stage: &str, error: String) -> Self {
        Self {
            contract: CONTRACT_VERSION,
            ok: false,
            version: super::RUNNING_VERSION.to_string(),
            stage: stage.to_string(),
            error: Some(error),
            main_schema: None,
            secure_schema: None,
        }
    }

    /// The line printed to stdout.
    pub fn line(&self) -> String {
        format!(
            "{VERDICT_PREFIX}{}",
            serde_json::to_string(self).unwrap_or_else(|_| "{}".into())
        )
    }

    /// Find the verdict line in a child's stdout.
    pub fn parse_from(stdout: &str) -> Option<Self> {
        stdout
            .lines()
            .rev()
            .find_map(|l| l.strip_prefix(VERDICT_PREFIX))
            .and_then(|json| serde_json::from_str(json).ok())
    }
}

async fn integrity(pool: &sqlx::SqlitePool) -> Result<i64, String> {
    let rows: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
    if rows.as_slice() != ["ok"] {
        return Err(format!(
            "integrity_check: {}",
            rows.first().cloned().unwrap_or_default()
        ));
    }
    sqlx::query_scalar::<_, Option<i64>>(
        "SELECT MAX(version) FROM _sqlx_migrations WHERE success = 1",
    )
    .fetch_one(pool)
    .await
    .map(|v| v.unwrap_or(0))
    .map_err(|e| e.to_string())
}

/// Run the pre-flight (module docs). Never touches the live databases: both paths are given.
pub async fn run(config: &Path, db: &Path, secure_db: &Path) -> Verdict {
    let text = match std::fs::read_to_string(config) {
        Ok(t) => t,
        Err(e) => return Verdict::failed("config", format!("{}: {e}", config.display())),
    };
    let mut cfg = match crate::config::AppConfig::from_toml(&text) {
        Ok(c) => c,
        Err(e) => return Verdict::failed("config", e.to_string()),
    };
    cfg.database.db_path = db.to_path_buf();
    cfg.database.secure_db_path = secure_db.to_path_buf();
    let app = match crate::App::boot(cfg).await {
        Ok(app) => app,
        Err(e) => return Verdict::failed("boot", e.to_string()),
    };
    let main_schema = match integrity(app.db()).await {
        Ok(v) => v,
        Err(e) => return Verdict::failed("integrity", format!("main: {e}")),
    };
    let secure_schema = match integrity(app.db_secure()).await {
        Ok(v) => v,
        Err(e) => return Verdict::failed("integrity", format!("secure: {e}")),
    };
    app.db().close().await;
    app.db_secure().close().await;
    drop(app);
    Verdict {
        contract: CONTRACT_VERSION,
        ok: true,
        version: super::RUNNING_VERSION.to_string(),
        stage: "done".to_string(),
        error: None,
        main_schema: Some(main_schema),
        secure_schema: Some(secure_schema),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(dir: &Path) -> std::path::PathBuf {
        let cfg = dir.join("prro.toml");
        std::fs::write(
            &cfg,
            "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\n\
             db_path = \"/nonexistent/live.db\"\nsecure_db_path = \"/nonexistent/live-secure.db\"\n\n\
             [admin_ui]\nenabled = false\nlisten = \"127.0.0.1:0\"\n",
        )
        .unwrap();
        cfg
    }

    #[tokio::test]
    async fn passes_on_copies_and_never_touches_the_configured_databases() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path());
        let v = run(&cfg, &dir.path().join("m.db"), &dir.path().join("s.db")).await;
        assert!(v.ok, "{v:?}");
        assert_eq!(v.stage, "done");
        assert!(v.main_schema.unwrap() > 0 && v.secure_schema.unwrap() > 0);
        assert!(!Path::new("/nonexistent/live.db").exists());
        let line = v.line();
        assert_eq!(Verdict::parse_from(&format!("noise\n{line}\n")), Some(v));
    }

    #[tokio::test]
    async fn a_config_it_cannot_read_and_a_damaged_copy_fail() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bad.toml"), "not = [toml").unwrap();
        let v = run(
            &dir.path().join("bad.toml"),
            &dir.path().join("m.db"),
            &dir.path().join("s.db"),
        )
        .await;
        assert!(!v.ok);
        assert_eq!(v.stage, "config");
        let cfg = config(dir.path());
        let broken = dir.path().join("broken.db");
        std::fs::write(&broken, vec![0x5Au8; 8192]).unwrap();
        let v = run(&cfg, &broken, &dir.path().join("s2.db")).await;
        assert!(!v.ok, "{v:?}");
        assert_eq!(v.stage, "boot");
    }
}
