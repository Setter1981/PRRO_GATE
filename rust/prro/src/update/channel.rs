//! The update channel in force — which channel's releases this gateway takes. The config file
//! names one (`[updates] manifest_url` = `…/channels/<channel>/<target>/manifest.json`); a switch
//! replaces that ONE segment of the address and nothing else. ONE implementation
//! ([`super::controller::UpdateController::set_channel`], which stores through [`store`]) behind
//! three entrances: `prro admin update channel <name>`, the admin page's block «Канал оновлень»,
//! and the developer's collector (its answer to a report,
//! [`super::controller::UpdateController::collector_wish`]).
//!
//! * Stored in `gateway_meta` (migration `045`) under [`META_KEY`]: the channel, who chose it and
//!   when, and the configured address it was set over. A config whose address is ANOTHER one drops
//!   the switch ([`in_force`] ignores it, a start removes it): the hand in the config file wins.
//! * A channel is taken only after its manifest was fetched and verified as an ordinary check
//!   verifies one — outside every transaction, before anything is stored: a channel nobody has
//!   published to, or that does not verify, is refused with the reason and nothing changes.
//!   Publish first, then switch.
//! * It says where releases come FROM, never what installs: `[updates] enabled`, "only by the
//!   button" ([`super::auto_install`]) and the install rules stand; a channel whose release is not
//!   newer than the running program installs nothing — a switch never downgrades.
//! * What was staged from the old channel is forgotten, in memory and on disk, before the switch
//!   is stored.
//! * Audited: [`super::events::CHANNEL_SET`] (from, to, the entrance);
//!   [`super::events::CHANNEL_REFUSED`] for a refused request — the collector's once per wish and
//!   reason, though it repeats the wish with every answer.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::db::models::enums::Severity;
use crate::db::repositories::audit_log;
use crate::problems::store as meta;

/// The `gateway_meta` key of the switch.
pub const META_KEY: &str = "update.channel";
/// … of the last refused request to change it (what the next report carries).
pub const REFUSED_KEY: &str = "update.channel_refused";
/// … of the collector's wish this gateway has already answered.
pub const WISH_KEY: &str = "update.channel_wish";

/// The entrance the collector's switch is recorded under (the others: [`super::auto_install::VIA_CLI`],
/// [`crate::admin_ui::AUDIT_ACTOR`]).
pub const VIA_COLLECTOR: &str = "collector";
/// Who "changed" the channel when another address in the config dropped the switch.
pub const VIA_CONFIG: &str = "config";

const SEGMENT: &str = "/channels/";
/// How much of a name asked for is kept: a valid one's whole length.
const MAX_NAME: usize = 32;

/// A channel's name — one rule with the collector, whoever asks.
pub use prro_telemetry_contract::channel_name_ok as valid_name;

/// The place of the channel's name in `url`: what follows the last `/channels/`, up to a `/`
/// that has something after it.
fn place(url: &str) -> Option<std::ops::Range<usize>> {
    let start = url.rfind(SEGMENT)? + SEGMENT.len();
    let len = url[start..].find('/')?;
    (len > 0 && start + len + 1 < url.len()).then_some(start..start + len)
}

/// The channel an address names; `None` — it has no `/channels/<name>/`.
pub fn channel_of(url: &str) -> Option<&str> {
    place(url).map(|at| &url[at])
}

/// `url` with its channel replaced by `name`; `None` — it has none to replace.
pub fn with_channel(url: &str, name: &str) -> Option<String> {
    place(url).map(|at| format!("{}{name}{}", &url[..at.start], &url[at.end..]))
}

/// The switch as it is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stored {
    channel: String,
    /// The configured address it was set over.
    over: String,
    via: String,
    at: String,
}

/// The channel in force.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InForce {
    /// Where the manifest is asked for; `None` — the config names no address.
    pub address: Option<String>,
    /// The channel in that address; `None` — it names none.
    pub name: Option<String>,
    /// Who chose it and when; `None` — the config file's own.
    pub set: Option<(String, String)>,
}

impl InForce {
    fn configured(address: Option<&str>) -> Self {
        Self {
            address: address.map(str::to_string),
            name: address.and_then(channel_of).map(str::to_string),
            set: None,
        }
    }

