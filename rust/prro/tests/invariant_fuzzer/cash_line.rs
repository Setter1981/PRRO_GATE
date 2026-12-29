//! **P15 — the cash line**: what a receipt settled in cash states in its SIGNED XML — the goods,
//! the rounding and the money — is one arithmetic with what was asked, answered, and counted in
//! the shift's Z and X, and no later signature changes it.
//!
//! The oracle of its own of the cash rounding (`cash_rounding_kopecks`), shared by the main
//! fuzzer and the link lanes (each names this file). It reads the stored signed bytes
//! (`document_files`, `PAYLOAD_XML`) with its own reader and does its own sums; it reads neither
//! the gateway's aggregation nor the lanes' models. In detail:
//! - a receipt ([`receipt`]): the largest cash leg carries the rounding —
//!   `SM − RM = SMB + SMP − SMM`, exactly one of `SMP` / `SMM` (1..=50 kop), `SMB` the goods total
//!   less every other leg, the sum whole tens above zero —, and the legs together settle the goods
//!   total with the rounding; none of the three on a receipt that is not rounded, whose legs settle
//!   the goods total. (Without change `RM` is absent; with change `SM` is the cash handed over.)
//! - a request ([`as_asked`]): the document it minted carries its goods, its rounding, its money;
//! - an answer ([`Answered`]): `to_pay = the goods total + the rounding`, `change = paid − to
//!   pay`; the rounding and `to_pay` absent when nothing was rounded;
//! - a Z, first seen at the step that made it: per payment form `SMI` / `SMO` and
//!   `SMIM` / `SMIP` / `SMOM` / `SMOP` equal the sums over its shift's counted receipts, the four
//!   absent when zero;
//! - an X ([`check_x`]): its cash rows equal the same sums at the moment it is asked;
//! - every later step: the `<M …>` rows of a receipt and of a Z are byte for byte what they were
//!   (a re-chained document is signed again).

use std::collections::{BTreeMap, BTreeSet};

use sqlx::SqlitePool;

/// The largest rounding a request may ask for (the oracle's own copy).
const LARGEST_KOP: i64 = 50;

/// `[SMI, SMO, SMIM, SMIP, SMOM, SMOP]`.
pub type Sums = [i64; 6];
const SUM_NAMES: [&str; 6] = ["SMI", "SMO", "SMIM", "SMIP", "SMOM", "SMOP"];
/// The sums per payment form (its class, its name).
type Forms = BTreeMap<(String, String), Sums>;

/// What the register's documents showed at the steps before this one.
#[derive(Debug, Default)]
pub struct Memory {
    /// document id → its `<M …>` rows and all its bytes, as signed.
    signed: BTreeMap<String, (Vec<String>, Vec<u8>)>,
    /// The receipts that carry a rounding.
    rounded: BTreeSet<String>,
}

/// What one look met (for the reach counters).
#[derive(Debug, Default)]
pub struct Seen {
    /// New Zs whose rows carry a rounding.
    pub rounded_z: usize,
    /// Rounded receipts whose bytes are other than at the last step (a re-chained one).
    pub rounded_signed_again: usize,
}

/// The oracle's own reading of which receipts a Z and an X count: issued and not taken back. A Z
/// made on an offline register may go over receipts whose outcome is not known yet: those that are
/// not issued here (an online one held with no answer) [`Memory::check`] adds to that Z's sums.
fn counts(state: &str, offline: bool) -> bool {
    match state {
        "ACK" | "OFFLINE_LOCAL_ACK" | "SENT" | "KVT1" | "KVT2" => true,
        "SENDING" | "ERROR_RETRYABLE" => offline,
        _ => false,
    }
}

/// One start tag: its name, its attributes, its text. The bytes are read one to one as chars, so
/// a windows-1251 name keeps its bytes.
struct Tag {
    name: String,
    attrs: BTreeMap<String, String>,
    text: String,
}

