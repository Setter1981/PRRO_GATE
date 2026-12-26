//! A person's ruling on a held document is checked with the tax service BEFORE it is stored (bd
//! `PRRO_GATE-frt`, part 2; every ruling — bd `PRRO_GATE-dv7n`). One implementation behind the
//! command line and the maintenance page (`operator_actions::ActionRunner`).
//!
//! `lastChk` is read against the held document ([`tax_answer`]), and [`ask`] answers:
//!
//! | the answer | "accepted" | "not accepted" (all three) |
//! |---|---|---|
//! | our document's content under the typed number | [`Verdict::MayRule`] | — |
//! | our document | [`Verdict::NotConfirmed`], its number shown | [`Verdict::TaxServiceHoldsIt`] |
//! | our later document, signed on top of it ([`chains_through`]) | `NotConfirmed` | `TaxServiceHoldsIt` |
//! | what stands before it | `NotConfirmed` | `MayRule`: the ruling is true |
//! | behind | `NotConfirmed` | [`Verdict::AnswerBehind`] |
//! | anything else it names | `NotConfirmed` | `MayRule`, one Warning [`UNPROVEN_EVENT`] row |
//! | the question refused with a definite code | `NotConfirmed` | the same, the row naming the code |
//! | a check that cannot be opened | [`Verdict::Unavailable`], whatever its number | by its number |
//! | none, or one that says nothing | `Unavailable` | `Unavailable` |
//!
//! A refused question is an answer: a register taken off the tax service's books is refused every
//! question for good, and a document held on it could never be ruled on otherwise.
//!
//! **"Accepted" is confirmed by the CONTENT alone** ([`tax_answer`]'s "content first"): the check
//! opens, and what was signed in it is the held document. The typed number is the person's word, not
//! the ledger's: another program's check under that very number is not our document
//! (`TAX_ANSWER_ID_CONTENT_DISAGREE` says so), and one that does not open proves nothing — as for the
//! held resolver.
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

use super::tax_answer::{self, Asked, Content, Raw, Reading, Subject, Why};
use super::tax_answer_rows::{read_and_record, record_typed_number_disagrees, About};
use crate::db::models::enums::Severity;
use crate::db::models::ids::DocumentId;
use crate::db::repositories::audit_log;
use crate::db::repositories::delivery_reservation::{
    OperatorResolution, ReservationId, RESTING_HOLD_FROM_WHERE,
};
use crate::db::types::DbDocumentId;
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
}

/// What the tax service's answer means for the ruling (module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    MayRule,
    /// `shown` — its latest document for the register, when it named one; `reading` — what the
    /// answer said of the held document.
    NotConfirmed {
        shown: Option<String>,
        reading: Reading,
    },
    /// `number` — the number it holds the document under, when it named one. `later` — its latest
    /// check is not the document but the register's later one with this `lnd`, chained through it:
    /// then the number shown is the later one's, and `number` is `None`.
    TaxServiceHoldsIt {
        number: Option<String>,
        later: Option<i64>,
    },
    AnswerBehind {
        shown: Option<String>,
        reading: Reading,
    },
    Unavailable {
        reason: String,
        reading: Reading,
    },
}

