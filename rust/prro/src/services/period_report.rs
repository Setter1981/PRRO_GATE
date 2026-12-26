//! The periodic report — the Z reports of a period, summed.
//!
//! Not a fiscal document and nothing is sent anywhere: the reference register software
//! builds its periodic report locally, from the Z reports it has stored for the days asked
//! for, and so does this. Read-only — it takes no lease and writes nothing, so it can run
//! beside a serving gateway.
//!
//! **Which Z reports.** Those of the register whose date — the calendar day in Kyiv of
//! the document's `business_ts` — lies within `from ..= to`, and that count in turnover
//! ([`fiscal_documents::counted_in_turnover`]: issued and neither rejected nor held for
//! manual reconciliation).
//!
//! **What is summed.** Exactly what each Z report itself reports (its stored payload):
//! the payment forms by `(type, name)`, the tax groups by group and rates (with each Z's
//! excise, as its signed `DTI` / `DTO` — [`PeriodTax::dti`]), service cash in / out, cash
//! advances, and the counts of sales and returns.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate};
use chrono_tz::Europe::Kiev;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use thiserror::Error;

use crate::db::models::enums::DocType;
use crate::db::repositories::fiscal_documents;
use crate::xml::ZReportTaxSummary;

#[derive(Debug, Error)]
pub enum PeriodReportError {
    #[error("the period ends ({to}) before it starts ({from})")]
    InvertedPeriod { from: NaiveDate, to: NaiveDate },
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Z report lnd {lnd}: its date {value:?} cannot be read")]
    BadTimestamp { lnd: i64, value: String },
    #[error("Z report lnd {lnd}: its stored content cannot be read: {detail}")]
    MalformedZ { lnd: i64, detail: String },
    #[error("a sum of the period overflows")]
    SumOverflow,
}

/// One Z report that went into the period's sums.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PeriodZ {
    pub local_number: i64,
    pub z_report_number: Option<i64>,
    /// The calendar day in Kyiv, `YYYY-MM-DD`.
    pub date: String,
    /// The number DPS gave it (or the offline one while it is not delivered yet).
    pub fiscal_number_of_document: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct PeriodPayment {
    pub type_code: String,
    pub name: String,
    pub sum_in_kop: i64,
    pub sum_out_kop: i64,
    /// The form's cash rounding (the signed Z's `SMIM` / `SMIP` / `SMOM` / `SMOP`): sales rounded
    /// down / up, returns rounded down / up; the sums above are after it. Zero — and then no
    /// field in the JSON — without rounding, a Z stored before these existed included.
    #[serde(skip_serializing_if = "is_zero")]
    pub smim: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub smip: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub smom: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub smop: i64,
}

