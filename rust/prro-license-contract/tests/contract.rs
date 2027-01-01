//! The licence contract. Every key is made here, in memory, and thrown away.

use chrono::{DateTime, Duration, Utc};
use prro_license_contract::*;
use prro_release_trust::{generate_key_pair, sign_manifest, to_hex};
use serde_json::{json, Value};

const NOW: &str = "2027-03-10T12:00:00Z";

fn t(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

struct Key {
    pkcs8: Vec<u8>,
    public: [u8; 32],
}

fn key() -> Key {
    let (pkcs8, public) = generate_key_pair().unwrap();
    Key { pkcs8, public }
}

fn sign(key: &Key, text: &str) -> String {
    sign_manifest(&key.pkcs8, text.as_bytes()).unwrap()
}

/// A root, an issuing key, and the two texts as values to change before signing.
struct Chain {
    root: Key,
    issuing: Key,
    delegation: Value,
    licence: Value,
}

fn chain() -> Chain {
    let (root, issuing) = (key(), key());
    let delegation = json!({
        "schema": 1,
        "purpose": "licence",
        "issuing_key": to_hex(&issuing.public),
        "valid_from": "2027-01-01T00:00:00Z",
        "valid_to": "2027-12-31T00:00:00Z",
    });
    let licence = json!({
        "schema": 1,
        "serial": 7,
        "kind": "paid",
        "fiscal_number": "4000000001",
        "tax_number": "12345678",
        "dealer": "",
        "valid_from": "2027-03-01T00:00:00Z",
        "valid_to": "2027-04-04T21:00:00Z",
        "issued_at": "2027-03-01T00:00:00Z",
        "features": ["something_new"],
    });
    Chain {
        root,
        issuing,
        delegation,
        licence,
    }
}

impl Chain {
    fn signed(&self) -> SignedLicence {
        let (licence, delegation) = (self.licence.to_string(), self.delegation.to_string());
        SignedLicence {
            signature: sign(&self.issuing, &licence),
            delegation_signature: sign(&self.root, &delegation),
            licence,
            delegation,
        }
    }

    fn verify(&self, signed: &SignedLicence) -> Result<Licence, Refusal> {
        verify(signed, &[self.root.public], t(NOW))
    }
}

/// The name of a refusal without its words (serde's own wording is not the contract).
fn name(r: &Result<Licence, Refusal>) -> String {
    match r {
        Ok(_) => "accepted".into(),
        Err(e) => {
            let s = format!("{e:?}");
            s.split('(').next().unwrap().to_string()
        }
    }
}

type Change = Box<dyn Fn(&mut Chain)>;
type Spoil = Box<dyn Fn(&mut SignedLicence)>;

/// One field changed and everything signed again by the right keys.
fn resigned(change: impl Fn(&mut Chain) + 'static) -> (Change, Spoil) {
    (Box::new(change), Box::new(|_| {}))
}

/// Everything signed, and one thing changed after that.
fn spoiled(spoil: impl Fn(&mut SignedLicence) + 'static) -> (Change, Spoil) {
    (Box::new(|_| {}), Box::new(spoil))
}

/// Every refusal of [`verify`], each reached by one changed byte or field, and the accepted
/// cases beside them. All rows are run, and every wrong one is named.
#[test]
fn the_verify_table() {
    let rows: Vec<(&str, (Change, Spoil), &str)> = vec![
        ("as issued", resigned(|_| {}), "accepted"),
        (
            "the delegation signed by a key that is no root",
            spoiled(|s| s.delegation_signature = sign(&key(), &s.delegation)),
            "DelegationNotSignedByRoot",
        ),
        (
            "one byte of the delegation changed",
            spoiled(|s| s.delegation = s.delegation.replace("2027-12-31", "2028-12-31")),
            "DelegationNotSignedByRoot",
        ),
        (
            "the delegation's signature is no signature",
            spoiled(|s| s.delegation_signature = "ed25519 00".into()),
            "DelegationNotSignedByRoot",
        ),
        (
            "a delegation for another purpose",
            resigned(|c| c.delegation["purpose"] = json!("release")),
            "DelegationPurpose",
        ),
        (
            "a delegation of another schema",
            resigned(|c| c.delegation["schema"] = json!(2)),
            "DelegationSchema",
        ),
        (
            "a delegation without its end",
            resigned(|c| {
                c.delegation.as_object_mut().unwrap().remove("valid_to");
            }),
            "DelegationUnreadable",
        ),
        (
            "a delegation whose issuing key is no key",
            resigned(|c| c.delegation["issuing_key"] = json!("abcd")),
            "DelegationUnreadable",
        ),
        (
            "the licence signed by another key",
            spoiled(|s| s.signature = sign(&key(), &s.licence)),
            "LicenceNotSignedByIssuingKey",
        ),
        (
            "one byte of the licence changed",
            spoiled(|s| s.licence = s.licence.replace("4000000001", "4000000002")),
            "LicenceNotSignedByIssuingKey",
        ),
        (
            "issued a second before the delegation begins",
            resigned(|c| c.licence["issued_at"] = json!("2026-12-31T23:59:59Z")),
            "IssuedOutsideDelegation",
        ),
        (
            "issued as the delegation begins",
            resigned(|c| c.licence["issued_at"] = json!("2027-01-01T00:00:00Z")),
            "accepted",
        ),
        (
            "issued a second after the delegation ends",
            resigned(|c| c.licence["issued_at"] = json!("2027-12-31T00:00:01Z")),
            "IssuedOutsideDelegation",
        ),
        (
            "it ends with the delegation",
            resigned(|c| c.licence["valid_to"] = json!("2027-12-31T00:00:00Z")),
            "accepted",
        ),
        (
            "it ends a second after the delegation",
            resigned(|c| c.licence["valid_to"] = json!("2027-12-31T00:00:01Z")),
            "OutlivesDelegation",
        ),
        (
            "a licence of another schema",
            resigned(|c| c.licence["schema"] = json!(2)),
            "LicenceSchema",
        ),
        (
            "a licence without a serial",
            resigned(|c| {
                c.licence.as_object_mut().unwrap().remove("serial");
            }),
            "LicenceUnreadable",
        ),
        (
            "a fiscal number of nine digits",
            resigned(|c| c.licence["fiscal_number"] = json!("400000001")),
            "LicenceUnreadable",
        ),
        (
            "a time that is not UTC",
            resigned(|c| c.licence["valid_to"] = json!("2027-04-04T23:00:00+02:00")),
            "LicenceUnreadable",
        ),
        (
            "it ends a second before it begins",
            resigned(|c| c.licence["valid_from"] = json!("2027-04-04T21:00:01Z")),
            "TermBackwards",
        ),
        (
            "it ends as it begins",
            resigned(|c| c.licence["valid_from"] = json!("2027-04-04T21:00:00Z")),
            "accepted",
        ),
        (
            "a kind and a field of a newer server",
            resigned(|c| {
                c.licence["kind"] = json!("gift");
                c.licence["colour"] = json!("green");
            }),
            "accepted",
        ),
    ];
    let mut wrong = Vec::new();
    for (what, (change, spoil), want) in &rows {
        let mut c = chain();
        change(&mut c);
        let mut signed = c.signed();
        spoil(&mut signed);
        let got = name(&c.verify(&signed));
        if got != *want {
            wrong.push(format!("{what}: {got}, want {want}"));
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
}

#[test]
fn an_empty_root_list_verifies_nothing() {
    let c = chain();
    assert_eq!(
        verify(&c.signed(), &[], t(NOW)),
        Err(Refusal::NoRootKey),
        "the list compiled in today"
    );
    // Any one root of several is enough.
    assert!(verify(&c.signed(), &[key().public, c.root.public], t(NOW)).is_ok());
}

/// The same values in other white space are another text: it does not verify.
#[test]
fn a_licence_serialised_again_does_not_verify() {
    let c = chain();
    let mut signed = c.signed();
    let again: Value = serde_json::from_str(&signed.licence).unwrap();
    signed.licence = serde_json::to_string_pretty(&again).unwrap();
    assert_eq!(
        serde_json::from_str::<Licence>(&signed.licence).unwrap(),
        serde_json::from_str::<Licence>(&c.signed().licence).unwrap(),
        "the same licence by its values"
    );
    assert_eq!(
        c.verify(&signed),
        Err(Refusal::LicenceNotSignedByIssuingKey)
    );
}

/// What is carried arrives byte for byte, through the answer's own JSON.
#[test]
fn a_licence_survives_the_answer_byte_for_byte() {
    let c = chain();
    let signed = c.signed();
    let text = serde_json::to_string(&signed).unwrap();
    let back: SignedLicence = serde_json::from_str(&text).unwrap();
    assert_eq!(back, signed);
    let l = c.verify(&back).unwrap();
    assert_eq!(
        (l.serial, l.kind, l.fiscal_number.as_str()),
        (7, LicenceKind::Paid, "4000000001")
    );
}

/// A lapsed licence is genuine, and not in force; `verify` does not look at the clock.
#[test]
fn in_force_is_another_question() {
    let c = chain();
    let signed = c.signed();
    let much_later = t("2031-01-01T00:00:00Z");
    let l = verify(&signed, &[c.root.public], much_later).unwrap();
    assert!(!in_force(&l, much_later));
    let second = Duration::seconds(1);
    for (at, want) in [
        (l.valid_from - second, false),
        (l.valid_from, true),
        (l.valid_to, true),
        (l.valid_to + second, false),
    ] {
        assert_eq!(in_force(&l, at), want, "{at}");
    }
}

// ------------------------------------------------------------- the check

fn request() -> Value {
    json!({
        "schema": 1,
        "install_id": "0123456789abcdef",
        "gateway_version": "0.2.6",
        "registers": [
            {"fiscal_number": "4000000001", "tax_number": "12345678", "production": true,
             "dealer_named": "87654321"},
            {"fiscal_number": "4000000002", "tax_number": "12345678", "production": false}
        ]
    })
}

#[test]
fn an_unknown_field_of_a_request_is_refused() {
    let r: CheckRequest = serde_json::from_value(request()).unwrap();
    assert_eq!(r.registers[0].dealer_named.as_deref(), Some("87654321"));
    assert_eq!(r.registers[1].dealer_named, None);
    assert_eq!(serde_json::to_value(&r).unwrap(), request());
    let mut top = request();
    top["colour"] = json!("green");
    assert!(serde_json::from_value::<CheckRequest>(top).is_err());
    let mut inner = request();
    inner["registers"][0]["colour"] = json!("green");
    assert!(serde_json::from_value::<CheckRequest>(inner).is_err());
}

#[test]
fn an_answer_of_a_newer_server_is_read() {
    let a: CheckAnswer = serde_json::from_value(json!({
        "schema": 1,
        "server_time": "2027-03-10T12:00:00Z",
        "colour": "green",
        "registers": [{
            "fiscal_number": "4000000001",
            "state": "suspended_by_the_moon",
            "paid_until": "2027-04-01",
            "trial_until": "2027-03-15T10:00:00Z",
            "dealer": {"edrpou": "87654321", "state": "promoted", "colour": "green"},
            "colour": "green"
        }]
    }))
    .unwrap();
    let r = &a.registers[0];
    assert_eq!(r.state, RegisterState::Unknown);
    assert_eq!(r.licence, None);
    assert_eq!(r.paid_until.unwrap().to_string(), "2027-04-01");
    assert_eq!(r.trial_until, Some(t("2027-03-15T10:00:00Z")));
    assert_eq!(r.dealer.as_ref().unwrap().state, AttachmentState::Unknown);
}

/// The words on the wire, pinned.
#[test]
fn the_states_words_and_the_limits() {
    let word = |v: Value| v.as_str().unwrap().to_string();
    let states = [
        RegisterState::Licensed,
        RegisterState::Trial,
        RegisterState::None,
        RegisterState::NotNeeded,
    ]
    .map(|s| word(serde_json::to_value(s).unwrap()));
    assert_eq!(states, ["licensed", "trial", "none", "not_needed"]);
    let dealers = [
        AttachmentState::Requested,
        AttachmentState::Confirmed,
        AttachmentState::Refused,
        AttachmentState::ChangeRequested,
    ]
    .map(|s| word(serde_json::to_value(s).unwrap()));
    assert_eq!(
        dealers,
        ["requested", "confirmed", "refused", "change_requested"]
    );
    let kinds = [LicenceKind::Trial, LicenceKind::Paid, LicenceKind::Benefit]
        .map(|k| word(serde_json::to_value(k).unwrap()));
    assert_eq!(kinds, ["trial", "paid", "benefit"]);
    assert_eq!(CHECK_PATH, "/license/v1/check");
    assert_eq!((MAX_REGISTERS, MAX_BODY_BYTES), (64, 65536));
    assert!(is_fiscal_number("4000000001"));
    for bad in [
        "",
        "400000000",
        "40000000011",
        "400000000a",
        "４000000001",
        " 400000001",
    ] {
        assert!(!is_fiscal_number(bad), "{bad:?}");
    }
}
