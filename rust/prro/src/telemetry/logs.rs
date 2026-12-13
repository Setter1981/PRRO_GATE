//! A tracing layer that counts ERROR / WARN events by CALL SITE — the site (target +
//! `file:line` + level) names the error without carrying its data. Allocation-light: a site
//! allocates once, at its first event; a later event only bumps its count under a `try_lock`
//! — when the map is busy the event is counted in [`missed`] instead: logging never waits.
//! The last formatted message is kept only while consent level 2 is on ([`set_keep_messages`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

/// Most call sites kept (a guard: sites are compiled in, so they are a closed set).
pub const MAX_SITES: usize = 2048;
pub const MAX_MESSAGE_CHARS: usize = 300;

static KEEP_MESSAGES: AtomicBool = AtomicBool::new(false);
static MISSED: AtomicU64 = AtomicU64::new(0);

/// One call site's tally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    pub target: &'static str,
    /// `file:line`.
    pub location: String,
    /// `ERROR` or `WARN`.
    pub level: &'static str,
    pub count: u64,
    pub first_at: chrono::DateTime<chrono::Utc>,
    pub last_at: chrono::DateTime<chrono::Utc>,
    pub last_message: Option<String>,
}

type Sites = HashMap<usize, Site>;

fn sites() -> &'static Mutex<Sites> {
    static SITES: OnceLock<Mutex<Sites>> = OnceLock::new();
    SITES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Keep the last message of each site (consent level 2) or not.
pub fn set_keep_messages(keep: bool) {
    KEEP_MESSAGES.store(keep, Ordering::Relaxed);
    if !keep {
        if let Ok(mut map) = sites().lock() {
            for s in map.values_mut() {
                s.last_message = None;
            }
        }
    }
}

/// Events not counted because the map was busy.
pub fn missed() -> u64 {
    MISSED.load(Ordering::Relaxed)
}

/// Every site seen since the process started.
pub fn snapshot() -> Vec<Site> {
    let map = sites()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut out: Vec<Site> = map.values().cloned().collect();
    out.sort_by(|a, b| (a.target, &a.location).cmp(&(b.target, &b.location)));
    out
}

struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" && self.0.is_empty() {
            self.0 = format!("{value:?}")
                .chars()
                .take(MAX_MESSAGE_CHARS)
                .collect();
        }
    }
}

/// The layer (added to the subscriber in `main`).
pub struct ErrorCountLayer;

fn location(meta: &Metadata<'_>) -> String {
    format!(
        "{}:{}",
        meta.file().unwrap_or("?"),
        meta.line().unwrap_or(0)
    )
}

impl<S: Subscriber> Layer<S> for ErrorCountLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta: &'static Metadata<'static> = event.metadata();
        let level = *meta.level();
        if level > Level::WARN {
            return;
        }
        let Ok(mut map) = sites().try_lock() else {
            MISSED.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let key = meta as *const Metadata<'static> as usize;
        let now = chrono::Utc::now();
        let message = KEEP_MESSAGES.load(Ordering::Relaxed).then(|| {
            let mut v = MessageVisitor(String::new());
            event.record(&mut v);
            v.0
        });
        if let Some(site) = map.get_mut(&key) {
            site.count += 1;
            site.last_at = now;
            if message.is_some() {
                site.last_message = message;
            }
            return;
        }
        if map.len() >= MAX_SITES {
            MISSED.fetch_add(1, Ordering::Relaxed);
            return;
        }
        map.insert(
            key,
            Site {
                target: meta.target(),
                location: location(meta),
                level: if level == Level::ERROR {
                    "ERROR"
                } else {
                    "WARN"
                },
                count: 1,
                first_at: now,
                last_at: now,
                last_message: message,
            },
        );
    }
}
