//! The signed texts and the one function that verifies them.

use chrono::{DateTime, Utc};
use prro_release_trust::{from_hex, signature_verifies};
use serde::{Deserialize, Serialize};

use crate::check::is_fiscal_number;

pub const LICENCE_SCHEMA: u32 = 1;
pub const DELEGATION_SCHEMA: u32 = 1;
/// The only [`Delegation::purpose`] a licence is believed under: a root key may sign other texts
/// for other purposes.
pub const PURPOSE_LICENCE: &str = "licence";

/// What a register may do, until when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Licence {
    pub schema: u32,
    /// Strictly increasing over everything the server ever issued: of two licences of one
    /// register the one with the higher serial is the newer.
    pub serial: u64,
    pub kind: LicenceKind,
    pub fiscal_number: String,
    /// The client's.
    pub tax_number: String,
    /// The confirmed dealer's EDRPOU, or empty.
    #[serde(default)]
    pub dealer: String,
    #[serde(with = "crate::utc")]
    pub valid_from: DateTime<Utc>,
    /// The last moment it is in force.
    #[serde(with = "crate::utc")]
    pub valid_to: DateTime<Utc>,
    #[serde(with = "crate::utc")]
    pub issued_at: DateTime<Utc>,
    /// Reserved; a reader ignores the ones it does not know.
    #[serde(default)]
    pub features: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LicenceKind {
    Trial,
    Paid,
    Benefit,
    /// A kind a newer server knows. It licenses like any other.
    #[serde(other)]
    Unknown,
}

/// "This issuing key may issue licences in this term", signed by a root key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delegation {
    pub schema: u32,
    pub purpose: String,
    /// The issuing public key (raw Ed25519), 64 hex digits.
    pub issuing_key: String,
    #[serde(with = "crate::utc")]
    pub valid_from: DateTime<Utc>,
    #[serde(with = "crate::utc")]
    pub valid_to: DateTime<Utc>,
}

/// What travels and what is stored: both texts exactly as signed, and their signatures
/// (`ed25519 <128 hex digits>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedLicence {
    /// A [`Licence`], as the exact text.
    pub licence: String,
    /// The issuing key's signature over `licence`.
    pub signature: String,
    /// A [`Delegation`], as the exact text.
    pub delegation: String,
    /// A root key's signature over `delegation`.
    pub delegation_signature: String,
}

/// Why a licence is not genuine.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("this program knows no licence root key")]
    NoRootKey,
    #[error("the delegation is not signed by a licence root key")]
    DelegationNotSignedByRoot,
    #[error("the delegation cannot be read: {0}")]
    DelegationUnreadable(String),
    #[error("the delegation's schema is {0}, this program knows {DELEGATION_SCHEMA}")]
    DelegationSchema(u32),
    #[error("the delegation is for {0:?}, not for licences")]
    DelegationPurpose(String),
    #[error("the licence is not signed by the delegated issuing key")]
    LicenceNotSignedByIssuingKey,
    #[error("the licence cannot be read: {0}")]
    LicenceUnreadable(String),
    #[error("the licence's schema is {0}, this program knows {LICENCE_SCHEMA}")]
    LicenceSchema(u32),
    #[error("the licence was issued outside the delegation's term")]
    IssuedOutsideDelegation,
    #[error("the licence ends after the delegation does")]
    OutlivesDelegation,
    #[error("the licence ends before it begins")]
    TermBackwards,
}

/// Only the schema: a text of another schema may have other fields, and is refused for the schema.
#[derive(Deserialize)]
struct SchemaOnly {
    schema: u32,
}

/// Is the delegation genuine: signed by one of `roots`, readable, for licences. Its term is
/// returned, not judged. ([`verify`] uses it; the server uses it to accept a delegation.)
pub fn verify_delegation(
    text: &str,
    signature: &str,
    roots: &[[u8; 32]],
) -> Result<(Delegation, [u8; 32]), Refusal> {
    if roots.is_empty() {
        return Err(Refusal::NoRootKey);
    }
    if !roots
        .iter()
        .any(|root| signature_verifies(root, text.as_bytes(), signature))
    {
        return Err(Refusal::DelegationNotSignedByRoot);
    }
    let unreadable = |e: serde_json::Error| Refusal::DelegationUnreadable(e.to_string());
    let SchemaOnly { schema } = serde_json::from_str(text).map_err(unreadable)?;
    if schema != DELEGATION_SCHEMA {
        return Err(Refusal::DelegationSchema(schema));
    }
    let d: Delegation = serde_json::from_str(text).map_err(unreadable)?;
    if d.purpose != PURPOSE_LICENCE {
        return Err(Refusal::DelegationPurpose(d.purpose));
    }
    let key = from_hex::<32>(&d.issuing_key).ok_or_else(|| {
        Refusal::DelegationUnreadable("issuing_key is not 64 hex digits".to_string())
    })?;
    Ok((d, key))
}

/// Is the licence genuine? The chain is checked from the root down, each text's signature over
/// its exact bytes BEFORE the text is parsed.
///
/// `_now` is part of the agreed signature and no check reads it: a genuine licence stays genuine
/// whatever a PC's clock says. Whether it is in force is [`in_force`]'s answer.
pub fn verify(
    signed: &SignedLicence,
    roots: &[[u8; 32]],
    _now: DateTime<Utc>,
) -> Result<Licence, Refusal> {
    let (delegation, issuing_key) =
        verify_delegation(&signed.delegation, &signed.delegation_signature, roots)?;
    if !signature_verifies(&issuing_key, signed.licence.as_bytes(), &signed.signature) {
        return Err(Refusal::LicenceNotSignedByIssuingKey);
    }
    let unreadable = |e: serde_json::Error| Refusal::LicenceUnreadable(e.to_string());
    let SchemaOnly { schema } = serde_json::from_str(&signed.licence).map_err(unreadable)?;
    if schema != LICENCE_SCHEMA {
        return Err(Refusal::LicenceSchema(schema));
    }
    let licence: Licence = serde_json::from_str(&signed.licence).map_err(unreadable)?;
    if !is_fiscal_number(&licence.fiscal_number) {
        return Err(Refusal::LicenceUnreadable(
            "fiscal_number is not 10 digits".to_string(),
        ));
    }
    if licence.issued_at < delegation.valid_from || licence.issued_at > delegation.valid_to {
        return Err(Refusal::IssuedOutsideDelegation);
    }
    // A taken server cannot issue beyond the delegation's end.
    if licence.valid_to > delegation.valid_to {
        return Err(Refusal::OutlivesDelegation);
    }
    if licence.valid_from > licence.valid_to {
        return Err(Refusal::TermBackwards);
    }
    Ok(licence)
}

/// Is a (genuine) licence in force at `now`? Both ends of its term belong to it.
pub fn in_force(licence: &Licence, now: DateTime<Utc>) -> bool {
    licence.valid_from <= now && now <= licence.valid_to
}
