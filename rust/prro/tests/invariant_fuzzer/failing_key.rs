//! A register's key that signs nothing for ONE document, then works again (bd `PRRO_GATE-yeue`,
//! `Op::KeyFails`): the device alone, a part of the interpreter, which other test binaries use too.
//! When it fails and what must hold then is `signing.rs`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prro::crypto::errors::{CryptoError, SignKind};
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Healthy,
    /// It fails at the next step, after this many signatures.
    Armed(u8),
    /// The step runs.
    Active { left: u8, failed: bool },
}

/// A register's key, as the steps of a case leave it.
#[derive(Default)]
pub struct Key {
    phase: Mutex<Phase>,
    wrapped: AtomicBool,
}

impl Key {
    /// It fails at the next step. Answers the provider the register signs with from now on:
    /// `inner` behind this key, once for a register.
    pub fn arm(
        self: &Arc<Self>,
        signs: u8,
        inner: Arc<dyn CryptoProvider>,
    ) -> Arc<dyn CryptoProvider> {
        *self.phase.lock().unwrap() = Phase::Armed(signs);
        if self.wrapped.swap(true, Ordering::SeqCst) {
            inner
        } else {
            Arc::new(Signer {
                inner,
                key: Arc::clone(self),
            })
        }
    }

    pub fn armed(&self) -> Option<u8> {
        match *self.phase.lock().unwrap() {
            Phase::Armed(signs) => Some(signs),
            _ => None,
        }
    }

    /// The step begins.
    pub fn begin(&self) {
        if let Some(left) = self.armed() {
            *self.phase.lock().unwrap() = Phase::Active {
                left,
                failed: false,
            };
        }
    }

    /// The step is over: the key works again. Did it fail?
    pub fn end(&self) -> bool {
        let phase = std::mem::take(&mut *self.phase.lock().unwrap());
        matches!(phase, Phase::Active { failed: true, .. })
    }

    /// Does this signature fail?
    fn fails_now(&self) -> bool {
        match &mut *self.phase.lock().unwrap() {
            Phase::Active {
                left: 0,
                failed: failed @ false,
            } => {
                *failed = true;
                true
            }
            Phase::Active { left, .. } => {
                *left = left.saturating_sub(1);
                false
            }
            _ => false,
        }
    }
}

struct Signer {
    inner: Arc<dyn CryptoProvider>,
    key: Arc<Key>,
}

#[async_trait::async_trait]
impl CryptoProvider for Signer {
    async fn sign_cms_detached(
        &self,
        request: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        if self.key.fails_now() {
            Err(CryptoError::CmsSign {
                reason: SignKind::BackendError,
            })
        } else {
            self.inner.sign_cms_detached(request).await
        }
    }
    async fn verify_dstu(
        &self,
        digest: &[u8],
        signature: &[u8],
        public_key: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        self.inner.verify_dstu(digest, signature, public_key).await
    }
    async fn unwrap_envelope(
        &self,
        envelope: &[u8],
        originator: &[u8],
        session: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        self.inner
            .unwrap_envelope(envelope, originator, session)
            .await
    }
    async fn fetch_cert_by_ski(
        &self,
        urls: &[String],
        ski: &[u8; 32],
        timeout: Duration,
    ) -> Result<CertDer, CryptoError> {
        self.inner.fetch_cert_by_ski(urls, ski, timeout).await
    }
}
