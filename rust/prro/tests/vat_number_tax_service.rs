//! The VAT payer number the tax service holds for a register (`infoRro`'s `pn`), against the
//! register's setting (`services::vat_number_check`), as the cashier-roles refresh brings it:
//! ONE audit warning per change of the pair, the line on the register's page, and never a
//! change of the setting or of the documents' `TN`. The numbers are invented.

mod admin_ui_common;
mod common;
mod console_stand;

use std::sync::Mutex;

use admin_ui_common::{get, send};
use async_trait::async_trait;
use console_stand::*;
use prro::services::cashier_roles::refresh_for_register;
use prro::services::vat_number_check::{
    current_difference, VatNumberDifference, VAT_NUMBER_AGREES_EVENT, VAT_NUMBER_DIFFERS_EVENT,
};
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use prro::transports::dps::raw_reply::RawSendObservation;

/// The register's VAT payer number in its settings.
const VAT: &str = "123456789012";
/// Another one, at the tax service.
const OTHER: &str = "210987654321";

/// The stand's tax service, whose register-info answer carries `pn`.
struct InfoDps {
    inner: GenDps,
    pn: Mutex<String>,
}

impl InfoDps {
    fn new() -> Self {
        Self {
            inner: GenDps::default(),
            pn: Mutex::new(String::new()),
        }
    }
}

#[async_trait]
impl DpsChannel for InfoDps {
    async fn send_chk(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.inner.send_chk(e).await
    }
    async fn send_chk_observed(
        &self,
        e: CheckEnvelope,
    ) -> (Result<CheckAck, DpsError>, RawSendObservation) {
        self.inner.send_chk_observed(e).await
    }
    async fn last_chk(&self, s: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        self.inner.last_chk(s).await
    }
    async fn ping(&self, e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        self.inner.ping(e).await
    }
    async fn status_rro(&self, s: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        self.inner.status_rro(s).await
    }
    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Ok(RroInfo {
            status_rro: 0,
            open_shift: false,
            online: true,
            last_signer: String::new(),
            name: String::new(),
            name_to: String::new(),
            addr: String::new(),
            single_tax: false,
            offline_allowed: true,
            add_num: 0,
            pn: self.pn.lock().unwrap().clone(),
            operators: Vec::new(),
            tins: "87654321".into(),
            lnum: 0,
            name_pay: String::new(),
        })
    }
    async fn ask_offline_codes(&self, e: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        self.inner.ask_offline_codes(e).await
    }
}

async fn set_vat_number(s: &Stand, vat: Option<&str>) {
    sqlx::query("UPDATE fiscal_number_config SET vat_payer_inn = ? WHERE fiscal_number = ?")
        .bind(vat)
        .bind(FN)
        .execute(s.db())
        .await
        .expect("set the VAT payer number");
}

/// One cashier-roles refresh with the tax service answering `pn`.
async fn refresh(s: &Stand, dps: &InfoDps, pn: &str) {
    *dps.pn.lock().unwrap() = pn.to_string();
    refresh_for_register(s.db(), dps, &CheckSignBlob(vec![1, 2, 3]), FN, &[], "t")
        .await
        .expect("the refresh");
}

/// `(event, severity, tax service's number, setting)` of the comparison's rows, oldest first.
async fn rows(s: &Stand) -> Vec<(String, String, String, String)> {
    let raw: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT event_type, severity, event_payload_json FROM audit_log \
         WHERE entity_type = 'fn' AND entity_id = ? AND event_type IN (?, ?) ORDER BY audit_id",
    )
    .bind(FN)
    .bind(VAT_NUMBER_DIFFERS_EVENT)
    .bind(VAT_NUMBER_AGREES_EVENT)
    .fetch_all(s.db())
    .await
    .unwrap();
    raw.into_iter()
        .map(|(event, severity, payload)| {
            let v: serde_json::Value = serde_json::from_str(&payload.expect("a payload")).unwrap();
            let text = |k: &str| v[k].as_str().expect(k).to_string();
            (
                event,
                severity,
                text("tax_service_pn"),
                text("vat_payer_inn"),
            )
        })
        .collect()
}

fn differs(tax_service: &str, configured: &str) -> (String, String, String, String) {
    (
        VAT_NUMBER_DIFFERS_EVENT.into(),
        "WARNING".into(),
        tax_service.into(),
        configured.into(),
    )
}

fn agrees(number: &str) -> (String, String, String, String) {
    (
        VAT_NUMBER_AGREES_EVENT.into(),
        "INFO".into(),
        number.into(),
        number.into(),
    )
}

