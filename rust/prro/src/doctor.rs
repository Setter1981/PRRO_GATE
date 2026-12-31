//! `prro doctor` — preflight checks for config, DB, lock, listen address.
//!
//! Extended with an optional `--live` section (see `live` submodule):
//! FormTest-parity READ-ONLY diagnostics against the live DPS.  The live
//! section runs ONLY when `live_args` is `Some`; without it the function
//! is behaviorally identical to the original single-arg version
//! (regression-pinned in `tests/doctor_smoke.rs` and
//! `tests/doctor_live_verdicts.rs`).

pub mod live;
pub use live::LiveArgs;

use crate::config::AppConfig;
use crate::runtime::ingress::firewall::{Firewall, Rule};
use std::path::Path;

pub async fn run(config_path: &Path, live_args: Option<LiveArgs>) -> anyhow::Result<()> {
    println!("== prro doctor ==");

    // 1. Config file readable + parses.
    let text = std::fs::read_to_string(config_path)?;
    let cfg = AppConfig::from_toml(&text)?;
    println!("[OK]  config:  {}", config_path.display());

    // 2. DB parent directory exists or can be created.
    if let Some(parent) = cfg.database.db_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
            println!("[OK]  db dir:  {}", parent.display());
        }
    }

    // 3. Singleton lock — must come BEFORE opening the DB pool.  Per spec
    //    §3.4.1 maintenance CLI refuses *before* any direct DB-touch, so a
    //    running `prro serve` is not racing us through migrations or other
    //    write paths just because we ran `doctor`.  Lock is held through
    //    the rest of the checks and released on function return.
    // Diagnostics stay available while an update is pending (no update gate).
    let lock = crate::runtime::singleton::acquire_without_update_gate(&cfg.database.db_path)?;
    println!("[OK]  pid lock acquirable");

    // 4. DB pool opens (this also runs migrations idempotently — safe now
    //    that we hold the lock).
    let pool = crate::db::open_pool(&cfg.database.db_path).await?;
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await?;
    println!("[OK]  migrations applied: {n}");

    // 4b. W2 / HIGH-AUDIT-01 — secure pool preflight.  Mirrors the
    //     boot-time secure-DB open in `App::boot` step (4b).  Without
    //     this, `prro doctor` succeeds on a corrupted or missing
    //     `secure.db` and the operator only learns about the failure
    //     at the first `prro serve` invocation.
    if let Some(parent) = cfg.database.secure_db_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
            println!("[OK]  secure db dir:  {}", parent.display());
        }
    }
    let secure_pool = crate::db::open_secure_pool(&cfg.database.secure_db_path).await?;
    let secure_mig: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
        .fetch_one(&secure_pool)
        .await?;
    let operators_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM operators")
        .fetch_one(&secure_pool)
        .await?;
    println!(
        "[OK]  secure migrations applied: {secure_mig}, operators registered: {operators_count}"
    );

    // 5. Admin UI listen address parses (whether or not enabled).
    let _: std::net::SocketAddr = cfg.admin_ui.listen.parse()?;
    println!("[OK]  admin_ui.listen: {}", cfg.admin_ui.listen);

    // 5b. The offline time limits — enforced, or lifted (the emergency regime).
    println!(
        "{}",
        crate::services::offline_regime::doctor_line(
            cfg.offline.session_36h_lifted_by(),
            cfg.offline.month_168h_lifted_by(),
        )
    );

    // 5c. Where each register's listener answers and what it asks of a caller.
    for line in register_lines(&cfg, &pool).await? {
        println!("{line}");
    }

    drop(secure_pool);
    println!("== ALL LOCAL CHECKS PASSED ==");

    // 6. Live DPS section — only when --live is supplied.
    if let Some(args) = live_args {
        live::run_live_from_env(&pool, &cfg.offline.auto_replenish(), &args).await?;
    }

    drop(pool);
    drop(lock);
    Ok(())
}

/// One line per register: the address its listener answers at by the settings, whether a caller's
/// key is required, and how many live keys there are; one that speaks HTTPS has a line more, and on
/// Windows one that answers on the network too.
pub async fn register_lines(
    cfg: &AppConfig,
    main: &sqlx::SqlitePool,
) -> anyhow::Result<Vec<String>> {
    register_lines_behind(cfg, main, &Firewall::of_this_system()).await
}

