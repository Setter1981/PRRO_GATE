//! Protecting the host the collector shares with a site: the free-disk guard, the database size
//! cap with oldest-first eviction of raw reports and level-2 cases (aggregates stay), the
//! level-2 quota, the per-installation daily byte quota and the per-address rate limit.

use std::net::{IpAddr, SocketAddr};

use axum::http::HeaderMap;
use sqlx::{Row, SqliteConnection, SqlitePool};

use crate::state::AppState;

/// The client's address: the direct peer, or — when it is the local web server and the config
/// trusts it — the header named by `client_ip_header`, or, with none named, `X-Real-IP` / the
/// last `X-Forwarded-For` entry. `None` — not known: a named header is missing or no address
/// (the others are never read instead: the caller may have written them).
pub fn client_ip(st: &AppState, peer: Option<SocketAddr>, headers: &HeaderMap) -> Option<IpAddr> {
    let peer_ip = peer.map(|p| p.ip());
    let from_proxy = st.cfg.trust_proxy_headers && peer_ip.is_none_or(|ip| ip.is_loopback());
    if from_proxy {
        let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        if let Some(named) = &st.cfg.client_ip_header {
            return header(named).and_then(|v| v.trim().parse().ok());
        }
        if let Some(ip) = header("x-real-ip").and_then(|v| v.trim().parse().ok()) {
            return Some(ip);
        }
        if let Some(ip) = header("x-forwarded-for")
            .and_then(|v| v.rsplit(',').next())
            .and_then(|v| v.trim().parse().ok())
        {
            return Some(ip);
        }
    }
    peer_ip
}

/// One request from `ip` — `false` when its bucket is empty (429).
pub fn ip_allowed(st: &AppState, ip: Option<IpAddr>) -> bool {
    let Some(ip) = ip else { return true };
    let now = st.now();
    let burst = f64::from(st.cfg.limits.ip_burst.max(1));
    let per_sec = f64::from(st.cfg.limits.ip_requests_per_minute) / 60.0;
    let mut buckets = st.ip_buckets.lock().unwrap();
    if buckets.len() > 50_000 {
        // Forget full (idle) buckets rather than grow without bound.
        buckets.retain(|_, (tokens, at)| {
            let idle = (now - *at).num_milliseconds() as f64 / 1000.0;
            *tokens + idle * per_sec < burst
        });
    }
    let (tokens, at) = buckets.entry(ip).or_insert((burst, now));
    let elapsed = ((now - *at).num_milliseconds().max(0) as f64) / 1000.0;
    *tokens = (*tokens + elapsed * per_sec).min(burst);
    *at = now;
    if *tokens >= 1.0 {
        *tokens -= 1.0;
        true
    } else {
        false
    }
}

/// The free-disk guard: `false` → answer 503 and write nothing.
pub fn disk_ok(st: &AppState) -> bool {
    st.disk
        .free_bytes()
        .is_some_and(|free| free >= st.cfg.limits.min_free_disk_bytes)
}

/// Pages in use × page size (freed pages are reused, so this is what counts against the cap).
pub async fn db_used_bytes(pool: &SqlitePool) -> sqlx::Result<u64> {
    let pages: i64 = sqlx::query_scalar("PRAGMA page_count")
        .fetch_one(pool)
        .await?;
    let free: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(pool)
        .await?;
    let size: i64 = sqlx::query_scalar("PRAGMA page_size")
        .fetch_one(pool)
        .await?;
    Ok(((pages - free).max(0) as u64) * size.max(0) as u64)
}

/// Under the write lock: bring the database under its cap by evicting raw reports and level-2
/// cases, oldest first (to 90 % of the cap, so it does not run on every request). `false` —
/// still over the cap with nothing evictable left (aggregates alone): refuse ingestion.
pub async fn make_room(st: &AppState) -> sqlx::Result<bool> {
    let cap = st.cfg.limits.db_max_bytes;
    let mut used = db_used_bytes(&st.pool).await?;
    if used <= cap {
        return Ok(true);
    }
    let target = cap / 10 * 9;
    let mut evicted = 0u64;
    while used > target {
        let raw: Option<String> = sqlx::query_scalar("SELECT MIN(received_at) FROM reports_raw")
            .fetch_one(&st.pool)
            .await?;
        let case: Option<String> = sqlx::query_scalar("SELECT MIN(received_at) FROM cases")
            .fetch_one(&st.pool)
            .await?;
        let sql = match (raw, case) {
            (None, None) => break,
            (Some(r), Some(c)) if c < r => CASES_OLDEST,
            (None, Some(_)) => CASES_OLDEST,
            _ => RAW_OLDEST,
        };
        let n = sqlx::query(sql).execute(&st.pool).await?.rows_affected();
        if n == 0 {
            break; // nothing left to evict (never loop)
        }
        evicted += n;
        used = db_used_bytes(&st.pool).await?;
    }
    if evicted > 0 {
        sqlx::query("PRAGMA incremental_vacuum")
            .fetch_all(&st.pool)
            .await?;
        tracing::warn!(
            evicted,
            used,
            cap,
            "database over its cap: oldest raw data evicted"
        );
    }
    Ok(used <= cap)
}

const RAW_OLDEST: &str =
    "DELETE FROM reports_raw WHERE id IN (SELECT id FROM reports_raw ORDER BY received_at, id LIMIT 20)";
const CASES_OLDEST: &str =
    "DELETE FROM cases WHERE id IN (SELECT id FROM cases ORDER BY received_at, id LIMIT 20)";

/// Keep all level-2 cases together under `cases_max_bytes` (oldest go first).
pub async fn enforce_cases_quota(conn: &mut SqliteConnection, cap: u64) -> sqlx::Result<u64> {
    let mut removed = 0;
    loop {
        let total: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(bytes), 0) FROM cases")
            .fetch_one(&mut *conn)
            .await?;
        if (total as u64) <= cap {
            return Ok(removed);
        }
        let n = sqlx::query(
            "DELETE FROM cases WHERE id = (SELECT id FROM cases ORDER BY received_at, id LIMIT 1)",
        )
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if n == 0 {
            return Ok(removed);
        }
        removed += n;
    }
}

/// Count `bytes` against the installation's daily quota — `false` (nothing counted) when it
/// would go over.
pub async fn take_daily_quota(
    conn: &mut SqliteConnection,
    install_id: &str,
    day: &str,
    bytes: u64,
    cap: u64,
) -> sqlx::Result<bool> {
    let used: i64 =
        sqlx::query("SELECT bytes FROM install_daily_bytes WHERE install_id = ? AND day = ?")
            .bind(install_id)
            .bind(day)
            .fetch_optional(&mut *conn)
            .await?
            .map(|r| r.get(0))
            .unwrap_or(0);
    if used as u64 + bytes > cap {
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO install_daily_bytes (install_id, day, bytes) VALUES (?, ?, ?) \
         ON CONFLICT(install_id, day) DO UPDATE SET bytes = bytes + excluded.bytes",
    )
    .bind(install_id)
    .bind(day)
    .bind(bytes as i64)
    .execute(&mut *conn)
    .await?;
    Ok(true)
}
