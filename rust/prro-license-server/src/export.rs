//! Everything as JSON, and the registers with their terms as CSV. (No key is in the database, so
//! none is in an export.) Each export is an audited action.

use serde_json::{json, Map, Value};
use sqlx::{Column, Row, TypeInfo, ValueRef};

use crate::actions::{audit, Fail};
use crate::state::AppState;
use crate::store::{all_registers, attachment_word, terms};
use crate::term::{replay, standing, trial_end, Standing};
use crate::util::ts;

const TABLES: [(&str, &str); 8] = [
    ("dealers", "id"),
    ("clients", "tax_number"),
    ("registers", "fiscal_number"),
    ("terms", "id"),
    ("trials", "id"),
    ("delegations", "id"),
    ("licences", "serial"),
    ("audit", "id"),
];

/// The whole database: one array of rows for each table, every column by its name.
pub async fn everything(st: &AppState, who: &str) -> Result<Value, Fail> {
    let now = st.now();
    let mut tx = st.write().await?;
    let mut out = Map::new();
    out.insert("exported_at".into(), json!(ts(now)));
    for (table, order) in TABLES {
        let rows = sqlx::query(&format!("SELECT * FROM {table} ORDER BY {order}"))
            .fetch_all(&mut *tx)
            .await?;
        let mut list = Vec::with_capacity(rows.len());
        for r in &rows {
            let mut o = Map::new();
            for c in r.columns() {
                let raw = r.try_get_raw(c.ordinal())?;
                let value = if raw.is_null() {
                    Value::Null
                } else if raw.type_info().name() == "INTEGER" {
                    json!(r.try_get::<i64, _>(c.ordinal())?)
                } else {
                    json!(r.try_get::<String, _>(c.ordinal())?)
                };
                o.insert(c.name().to_string(), value);
            }
            list.push(Value::Object(o));
        }
        out.insert(table.into(), Value::Array(list));
    }
    audit(&mut tx, now, who, "export", "json", "").await?;
    tx.commit().await?;
    Ok(Value::Object(out))
}

/// A CSV cell: quoted, and never a formula when a spreadsheet opens the file. A spreadsheet that
/// splits on `;` takes a line of `"a","b"` for one run of text, so there the quotes inside it
/// protect nothing and a `;` in a value does start a cell: what follows one is guarded as the
/// value's own beginning is (past spaces and quotes, which such a program may drop).
fn cell(s: &str) -> String {
    let mut out = String::from("\"");
    let mut begins = true;
    for c in s.chars() {
        if begins && matches!(c, '=' | '+' | '-' | '@' | '\t' | '\r') {
            out.push('\'');
        }
        begins = c == ';' || (begins && matches!(c, ' ' | '"'));
        if c == '"' {
            out.push('"');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The registers, one line each, with where each stands now and whether its `paid_until` is what
/// its log of terms gives.
pub async fn registers_csv(st: &AppState, who: &str) -> Result<String, Fail> {
    let now = st.now();
    let mut tx = st.write().await?;
    let mut out = String::from(
        "fiscal_number,production,tax_number,client,state,paid_until,state_ends,trial_until,\
         dealer,dealer_name,attachment,dealer_asked,term_changes,log_agrees,first_seen_at,\
         last_seen_at,gateway_version,install_id\r\n",
    );
    for r in all_registers(&mut tx).await? {
        let log = terms(&mut tx, &r.fiscal_number).await?;
        let rows: Vec<_> = log.iter().map(|t| t.row.clone()).collect();
        let (state, ends) = match standing(r.paid_until, r.trial_started_at, now, st.tz) {
            _ if !r.production => ("not_needed", String::new()),
            Standing::Term { ends } => ("licensed", ts(ends)),
            Standing::Trial { ends, .. } => ("trial", ts(ends)),
            Standing::Nothing => ("none", String::new()),
        };
        let dealer = r.dealer.as_ref();
        let cells = [
            r.fiscal_number.clone(),
            r.production.to_string(),
            r.tax_number.clone().unwrap_or_default(),
            r.client.clone(),
            state.to_string(),
            r.paid_until.map(|d| d.to_string()).unwrap_or_default(),
            ends,
            r.trial_started_at
                .map(|t| ts(trial_end(t)))
                .unwrap_or_default(),
            dealer.map(|d| d.edrpou.clone()).unwrap_or_default(),
            dealer.map(|d| d.name.clone()).unwrap_or_default(),
            r.attachment.map(attachment_word).unwrap_or("").to_string(),
            r.dealer_asked.clone().unwrap_or_default(),
            rows.len().to_string(),
            (replay(&rows) == Ok(r.paid_until)).to_string(),
            ts(r.first_seen_at),
            ts(r.last_seen_at),
            r.gateway_version.clone().unwrap_or_default(),
            r.install_id.clone().unwrap_or_default(),
        ];
        out.push_str(&cells.map(|c| cell(&c)).join(","));
        out.push_str("\r\n");
    }
    audit(&mut tx, now, who, "export", "csv", "").await?;
    tx.commit().await?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::cell;

    #[test]
    fn a_csv_cell_is_quoted_and_is_no_formula() {
        assert_eq!(cell("a,b"), "\"a,b\"");
        assert_eq!(cell("a\"b"), "\"a\"\"b\"");
        assert_eq!(cell("=1+1"), "\"'=1+1\"");
        assert_eq!(cell(""), "\"\"");
        assert_eq!(cell("1;=1+1;"), "\"1;'=1+1;\"");
        assert_eq!(cell("a; \"@b"), "\"a; \"\"'@b\"");
        assert_eq!(cell("1-2 +3;4"), "\"1-2 +3;4\"");
    }
}