    /// The line `prro admin update status` prints.
    pub fn line(&self) -> String {
        let name = self.name.as_deref().unwrap_or("-");
        match &self.set {
            Some((via, at)) => format!("channel={name} (set by {via} at {at})"),
            None => format!("channel={name} (the config file's)"),
        }
    }
}

async fn stored(pool: &SqlitePool) -> sqlx::Result<Option<Stored>> {
    // A row no version of this program writes reads as no switch: the config file's channel.
    Ok(meta::meta_get(pool, META_KEY)
        .await?
        .and_then(|text| serde_json::from_str(&text).ok()))
}

/// The channel in force over the `configured` address: the switch, when it was set over that very
/// address — else the config file's own.
pub async fn in_force(pool: &SqlitePool, configured: Option<&str>) -> sqlx::Result<InForce> {
    let Some(address) = configured else {
        return Ok(InForce::configured(None));
    };
    let switched = stored(pool)
        .await?
        .filter(|s| s.over == address && valid_name(&s.channel))
        .and_then(|s| {
            Some(InForce {
                address: Some(with_channel(address, &s.channel)?),
                name: Some(s.channel),
                set: Some((s.via, s.at)),
            })
        });
    Ok(switched.unwrap_or_else(|| InForce::configured(configured)))
}

/// The channel in force with the service stopped, for `status` (as
/// [`super::auto_install::mode_of_stopped`] reads its switch). `None` — the database cannot be
/// read.
pub async fn of_stopped(cfg: &crate::config::AppConfig) -> Option<InForce> {
    let pool = crate::db::open_pool_no_migrate(&cfg.database.db_path)
        .await
        .ok()?;
    let read = in_force(&pool, cfg.updates.manifest_url.as_deref())
        .await
        .ok();
    pool.close().await;
    read
}

/// At a start: remove a switch set over another configured address, audited. `true` — there was
/// one.
pub async fn drop_stale(pool: &SqlitePool, configured: Option<&str>) -> sqlx::Result<bool> {
    let Some(was) = stored(pool)
        .await?
        .filter(|s| Some(s.over.as_str()) != configured)
    else {
        return Ok(false);
    };
    meta::meta_delete(pool, META_KEY).await?;
    audit_set(
        pool,
        Some(&was.channel),
        configured.and_then(channel_of),
        VIA_CONFIG,
    )
    .await?;
    Ok(true)
}

async fn audit_set(
    pool: &SqlitePool,
    from: Option<&str>,
    to: Option<&str>,
    via: &str,
) -> sqlx::Result<()> {
    audit(
        pool,
        super::events::CHANNEL_SET,
        via,
        &serde_json::json!({ "from": from, "to": to, "via": via }),
    )
    .await
}

async fn audit(
    pool: &SqlitePool,
    event: &str,
    via: &str,
    payload: &serde_json::Value,
) -> sqlx::Result<()> {
    audit_log::append(
        pool,
        "update",
        "gateway",
        event,
        Severity::Info,
        Some(via),
        Some(&payload.to_string()),
    )
    .await?;
    Ok(())
}

/// Store the switch to `name` over the `configured` address, chosen by `via`, and audit it. The
/// caller has verified the channel; nothing else may call this.
pub(super) async fn store(
    pool: &SqlitePool,
    from: Option<&str>,
    configured: &str,
    name: &str,
    via: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let switch = Stored {
        channel: name.to_string(),
        over: configured.to_string(),
        via: via.to_string(),
        at: moment(now),
    };
    let text = serde_json::to_string(&switch).expect("four strings serialize");
    meta::meta_set(pool, META_KEY, &text).await?;
    meta::meta_delete(pool, REFUSED_KEY).await?;
    audit_set(pool, from, Some(name), via).await
}

fn moment(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// What a request to change the channel did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Set {
    Changed {
        from: Option<String>,
        to: String,
        /// What the channel's manifest showed.
        offers: String,
    },
    /// That channel is in force already: nothing looked at, nothing written.
    Unchanged(String),
}

impl Set {
    /// The command line's one line.
    pub fn line(&self) -> String {
        match self {
            Set::Changed { from, to, offers } => format!(
                "UPDATE_CHANNEL OK {to} (was {}): {offers}",
                from.as_deref().unwrap_or("-")
            ),
            Set::Unchanged(now) => format!("UPDATE_CHANNEL OK already {now}: nothing changed"),
        }
    }
}