fn tags(xml: &[u8]) -> Vec<Tag> {
    let text: String = xml.iter().map(|b| char::from(*b)).collect();
    text.split('<')
        .skip(1)
        .filter_map(|piece| piece.split_once('>').map(|(body, _)| body))
        .filter(|body| !body.starts_with(['/', '?', '!']))
        .map(|body| {
            let (name, mut rest) = body.split_once(' ').unwrap_or((body, ""));
            let mut attrs = BTreeMap::new();
            while let Some((key, after)) = rest.split_once("=\"") {
                let Some((value, next)) = after.split_once('"') else {
                    break;
                };
                attrs.insert(key.trim().to_string(), value.to_string());
                rest = next;
            }
            Tag {
                name: name.to_string(),
                attrs,
                text: body.to_string(),
            }
        })
        .collect()
}

impl Tag {
    fn kop(&self, key: &str) -> Result<Option<i64>, String> {
        self.attrs
            .get(key)
            .map(|v| {
                v.parse()
                    .map_err(|e| format!("<{}> {key} is not a whole number: {e}", self.text))
            })
            .transpose()
    }

    fn is_cash(&self) -> bool {
        self.attrs.get("T").map(String::as_str) == Some("0")
    }

    /// The payment form as the Z groups it: its class and its name.
    fn form(&self) -> (String, String) {
        let of = |k: &str| self.attrs.get(k).cloned().unwrap_or_default();
        (of("T"), of("NM"))
    }
}

/// What one signed receipt states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// `<E SM>` — the goods total before rounding.
    pub goods: i64,
    /// `SMP − SMM`; `0` when none is there.
    pub rounding: i64,
    /// `Σ SM` over every leg.
    pub paid: i64,
    /// `Σ RM` over every leg.
    pub change: i64,
    /// Per form: what it settled (net of change).
    forms: BTreeMap<(String, String), i64>,
    /// The form the rounding is on.
    rounded_form: Option<(String, String)>,
    rows: Vec<String>,
}

/// Read and check one signed SELL / RETURN.
pub fn receipt(xml: &[u8]) -> Result<Receipt, String> {
    let tags = tags(xml);
    let mut goods = None;
    let mut out = Receipt {
        goods: 0,
        rounding: 0,
        paid: 0,
        change: 0,
        forms: BTreeMap::new(),
        rounded_form: None,
        rows: Vec::new(),
    };
    for tag in &tags {
        match tag.name.as_str() {
            "E" => goods = tag.kop("SM")?,
            "M" => {
                let sm = tag.kop("SM")?.unwrap_or(0);
                let rm = tag.kop("RM")?.unwrap_or(0);
                out.paid += sm;
                out.change += rm;
                *out.forms.entry(tag.form()).or_default() += sm - rm;
                out.rows.push(tag.text.clone());
            }
            _ => {}
        }
    }
    out.goods = goods.ok_or("no <E SM> in the signed XML")?;
    if out.rows.is_empty() {
        return Ok(out);
    }
    let rounded: Vec<&Tag> = tags
        .iter()
        .filter(|t| {
            t.name == "M"
                && ["SMB", "SMP", "SMM"]
                    .iter()
                    .any(|k| t.attrs.contains_key(*k))
        })
        .collect();
    let settled = out.paid - out.change;
    let row = match rounded.as_slice() {
        [] => {
            return if settled == out.goods {
                Ok(out)
            } else {
                Err(format!(
                    "the legs {:?} settle {settled}, the goods are {}, and no leg carries a \
                     rounding",
                    out.rows, out.goods
                ))
            };
        }
        [one] => *one,
        many => {
            return Err(format!(
                "{} legs carry a rounding: {:?}",
                many.len(),
                out.rows
            ))
        }
    };
    let (row_sm, row_rm) = (row.kop("SM")?.unwrap_or(0), row.kop("RM")?.unwrap_or(0));
    let mut largest_cash = 0;
    for leg in tags.iter().filter(|t| t.name == "M" && t.is_cash()) {
        largest_cash = largest_cash.max(leg.kop("SM")?.unwrap_or(0));
    }
    if !row.is_cash() || row_sm != largest_cash {
        return Err(format!(
            "a rounding on a leg other than the largest cash one: {:?}",
            out.rows
        ));
    }
    let smb = row
        .kop("SMB")?
        .ok_or_else(|| format!("a rounding without SMB: <{}>", row.text))?;
    // What the row is left to settle before rounding: the goods less every other leg.
    let base = out.goods - (out.paid - row_sm);
    out.rounding = match (row.kop("SMP")?, row.kop("SMM")?) {
        (Some(up), None) if (1..=LARGEST_KOP).contains(&up) => up,
        (None, Some(down)) if (1..=LARGEST_KOP).contains(&down) => -down,
        _ => {
            return Err(format!(
                "not exactly one of SMP / SMM of 1..={LARGEST_KOP} kop: <{}>",
                row.text
            ))
        }
    };
    out.rounded_form = Some(row.form());
    if smb != base || smb <= 0 {
        return Err(format!(
            "SMB is {smb}, the goods {} (less the other legs: {base}): {:?}",
            out.goods, out.rows
        ));
    }
    if settled != out.goods + out.rounding {
        return Err(format!(
            "Σ(SM − RM) = {settled} over {:?}, the goods with their rounding are {}",
            out.rows,
            out.goods + out.rounding
        ));
    }
    let to_pay = smb + out.rounding;
    if row_sm - row_rm != to_pay || to_pay <= 0 || to_pay % 10 != 0 {
        return Err(format!(
            "SMB + SMP − SMM = {to_pay} is not the row's SM − RM, or not whole tens above zero: \
             <{}>",
            row.text
        ));
    }
    Ok(out)
}

