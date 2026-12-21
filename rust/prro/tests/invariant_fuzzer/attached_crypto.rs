//! A signer for the fuzzer whose output is a real ATTACHED CMS around the signed XML.
//!
//! Why the fuzzer needs it: the tax service's `lastChk` returns its latest check WITH the signed
//! content it received, and the boot tip guard recognises a request for offline codes (T=112) —
//! a check whose id the register never learns — only by that content
//! (`sha256(eContent(data_sign))` against our active chain tip; live finding 2026-12-09).  The
//! shared `det_signing_ctx` (`tests/common/mod.rs`) signs everything as the constant bytes
//! `RECOVERED-CMS`, which have no content, so a simulated tax service echoing what it received
//! could never be recognised — and the fuzzer could never see the guard decide by content.
//!
//! Same shape as the gateway's own signature (`crypto/in_process.rs` builds an attached CMS): a
//! real CMS over the committed self-signed test certificate, with the signature value stubbed (no
//! key material).  `prro_crypto::cms::signed_data::extract_econtent` reads the XML back.
//!
//! Used for the code request only (`interp.rs` `replenish`); documents keep `det_signing_ctx`
//! (their checks are recognised by id, and changing their signed bytes is outside slice 1).

use std::sync::Arc;

use async_trait::async_trait;

use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::services::write_path::stage_sign::SigningContext;
use prro_crypto::cms::{CmsBuildOptions, CmsProfile, CmsSigner, RawSigner, SignerError};

/// Committed self-signed X.509 test certificate (DER) — public, no key material.
const TEST_CERT_DER: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/SELF_SIGNED_ENC_6929.cer"
));

/// A fixed signing time, so the signed bytes of a replayed case do not depend on the clock.
const SIGNING_TIME_UNIX_SECS: u64 = 1_765_000_000;

struct StubRawSigner;

impl RawSigner for StubRawSigner {
    fn sign_digest(&self, _digest: &[u8]) -> Result<Vec<u8>, SignerError> {
        Ok(vec![0u8; 64])
    }
}

/// An attached CMS around `content`, as the gateway signs it.
pub fn attached_cms(content: &[u8]) -> Vec<u8> {
    let signer = StubRawSigner;
    CmsSigner {
        cert_der: TEST_CERT_DER,
        signer: &signer,
        profile: CmsProfile::Dstu4145WithGost34311Pb,
    }
    .sign_with(
        content,
        CmsBuildOptions {
            attached: true,
            signing_time: Some(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(SIGNING_TIME_UNIX_SECS),
            ),
        },
    )
    .expect("attached CMS over the committed test certificate")
    .cms_der
}

/// The crypto provider: `sign_cms_detached` (the gateway's one signing entry, which builds an
/// ATTACHED CMS despite its name) returns [`attached_cms`] of the XML it is given.
pub struct AttachedCmsCrypto;

#[async_trait]
impl CryptoProvider for AttachedCmsCrypto {
    async fn sign_cms_detached(
        &self,
        request: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        Ok(SignedCmsBytes(attached_cms(request.canonical_xml)))
    }
    async fn verify_dstu(
        &self,
        _: &[u8],
        _: &[u8],
        _: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        unreachable!("stub: verify_dstu not exercised");
    }
    async fn unwrap_envelope(
        &self,
        _: &[u8],
        _: &[u8],
        _: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        unreachable!("stub: unwrap_envelope not exercised");
    }
    async fn fetch_cert_by_ski(
        &self,
        _: &[String],
        _: &[u8; 32],
        _: std::time::Duration,
    ) -> Result<CertDer, CryptoError> {
        unreachable!("stub: fetch_cert_by_ski not exercised");
    }
}

/// Like `det_signing_ctx` (same operator and profile), but signing with [`AttachedCmsCrypto`] —
/// and with the committed test certificate in its session, so the register can sign its own
/// question to the tax service (`build_fn_sign`): the replenish service asks the latest check
/// after a lost answer (`offline_code_replenish::clear_ambiguity`, 2026-12-21).
pub fn attached_signing_ctx() -> SigningContext {
    SigningContext {
        provider: Arc::new(AttachedCmsCrypto) as Arc<dyn CryptoProvider>,
        session: SigningSession::new_for_test(
            "operator-1".into(),
            [7u8; 32],
            TEST_CERT_DER.to_vec(),
        ),
        profile: CmsProfile::Dstu4145WithGost34311Pb,
    }
}
