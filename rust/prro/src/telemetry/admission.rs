//! Where this installation stands with the collector: not answered yet (nothing is stored and
//! there is no enrollment key), admitted, waiting for admission, or refused. Learned from the
//! collector's answers ([`super::runner`]), kept in `gateway_meta` across restarts, shown on the
//! "Шлюз" page and by `prro admin telemetry`. An installation WITH an enrollment key needs no
//! first answer: with nothing stored it counts as admitted.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::problems::store;

/// `gateway_meta` key.
pub const META_ADMISSION: &str = "telemetry.admission";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// No enrollment key, and the collector has not answered this installation once: whether
    /// it knows us is not known, so no report leaves — only the pulse and the card.
    Unanswered,
    Admitted,
    /// The collector keeps a card of us and stores nothing we send: the reports stay queued.
    Waiting,
    /// A person refused us: nothing is made or sent, until a DIFFERENT enrollment key is
    /// configured (only a key changes a refusal).
    Refused,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "standing", rename_all = "snake_case")]
enum Stored {
    Admitted,
    Waiting,
    /// With the SHA-256 of the enrollment key that was configured then (`null` — none).
    Refused {
        key_sha256: Option<String>,
    },
}

fn key_hash(key: Option<&str>) -> Option<String> {
    let key = key.map(str::trim).filter(|k| !k.is_empty())?;
    Some(
        Sha256::digest(key.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

/// The standing in force with `key` (`[telemetry] enrollment_key`) configured. A value that
/// does not read counts as none: the next answer says it again.
pub async fn standing(pool: &SqlitePool, key: Option<&str>) -> sqlx::Result<Standing> {
    let stored = store::meta_get(pool, META_ADMISSION)
        .await?
        .and_then(|v| serde_json::from_str::<Stored>(&v).ok());
    let key = key_hash(key);
    Ok(match stored {
        None if key.is_none() => Standing::Unanswered,
        None | Some(Stored::Admitted) => Standing::Admitted,
        Some(Stored::Waiting) => Standing::Waiting,
        Some(Stored::Refused { key_sha256 }) => {
            if key.is_some() && key != key_sha256 {
                Standing::Admitted
            } else {
                Standing::Refused
            }
        }
    })
}

/// [`standing`] for the loop: a refusal that a different key has ended is forgotten, so that
/// taking that key out of the settings later does not bring it back.
pub async fn settle(pool: &SqlitePool, key: Option<&str>) -> sqlx::Result<Standing> {
    let now = standing(pool, key).await?;
    // Without the key it is refused, with it not: the key has ended a refusal.
    if now == Standing::Admitted && standing(pool, None).await? == Standing::Refused {
        store::meta_delete(pool, META_ADMISSION).await?;
    }
    Ok(now)
}

/// Keep what the collector said (`key`: the one configured now).
pub async fn keep(pool: &SqlitePool, standing: Standing, key: Option<&str>) -> sqlx::Result<()> {
    let stored = match standing {
        Standing::Unanswered => return store::meta_delete(pool, META_ADMISSION).await,
        Standing::Admitted => Stored::Admitted,
        Standing::Waiting => Stored::Waiting,
        Standing::Refused => Stored::Refused {
            key_sha256: key_hash(key),
        },
    };
    let text = serde_json::to_string(&stored).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    store::meta_set(pool, META_ADMISSION, &text).await
}

/// The standing in words for the operator (`None` — admitted, or not known yet: nothing to
/// say). The caller shows the installation's id beside it.
pub fn words(standing: Standing) -> Option<&'static str> {
    match standing {
        Standing::Unanswered | Standing::Admitted => None,
        Standing::Waiting => Some(
            "Очікує підтвердження службою підтримки. Назвіть їй ідентифікатор встановлення. До \
             підтвердження звіти чекають на цьому комп'ютері; надсилаються лише «пульс» і картка \
             встановлення: версія шлюзу, номери кас, назви та податкові номери підприємств. \
             Збирач зберігає лише картку, мережеву адресу і час звернень.",
        ),
        Standing::Refused => Some(
            "Служба підтримки відмовила цьому встановленню: нічого не надсилається, черга звітів \
             порожня. Щоб надсилати знову, попросіть у служби підтримки ключ реєстрації і \
             впишіть його в налаштування шлюзу ([telemetry] enrollment_key).",
        ),
    }
}
