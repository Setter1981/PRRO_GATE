//! `export`: the aggregates as one JSON document for analysis with other tools. Secrets and key
//! hashes are never exported; raw report bodies only on request.

use serde_json::{Map, Value};
use sqlx::sqlite::SqliteRow;
use sqlx::{Column, Row, SqlitePool, TypeInfo, ValueRef};

/// (table, columns to leave out, has `install_id`).
const TABLES: &[(&str, &[&str], bool)] = &[
    ("installations", &["secret_sha256"], true),
    ("installation_versions", &[], true),
    ("registers", &[], true),
    ("pulse_last", &[], true),
    ("pulse_hours", &[], true),
    ("pulse_events", &[], true),
    ("daily_docs", &[], true),
    ("daily_codes", &[], true),
    ("daily_latency", &[], true),
    ("daily_offline_codes", &[], true),
    ("problems", &[], false),
    ("problem_occurrences", &[], true),
    ("crash_groups", &[], false),
    ("crash_events", &[], true),
    ("log_errors", &[], true),
    ("companions", &[], true),
    ("user_reports", &[], true),
    ("cases", &[], true),
    ("alerts_log", &[], false),
    ("enrollment_keys", &["key_sha256"], false),
    ("chains", &[], false),
    ("companion_counter_days", &[], true),
    ("midnight_snapshots", &[], false),
    ("midnight_shifts", &[], true),
    ("report_seq_resets", &[], true),
    ("offline_sessions", &[], true),
    ("report_pace", &[], true),
    ("channel_wishes", &[], true),
    ("offline_wishes", &[], true),
    ("admission_cards", &["secret_sha256"], true),
    ("expected_clients", &[], false),
];

fn cell(row: &SqliteRow, i: usize) -> Value {
    let Ok(raw) = row.try_get_raw(i) else {
        return Value::Null;
    };
    if raw.is_null() {
        return Value::Null;
    }
    match raw.type_info().name() {
        "INTEGER" => row
            .try_get::<i64, _>(i)
            .map(Value::from)
            .unwrap_or(Value::Null),
        "REAL" => row
            .try_get::<f64, _>(i)
            .map(Value::from)
            .unwrap_or(Value::Null),
        "BLOB" => row
            .try_get::<Vec<u8>, _>(i)
            .map(|b| Value::from(String::from_utf8_lossy(&b).into_owned()))
            .unwrap_or(Value::Null),
        _ => row
            .try_get::<String, _>(i)
            .map(Value::from)
            .unwrap_or(Value::Null),
    }
}

fn rows_to_json(rows: &[SqliteRow], skip: &[&str]) -> Value {
    Value::Array(
        rows.iter()
            .map(|r| {
                let mut m = Map::new();
                for (i, c) in r.columns().iter().enumerate() {
                    if !skip.contains(&c.name()) {
                        m.insert(c.name().to_string(), cell(r, i));
                    }
                }
                Value::Object(m)
            })
            .collect(),
    )
}

pub async fn export(
    pool: &SqlitePool,
    install_id: Option<&str>,
    with_raw: bool,
) -> sqlx::Result<Value> {
    let mut out = Map::new();
    out.insert("exported_by".into(), Value::from("prro-collector"));
    let mut tables: Vec<(&str, &[&str], bool)> = TABLES.to_vec();
    if with_raw {
        tables.push(("reports_raw", &[], true));
    }
    for (table, skip, has_install) in tables {
        let rows = match (install_id, has_install) {
            (Some(id), true) => {
                sqlx::query(&format!("SELECT * FROM {table} WHERE install_id = ?"))
                    .bind(id)
                    .fetch_all(pool)
                    .await?
            }
            _ => {
                sqlx::query(&format!("SELECT * FROM {table}"))
                    .fetch_all(pool)
                    .await?
            }
        };
        out.insert(table.to_string(), rows_to_json(&rows, skip));
    }
    Ok(Value::Object(out))
}