/// A receipt as its request asked for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asked {
    pub is_return: bool,
    pub goods: i64,
    pub rounding: i64,
    /// The money of every payment leg.
    pub paid: i64,
}

impl Asked {
    fn to_pay(self) -> i64 {
        self.goods + self.rounding
    }

    /// What the gateway must answer about the money.
    pub fn answer(&self) -> Answered {
        let change = self.paid - self.to_pay();
        Answered {
            sale: if self.is_return { 0 } else { self.goods },
            ret: if self.is_return { self.goods } else { 0 },
            change: (change > 0).then_some(change),
            rounding: (self.rounding != 0).then_some(self.rounding),
            to_pay: (self.rounding != 0).then_some(self.to_pay()),
        }
    }
}

/// The money of a success answer (`sale_total_kopecks`, `return_total_kopecks`,
/// `change_kopecks`, `cash_rounding_kopecks`, `to_pay_kopecks`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answered {
    pub sale: i64,
    pub ret: i64,
    pub change: Option<i64>,
    pub rounding: Option<i64>,
    pub to_pay: Option<i64>,
}

impl Answered {
    pub fn of(r: &prro::runtime::ingress::dto::CanonicalResponse) -> Self {
        let kop = |v: u64| i64::try_from(v).expect("kopecks fit");
        Self {
            sale: kop(r.sale_total_kopecks),
            ret: kop(r.return_total_kopecks),
            change: r.change_kopecks.map(kop),
            rounding: r.cash_rounding_kopecks,
            to_pay: r.to_pay_kopecks.map(kop),
        }
    }
}

/// The signed bytes `xml` are the receipt `asked` for.
pub fn as_asked(xml: &[u8], asked: &Asked) -> Result<(), String> {
    let r = receipt(xml)?;
    let change = asked.paid - asked.to_pay();
    if (r.goods, r.rounding, r.paid, r.change) != (asked.goods, asked.rounding, asked.paid, change)
    {
        return Err(format!(
            "signed goods {}, rounding {}, paid {}, change {} for {asked:?} ({:?})",
            r.goods, r.rounding, r.paid, r.change, r.rows
        ));
    }
    Ok(())
}

/// The signed bytes of a document.
pub async fn signed_xml(pool: &SqlitePool, document_id_hex: &str) -> Option<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT content FROM document_files \
         WHERE lower(hex(document_id)) = ? AND kind = 'PAYLOAD_XML'",
    )
    .bind(document_id_hex)
    .fetch_optional(pool)
    .await
    .expect("read the signed XML")
}

/// `(document id, lnd, type, state, shift, signed XML, made offline)`.
type Row = (String, i64, String, String, Option<Vec<u8>>, Vec<u8>, bool);

/// The receipts a Z's payments add up.
const RECEIPTS: &str = "'SELL','RETURN'";
const CLOSING: &str = "'Z_REPORT','SHIFT_CLOSE'";
/// What a Z may be made over beside them: it waits for these too.
const CASH_DOCUMENTS: &str = "'SERVICE_IN','SERVICE_OUT','CASH_ADVANCE_EPZ'";

