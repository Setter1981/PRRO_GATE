//! A check as the tax service's `lastChk` gives it back: signed data that opens to a content.
//! `tax_answer` calls a check foreign only when its content was read; one that cannot be opened,
//! under an unknown id, is no answer about anything.

/// The DER an attached CMS has around `content`, and nothing else: all that opening one reads
/// (`prro_crypto::cms::signed_data::extract_econtent`). Short contents only.
pub fn attached_check(content: &[u8]) -> Vec<u8> {
    fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        assert!(body.len() < 0x80, "short form only");
        let mut out = vec![tag, body.len() as u8];
        out.extend_from_slice(body);
        out
    }
    let oid = tlv(0x06, &[0x2A]);
    let encap = tlv(
        0x30,
        &[oid.clone(), tlv(0xA0, &tlv(0x04, content))].concat(),
    );
    let signed = tlv(0x30, &[tlv(0x02, &[1]), tlv(0x31, &[]), encap].concat());
    tlv(0x30, &[oid, tlv(0xA0, &signed)].concat())
}
