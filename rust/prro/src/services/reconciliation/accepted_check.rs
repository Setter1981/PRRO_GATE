//! A person's ruling on a held document is checked with the tax service BEFORE it is stored (bd
//! `PRRO_GATE-frt`, part 2; every ruling — bd `PRRO_GATE-dv7n`). One implementation behind the
//! command line and the maintenance page (`operator_actions::ActionRunner`).
//!
//! `lastChk` is read against the held document ([`tax_answer`]), and [`ask`] answers:
//!
//! | the answer | "accepted" | "not accepted" (all three) |
//! |---|---|---|
//! | our document under the typed number | [`Verdict::MayRule`] | — |
//! | our document | [`Verdict::NotConfirmed`], its number shown | [`Verdict::TaxServiceHoldsIt`] |
//! | what stands before it | `NotConfirmed` | `MayRule`: the ruling is true |
//! | behind | `NotConfirmed` | [`Verdict::AnswerBehind`] |
//! | anything else it names | `NotConfirmed` | `MayRule`, one Warning [`UNPROVEN_EVENT`] row |
//! | none, one that says nothing, a refusal of the question | [`Verdict::Unavailable`] | `Unavailable` |
//!
//! An `Accepted` ruling stored unchecked with a wrong number wedges the register: the drain's
//! replay of the `SENT` document meets `LASTCHK_ID_MISMATCH` (`KVT2_CONFIRM_STRUCTURAL_DRIFT`),
//! every tick errors, the node stays `GOING_ONLINE` with no reservation left to rule on. A false
//! "not accepted" takes a document the tax service holds out of the chain. A refused ruling
//! changes nothing; `NotConfirmed` and `TaxServiceHoldsIt` leave one Warning row, the others none.
//!
//! The caller asks under the register's write lease and OUTSIDE any write transaction (invariant
//! #1), before the ruling's own transaction, which itself checks again that the document is still
//! held (`delivery_reservation::complete_operator_pending`). A MAC reseed is not a ruling on a
//! document and is not asked about.

use sqlx::SqlitePool;

use super::held_resolution::held_subject;
use super::tax_answer::{self, Asked, Reading, Subject};
use super::tax_answer_rows::read_and_record;
use crate::db::models::enums::Severity;
use crate::db::models::ids::DocumentId;
use crate::db::repositories::audit_log;
use crate::db::repositories::delivery_reservation::{
    OperatorResolution, ReservationId, RESTING_HOLD_FROM_WHERE,
};
use crate::services::write_path::types::hex_encode_lower as hex_lower;
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::CheckSignBlob;

/// The Warning row of an "accepted" ruling the tax service did not confirm (entity: the
/// reservation, as for the two below).
pub const NOT_CONFIRMED_EVENT: &str = "ACCEPTED_RULING_NOT_CONFIRMED";
/// The Warning row of a "not accepted" ruling on a document the tax service holds.
pub const TAX_SERVICE_HOLDS_IT_EVENT: &str = "NOT_ACCEPTED_BUT_TAX_SERVICE_HOLDS_IT";
/// The Warning row of a "not accepted" ruling the answer neither proves nor disproves; the ruling
/// goes on.
pub const UNPROVEN_EVENT: &str = "NOT_ACCEPTED_RULING_UNPROVEN";

/// The held document a ruling is about.
#[derive(Debug, Clone)]
pub struct HeldDocument {
    reservation_id: ReservationId,
    document_id: DocumentId,
    lnd: i64,
    doc_type: String,
    unsigned_xml_sha256: [u8; 32],
    previous_hash: Option<Vec<u8>>,
}

/// What the tax service's answer means for the ruling (module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    MayRule,
    /// `shown` — its latest document for the register, when it named one.
    NotConfirmed {
        shown: Option<String>,
    },
    /// `number` — the number it holds the document under, when it named one.
    TaxServiceHoldsIt {
        number: Option<String>,
    },
    AnswerBehind {
        shown: Option<String>,
    },
    Unavailable {
        reason: String,
    },
}

