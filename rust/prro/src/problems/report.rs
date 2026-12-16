//! The journal as the operator reads it — ONE implementation for both entries: the admin
//! page "Журнал проблем" renders [`lines`], `prro admin problems` prints [`text`] of the same.

use std::path::Path;

use sqlx::SqlitePool;

use super::store::{self, ProblemRow};
use super::{explain, ProblemClass, Source};
use crate::admin_ui::html::kyiv_str;

/// One journal row in words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub problem_id: i64,
    pub class: ProblemClass,
    /// The register's fiscal number, or `шлюз` for the gateway as a whole.
    pub register: String,
    pub kind: String,
    pub code: String,
    pub explanation: String,
    pub count: i64,
    pub first_seen: String,
    pub last_seen: String,
    pub version: String,
    /// Seen since it was last marked "переглянуто" (or never marked).
    pub is_new: bool,
}

/// The register's name in the journal: its fiscal number, or `шлюз`.
pub fn register_word(fiscal_number: &str) -> String {
    if fiscal_number.is_empty() {
        "шлюз".to_string()
    } else {
        fiscal_number.to_string()
    }
}

/// The rows in words, by class (in [`ProblemClass::ALL`] order), newest first within a class.
pub fn lines(rows: &[ProblemRow]) -> Vec<Line> {
    let mut out: Vec<Line> = rows
        .iter()
        .map(|r| {
            let source = r.source().unwrap_or(Source::Audit);
            Line {
                problem_id: r.problem_id,
                class: r.class(),
                register: register_word(&r.fiscal_number),
                kind: r.kind.clone(),
                code: r.code.clone(),
                explanation: explain(source, &r.kind, &r.code),
                count: r.count,
                first_seen: kyiv_str(&r.first_seen_at),
                last_seen: kyiv_str(&r.last_seen_at),
                version: r.gateway_version.clone(),
                is_new: r.is_new(),
            }
        })
        .collect();
    // `rows` come newest first; a stable sort by class keeps that order within a class.
    out.sort_by_key(|l| l.class);
    out
}

/// The journal of `fiscal_number` (all registers when `None`), in words.
pub async fn load(pool: &SqlitePool, fiscal_number: Option<&str>) -> sqlx::Result<Vec<Line>> {
    Ok(lines(&store::list(pool, fiscal_number).await?))
}

/// What `prro admin problems` prints.
pub fn text(lines: &[Line]) -> String {
    if lines.is_empty() {
        return "Журнал проблем порожній.\n".to_string();
    }
    let mut out = String::new();
    let mut current: Option<ProblemClass> = None;
    for l in lines {
        if current != Some(l.class) {
            out.push_str(&format!("\n== {} ==\n", l.class.title_uk()));
            current = Some(l.class);
        }
        out.push_str(&format!(
            "#{} [{}] каса {} · {}{} · {} раз(и) · вперше {} · востаннє {} · версія {}\n    {}\n",
            l.problem_id,
            if l.is_new {
                "нове"
            } else {
                "переглянуто"
            },
            l.register,
            l.kind,
            if l.code.is_empty() {
                String::new()
            } else {
                format!(" ({})", l.code)
            },
            l.count,
            l.first_seen,
            l.last_seen,
            l.version,
            l.explanation,
        ));
    }
    out
}

/// `prro admin problems --config …`: the journal as text (only `fiscal_number`'s rows when
/// given); with `ack`, that row is first marked "переглянуто". Runs beside a serving gateway.
pub async fn run_cli(
    config: &Path,
    fiscal_number: Option<String>,
    ack: Option<i64>,
) -> anyhow::Result<String> {
    let cfg_text =
        std::fs::read_to_string(config).map_err(|e| anyhow::anyhow!("read config: {e}"))?;
    let cfg = crate::config::AppConfig::from_toml(&cfg_text)?;
    let pools = crate::admin::open_for_settings(&cfg)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let result = async {
        let mut out = String::new();
        if let Some(id) = ack {
            let now = store::ts(chrono::Utc::now());
            if store::acknowledge(&pools.main, id, &now).await? {
                out.push_str(&format!("#{id}: позначено «переглянуто».\n"));
            } else {
                anyhow::bail!("запису #{id} у журналі проблем немає");
            }
        }
        let lines = load(&pools.main, fiscal_number.as_deref()).await?;
        out.push_str(&text(&lines));
        Ok(out)
    }
    .await;
    pools.secure.close().await;
    pools.main.close().await;
    result
}