async fn vat_setting(s: &Stand) -> Option<String> {
    sqlx::query_scalar("SELECT vat_payer_inn FROM fiscal_number_config WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(s.db())
        .await
        .unwrap()
}

/// The register's page, as the signed-in admin (`cookie`) sees it.
async fn register_page(s: &Stand, cookie: &str) -> String {
    let page = send(&s.router, get(&format!("/kasa/{FN}"), Some(cookie))).await;
    assert_eq!(page.status.as_u16(), 200, "{}", page.body);
    page.body
}

const LINE_START: &str = "ДПС: номер платника ПДВ";

/// Equal numbers leave no row; a different one is warned about ONCE, however many refreshes
/// bring it; the setting stays as it was.
#[tokio::test]
async fn a_different_number_is_warned_about_once_per_change() {
    let s = stand_with(false).await;
    set_vat_number(&s, Some(VAT)).await;
    let dps = InfoDps::new();

    refresh(&s, &dps, VAT).await;
    refresh(&s, &dps, VAT).await;
    assert_eq!(rows(&s).await, vec![]);

    refresh(&s, &dps, OTHER).await;
    refresh(&s, &dps, OTHER).await;
    refresh(&s, &dps, OTHER).await;
    assert_eq!(rows(&s).await, vec![differs(OTHER, VAT)]);
    assert_eq!(vat_setting(&s).await.as_deref(), Some(VAT), "never applied");
}

/// The tax service has no VAT payer number for a register whose settings have one — and the
/// other way round: both differ.
#[tokio::test]
async fn a_number_on_one_side_only_differs() {
    let s = stand_with(false).await;
    set_vat_number(&s, Some(VAT)).await;
    let dps = InfoDps::new();
    refresh(&s, &dps, "").await;
    assert_eq!(rows(&s).await, vec![differs("", VAT)]);
    assert_eq!(
        current_difference(s.db(), FN).await.unwrap(),
        Some(VatNumberDifference {
            tax_service: String::new(),
            configured: VAT.into(),
        })
    );

    let s = stand_with(false).await;
    let dps = InfoDps::new();
    refresh(&s, &dps, VAT).await;
    assert_eq!(rows(&s).await, vec![differs(VAT, "")]);
    assert_eq!(vat_setting(&s).await, None, "never applied");
}

/// A difference that goes away is closed by one info row; when it comes back it is warned
/// about again.
#[tokio::test]
async fn agreement_after_a_difference_closes_it_and_a_new_difference_warns_again() {
    let s = stand_with(false).await;
    set_vat_number(&s, Some(VAT)).await;
    let dps = InfoDps::new();
    refresh(&s, &dps, OTHER).await;
    refresh(&s, &dps, "").await;
    // The tax service's number with spaces around it is the same number.
    refresh(&s, &dps, &format!(" {VAT} ")).await;
    refresh(&s, &dps, VAT).await;
    assert_eq!(current_difference(s.db(), FN).await.unwrap(), None);
    refresh(&s, &dps, OTHER).await;
    assert_eq!(
        rows(&s).await,
        vec![
            differs(OTHER, VAT),
            differs("", VAT),
            agrees(VAT),
            differs(OTHER, VAT)
        ]
    );
}

/// The register's page says what differs while it differs, and nothing once they agree.
#[tokio::test]
async fn the_register_page_shows_the_difference_while_it_lasts() {
    let s = stand_with(false).await;
    set_vat_number(&s, Some(VAT)).await;
    let dps = InfoDps::new();
    let (cookie, _csrf) = sign_in(&s.router).await;

    refresh(&s, &dps, VAT).await;
    assert!(!register_page(&s, &cookie).await.contains(LINE_START));

    refresh(&s, &dps, OTHER).await;
    let page = register_page(&s, &cookie).await;
    assert!(
        page.contains(&format!(
            "ДПС: номер платника ПДВ — {OTHER}; у налаштуваннях — {VAT}"
        )),
        "{page}"
    );

    refresh(&s, &dps, "").await;
    let page = register_page(&s, &cookie).await;
    assert!(
        page.contains(&format!(
            "ДПС: номер платника ПДВ — немає; у налаштуваннях — {VAT}"
        )),
        "{page}"
    );

    refresh(&s, &dps, VAT).await;
    assert!(!register_page(&s, &cookie).await.contains(LINE_START));
}

#[test]
fn the_page_line_names_a_missing_number_as_none() {
    let line = |tax_service: &str, configured: &str| {
        VatNumberDifference {
            tax_service: tax_service.into(),
            configured: configured.into(),
        }
        .page_line()
    };
    assert_eq!(
        line(OTHER, VAT),
        format!("ДПС: номер платника ПДВ — {OTHER}; у налаштуваннях — {VAT}")
    );
    assert_eq!(
        line(OTHER, ""),
        format!("ДПС: номер платника ПДВ — {OTHER}; у налаштуваннях — немає")
    );
    assert_eq!(
        line("", VAT),
        format!("ДПС: номер платника ПДВ — немає; у налаштуваннях — {VAT}")
    );
}