async fn signed_rows(pool: &SqlitePool, fiscal_number: &str, types: &str) -> Vec<Row> {
    sqlx::query_as(&format!(
        "SELECT lower(hex(d.document_id)), d.lnd, d.doc_type, d.state, d.shift_id, f.content, \
                d.offline_fiscal_no IS NOT NULL \
         FROM fiscal_documents d \
         JOIN document_files f ON f.document_id = d.document_id AND f.kind = 'PAYLOAD_XML' \
         WHERE d.fiscal_number = ? AND d.doc_type IN ({types}) ORDER BY d.lnd"
    ))
    .bind(fiscal_number)
    .fetch_all(pool)
    .await
    .expect("read the signed documents")
}

/// The sums of `receipts` per payment form; a form that moved nothing makes no row.
fn sums<'a>(receipts: impl Iterator<Item = (&'a str, &'a Receipt)>) -> Forms {
    let mut out = Forms::new();
    for (doc_type, r) in receipts {
        // The return's columns stand after the sale's: SMO after SMI, SMOM / SMOP after
        // SMIM / SMIP.
        let is_return = usize::from(doc_type == "RETURN");
        for (form, settled) in &r.forms {
            out.entry(form.clone()).or_default()[is_return] += settled;
        }
        if let Some(form) = &r.rounded_form {
            let up = usize::from(r.rounding > 0);
            out.entry(form.clone()).or_default()[2 + 2 * is_return + up] += r.rounding.abs();
        }
    }
    out.retain(|_, s| *s != [0; 6]);
    out
}

/// The `<M>` rows of a signed Z: `(per form its six sums, the rows as signed)`.
fn z_rows(xml: &[u8]) -> Result<(Forms, Vec<String>), String> {
    let mut forms = Forms::new();
    let mut rows = Vec::new();
    for tag in tags(xml).iter().filter(|t| t.name == "M") {
        let mut s: Sums = [0; 6];
        for (i, name) in SUM_NAMES.iter().enumerate() {
            match tag.kop(name)? {
                Some(0) if i >= 2 => {
                    return Err(format!(
                        "{name} is written although it is zero: <{}>",
                        tag.text
                    ))
                }
                Some(v) => s[i] = v,
                None if i < 2 => return Err(format!("no {name}: <{}>", tag.text)),
                None => {}
            }
        }
        if forms.insert(tag.form(), s).is_some() {
            return Err(format!("two rows of one payment form: <{}>", tag.text));
        }
        rows.push(tag.text.clone());
    }
    Ok((forms, rows))
}

impl Memory {
    /// Is `doc` one of the receipts that carry a rounding?
    pub fn is_rounded(&self, doc: &str) -> bool {
        self.rounded.contains(doc)
    }

    /// The rows of `doc` are what they were at every step before.
    fn unchanged(&mut self, doc: &str, rows: &[String], xml: &[u8]) -> Result<Look, String> {
        let now = (rows.to_vec(), xml.to_vec());
        match self.signed.insert(doc.to_string(), now) {
            None => Ok(Look::New),
            Some((before, _)) if before != rows => Err(format!(
                "its cash line changed after it was signed: {before:?} → {rows:?}"
            )),
            Some((_, bytes)) if bytes != xml => Ok(Look::SignedAgain),
            Some(_) => Ok(Look::AsItWas),
        }
    }

