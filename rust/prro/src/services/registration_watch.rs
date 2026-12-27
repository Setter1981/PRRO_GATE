//! The tax service's channel of one register, watched for "not registered" (`-13`).
//!
//! A pure decorator: every call goes to the channel underneath once and its answer comes back as it
//! came — no retry, no wait, no other error. A `-13` in ANY of them also files the wish that brings
//! the registration check forward (`runtime::fn_gate::RegistrationWishes`); it decides nothing
//! itself (`services::registration_check` does, by its own question).
//!
//! Put on in one place, `App::watch_registration`. A method added to `DpsChannel` and not here
//! fails `tests/registration_check.rs`.

use async_trait::async_trait;

use crate::runtime::fn_gate::RegistrationWishes;
use crate::services::registration_check::is_not_registered;
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use crate::transports::dps::error::DpsError;
use crate::transports::dps::raw_reply::RawSendObservation;

pub struct RegistrationWatch<'a> {
    inner: &'a dyn DpsChannel,
    wishes: &'a RegistrationWishes,
    fiscal_number: &'a str,
}

impl<'a> RegistrationWatch<'a> {
    pub(crate) fn new(
        inner: &'a dyn DpsChannel,
        wishes: &'a RegistrationWishes,
        fiscal_number: &'a str,
    ) -> Self {
        Self {
            inner,
            wishes,
            fiscal_number,
        }
    }

    /// `answer`, unchanged.
    fn seen<T>(&self, answer: Result<T, DpsError>) -> Result<T, DpsError> {
        if answer.as_ref().is_err_and(is_not_registered) {
            self.wishes.ask_out_of_turn(self.fiscal_number);
        }
        answer
    }
}

#[async_trait]
impl DpsChannel for RegistrationWatch<'_> {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.seen(self.inner.send_chk(envelope).await)
    }

    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        let (answer, observation) = self.inner.send_chk_observed(envelope).await;
        (self.seen(answer), observation)
    }

    async fn last_chk(&self, fn_sign: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        self.seen(self.inner.last_chk(fn_sign).await)
    }

    async fn ping(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.seen(self.inner.ping(envelope).await)
    }

    async fn status_rro(&self, fn_sign: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.seen(self.inner.status_rro(fn_sign).await)
    }

    async fn info_rro(&self, fn_sign: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        self.seen(self.inner.info_rro(fn_sign).await)
    }

    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        self.seen(self.inner.ask_offline_codes(envelope).await)
    }

    async fn query_by_local_identity(
        &self,
        fn_id: &str,
        local_number: i32,
    ) -> Result<CheckAck, DpsError> {
        self.seen(
            self.inner
                .query_by_local_identity(fn_id, local_number)
                .await,
        )
    }
}