/// Why the channel was not changed. Nothing was changed either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// Not a channel's name ([`valid_name`]).
    BadName,
    /// The collector may not move this installation there (`[updates] collector_channels`).
    NotAllowed,
    /// `[updates] manifest_url` is not set.
    NoSource,
    /// The configured address has no `/channels/<name>/` to replace.
    NoChannelInAddress,
    /// The channel's manifest was not reached, or does not verify: why.
    NotProven(String),
    /// A check or an install is going on.
    Busy,
    /// The service is not serving.
    NotServing,
    /// What was staged from the old channel could not be put away: why.
    Staged(String),
    Database(String),
}

impl Refused {
    pub fn code(&self) -> &'static str {
        match self {
            Refused::BadName => "BAD_NAME",
            Refused::NotAllowed => "NOT_ALLOWED",
            Refused::NoSource => "NO_SOURCE",
            Refused::NoChannelInAddress => "NO_CHANNEL_IN_ADDRESS",
            Refused::NotProven(_) => "NOT_PROVEN",
            Refused::Busy => "BUSY",
            Refused::NotServing => "NOT_SERVING",
            Refused::Staged(_) => "STAGED_RELEASE_KEPT",
            Refused::Database(_) => "DATABASE",
        }
    }

    /// The command line's exit code: `64` a wrong name, `75` not now, `70` a failure here, `69`
    /// the rest — the channel cannot be taken as things stand.
    pub fn exit_code(&self) -> i32 {
        match self {
            Refused::BadName => 64,
            Refused::Busy => 75,
            Refused::Staged(_) | Refused::Database(_) => 70,
            _ => 69,
        }
    }

    pub fn line(&self) -> String {
        let why = match self {
            Refused::BadName => "a channel's name is 1 to 32 of a-z, 0-9 and -, not beginning \
                                 with -"
                .to_string(),
            Refused::NotAllowed => {
                "[updates] collector_channels does not allow the collector this channel".into()
            }
            Refused::NoSource => "no update source: [updates] manifest_url is not set".into(),
            Refused::NoChannelInAddress => {
                "[updates] manifest_url has no /channels/<name>/ to replace".into()
            }
            Refused::NotProven(why) => {
                format!(
                    "the channel's manifest was not verified ({why}); publish first, then switch"
                )
            }
            Refused::Busy => "an update is being checked or installed; try again".into(),
            Refused::NotServing => "the service is not serving".into(),
            Refused::Staged(why) => {
                format!("the release staged from the present channel could not be put away ({why})")
            }
            Refused::Database(why) => format!("database: {why}"),
        };
        format!("{why}. Nothing was changed")
    }

    /// Passing by itself, and costing nothing to ask again: not a refusal of the channel.
    pub(super) fn passing(&self) -> bool {
        matches!(self, Refused::Busy | Refused::NotServing)
    }

    /// Asking again needs the update source or repeats a failure here: not at every answer.
    pub(super) fn worth_a_wait(&self) -> bool {
        matches!(
            self,
            Refused::NotProven(_) | Refused::Staged(_) | Refused::Database(_)
        )
    }
}

/// The last refused request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastRefused {
    pub channel: String,
    pub via: String,
    pub code: String,
    #[serde(default)]
    pub why: Option<String>,
    pub at: String,
}

/// At most `max` characters of `s`, on one line.
fn cut(s: &str, max: usize) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect()
}

/// Keep and audit a refused request to change the channel to `name`.
pub(super) async fn note_refused(
    pool: &SqlitePool,
    name: &str,
    via: &str,
    refused: &Refused,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let last = LastRefused {
        channel: cut(name, MAX_NAME),
        via: via.to_string(),
        code: refused.code().to_string(),
        // Only what the update source showed: another failure's words may name a path of this PC.
        why: match refused {
            Refused::NotProven(why) => Some(cut(why, 200)),
            _ => None,
        },
        at: moment(now),
    };
    let text = serde_json::to_string(&last).expect("strings serialize");
    meta::meta_set(pool, REFUSED_KEY, &text).await?;
    audit(
        pool,
        super::events::CHANNEL_REFUSED,
        via,
        &serde_json::json!({
            "channel": last.channel, "via": via, "code": last.code, "why": last.why,
        }),
    )
    .await
}

