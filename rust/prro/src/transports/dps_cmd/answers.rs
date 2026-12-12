//! The tax service's answers to the command API, typed.
//!
//! Field names are the tax service's (`PascalCase`). Every field is optional — a live answer
//! leaves many out — and a field this gateway does not know is ignored. Numbers the tax service
//! sometimes writes as text (and text it sometimes writes as a number: a register's `NumFiscal`
//! is a number in one answer and a string in another) are read either way; a value of another
//! kind is a decode error, so a change in the answer's shape is reported, not hidden.
//!
//! Codes are kept as the numbers the tax service sends:
//! * `ShiftState`: 0 — closed, 1 — opened;
//! * `DocClass`: 0 — a check, 1 — a Z report;
//! * `CheckDocType`: 0 — sale, 1 — transfer of funds, 2 — currency exchange, 3 — cash
//!   withdrawal, 4 — pawnshop, 100 — shift opening, 101 — shift closing, 102 — offline start,
//!   103 — offline end.
//!
//! Money (`LastShiftTotals.Totals`) is kept as the JSON the tax service sent: it is for showing
//! and for later comparison, and reading it into floating point here would lose what it said.

use serde::{Deserialize, Serialize};

/// Readers for values the tax service writes either as a number or as text.
mod lenient {
    use serde::de::Error;
    use serde::{Deserialize, Deserializer};
    use serde_json::Value;

    /// A whole number, written as a JSON number or as text; empty text or `null` is absent.
    pub fn int<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
        match Option::<Value>::deserialize(d)? {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(n)) => n
                .as_i64()
                .map(Some)
                .ok_or_else(|| D::Error::custom(format!("expected a whole number, got {n}"))),
            Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
            Some(Value::String(s)) => s
                .trim()
                .parse()
                .map(Some)
                .map_err(|_| D::Error::custom(format!("expected a whole number, got {s:?}"))),
            Some(other) => Err(D::Error::custom(format!(
                "expected a whole number, got {other}"
            ))),
        }
    }

    /// Text, written as a JSON string or as a number; empty text or `null` is absent.
    pub fn text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        match Option::<Value>::deserialize(d)? {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(Value::Number(n)) => Ok(Some(n.to_string())),
            Some(other) => Err(D::Error::custom(format!("expected text, got {other}"))),
        }
    }
}

/// `Objects` — the places of business and the registers the key may work with.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ObjectsAnswer {
    #[serde(rename = "UID", default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tax_objects: Option<Vec<TaxObject>>,
}

/// One place of business (`Objects.TaxObjects[]`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct TaxObject {
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tin: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipn: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org_name: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tax_obj_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub single_tax: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transactions_registrars: Option<Vec<TransactionsRegistrar>>,
}

/// One register of a place of business (`TaxObjects[].TransactionsRegistrars[]`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct TransactionsRegistrar {
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_fiscal: Option<String>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_local: Option<i64>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<bool>,
    /// The register is in the tax service's test mode — when the answer says so (absent in
    /// answers seen so far; `TransactionsRegistrarState.Testing` always carries it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub testing: Option<bool>,
}

/// `Operators` — the taxpayer's cashiers as the tax service holds them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct OperatorsAnswer {
    #[serde(rename = "UID", default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operators: Option<Vec<OperatorEntry>>,
}

/// One cashier (`Operators.Operators[]`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct OperatorEntry {
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject_key_id: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reg_num: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chief_cashier: Option<bool>,
}

/// `TransactionsRegistrarState` — the register as the tax service sees it now.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RegistrarState {
    /// 0 — closed, 1 — opened.
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shift_state: Option<i64>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shift_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub z_rep_present: Option<bool>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject_key_id: Option<String>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_local_num: Option<i64>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_local_num: Option<i64>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_fiscal_num: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_supported: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chief_cashier: Option<bool>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_local_num_for_send: Option<i64>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offline_session_id: Option<i64>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offline_seed: Option<i64>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offline_next_local_num: Option<i64>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offline_session_duration: Option<i64>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offline_sessions_monthly_duration: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub testing: Option<bool>,
    /// The place of business, as sent (its shape is not relied on).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tax_object: Option<serde_json::Value>,
}

/// `DocumentInfoByLocalNum` — what the tax service holds under one local number.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DocumentInfo {
    /// The DOCUMENT's fiscal number.
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_fiscal: Option<String>,
    /// 0 — a check, 1 — a Z report.
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_class: Option<i64>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_doc_type: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storned: Option<bool>,
}

/// `Documents` — the documents of a shift.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DocumentsAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documents: Option<Vec<DocumentEntry>>,
}

/// One document of a shift (`Documents.Documents[]`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DocumentEntry {
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_fiscal: Option<String>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_local: Option<i64>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_class: Option<i64>,
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_doc_type: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storned: Option<bool>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_date_time: Option<String>,
}

/// `Shifts` — the register's shifts in a period.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ShiftsAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shifts: Option<Vec<ShiftEntry>>,
}

/// One shift (`Shifts.Shifts[]`). Times are kept as the tax service wrote them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ShiftEntry {
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shift_id: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_shift_fiscal_num: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opened: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_name: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_subject_key_id: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_name: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_subject_key_id: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub z_rep_fiscal_num: Option<String>,
}

/// `LastShiftTotals` — the totals of the register's last shift.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct LastShiftTotals {
    /// 0 — closed, 1 — opened.
    #[serde(default, deserialize_with = "lenient::int")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shift_state: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub z_rep_present: Option<bool>,
    /// The totals as sent (sums, counts, payment forms, taxes) — see the module note on money.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totals: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub testing: Option<bool>,
}

/// `ServerState` — the tax service's clock.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ServerState {
    /// As the tax service wrote it.
    #[serde(default, deserialize_with = "lenient::text")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}
