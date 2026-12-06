//! Migration 041 — CA addresses for certificate lookup: the bank and commercial CAs.
//!
//! Data only. `ca_endpoints` used to hold the two tax-service CAs; a cashier key issued by a
//! bank (PrivatBank, monobank, …) in a key-only container could not get its certificate — no
//! address to ask. These tests pin what the migration adds and what it leaves alone.

use std::collections::HashSet;

async fn fresh_pool() -> (tempfile::TempDir, sqlx::SqlitePool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = prro::db::open_pool(&dir.path().join("m.db"))
        .await
        .expect("open_pool runs every migration");
    (dir, pool)
}

async fn enabled_rows(pool: &sqlx::SqlitePool) -> Vec<(String, String, i64)> {
    sqlx::query_as(
        "SELECT name, cmp_url, priority FROM ca_endpoints WHERE enabled = 1 ORDER BY priority",
    )
    .fetch_all(pool)
    .await
    .expect("ca_endpoints readable")
}

#[tokio::test]
async fn the_tax_service_cas_stay_first_and_the_banks_follow() {
    let (_d, pool) = fresh_pool().await;

    let rows = enabled_rows(&pool).await;

    // The two rows of the baseline are untouched and are still asked first.
    assert_eq!(
        rows[0],
        (
            "acskidd".to_owned(),
            "http://acskidd.gov.ua:80/services/cmp/".to_owned(),
            10
        )
    );
    assert_eq!(
        rows[1],
        (
            "ca.tax.gov.ua".to_owned(),
            "http://ca.tax.gov.ua:80/services/cmp/".to_owned(),
            20
        )
    );
    // 22 added.
    assert_eq!(rows.len(), 24, "{rows:?}");
    // The two issuers of the keys this was written for, with the addresses IIT publishes.
    assert_eq!(
        rows[2],
        (
            "acsk.privatbank.ua".to_owned(),
            "http://acsk.privatbank.ua/services/cmp/".to_owned(),
            30
        )
    );
    assert_eq!(
        rows[3],
        (
            "ca.monobank.ua".to_owned(),
            "http://ca.monobank.ua/services/cmp/".to_owned(),
            40
        )
    );
    assert!(
        rows[2..].iter().all(|(_, _, priority)| *priority > 20),
        "{rows:?}"
    );
}

#[tokio::test]
async fn every_address_is_a_plain_http_url_and_no_name_address_or_priority_repeats() {
    let (_d, pool) = fresh_pool().await;

    let rows = enabled_rows(&pool).await;

    let mut names = HashSet::new();
    let mut urls = HashSet::new();
    let mut priorities = HashSet::new();
    for (name, url, priority) in &rows {
        // CMP is spoken over plain HTTP (the payload is signed); a path is always present.
        let rest = url
            .strip_prefix("http://")
            .unwrap_or_else(|| panic!("{url} is not http://"));
        let (host, path) = rest
            .split_once('/')
            .unwrap_or_else(|| panic!("{url} has no path"));
        assert!(!host.is_empty() && !path.is_empty(), "{url}");
        assert!(!url.contains(char::is_whitespace), "{url:?}");
        assert!(names.insert(name.clone()), "name {name} repeats");
        assert!(urls.insert(url.clone()), "address {url} repeats");
        // The order CAs are asked in must be total: a tie would make it depend on row order.
        assert!(priorities.insert(*priority), "priority {priority} repeats");
    }
}

#[tokio::test]
async fn no_defence_or_security_ca_is_asked() {
    let (_d, pool) = fresh_pool().await;

    let rows = enabled_rows(&pool).await;

    // Left out on purpose (see the migration's header): no cashier holds such a key, and the
    // gateway has no business sending key identifiers there.
    for (name, url, _) in &rows {
        for excluded in [
            "mil.gov.ua",
            "ssu.gov.ua",
            "szru.gov.ua",
            "dpsu.gov.ua",
            "ngu.gov.ua",
            "mvs.gov.ua",
            "gp.gov.ua",
        ] {
            assert!(
                !name.contains(excluded) && !url.contains(excluded),
                "{name} {url}"
            );
        }
    }
}

#[tokio::test]
async fn the_certificate_lookup_reads_the_addresses_in_priority_order() {
    let (_d, pool) = fresh_pool().await;

    // What `admin add-operator` / `doctor --live` hand to the CA lookup.
    let urls: Vec<String> = sqlx::query_scalar(
        "SELECT cmp_url FROM ca_endpoints WHERE enabled = 1 ORDER BY priority ASC",
    )
    .fetch_all(&pool)
    .await
    .unwrap();

    assert_eq!(urls.len(), 24);
    assert_eq!(urls[0], "http://acskidd.gov.ua:80/services/cmp/");
    assert_eq!(urls[3], "http://ca.monobank.ua/services/cmp/");
    // A disabled row drops out.
    sqlx::query("UPDATE ca_endpoints SET enabled = 0 WHERE name = 'ca.monobank.ua'")
        .execute(&pool)
        .await
        .unwrap();
    let urls: Vec<String> = sqlx::query_scalar(
        "SELECT cmp_url FROM ca_endpoints WHERE enabled = 1 ORDER BY priority ASC",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(urls.len(), 23);
    assert!(!urls.iter().any(|u| u.contains("monobank")));
}