    /// Every signed receipt and every signed Z of the register, after a step.
    pub async fn check(&mut self, pool: &SqlitePool, fiscal_number: &str) -> Result<Seen, String> {
        let mut seen = Seen::default();
        let mut receipts: Vec<(Row, Receipt)> = Vec::new();
        let cash_documents = signed_rows(pool, fiscal_number, CASH_DOCUMENTS).await;
        for row in signed_rows(pool, fiscal_number, RECEIPTS).await {
            let label = format!(
                "P15: fn {fiscal_number} {} lnd {} [{}]",
                row.2, row.1, row.3
            );
            let r = receipt(&row.5).map_err(|e| format!("{label}: {e}"))?;
            let look = self
                .unchanged(&row.0, &r.rows, &row.5)
                .map_err(|e| format!("{label}: {e}"))?;
            if r.rounding != 0 {
                self.rounded.insert(row.0.clone());
                seen.rounded_signed_again += usize::from(look == Look::SignedAgain);
            }
            receipts.push((row, r));
        }
        for z in signed_rows(pool, fiscal_number, CLOSING).await {
            let label = format!("P15: fn {fiscal_number} {} lnd {} [{}]", z.2, z.1, z.3);
            let (forms, rows) = z_rows(&z.5).map_err(|e| format!("{label}: {e}"))?;
            let look = self
                .unchanged(&z.0, &rows, &z.5)
                .map_err(|e| format!("{label}: {e}"))?;
            if look != Look::New {
                continue;
            }
            // What this Z says it was made over (`Z_OVER_UNCONFIRMED_DOCUMENT`: receipts whose
            // outcome is not known). Its word is not enough: each must be, by the rows read here,
            // a receipt or a cash document of the Z's shift, before it, on its way or issued.
            let over: Vec<String> = sqlx::query_scalar(
                "SELECT event_payload_json FROM audit_log \
                 WHERE event_type = 'Z_OVER_UNCONFIRMED_DOCUMENT' \
                   AND json_extract(event_payload_json, '$.z_document_id') = ?",
            )
            .bind(&z.0)
            .fetch_all(pool)
            .await
            .expect("read what the Z was made over");
            let named: BTreeSet<String> = over
                .iter()
                .map(|row| serde_json::from_str::<serde_json::Value>(row).expect("the row's JSON"))
                .flat_map(|row| row["documents"].as_array().cloned().unwrap_or_default())
                .map(|d| d["document_id"].as_str().unwrap_or_default().to_string())
                .collect();
            let counted = |d: &Row| {
                let unconfirmed = ["SENDING", "SENT", "KVT1", "KVT2"].contains(&d.3.as_str());
                d.4 == z.4
                    && d.1 < z.1
                    && (counts(&d.3, d.6) || (unconfirmed && named.contains(&d.0)))
            };
            named
                .iter()
                .find(|id| {
                    !(receipts.iter().map(|(d, _)| d))
                        .chain(&cash_documents)
                        .any(|d| d.0 == **id && counted(d))
                })
                .map_or(Ok(()), |id| {
                    Err(format!(
                        "{label}: made over {id}, which is no unconfirmed receipt of its shift \
                         before it: {over:?}"
                    ))
                })?;
            let own = sums(
                receipts
                    .iter()
                    .filter(|(d, _)| counted(d))
                    .map(|(d, r)| (d.2.as_str(), r)),
            );
            if forms != own {
                return Err(format!(
                    "{label}: per form {SUM_NAMES:?} — signed {forms:?}, its shift's receipts add \
                     up to {own:?}; made over {over:?}"
                ));
            }
            seen.rounded_z += usize::from(own.values().any(|s| s[2..] != [0; 4]));
        }
        Ok(seen)
    }
}

/// What the bytes of a document are beside the last step's.
#[derive(Debug, PartialEq, Eq)]
enum Look {
    New,
    AsItWas,
    /// Other bytes, the same cash line.
    SignedAgain,
}

