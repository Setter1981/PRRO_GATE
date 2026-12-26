//! The signed data of a check that is not this gateway's: a real ATTACHED CMS around a content of its
//! own (the signature value stubbed, the committed test certificate). A check that does not open says
//! nothing about what the tax service holds (`tax_answer::Why::Unopenable`), so a test of "a check
//! that is not ours" needs one that opens.
#![allow(dead_code)]

const CERT_DER: &[u8] = include_bytes!("../fixtures/SELF_SIGNED_ENC_6929.cer");

struct StubRawSigner;
impl prro_crypto::cms::RawSigner for StubRawSigner {
    fn sign_digest(&self, _digest: &[u8]) -> Result<Vec<u8>, prro_crypto::cms::SignerError> {
        Ok(vec![0u8; 64])
    }
}

/// `content` in an attached envelope, as `lastChk` gives a check back.
pub fn attached(content: &[u8]) -> Vec<u8> {
    prro_crypto::cms::CmsSigner {
        cert_der: CERT_DER,
        signer: &StubRawSigner,
        profile: prro_crypto::cms::CmsProfile::Dstu4145WithGost34311Pb,
    }
    .sign_with(
        content,
        prro_crypto::cms::CmsBuildOptions {
            attached: true,
            signing_time: Some(std::time::SystemTime::now()),
        },
    )
    .expect("an attached CMS over the committed test certificate")
    .cms_der
}

/// The signed data of a check no ledger of ours knows.
pub fn foreign_data_sign() -> Vec<u8> {
    attached(b"<CHECK>of another program</CHECK>")
}