/// The document `reservation_id` holds on this register; `None` — it rests in no hold (or has no
/// content hash to be asked about): there is nothing to ask, the ruling's own transaction judges.
pub async fn held_document(
    pool: &SqlitePool,
    fiscal_number: &str,
    reservation_id: ReservationId,
) -> sqlx::Result<Option<HeldDocument>> {
    #[allow(clippy::type_complexity)]
    let row: Option<(Vec<u8>, i64, String, Option<Vec<u8>>, Option<Vec<u8>>)> =
        sqlx::query_as(&format!(
            "SELECT fd.document_id, fd.lnd, fd.doc_type, fd.unsigned_xml_sha256, fd.previous_hash \
             {RESTING_HOLD_FROM_WHERE} AND dr.reservation_id = ? AND dr.fiscal_number = ?"
        ))
        .bind(&reservation_id[..])
        .bind(fiscal_number)
        .fetch_optional(pool)
        .await?;
    let Some((document_id, lnd, doc_type, Some(unsigned), previous_hash)) = row else {
        return Ok(None);
    };
    let decode = |what: &str| sqlx::Error::Decode(what.to_string().into());
    Ok(Some(HeldDocument {
        reservation_id,
        document_id: DocumentId::from_bytes(
            <[u8; 16]>::try_from(document_id.as_slice())
                .map_err(|_| decode("document_id is not 16 bytes"))?,
        ),
        lnd,
        doc_type,
        unsigned_xml_sha256: <[u8; 32]>::try_from(unsigned.as_slice())
            .map_err(|_| decode("unsigned_xml_sha256 is not 32 bytes"))?,
        previous_hash,
    }))
}

/// Ask the tax service about `held` and judge `resolution` by its answer (module docs). The wire
/// call is outside any transaction; the only write is a Warning row.
pub async fn ask(
    pool: &SqlitePool,
    dps: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    fiscal_number: &str,
    held: &HeldDocument,
    resolution: &OperatorResolution,
    actor: Option<&str>,
) -> sqlx::Result<Verdict> {
    let typed = match resolution {
        OperatorResolution::Accepted {
            fiscal_number: typed,
        } => Some(typed.as_str()),
        _ => None,
    };
    let subject: Subject = held_subject(
        held.lnd,
        typed.map(str::to_string),
        held.unsigned_xml_sha256,
        held.previous_hash.clone(),
    )?;
    let asked = tax_answer::ask_in_words(dps, fn_sign).await;
    let reading = read_and_record(pool, fiscal_number, "ruling", &subject, &asked).await?;
    let (verdict, event) = judge(typed, reading, &asked);
    if let Some(event) = event {
        let reservation_hex = hex_lower(&held.reservation_id);
        let mut payload = serde_json::json!({
            "fiscal_number": fiscal_number,
            "reservation_id": reservation_hex,
            "document_id": hex_lower(held.document_id.as_bytes()),
            "lnd": held.lnd,
            "doc_type": held.doc_type,
            "reading": format!("{reading:?}"),
            "tax_service_last": asked.shown_id(),
        });
        if let Some(typed) = typed {
            payload["typed_fiscal_number"] = typed.into();
        }
        audit_log::append(
            pool,
            "delivery_reservation",
            &reservation_hex,
            event,
            Severity::Warning,
            actor,
            Some(&payload.to_string()),
        )
        .await?;
    }
    Ok(verdict)
}

/// The table of the module docs: the verdict and the row it leaves. `typed` — the number of an
/// "accepted" ruling, `None` — "not accepted".
fn judge(
    typed: Option<&str>,
    reading: Reading,
    asked: &Asked,
) -> (Verdict, Option<&'static str>) {
    let shown = asked.shown_id().map(str::to_string);
    if reading.is_no_answer() || matches!(reading, Reading::Refused { .. }) {
        let reason = asked.reason();
        return (Verdict::Unavailable { reason }, None);
    }
    if let Some(typed) = typed {
        return if reading == Reading::This && shown.as_deref() == Some(typed) {
            (Verdict::MayRule, None)
        } else {
            (Verdict::NotConfirmed { shown }, Some(NOT_CONFIRMED_EVENT))
        };
    }
    match reading {
        Reading::This => (
            Verdict::TaxServiceHoldsIt { number: shown },
            Some(TAX_SERVICE_HOLDS_IT_EVENT),
        ),
        Reading::Predecessor
        | Reading::Empty {
            nothing_before: true,
        } => (Verdict::MayRule, None),
        behind if behind.is_behind() => (Verdict::AnswerBehind { shown }, None),
        _ => (Verdict::MayRule, Some(UNPROVEN_EVENT)),
    }
}