/// The last refused request, while it stands.
pub async fn last_refused(pool: &SqlitePool) -> sqlx::Result<Option<LastRefused>> {
    Ok(meta::meta_get(pool, REFUSED_KEY)
        .await?
        .and_then(|text| serde_json::from_str(&text).ok()))
}

/// The collector's wish as this gateway answered it: the channel, and `DONE` or the refusal's
/// code. Kept while the collector repeats the wish, over a restart too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Wish {
    pub channel: String,
    pub outcome: String,
}

/// [`Wish::outcome`] of a wish fulfilled: it is not acted on again, though the collector repeats
/// it until a report shows the channel — a person may have moved the channel on since.
pub(super) const DONE: &str = "DONE";

impl Wish {
    pub fn new(channel: &str, outcome: &str) -> Self {
        Self {
            channel: cut(channel, MAX_NAME),
            outcome: outcome.to_string(),
        }
    }
}

pub(super) async fn wish(pool: &SqlitePool) -> sqlx::Result<Option<Wish>> {
    Ok(meta::meta_get(pool, WISH_KEY)
        .await?
        .and_then(|text| serde_json::from_str(&text).ok()))
}

pub(super) async fn keep_wish(pool: &SqlitePool, wish: &Wish) -> sqlx::Result<()> {
    let text = serde_json::to_string(wish).expect("two strings serialize");
    meta::meta_set(pool, WISH_KEY, &text).await
}

/// The collector asks no more: its wish is forgotten, and its refusal with it.
pub(super) async fn wish_withdrawn(pool: &SqlitePool) -> sqlx::Result<()> {
    meta::meta_delete(pool, WISH_KEY).await?;
    if last_refused(pool)
        .await?
        .is_some_and(|r| r.via == VIA_COLLECTOR)
    {
        meta::meta_delete(pool, REFUSED_KEY).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://u.example/channels/demo/x86_64-pc-windows-msvc/manifest.json";

    #[test]
    fn only_the_channels_segment_of_the_address_is_replaced() {
        assert_eq!(channel_of(URL), Some("demo"));
        assert_eq!(
            with_channel(URL, "pilot-2").as_deref(),
            Some("https://u.example/channels/pilot-2/x86_64-pc-windows-msvc/manifest.json")
        );
        for without in [
            "https://u.example/rel/manifest.json",
            "https://u.example/channels/manifest.json",
            "https://u.example/channels//t/manifest.json",
            "https://u.example/channels/demo/",
            "",
        ] {
            assert_eq!(channel_of(without), None, "{without}");
            assert_eq!(with_channel(without, "pilot"), None, "{without}");
        }
    }

    /// Each refusal: the command line's exit code; whether it passes by itself (the collector's
    /// wish is then not recorded as refused); whether asking again is worth a wait.
    #[test]
    fn what_each_refusal_means_to_who_asks() {
        let why = || "why".to_string();
        for (refused, exit_code, passing, worth_a_wait) in [
            (Refused::BadName, 64, false, false),
            (Refused::NotAllowed, 69, false, false),
            (Refused::NoSource, 69, false, false),
            (Refused::NoChannelInAddress, 69, false, false),
            (Refused::NotProven(why()), 69, false, true),
            (Refused::Busy, 75, true, false),
            (Refused::NotServing, 69, true, false),
            (Refused::Staged(why()), 70, false, true),
            (Refused::Database(why()), 70, false, true),
        ] {
            assert_eq!(refused.exit_code(), exit_code, "{refused:?}");
            assert_eq!(refused.passing(), passing, "{refused:?}");
            assert_eq!(refused.worth_a_wait(), worth_a_wait, "{refused:?}");
        }
    }

    #[test]
    fn a_channels_name() {
        for good in ["demo", "a", "7", "pilot-2", &"x".repeat(32)] {
            assert!(valid_name(good), "{good}");
        }
        for bad in [
            "",
            "-demo",
            "Demo",
            "a/b",
            "..",
            "a b",
            "демо",
            "a_b",
            &"x".repeat(33),
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
    }
}