/// [`register_lines`] on a computer with this firewall. It is asked, never changed.
pub async fn register_lines_behind(
    cfg: &AppConfig,
    main: &sqlx::SqlitePool,
    firewall: &Firewall,
) -> anyhow::Result<Vec<String>> {
    let mut lines = Vec::new();
    for register in crate::db::repositories::fiscal_number_config::list_all(main).await? {
        let fiscal_number = register.fiscal_number;
        let access = crate::admin_w4_z0::caller_access(cfg, main, &fiscal_number).await?;
        let address = match access.answers_at {
            Some(at) => format!("answers at {at}"),
            None => "has no listener".to_string(),
        };
        let asks = access.settings.asks_for_a_key();
        let live = access.live_keys();
        let (verdict, nobody) = if asks && live == 0 {
            ("[WARN]", " — nobody is served until a key is made")
        } else {
            ("[OK] ", "")
        };
        let key = if asks { "required" } else { "not required" };
        lines.push(format!(
            "{verdict} register {fiscal_number}: {address}, a caller's key is {key}, live keys: \
             {live}{nobody}"
        ));
        if access.settings.tls {
            lines.push(certificate_line(main, &fiscal_number, chrono::Utc::now()));
        }
        let network = access.answers_at.filter(|_| access.settings.accept_network);
        if let Some(at) = network {
            let rule = firewall.look(at.port()).await;
            lines.extend(rule.map(|rule| firewall_line(&fiscal_number, at.port(), &rule)));
        }
    }
    Ok(lines)
}

/// The line of a register whose listener answers on the network of a Windows computer.
fn firewall_line(fiscal_number: &str, port: u16, rule: &Rule) -> String {
    let (verdict, said) = match rule {
        Rule::There => ("[OK] ", format!("has the rule for port {port}")),
        Rule::Missing { command } => (
            "[WARN]",
            format!(
                "has no rule for port {port}, other computers may not get through; as \
                 administrator: {command}"
            ),
        ),
        Rule::NotKnown { why, command } => (
            "[WARN]",
            format!(
                "could not be asked about port {port} ({why}); the rule is made, as \
                 administrator, by: {command}"
            ),
        ),
    };
    format!("{verdict} register {fiscal_number}: Windows Firewall {said}")
}

/// The line of a register whose listener speaks HTTPS: whether its certificate can be, and its end.
fn certificate_line(
    main: &sqlx::SqlitePool,
    fiscal_number: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    use crate::runtime::ingress::tls::{day, Files};
    let (verdict, said) = match Files::of(main, fiscal_number).load().map(|i| i.about) {
        Err(e) => ("[WARN]", format!("the listener is not served: {e}")),
        Ok(about) => {
            let until = day(&about.valid_until);
            let told = format!(
                "the certificate {} is valid until {until}",
                about.fingerprint
            );
            if about.valid_until <= now {
                let refused = "it has ended, the calling programs refuse it";
                ("[WARN]", format!("{told}: {refused}"))
            } else if about.ends_soon(now) {
                ("[WARN]", format!("{told}: it ends soon"))
            } else {
                ("[OK] ", told)
            }
        }
    };
    format!("{verdict} register {fiscal_number}: speaks HTTPS, {said}")
}

/// `prro doctor --registers`: ask DPS which registers the key in `PRRO_LIVE_DPS_JKS_PATH` may
/// work with (what WebCheck does when a key is added) and print them. Read-only.
///
/// Opens the main database only for the CA address list, which a key-only container needs to
/// fetch its certificate; nothing is written to it.
pub async fn run_registers(config_path: &Path, url: &str) -> anyhow::Result<()> {
    let cfg_text = std::fs::read_to_string(config_path)
        .map_err(|e| anyhow::anyhow!("read config {}: {e}", config_path.display()))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)
        .map_err(|e| anyhow::anyhow!("parse config: {e}"))?;
    let _lock = crate::runtime::singleton::acquire_without_update_gate(&cfg.database.db_path)
        .map_err(|e| anyhow::anyhow!("singleton lock: {e}"))?;
    let pool = crate::db::open_pool(&cfg.database.db_path).await?;
    let result = live::run_registers_from_env(&pool, url).await;
    pool.close().await;
    result
}