/// `skip_serializing_if` of the rounding totals.
fn is_zero(n: &i64) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PeriodTax {
    pub tx: i64,
    pub tx_short_form: bool,
    pub txpr: String,
    pub dtpr: String,
    pub txal: i64,
    pub txty: i64,
    /// Turnover of sales / of returns.
    pub smi: i64,
    pub smo: i64,
    /// Tax of sales / of returns.
    pub txi: i64,
    pub txo: i64,
    /// Excise of sales / of returns: what the signed Z carries for the row as `DTI` / `DTO`,
    /// by the signer's own rule (`xml::z_excise`) — the stored body holds no excise sum. `0` in
    /// the short form (that Z writes none). On the period report, the sum of each Z's. `None`
    /// when the row's rates cannot be read (only a hand-made body: the signer could not have
    /// built that Z) — never a number in its place.
    pub dti: Option<i64>,
    pub dto: Option<i64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PeriodServiceCash {
    pub name: String,
    pub sum_in_kop: i64,
    pub sum_out_kop: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PeriodCashAdvances {
    pub count: i64,
    pub sum_kop: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PeriodReport {
    pub fiscal_number: String,
    pub from: String,
    pub to: String,
    pub z_count: usize,
    pub z_reports: Vec<PeriodZ>,
    pub sell_count: u64,
    pub return_count: u64,
    pub payments: Vec<PeriodPayment>,
    pub tax_summaries: Vec<PeriodTax>,
    pub service_cash: Vec<PeriodServiceCash>,
    pub cash_advances: Option<PeriodCashAdvances>,
}

// ── a stored Z report, as `convert.rs` (`ZReportOut`) writes it ───────────────

#[derive(Deserialize)]
struct StoredZ {
    #[serde(default)]
    payments: Vec<StoredPayment>,
    #[serde(default)]
    tax_summaries: Vec<StoredTax>,
    #[serde(default)]
    service_sums: Vec<StoredService>,
    #[serde(default)]
    epz: Option<StoredEpz>,
    sell_count: u64,
    return_count: u64,
}

#[derive(Deserialize)]
struct StoredPayment {
    name: String,
    sum_in_kop: i64,
    sum_out_kop: i64,
    type_code: String,
    #[serde(default)]
    smim: i64,
    #[serde(default)]
    smip: i64,
    #[serde(default)]
    smom: i64,
    #[serde(default)]
    smop: i64,
}

#[derive(Deserialize)]
struct StoredTax {
    tx: i64,
    tx_short_form: bool,
    txpr: String,
    txal: i64,
    txty: i64,
    dtpr: String,
    smi: i64,
    smo: i64,
    txi: i64,
    txo: i64,
}

#[derive(Deserialize)]
struct StoredService {
    name: String,
    sum_in_kop: i64,
    sum_out_kop: i64,
}

#[derive(Deserialize)]
struct StoredEpz {
    epc: i64,
    epsm: i64,
}

/// ONE Z report's own totals: its stored body — or the body `convert::aggregate_z_payload*`
/// builds for the open shift, which is what the X report shows — read with the SAME parse the
/// period report applies to each Z (receipt printing, slice D). No summing across documents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZTotals {
    pub sell_count: u64,
    pub return_count: u64,
    pub payments: Vec<PeriodPayment>,
    pub tax_summaries: Vec<PeriodTax>,
    pub service_cash: Vec<PeriodServiceCash>,
    pub cash_advances: Option<PeriodCashAdvances>,
}

/// Read one Z body (see [`ZTotals`]). Rows keep their stored order.
pub fn z_totals(payload_json: &str) -> Result<ZTotals, serde_json::Error> {
    let z: StoredZ = serde_json::from_str(payload_json)?;
    Ok(ZTotals {
        sell_count: z.sell_count,
        return_count: z.return_count,
        payments: z
            .payments
            .into_iter()
            .map(|p| PeriodPayment {
                type_code: p.type_code,
                name: p.name,
                sum_in_kop: p.sum_in_kop,
                sum_out_kop: p.sum_out_kop,
                smim: p.smim,
                smip: p.smip,
                smom: p.smom,
                smop: p.smop,
            })
            .collect(),
        tax_summaries: z
            .tax_summaries
            .into_iter()
            .map(|t| {
                let excise = z_row_excise(&t);
                PeriodTax {
                    tx: t.tx,
                    tx_short_form: t.tx_short_form,
                    txpr: t.txpr,
                    dtpr: t.dtpr,
                    txal: t.txal,
                    txty: t.txty,
                    smi: t.smi,
                    smo: t.smo,
                    txi: t.txi,
                    txo: t.txo,
                    dti: excise.map(|e| e.0),
                    dto: excise.map(|e| e.1),
                }
            })
            .collect(),
        service_cash: z
            .service_sums
            .into_iter()
            .map(|s| PeriodServiceCash {
                name: s.name,
                sum_in_kop: s.sum_in_kop,
                sum_out_kop: s.sum_out_kop,
            })
            .collect(),
        cash_advances: z.epz.map(|e| PeriodCashAdvances {
            count: e.epc,
            sum_kop: e.epsm,
        }),
    })
}

/// `(DTI, DTO)` of one stored tax row ([`PeriodTax::dti`]): the full form through the signer's
/// own `xml::z_excise` — the `<TXS>` row is rebuilt from the stored fields as the signer builds
/// it (`stage_sign`) — and `(0, 0)` in the short form, where the signed Z writes no excise.
fn z_row_excise(t: &StoredTax) -> Option<(i64, i64)> {
    if t.tx_short_form {
        return Some((0, 0));
    }
    crate::xml::z_excise(&ZReportTaxSummary {
        tx: t.tx,
        tx_short_form: t.tx_short_form,
        txpr: t.txpr.clone(),
        txal: t.txal,
        txty: t.txty,
        dtpr: t.dtpr.clone(),
        smi: t.smi,
        smo: t.smo,
        txi: t.txi,
        txo: t.txo,
        // The Z's date: not an input of the excise.
        ts_prefix: String::new(),
    })
    .ok()
}

fn add(total: &mut i64, value: i64) -> Result<(), PeriodReportError> {
    *total = total
        .checked_add(value)
        .ok_or(PeriodReportError::SumOverflow)?;
    Ok(())
}

/// What makes two tax rows the same row: the group and its rates
/// (`tx, tx_short_form, txpr, dtpr, txal, txty`) — as each Z issued them, so a rate changed
/// within the period is one row per rate, never summed under one (PRRO_GATE-y1j.7; a payment
/// form renamed within it is likewise one row per `(type, name)`).
type TaxKey = (i64, bool, String, String, i64, i64);

type ZRow = (
    i64,
    String,
    String,
    String,
    Option<i64>,
    Option<String>,
    Option<i64>,
);

/// The periodic report of `fiscal_number` for the days `from ..= to` (calendar days in Kyiv).
pub async fn period_report(
    pool: &SqlitePool,
    fiscal_number: &str,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<PeriodReport, PeriodReportError> {
    if to < from {
        return Err(PeriodReportError::InvertedPeriod { from, to });
    }
    let rows: Vec<ZRow> = sqlx::query_as(
        "SELECT lnd, state, business_ts, payload_json, offline_fiscal_no, server_fiscal_no, \
                z_report_number \
         FROM fiscal_documents \
         WHERE fiscal_number = ? AND doc_type = ? \
         ORDER BY lnd ASC",
    )
    .bind(fiscal_number)
    .bind(DocType::ZReport.as_str())
    .fetch_all(pool)
    .await?;

    let mut z_reports = Vec::new();
    let mut sell_count = 0u64;
    let mut return_count = 0u64;
    let mut payments: BTreeMap<(String, String), PeriodPayment> = BTreeMap::new();
    // `[smi, smo, txi, txo]` and the excise `[dti, dto]` (`None` once a Z's cannot be computed).
    let mut taxes: BTreeMap<TaxKey, ([i64; 4], Option<[i64; 2]>)> = BTreeMap::new();
    let mut service: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    let mut advances: Option<PeriodCashAdvances> = None;

    for (lnd, state, business_ts, payload_json, offline_fiscal_no, server_fiscal_no, z_number) in
        rows
    {
        if !fiscal_documents::counted_in_turnover(
            &state,
            offline_fiscal_no,
            server_fiscal_no.as_deref(),
        ) {
            continue;
        }
        let date = DateTime::parse_from_rfc3339(&business_ts)
            .map_err(|_| PeriodReportError::BadTimestamp {
                lnd,
                value: business_ts.clone(),
            })?
            .with_timezone(&Kiev)
            .date_naive();
        if date < from || date > to {
            continue;
        }
        let z: StoredZ =
            serde_json::from_str(&payload_json).map_err(|e| PeriodReportError::MalformedZ {
                lnd,
                detail: e.to_string(),
            })?;

        sell_count = sell_count
            .checked_add(z.sell_count)
            .ok_or(PeriodReportError::SumOverflow)?;
        return_count = return_count
            .checked_add(z.return_count)
            .ok_or(PeriodReportError::SumOverflow)?;
        for p in z.payments {
            let sums = payments.entry((p.type_code, p.name)).or_default();
            add(&mut sums.sum_in_kop, p.sum_in_kop)?;
            add(&mut sums.sum_out_kop, p.sum_out_kop)?;
            add(&mut sums.smim, p.smim)?;
            add(&mut sums.smip, p.smip)?;
            add(&mut sums.smom, p.smom)?;
            add(&mut sums.smop, p.smop)?;
        }
        for t in z.tax_summaries {
            // This Z's own excise, summed: the period carries what each Z carried.
            let excise = z_row_excise(&t);
            let (sums, excise_sums) = taxes
                .entry((t.tx, t.tx_short_form, t.txpr, t.dtpr, t.txal, t.txty))
                .or_insert(([0; 4], Some([0; 2])));
            add(&mut sums[0], t.smi)?;
            add(&mut sums[1], t.smo)?;
            add(&mut sums[2], t.txi)?;
            add(&mut sums[3], t.txo)?;
            match (excise_sums.as_mut(), excise) {
                (Some(e), Some((dti, dto))) => {
                    add(&mut e[0], dti)?;
                    add(&mut e[1], dto)?;
                }
                _ => *excise_sums = None,
            }
        }
        for s in z.service_sums {
            let sums = service.entry(s.name).or_default();
            add(&mut sums.0, s.sum_in_kop)?;
            add(&mut sums.1, s.sum_out_kop)?;
        }
        if let Some(epz) = z.epz {
            let total = advances.get_or_insert(PeriodCashAdvances {
                count: 0,
                sum_kop: 0,
            });
            add(&mut total.count, epz.epc)?;
            add(&mut total.sum_kop, epz.epsm)?;
        }
        z_reports.push(PeriodZ {
            local_number: lnd,
            z_report_number: z_number,
            date: date.to_string(),
            fiscal_number_of_document: server_fiscal_no
                .filter(|number| !number.is_empty())
                .or_else(|| offline_fiscal_no.map(|number| number.to_string())),
        });
    }

    Ok(PeriodReport {
        fiscal_number: fiscal_number.to_string(),
        from: from.to_string(),
        to: to.to_string(),
        z_count: z_reports.len(),
        z_reports,
        sell_count,
        return_count,
        payments: payments
            .into_iter()
            .map(|((type_code, name), sums)| PeriodPayment {
                type_code,
                name,
                ..sums
            })
            .collect(),
        tax_summaries: taxes
            .into_iter()
            .map(
                |((tx, tx_short_form, txpr, dtpr, txal, txty), ([smi, smo, txi, txo], excise))| {
                    PeriodTax {
                        tx,
                        tx_short_form,
                        txpr,
                        dtpr,
                        txal,
                        txty,
                        smi,
                        smo,
                        txi,
                        txo,
                        dti: excise.map(|e| e[0]),
                        dto: excise.map(|e| e[1]),
                    }
                },
            )
            .collect(),
        service_cash: service
            .into_iter()
            .map(|(name, (sum_in_kop, sum_out_kop))| PeriodServiceCash {
                name,
                sum_in_kop,
                sum_out_kop,
            })
            .collect(),
        cash_advances: advances,
    })
}