/// The document `reservation_id` holds on this register; `None` — it rests in no hold (or has no
/// content hash to be asked about): there is nothing to ask, the ruling's own transaction judges.
pub async fn held_document(
    pool: &SqlitePool,
    fiscal_number: &str,
    reservation_id: ReservationId,
) -> sqlx::Result<Option<HeldDocument>> {
    let row: Option<(DbDocumentId, i64, String)> = sqlx::query_as(&format!(
        "SELECT fd.document_id, fd.lnd, fd.doc_type \
         {RESTING_HOLD_FROM_WHERE} AND dr.reservation_id = ? AND dr.fiscal_number = ? \
           AND fd.unsigned_xml_sha256 IS NOT NULL"
    ))
    .bind(&reservation_id[..])
    .bind(fiscal_number)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(document_id, lnd, doc_type)| HeldDocument {
        reservation_id,
        document_id: document_id.0,
        lnd,
        doc_type,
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
    // Read as the ledger has it: the typed number is only what the person says.
    let subject = Subject::of_document(pool, held.document_id).await?;
    let asked = tax_answer::ask_whole(dps, fn_sign).await;
    let about = About::nobody_waits(fiscal_number, "ruling");
    let told = read_and_record(pool, &about, &subject, &asked).await?;
    let (reading, (verdict, event)) = match typed {
        Some(typed) => {
            let shows = shows(&asked, &subject);
            if shows == Shows::AnotherContent && asked.shown_id() == Some(typed) {
                let subject = subject.under_the_number(typed);
                record_typed_number_disagrees(pool, &about, &subject, &asked, told).await;
            }
            let reading = by_the_content(shows, told.reading);
            (reading, judge_accepted(typed, shows, reading, &asked))
        }
        None => {
            let judged = match told.reading {
                Reading::OwnLater { lnd, .. }
                    if chains_through(pool, fiscal_number, lnd, held.lnd).await? =>
                {
                    let holds = Verdict::TaxServiceHoldsIt {
                        number: None,
                        later: Some(lnd),
                    };
                    (holds, Some(TAX_SERVICE_HOLDS_IT_EVENT))
                }
                reading => judge_not_accepted(reading, &asked),
            };
            (told.reading, judged)
        }
    };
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
        if let Reading::Refused { code } = reading {
            payload["code"] = code.into();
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

/// Is the document `later` signed on top of the document `held` — does the ledger's `previous_hash`,
/// followed from `later` back, reach it? The tax service checks the chain of what it takes, so when
/// it holds the one it holds the other. One pass over the documents between them, newest first: a
/// chain goes only back, so it is bounded by them. A chain that passes through something that is not a
/// document (a code request) is not followed: the ledger does not record what that was built on.
async fn chains_through(
    pool: &SqlitePool,
    fiscal_number: &str,
    later: i64,
    held: i64,
) -> sqlx::Result<bool> {
    // ordering-justified: `ux_fd_fn_lnd(fiscal_number, lnd)` is UNIQUE and this query is scoped to
    // one fiscal number, so `lnd` alone is a total order.
    let links: Vec<(i64, Vec<u8>, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT lnd, unsigned_xml_sha256, previous_hash FROM fiscal_documents \
          WHERE fiscal_number = ? AND lnd BETWEEN ? AND ? AND unsigned_xml_sha256 IS NOT NULL \
          ORDER BY lnd DESC",
    )
    .bind(fiscal_number)
    .bind(held)
    .bind(later)
    .fetch_all(pool)
    .await?;
    let mut links = links.into_iter();
    let Some((_, _, mut wanted)) = links.next().filter(|(lnd, _, _)| *lnd == later) else {
        return Ok(false);
    };
    for (lnd, own, previous) in links {
        if wanted.as_ref() == Some(&own) {
            if lnd == held {
                return Ok(true);
            }
            wanted = previous;
        }
    }
    Ok(false)
}

/// What the check that came back carries, against the held document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shows {
    ItsContent,
    AnotherContent,
    Unopenable,
    /// No check came back.
    NoCheck,
}

fn shows(asked: &Asked, subject: &Subject) -> Shows {
    let Raw::Check { content, .. } = &asked.raw else {
        return Shows::NoCheck;
    };
    match (content, subject) {
        (Content::Unopenable, _) => Shows::Unopenable,
        (
            Content::Opened {
                unsigned_xml_sha256: shown,
            },
            Subject::Document {
                unsigned_xml_sha256: own,
                ..
            },
        ) if shown == own => Shows::ItsContent,
        _ => Shows::AnotherContent,
    }
}

/// `reading` without what the check's number alone said: for an "accepted" ruling a number proves
/// nothing.
fn by_the_content(shows: Shows, reading: Reading) -> Reading {
    match shows {
        Shows::Unopenable => Reading::SaysNothing(Why::Unopenable),
        Shows::AnotherContent if reading == Reading::This => Reading::Foreign,
        _ => reading,
    }
}

/// The "accepted" column of the module docs' table: the verdict and the row it leaves.
fn judge_accepted(
    typed: &str,
    shows: Shows,
    reading: Reading,
    asked: &Asked,
) -> (Verdict, Option<&'static str>) {
    if reading.is_no_answer() {
        let reason = asked.reason();
        return (Verdict::Unavailable { reason, reading }, None);
    }
    if shows == Shows::ItsContent && asked.shown_id() == Some(typed) {
        return (Verdict::MayRule, None);
    }
    let shown = asked.shown_id().map(str::to_string);
    let refused = Verdict::NotConfirmed { shown, reading };
    (refused, Some(NOT_CONFIRMED_EVENT))
}

/// The "not accepted" column: the verdict and the row it leaves.
fn judge_not_accepted(reading: Reading, asked: &Asked) -> (Verdict, Option<&'static str>) {
    let shown = asked.shown_id().map(str::to_string);
    if reading.is_no_answer() {
        let reason = asked.reason();
        return (Verdict::Unavailable { reason, reading }, None);
    }
    match reading {
        Reading::This => (
            Verdict::TaxServiceHoldsIt {
                number: shown,
                later: None,
            },
            Some(TAX_SERVICE_HOLDS_IT_EVENT),
        ),
        Reading::Predecessor
        | Reading::Empty {
            nothing_before: true,
        } => (Verdict::MayRule, None),
        behind if behind.is_behind() => (Verdict::AnswerBehind { shown, reading }, None),
        _ => (Verdict::MayRule, Some(UNPROVEN_EVENT)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A held document that has a number of its own in the ledger: the number alone is not the
    /// document, for an "accepted" ruling.
    #[test]
    fn a_number_alone_is_no_reading_of_an_accepted_ruling() {
        let unopenable = Reading::SaysNothing(Why::Unopenable);
        let older = Reading::OwnBehind { lnd: 3 };
        for (shows, reading, read_as) in [
            (Shows::ItsContent, Reading::This, Reading::This),
            (Shows::AnotherContent, Reading::This, Reading::Foreign),
            (Shows::AnotherContent, older, older),
            (Shows::Unopenable, Reading::This, unopenable),
            (Shows::Unopenable, older, unopenable),
            (Shows::NoCheck, Reading::NoAnswer, Reading::NoAnswer),
        ] {
            assert_eq!(by_the_content(shows, reading), read_as, "{shows:?}");
        }
    }
}