/// The X's body (`turnover`), asked at this moment: its cash rows equal the sums over the current
/// shift's counted receipts.
pub async fn check_x(
    pool: &SqlitePool,
    fiscal_number: &str,
    turnover: &str,
) -> Result<Sums, String> {
    let turnover: serde_json::Value = serde_json::from_str(turnover).expect("the X's body");
    let shift: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT current_shift_id FROM node_state WHERE fiscal_number = ?")
            .bind(fiscal_number)
            .fetch_one(pool)
            .await
            .expect("read the current shift");
    let mut receipts = Vec::new();
    for row in signed_rows(pool, fiscal_number, RECEIPTS).await {
        if row.4 == shift && counts(&row.3, row.6) {
            let r = receipt(&row.5).map_err(|e| format!("P15: X, lnd {}: {e}", row.1))?;
            receipts.push((row.2, r));
        }
    }
    let cash = |acc: Sums, s: &Sums| std::array::from_fn(|i| acc[i] + s[i]);
    let own = sums(receipts.iter().map(|(t, r)| (t.as_str(), r)))
        .iter()
        .filter(|((class, _), _)| class == "0")
        .fold([0; 6], |acc, (_, s)| cash(acc, s));
    let keys = ["sum_in_kop", "sum_out_kop", "smim", "smip", "smom", "smop"];
    let said = turnover["payments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["type_code"] == "0")
        .map(|p| keys.map(|k| p[k].as_i64().unwrap_or(0)))
        .fold([0; 6], |acc, s| cash(acc, &s));
    if said != own {
        return Err(format!(
            "P15: fn {fiscal_number} X: cash {SUM_NAMES:?} — the report {said:?}, the open shift's \
             receipts add up to {own:?}"
        ));
    }
    Ok(own)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xml(legs: &str, goods: i64) -> Vec<u8> {
        format!(r#"<C T="0">{legs}<E NO="1" SM="{goods}"></E></C>"#).into_bytes()
    }

    #[test]
    fn a_cash_line_is_read_and_its_faults_are_seen() {
        let ok = |legs: &str, goods| receipt(&xml(legs, goods));
        let r = ok(
            r#"<M NM="C" RM="150" SM="24000" SMB="23837" SMP="13" T="0">"#,
            23_837,
        )
        .unwrap();
        assert_eq!(
            (r.goods, r.rounding, r.paid, r.change),
            (23_837, 13, 24_000, 150)
        );
        ok(r#"<M NM="C" SM="5050" SMB="5051" SMM="1" T="0">"#, 5_051).unwrap();
        ok(r#"<M NM="C" SM="5051" T="0">"#, 5_051).unwrap();
        for (legs, goods) in [
            // The rounding's sign turned round; SMB not the goods; both signs; no SMB; zero.
            (r#"<M NM="C" SM="5050" SMB="5051" SMP="1" T="0">"#, 5_051),
            (r#"<M NM="C" SM="5050" SMB="5050" SMM="1" T="0">"#, 5_051),
            (
                r#"<M NM="C" SM="5050" SMB="5051" SMM="2" SMP="1" T="0">"#,
                5_051,
            ),
            (r#"<M NM="C" SM="5050" SMM="1" T="0">"#, 5_051),
            (r#"<M NM="C" SM="5050" SMB="5050" SMP="0" T="0">"#, 5_050),
            // Rounded and not said; change off the goods; a card beside it.
            (r#"<M NM="C" SM="5050" T="0">"#, 5_051),
            (
                r#"<M NM="C" RM="949" SM="6000" SMB="5051" SMM="1" T="0">"#,
                5_051,
            ),
            (
                r#"<M NM="K" SM="50" T="1"><M NM="C" SM="5000" SMB="5051" SMM="1" T="0">"#,
                5_051,
            ),
        ] {
            assert!(ok(legs, goods).is_err(), "{legs}");
        }
        // A card beside the rounded cash: 60.51 of goods, 10.01 by card, 50.60 for 50.50.
        let mixed = r#"<M NM="K" SM="1001" T="1"><M NM="C" SM="5060" SMB="5050" SMP="10" T="0">"#;
        assert_eq!(ok(mixed, 6_051).unwrap().rounding, 10);
        // ... SMB must not be the whole total then.
        let whole = r#"<M NM="K" SM="1001" T="1"><M NM="C" SM="5060" SMB="6051" SMP="10" T="0">"#;
        assert!(ok(whole, 6_051).is_err());
    }

    #[test]
    fn a_z_row_is_the_sum_of_its_receipts() {
        let a = receipt(&xml(
            r#"<M NM="C" SM="5050" SMB="5051" SMM="1" T="0">"#,
            5_051,
        ))
        .unwrap();
        let b = receipt(&xml(r#"<M NM="C" SM="200" SMB="187" SMP="13" T="0">"#, 187)).unwrap();
        let own = sums([("SELL", &a), ("SELL", &b), ("RETURN", &b)].into_iter());
        let z = |m: &str| z_rows(m.as_bytes()).map(|(forms, _)| forms);
        let right = r#"<M NM="C" SMI="5250" SMIM="1" SMIP="13" SMO="200" SMOP="13" T="0">"#;
        assert_eq!(z(right).unwrap(), own);
        let dropped = r#"<M NM="C" SMI="5250" SMIM="1" SMO="200" SMOP="13" T="0">"#;
        assert_ne!(z(dropped).unwrap(), own);
        assert!(z(r#"<M NM="C" SMI="5250" SMIM="0" SMO="0" T="0">"#).is_err());
    }
}
