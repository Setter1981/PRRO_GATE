//! Harness of the drain-stop rulings' tests (bd `PRRO_GATE-frt` parts 2 and 3): a gateway with
//! one register and two cashiers, booted from a config file kept in its folder, the real ingress
//! core and write path over a stub tax service; the drain, the probe, the service's action runner
//! and its control channel (so `prro admin …` runs through the running service), the admin page's
//! router. Made-up register and names; nothing reaches a tax server.
#![allow(dead_code)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::{DriverId, ShiftId};
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::operator_actions::ActionRunner;
use prro::runtime::bindings::{
    BindingsRegistry, KeyLoadFailure, OperatorKeyLoader, RegistryHandle,
};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::inline_binding::InlineWritePath;
use prro::runtime::ingress::seam::WritePathEntry;
use prro::services::offline_sync::backlog_drain::DrainSummary;
use prro::services::offline_sync::return_online_probe;
use prro::services::reconciliation::RuntimeView;
use prro::services::time_budget::SystemClock;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;
use serde_json::Value;
use sha2::Digest;
use sqlx::SqlitePool;

use crate::common::det_signing_ctx_for;

/// An invented register number.
pub const FN: &str = "4000005551";
pub const CASHIER_A: &str = "cashier-a";
pub const CASHIER_B: &str = "cashier-b";
const FIXTURE_CERT_DER: &[u8] = include_bytes!("../fixtures/SELF_SIGNED_ENC_6929.cer");

pub const HALTED: &str = "OFFLINE_DRAIN_HALTED_ESCALATE_MANUAL";
pub const RESUMED: &str = "DELIVERY_RESUMED_AFTER_STOP";
pub const RMR: &str = "REQUIRES_MANUAL_RECONCILIATION";
pub const CLPD: &str = "CLOSING_LOCAL_PENDING_DRAIN";
pub const OLPD: &str = "OPENED_LOCAL_PENDING_DRAIN";

pub const NO_GOODS: &str = r#"{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}"#;
pub const CASH_SALE: &str = r#"{"direction":"SALE","goods":[{"name":"Item","quantity_milli":1000,"price_kopecks":1500,"tax_group_1":1,"tax_group_2":0,"article_code":1}],"payments":[{"type":"CASH","amount_kopecks":1500}],"totals":{"sale_kopecks":1500,"return_kopecks":0}}"#;

// ─── the tax service ──────────────────────────────────────────────────────────

/// Accepts every send: an offline document keeps the offline number it was issued with, an online
/// one gets a fresh number; `lastChk` answers the last one accepted, with that document's own
/// signed bytes (an attached CMS, as the tax service gives it). On demand: the send with a given
/// number (0-based, every send counted) is refused with a given code; or taken and its answer
/// lost; or lost WITHOUT being taken; `lastChk` cannot be reached, or answers once what it answered
/// before the last acceptance (a lag); a document it holds sent again is refused `-12` naming its
/// own hash, as the test server answers an exact copy; the link cut, every send going to a real
/// gRPC channel whose connection is closed before the handshake (a send that never left). It keeps
/// every envelope it got, and the order it accepted documents in.
/// What `lastChk` answers: the latest check's number and its signed bytes.
type Latest = (Option<String>, Option<Vec<u8>>);

/// An answer to `lastChk` other than the latest check. All but the first are made by production's
/// own decoder from the wire message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastChkReply {
    /// An error status of the call from the server in front of the service (no answer of the
    /// service itself).
    CarrierStatus,
    /// The service's own status code.
    Coded(i32),
    /// A body that does not decode (the status missing on the wire).
    Undecodable,
    /// The latest check's true number, and signed data that is not a signed envelope.
    Unopenable,
    /// The check with this number (its signed data is not a signed envelope).
    Named(&'static str),
    /// "No document of this register", as the service says it: an OK with neither an id nor a
    /// content.
    NoDocument,
    /// The same as the channel's own error.
    NotFound,
    /// A check with this number that opens, its content of another program.
    Foreign(&'static str),
    /// The document it received with this number, with that document's own signed bytes.
    Held(&'static str),
    /// The last code request: processed now, the latest check from here on.
    TheCodeRequest,
}

/// Both shapes of "no document of this register".
pub const NO_DOCUMENT: [LastChkReply; 2] = [LastChkReply::NoDocument, LastChkReply::NotFound];

/// The answers that tell nothing about what the tax service holds: `-3` and `-4` are the service
/// saying that it could not answer the question.
pub const SAYS_NOTHING: [LastChkReply; 5] = [
    LastChkReply::CarrierStatus,
    LastChkReply::Coded(-3),
    LastChkReply::Coded(-4),
    LastChkReply::Undecodable,
    LastChkReply::Unopenable,
];

/// The service's answer to `lastChk` with status `status`, through production's decoder.
fn last_chk_answer(status: i32, id: &str, data_sign: Vec<u8>) -> Result<CheckAck, DpsError> {
    prro::transports::dps::dto::scripted_raw_observation(
        prro::transports::dps::gen::CheckResponse {
            id: id.to_string(),
            status,
            id_sign: Vec::new(),
            data_sign,
            error_message: match status {
                1 => String::new(),
                _ => "stub: no usable answer".to_string(),
            },
        },
    )
    .0
}

impl LastChkReply {
    fn answer(self, tax: &TaxService) -> Result<CheckAck, DpsError> {
        let latest_id = || {
            let latest = tax.last_id.lock().unwrap().clone();
            latest.expect("the tax service holds a document")
        };
        match self {
            Self::CarrierStatus => Err(DpsError::RemoteStatus {
                code: "PermissionDenied".into(),
                message: "stub: refused before the service".into(),
                digest: prro_domain::delivery::GrpcStatusDigest::from_transport_digest([0xCD; 32]),
            }),
            Self::Coded(code) => last_chk_answer(code, "", Vec::new()),
            Self::Undecodable => last_chk_answer(0, "", Vec::new()),
            Self::Unopenable => last_chk_answer(1, &latest_id(), vec![0x5A; 96]),
            Self::Named(id) => last_chk_answer(1, id, vec![0x5A; 96]),
            Self::NoDocument => last_chk_answer(1, "", Vec::new()),
            Self::NotFound => Err(DpsError::NotFound),
            Self::Foreign(id) => {
                last_chk_answer(1, id, attached_cms(b"<CHECK>of another program</CHECK>"))
            }
            Self::Held(id) => {
                let signed = tax.signs.lock().unwrap().get(id).cloned();
                last_chk_answer(1, id, signed.expect("a document it received"))
            }
            Self::TheCodeRequest => {
                let id = tax.process_code_request();
                let signed = tax.last_sign.lock().unwrap().clone();
                last_chk_answer(1, &id, signed.expect("the request's bytes"))
            }
        }
    }
}

pub struct TaxService {
    sends: AtomicUsize,
    last_chks: AtomicUsize,
    pub last_id: Mutex<Option<String>>,
    last_sign: Mutex<Option<Vec<u8>>>,
    previous: Mutex<Option<Latest>>,
    lag_once: AtomicBool,
    /// The `lastChk` with this number (0-based, every one counted) lags, once.
    lag_at: Mutex<Option<usize>>,
    reject_send: Mutex<Option<(usize, i32)>>,
    /// The text of a refusal [`Self::reject_send_with`] orders.
    reject_text: Mutex<String>,
    lose_answer: Mutex<Option<usize>>,
    drop_send: Mutex<Option<usize>>,
    other_id: Mutex<Option<usize>>,
    last_chk_down: AtomicBool,
    last_chk_without_receipt: AtomicBool,
    /// `lastChk` answers that it holds no check of the register, until it takes one.
    last_chk_none: AtomicBool,
    copy_refused: AtomicBool,
    held: Mutex<HashSet<String>>,
    signs: Mutex<std::collections::HashMap<String, Vec<u8>>>,
    accepted: Mutex<Vec<String>>,
    cut: Mutex<Option<(usize, Arc<prro::transports::dps::GrpcDpsChannel>)>>,
    pub envelopes: Mutex<Vec<CheckEnvelope>>,
    refused: Mutex<Vec<String>>,
    /// Every code request (T=112) it received, signed; its answer is always lost.
    code_requests: Mutex<Vec<Vec<u8>>>,
    /// A document whose `<MAC>` is not the content hash of its latest check is refused `-12`.
    chain_checked: AtomicBool,
    says_no_document: AtomicBool,
    dies_in_send: Mutex<Option<(usize, bool)>>,
    last_chk_down_from: Mutex<Option<usize>>,
    /// It took an offline session's BEGIN and not its END yet.
    holds_session: AtomicBool,
    tells_the_session: AtomicBool,
    /// The `lastChk` with this number (0-based, every one counted) is answered so, once.
    last_chk_reply: Mutex<Option<(usize, LastChkReply)>>,
}

/// The hash inside the `<MAC>` of a document's XML, lower hex.
pub fn mac_of(xml: &[u8]) -> String {
    let text = String::from_utf8_lossy(xml);
    let open = text.rfind("<MAC").expect("a <MAC> element");
    let inner = open + text[open..].find('>').expect("the element's end") + 1;
    let close = inner + text[inner..].find("</MAC>").expect("</MAC>");
    text[inner..close].to_lowercase()
}

/// `sha256` of the content of a signed document.
pub fn content_hash(signed: &[u8]) -> [u8; 32] {
    let content = prro_crypto::cms::signed_data::extract_econtent(signed).expect("an attached CMS");
    sha2::Sha256::digest(&content).into()
}

impl TaxService {
    pub fn new() -> Arc<Self> {
        Arc::new(TaxService {
            sends: AtomicUsize::new(0),
            last_chks: AtomicUsize::new(0),
            last_id: Mutex::new(None),
            last_sign: Mutex::new(None),
            previous: Mutex::new(None),
            lag_once: AtomicBool::new(false),
            lag_at: Mutex::new(None),
            reject_send: Mutex::new(None),
            reject_text: Mutex::new("stub: refused".into()),
            lose_answer: Mutex::new(None),
            drop_send: Mutex::new(None),
            other_id: Mutex::new(None),
            last_chk_down: AtomicBool::new(false),
            last_chk_without_receipt: AtomicBool::new(false),
            last_chk_none: AtomicBool::new(false),
            copy_refused: AtomicBool::new(false),
            held: Mutex::new(HashSet::new()),
            signs: Mutex::new(std::collections::HashMap::new()),
            accepted: Mutex::new(Vec::new()),
            cut: Mutex::new(None),
            envelopes: Mutex::new(Vec::new()),
            refused: Mutex::new(Vec::new()),
            code_requests: Mutex::new(Vec::new()),
            chain_checked: AtomicBool::new(false),
            says_no_document: AtomicBool::new(false),
            dies_in_send: Mutex::new(None),
            last_chk_down_from: Mutex::new(None),
            holds_session: AtomicBool::new(false),
            tells_the_session: AtomicBool::new(false),
            last_chk_reply: Mutex::new(None),
        })
    }
    /// The `lastChk` asked `ahead` questions from now (0 = the next one) is answered with `how`,
    /// once.
    pub fn answer_last_chk_in(&self, ahead: usize, how: LastChkReply) {
        *self.last_chk_reply.lock().unwrap() = Some((self.last_chks() + ahead, how));
    }
    /// `statusRro` answers as the real service does: the register is NOT online while the tax
    /// service holds its offline session — from the session's BEGIN it took to the END it took
    /// (without this — always online).
    pub fn tell_the_session(&self) {
        self.tells_the_session.store(true, Ordering::SeqCst);
    }
    /// It holds an offline session of the register: a BEGIN taken, its END not.
    pub fn holds_an_offline_session(&self) -> bool {
        self.holds_session.load(Ordering::SeqCst)
    }
    /// While it holds no document of the register, `lastChk` says so as the real service does: an
    /// OK with neither an id nor a content (without this — "cannot be reached").
    pub fn say_no_document(&self) {
        self.says_no_document.store(true, Ordering::SeqCst);
    }
    /// The gateway goes down inside the send `ahead` sends from now — the request `taken` by the
    /// tax service or not: the call never comes back (a panic that unwinds the task making it, so
    /// nothing after the wire runs; the caller catches it and starts the service again).
    pub fn die_in_send(&self, ahead: usize, taken: bool) {
        *self.dies_in_send.lock().unwrap() = Some((self.sends() + ahead, taken));
    }
    /// `lastChk` answers `answers` more times, then cannot be reached (or always answers again,
    /// with `None`).
    pub fn last_chk_down_after(&self, answers: Option<usize>) {
        *self.last_chk_down_from.lock().unwrap() = answers.map(|n| self.last_chks() + n);
    }
    /// The same switch as [`Self::tell_the_session`], under the name the return-online tests
    /// use (live experiment E19: `online:false` from an offline session's BEGIN until its END).
    pub fn status_tells_the_session(&self) {
        self.tell_the_session();
    }
    /// From now a document whose `<MAC>` is not the content hash of the latest check is refused
    /// `-12`, as the tax service checks its chain.
    pub fn check_the_chain(&self) {
        self.chain_checked.store(true, Ordering::SeqCst);
    }
    /// The last code request (its answer lost) was PROCESSED: it is the latest check, a link of
    /// the chain. Returns its number.
    pub fn process_code_request(&self) -> String {
        let requests = self.code_requests.lock().unwrap().clone();
        let id = format!("T112-{}", requests.len());
        self.show_content_as_latest(&id, requests.last().expect("a code request"));
        id
    }
    /// `lastChk` answers the check `id` with the signed content `signed`.
    pub fn show_content_as_latest(&self, id: &str, signed: &[u8]) {
        *self.last_id.lock().unwrap() = Some(id.to_string());
        *self.last_sign.lock().unwrap() = Some(signed.to_vec());
    }
    /// `lastChk` answers a check that is nothing of this register's ledger: neither its number nor
    /// its content (which opens). Returns its number.
    pub fn show_a_foreign_check(&self) -> &'static str {
        const FOREIGN: &str = "DPS-SOMEBODY-ELSES";
        self.show_content_as_latest(FOREIGN, &attached_cms(b"<RQ>somebody else's</RQ>"));
        FOREIGN
    }
    /// `lastChk` answers "no document of this register" in one of its two shapes: the code, or an
    /// OK with neither an id nor a content.
    pub fn show_no_document(&self, coded: bool) {
        if coded {
            self.last_chk_holds_none();
        } else {
            *self.last_id.lock().unwrap() = None;
            self.say_no_document();
        }
    }
    /// It holds the document `id` with the signed bytes `signed` already, as its latest check.
    pub fn hold(&self, id: &str, signed: &[u8]) {
        self.take(id, signed);
    }
    /// The send `ahead` sends from now is lost on the way: an error, and NOT taken.
    pub fn drop_send_in(&self, ahead: usize) {
        *self.drop_send.lock().unwrap() = Some(self.sends() + ahead);
    }
    /// The send `ahead` sends from now is answered with an id other than the document's (an
    /// answer the gateway cannot use — its own defect suspected), and NOT taken.
    pub fn answer_another_id_in(&self, ahead: usize) {
        *self.other_id.lock().unwrap() = Some(self.sends() + ahead);
    }
    /// The next `lastChk` answers what it answered before the last acceptance (once).
    pub fn lag_once(&self) {
        self.lag_once.store(true, Ordering::SeqCst);
    }
    /// The same of the `lastChk` asked `ahead` questions from now (0 = the next one).
    pub fn lag_in(&self, ahead: usize) {
        *self.lag_at.lock().unwrap() = Some(self.last_chks() + ahead);
    }
    /// The link is cut `ahead` sends from now (or back, with `None`): while cut, every send goes
    /// to a real gRPC channel at `relay`, whose connection the relay closes before the TLS
    /// handshake — the request is never written (and the stub does not count it).
    pub fn cut_link(&self, ahead: usize, relay: Option<std::net::SocketAddr>) {
        let from = self.sends() + ahead;
        *self.cut.lock().unwrap() = relay.map(|addr| {
            (
                from,
                Arc::new(
                    prro::transports::dps::GrpcDpsChannel::connect_lazy(
                        &format!("https://{addr}"),
                        std::time::Duration::from_secs(5),
                    )
                    .expect("a lazy channel"),
                ),
            )
        });
    }
    /// `lastChk` answers the document with number `id` (one it received) as its latest check.
    pub fn show_as_latest(&self, id: &str) {
        let sign = self.signs.lock().unwrap().get(id).cloned();
        *self.last_id.lock().unwrap() = Some(id.to_string());
        *self.last_sign.lock().unwrap() = sign;
    }
    /// The numbers of the documents it accepted (or took), in the order it did.
    pub fn accepted(&self) -> Vec<String> {
        self.accepted.lock().unwrap().clone()
    }
    /// No document was registered twice.
    pub fn assert_nothing_registered_twice(&self) {
        let accepted = self.accepted();
        let distinct: HashSet<&String> = accepted.iter().collect();
        assert_eq!(
            distinct.len(),
            accepted.len(),
            "registered twice: {accepted:?}"
        );
    }
    fn take(&self, id: &str, sign: &[u8]) {
        let before = (
            self.last_id.lock().unwrap().clone(),
            self.last_sign.lock().unwrap().clone(),
        );
        *self.previous.lock().unwrap() = Some(before);
        self.last_chk_none.store(false, Ordering::SeqCst);
        self.held.lock().unwrap().insert(id.to_string());
        self.accepted.lock().unwrap().push(id.to_string());
        *self.last_id.lock().unwrap() = Some(id.to_string());
        *self.last_sign.lock().unwrap() = Some(sign.to_vec());
        // What it reads in the document itself: a session's BEGIN (`<C T="109">`) opens it, its
        // END (`<C T="110">`) closes it.
        let content = prro_crypto::cms::signed_data::extract_econtent(sign).unwrap_or_default();
        let xml = String::from_utf8_lossy(&content);
        if xml.contains(r#"<C T="109">"#) {
            self.holds_session.store(true, Ordering::SeqCst);
        } else if xml.contains(r#"<C T="110">"#) {
            self.holds_session.store(false, Ordering::SeqCst);
        }
    }
    pub fn sends(&self) -> usize {
        self.sends.load(Ordering::SeqCst)
    }
    /// How many times `lastChk` was asked (answered or not).
    pub fn last_chks(&self) -> usize {
        self.last_chks.load(Ordering::SeqCst)
    }
    /// Refuse (`-5`) the send `ahead` sends from now (0 = the next one).
    pub fn reject_send_in(&self, ahead: usize) {
        self.reject_send_with(ahead, -5);
    }
    /// Refuse the send `ahead` sends from now with `code`.
    pub fn reject_send_with(&self, ahead: usize, code: i32) {
        *self.reject_send.lock().unwrap() = Some((self.sends() + ahead, code));
    }
    /// The same, its refusal saying `text`.
    pub fn reject_send_saying(&self, ahead: usize, code: i32, text: &str) {
        *self.reject_text.lock().unwrap() = text.to_string();
        self.reject_send_with(ahead, code);
    }
    /// Take the send `ahead` sends from now, and lose its answer.
    pub fn lose_answer_in(&self, ahead: usize) {
        *self.lose_answer.lock().unwrap() = Some(self.sends() + ahead);
    }
    /// `lastChk` cannot be reached (or can again).
    pub fn last_chk_down(&self, down: bool) {
        self.last_chk_down.store(down, Ordering::SeqCst);
    }
    /// `lastChk` answers, but not yet with a usable receipt: the latest check's number with an
    /// empty signed content (or answers in full again, with `false`).
    pub fn last_chk_without_receipt(&self, without: bool) {
        self.last_chk_without_receipt
            .store(without, Ordering::SeqCst);
    }
    /// `lastChk` answers that it holds no check of the register — until it takes a document.
    pub fn last_chk_holds_none(&self) {
        self.last_chk_none.store(true, Ordering::SeqCst);
    }
    /// It answers with its latest check again.
    pub fn last_chk_holds_none_no_more(&self) {
        self.last_chk_none.store(false, Ordering::SeqCst);
    }
    /// A document it holds, sent again, is refused `-12` naming its own hash.
    pub fn refuse_copies(&self) {
        self.copy_refused.store(true, Ordering::SeqCst);
    }
    /// The number of the document refused last.
    pub fn refused_id(&self) -> String {
        self.refused
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("the tax service refused a document")
    }
    /// The tax service holds `id` as its latest check after all: `lastChk` answers it.
    pub fn confirm(&self, id: &str) {
        self.show_as_latest(id);
    }
    /// The offline numbers of the documents it registered (accepted or taken), in order.
    pub fn registered(&self) -> Vec<String> {
        let held = self.held.lock().unwrap();
        let mut ids: Vec<String> = held.iter().cloned().collect();
        ids.sort();
        ids
    }
    /// The envelopes of every send with offline number `id`, in order.
    pub fn sent_with(&self, id: &str) -> Vec<CheckEnvelope> {
        self.envelopes
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.id_offline == id)
            .cloned()
            .collect()
    }
}

#[async_trait]
impl DpsChannel for TaxService {
    async fn send_chk(&self, envelope: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let n = self.sends.fetch_add(1, Ordering::SeqCst);
        self.envelopes.lock().unwrap().push(envelope.clone());
        let id = if envelope.id_offline.is_empty() {
            format!("DPS-SFN-{n}")
        } else {
            envelope.id_offline.clone()
        };
        self.signs
            .lock()
            .unwrap()
            .insert(id.clone(), envelope.check_sign.clone());
        let reject = *self.reject_send.lock().unwrap();
        if let Some((at, code)) = reject {
            if at == n {
                self.refused.lock().unwrap().push(id);
                return Err(DpsError::Server {
                    code,
                    message: self.reject_text.lock().unwrap().clone(),
                });
            }
        }
        if *self.drop_send.lock().unwrap() == Some(n) {
            return Err(DpsError::Transport(
                "stub: the request was lost on its way".into(),
            ));
        }
        let dies = *self.dies_in_send.lock().unwrap();
        if let Some((at, taken)) = dies {
            if at == n {
                if taken {
                    self.take(&id, &envelope.check_sign);
                }
                panic!("stub: the gateway went down inside the call");
            }
        }
        if *self.other_id.lock().unwrap() == Some(n) {
            return Err(DpsError::ServerFiscalIdMismatch {
                expected_id: id.clone(),
                actual_id: format!("{id}-OTHER"),
            });
        }
        if self.copy_refused.load(Ordering::SeqCst) && self.held.lock().unwrap().contains(&id) {
            // The live shape: `store` = the content hash of the check it holds.
            let content = prro_crypto::cms::signed_data::extract_econtent(&envelope.check_sign)
                .expect("an attached CMS");
            let store: [u8; 32] = sha2::Sha256::digest(&content).into();
            let store_hex: String = store.iter().map(|b| format!("{b:02x}")).collect();
            return Err(DpsError::Server {
                code: -12,
                message: format!(
                    "ERROR_BAD_HASH_PREV  store {store_hex} chk {}",
                    "00".repeat(32)
                ),
            });
        }
        if self.chain_checked.load(Ordering::SeqCst) {
            let store = self.last_sign.lock().unwrap().as_deref().map(content_hash);
            let store: String = store
                .unwrap_or([0u8; 32])
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let content = prro_crypto::cms::signed_data::extract_econtent(&envelope.check_sign)
                .expect("an attached CMS");
            let chk = mac_of(&content);
            // A register's very first document has no hash in its `<MAC>`.
            if chk != store && !(chk.is_empty() && store == "00".repeat(32)) {
                self.refused.lock().unwrap().push(id);
                return Err(DpsError::Server {
                    code: -12,
                    message: format!("ERROR_BAD_HASH_PREV  store {store} chk {chk}"),
                });
            }
        }
        self.take(&id, &envelope.check_sign);
        if *self.lose_answer.lock().unwrap() == Some(n) {
            return Err(DpsError::Transport(
                "stub: the answer was lost after the request left".into(),
            ));
        }
        Ok(CheckAck {
            id,
            id_sign: vec![],
            data_sign: vec![0xDE; 64],
        })
    }

    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::raw_reply::RawSendObservation,
    ) {
        let cut = self.cut.lock().unwrap().clone();
        match cut {
            Some((from, wire)) if self.sends() >= from => wire.send_chk_observed(envelope).await,
            _ => prro::transports::dps::dto::scripted_observation(self.send_chk(envelope).await),
        }
    }

    async fn last_chk(&self, _: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        let asked = self.last_chks.fetch_add(1, Ordering::SeqCst);
        let down_from = *self.last_chk_down_from.lock().unwrap();
        if self.last_chk_down.load(Ordering::SeqCst) || down_from.is_some_and(|from| asked >= from)
        {
            return Err(DpsError::Transport("stub: no link".into()));
        }
        let reply = *self.last_chk_reply.lock().unwrap();
        if let Some((_, how)) = reply.filter(|(at, _)| *at == asked) {
            return how.answer(self);
        }
        if self.last_chk_none.load(Ordering::SeqCst) {
            return Err(DpsError::NotFound);
        }
        let lags = self.lag_once.swap(false, Ordering::SeqCst)
            || *self.lag_at.lock().unwrap() == Some(asked);
        let (id, sign) = match lags {
            true => self
                .previous
                .lock()
                .unwrap()
                .clone()
                .unwrap_or((None, None)),
            false => (
                self.last_id.lock().unwrap().clone(),
                self.last_sign.lock().unwrap().clone(),
            ),
        };
        let without_receipt = self.last_chk_without_receipt.load(Ordering::SeqCst);
        match id {
            Some(id) if without_receipt => Ok(CheckAck {
                id,
                id_sign: vec![],
                data_sign: vec![],
            }),
            Some(id) => Ok(CheckAck {
                id,
                id_sign: vec![],
                data_sign: sign.unwrap_or_else(|| vec![0xDE; 64]),
            }),
            None if self.says_no_document.load(Ordering::SeqCst) => Ok(CheckAck {
                id: String::new(),
                id_sign: vec![],
                data_sign: vec![],
            }),
            None => Err(DpsError::Transport("stub: nothing accepted yet".into())),
        }
    }

    async fn ping(&self, _: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Err(DpsError::Transport("stub: ping".into()))
    }

    async fn status_rro(&self, _: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Ok(StatusSnapshot {
            open_shift: true,
            online: !(self.tells_the_session.load(Ordering::SeqCst)
                && self.holds_an_offline_session()),
            last_signer: "stub".into(),
        })
    }

    async fn info_rro(&self, _: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Transport("stub: no operator list".into()))
    }

    async fn ask_offline_codes(
        &self,
        envelope: CheckEnvelope,
    ) -> Result<OfflineCodesResponse, DpsError> {
        self.code_requests.lock().unwrap().push(envelope.check_sign);
        Err(DpsError::Transport("stub: no codes".into()))
    }
}

// ─── the gateway ──────────────────────────────────────────────────────────────

/// The signature value stubbed (no key): the CMS around it is real.
struct StubRawSigner;
impl prro_crypto::cms::RawSigner for StubRawSigner {
    fn sign_digest(&self, _digest: &[u8]) -> Result<Vec<u8>, prro_crypto::cms::SignerError> {
        Ok(vec![0u8; 64])
    }
}

/// A real ATTACHED CMS around `content` (over the committed test certificate): what the tax
/// service's `lastChk` gives back, its content the document's own XML.
pub fn attached_cms(content: &[u8]) -> Vec<u8> {
    prro_crypto::cms::CmsSigner {
        cert_der: FIXTURE_CERT_DER,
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

/// Signs every document as an attached CMS around its XML (the signature value stubbed).
struct AttachedCmsCrypto;

#[async_trait]
impl prro::crypto::provider::CryptoProvider for AttachedCmsCrypto {
    async fn sign_cms_detached(
        &self,
        request: prro::crypto::provider::SignCmsRequest<'_>,
    ) -> Result<prro::crypto::provider::SignedCmsBytes, prro::crypto::errors::CryptoError> {
        Ok(prro::crypto::provider::SignedCmsBytes(attached_cms(
            request.canonical_xml,
        )))
    }
    async fn verify_dstu(
        &self,
        _: &[u8],
        _: &[u8],
        _: &[u8],
    ) -> Result<prro::crypto::provider::DstuVerifyResult, prro::crypto::errors::CryptoError> {
        unreachable!("verify_dstu is not exercised here");
    }
    async fn unwrap_envelope(
        &self,
        _: &[u8],
        _: &[u8],
        _: &SigningSession,
    ) -> Result<Vec<u8>, prro::crypto::errors::CryptoError> {
        unreachable!("unwrap_envelope is not exercised here");
    }
    async fn fetch_cert_by_ski(
        &self,
        _: &[String],
        _: &[u8; 32],
        _: std::time::Duration,
    ) -> Result<prro::crypto::provider::CertDer, prro::crypto::errors::CryptoError> {
        unreachable!("fetch_cert_by_ski is not exercised here");
    }
}

/// The register's signing as the service loads it for `operator_id`, every document an attached
/// CMS (so the tax service's `lastChk` content is the document's own XML).
pub fn signing_ctx_for(operator_id: &str) -> SigningContext {
    let mut ctx = det_signing_ctx_for(operator_id);
    ctx.provider = Arc::new(AttachedCmsCrypto);
    ctx.session = SigningSession::new_for_test(
        operator_id.to_string(),
        [7u8; 32],
        FIXTURE_CERT_DER.to_vec(),
    );
    ctx
}

struct FixtureLoader;
#[async_trait]
impl OperatorKeyLoader for FixtureLoader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        Ok(signing_ctx_for(operator_id))
    }
}

/// A cashier's key that signs nothing but the BEGIN of an offline session (so that the document the
/// session was begun for is reached).
pub mod broken_key {
    use super::*;
    use prro::crypto::errors::{CryptoError, SignKind};
    use prro::crypto::provider::{
        CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
    };

    /// What the key signs.
    type Signs = fn(&[u8]) -> bool;

    fn holds(content: &[u8], mark: &[u8]) -> bool {
        content.windows(mark.len()).any(|w| w == mark)
    }
    fn only_the_begin(content: &[u8]) -> bool {
        holds(content, br#"<C T="109">"#)
    }
    fn all_but_the_end(content: &[u8]) -> bool {
        !holds(content, br#"<C T="110">"#)
    }

    struct SignsOnly(Signs);
    #[async_trait]
    impl CryptoProvider for SignsOnly {
        async fn sign_cms_detached(
            &self,
            request: SignCmsRequest<'_>,
        ) -> Result<SignedCmsBytes, CryptoError> {
            let xml = request.canonical_xml;
            if (self.0)(xml) {
                Ok(SignedCmsBytes(attached_cms(xml)))
            } else {
                Err(CryptoError::CmsSign {
                    reason: SignKind::BackendError,
                })
            }
        }
        async fn verify_dstu(
            &self,
            _: &[u8],
            _: &[u8],
            _: &[u8],
        ) -> Result<DstuVerifyResult, CryptoError> {
            unreachable!("not exercised")
        }
        async fn unwrap_envelope(
            &self,
            _: &[u8],
            _: &[u8],
            _: &SigningSession,
        ) -> Result<Vec<u8>, CryptoError> {
            unreachable!("not exercised")
        }
        async fn fetch_cert_by_ski(
            &self,
            _: &[String],
            _: &[u8; 32],
            _: std::time::Duration,
        ) -> Result<CertDer, CryptoError> {
            unreachable!("not exercised")
        }
    }

    /// The cashier's signing with that key.
    pub fn signing(operator_id: &str) -> SigningContext {
        signing_with(operator_id, only_the_begin)
    }

    fn signing_with(operator_id: &str, signs: Signs) -> SigningContext {
        let mut ctx = signing_ctx_for(operator_id);
        ctx.provider = Arc::new(SignsOnly(signs));
        ctx
    }

    struct Loader(Signs);
    #[async_trait]
    impl OperatorKeyLoader for Loader {
        async fn load(
            &self,
            operator_id: &str,
            _: &Path,
            _: &[u8],
        ) -> Result<SigningContext, KeyLoadFailure> {
            Ok(signing_with(operator_id, self.0))
        }
    }

    /// The register's keys, that one in place of every cashier's: what the supervisor's loops and
    /// the service's actions sign with.
    pub async fn registry(g: &Gateway) -> Arc<BindingsRegistry> {
        registry_with(g, only_the_begin).await
    }

    /// The same with a key that signs everything but the END of an offline session.
    pub async fn registry_failing_the_end(g: &Gateway) -> Arc<BindingsRegistry> {
        registry_with(g, all_but_the_end).await
    }

    async fn registry_with(g: &Gateway, signs: Signs) -> Arc<BindingsRegistry> {
        let dps: Arc<dyn DpsChannel> = g.tax.clone();
        let loader = Loader(signs);
        let registry = BindingsRegistry::build_from_db(g.app.db_secure(), g.app.db(), dps, &loader)
            .await
            .expect("build_from_db");
        Arc::new(registry)
    }

    /// The register's write path with that key.
    pub async fn write_path(g: &Gateway) -> Arc<dyn WritePathEntry> {
        Arc::new(InlineWritePath::new(g.app.clone(), registry(g).await))
    }
}

/// HISTORY, without effect: until slice 6 of the design "a new shift during a long outage" the open
/// of the next shift beside a closing one was behind a test-only seam, and each test said how it
/// ran. There is one write path now, the production one; either value names it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Seam {
    Closed,
    Open,
}

pub struct Gateway {
    pub app: App,
    pub wp: Arc<dyn WritePathEntry>,
    pub tax: Arc<TaxService>,
    pub registry: Arc<BindingsRegistry>,
    pub cfg: AppConfig,
    pub config_path: PathBuf,
    _dir: tempfile::TempDir,
}

pub async fn gateway(seam: Seam) -> Gateway {
    gateway_with(seam, "").await
}

/// [`gateway`] with more lines at the end of its config file (`extra`: whole TOML tables).
pub async fn gateway_with(_: Seam, extra: &str) -> Gateway {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir
        .path()
        .join("drain_stop.db")
        .display()
        .to_string()
        .replace('\\', "/");
    let toml_text = format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{db_path}\"\n\
         secure_db_path = \"{db_path}_secure\"\n\n[admin_ui]\nenabled = false\n\
         listen = \"127.0.0.1:8447\"\n{extra}"
    );
    let config_path = dir.path().join("prro.toml");
    std::fs::write(&config_path, &toml_text).unwrap();
    let cfg = AppConfig::from_toml(&toml_text).unwrap();
    let app = App::boot(cfg.clone()).await.unwrap();
    fn_cfg::insert(
        app.db(),
        &fn_cfg::NewFnConfig {
            fiscal_number: FN.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .expect("seed FN config");
    for cashier in [CASHIER_A, CASHIER_B] {
        ops_repo::insert(
            app.db_secure(),
            &ops_repo::NewOperator {
                operator_id: cashier.to_string(),
                fiscal_number: FN.into(),
                name: "Cashier".into(),
                key_path: format!("/tmp/k-{FN}-{cashier}.dat"),
                key_pass_enc: Coding::encode(b"secret1").expect("encode test password"),
            },
        )
        .await
        .expect("seed operator");
    }
    prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
        .await
        .expect("bootstrap FN defaults");
    sqlx::query(
        "INSERT INTO node_state \
         (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
          backend_profile_id, transport_profile_id) \
         VALUES (?, ?, ?, NULL, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Closed.as_str())
    .execute(app.db())
    .await
    .unwrap();
    let tax = TaxService::new();
    let registry = bindings(&app, &tax).await;
    let wp: Arc<dyn WritePathEntry> = Arc::new(InlineWritePath::new(app.clone(), registry.clone()));
    Gateway {
        app,
        wp,
        tax,
        registry,
        cfg,
        config_path,
        _dir: dir,
    }
}

async fn bindings(app: &App, tax: &Arc<TaxService>) -> Arc<BindingsRegistry> {
    let dps: Arc<dyn DpsChannel> = tax.clone();
    Arc::new(
        BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &FixtureLoader)
            .await
            .expect("build_from_db"),
    )
}

impl Gateway {
    /// The service goes down and starts again over the same database (the seam closed): every
    /// handle of the old one is dropped, the new one boots and runs its boot reconciliation with
    /// the register's key. The tax service is the same.
    pub async fn restart(self) -> Gateway {
        let Gateway {
            app,
            wp,
            tax,
            registry,
            cfg,
            config_path,
            _dir,
        } = self;
        drop(wp);
        drop(registry);
        app.db().close().await;
        app.db_secure().close().await;
        drop(app);
        let app = App::boot(cfg.clone())
            .await
            .expect("the service starts again");
        let registry = bindings(&app, &tax).await;
        {
            let ctx = signing_ctx_for(CASHIER_A);
            let sign = fn_sign();
            let view = RuntimeView {
                dps: &*tax,
                signing_ctx: &ctx,
                fn_sign: &sign,
            };
            app.reconcile_pending_with(
                prro::services::reconciliation::ReconciliationRuntime::single_fn(view),
            )
            .await
            .expect("boot reconciliation");
        }
        let wp: Arc<dyn WritePathEntry> =
            Arc::new(InlineWritePath::new(app.clone(), registry.clone()));
        Gateway {
            app,
            wp,
            tax,
            registry,
            cfg,
            config_path,
            _dir,
        }
    }
}

#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub code: String,
    pub message: String,
}

pub async fn drive(g: &Gateway, cashier: &str, command: &str, idem: &str, payload: &str) -> Answer {
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"{command}","idempotency_key":"{idem}","cashier_id":"{cashier}","department":null,"return_check_number":null,"payload":{payload}}}"#
    );
    let cmd: CanonicalCommand = serde_json::from_str(&body).expect("parse wire command");
    let resp = handle_command(
        &cmd,
        FN,
        DriverId::new("drv-test").unwrap(),
        Protocol::Rest,
        g.app.db(),
        g.app.db_secure(),
        &*g.wp,
    )
    .await;
    let answer = match resp.body {
        IngressBody::Success(cr) => Answer {
            status: resp.http_status,
            code: cr.document_state,
            message: String::new(),
        },
        IngressBody::Error(er) => Answer {
            status: resp.http_status,
            code: er.error_code,
            message: er.error_message,
        },
        IngressBody::XReport(_) => unreachable!("no X-report is driven here"),
    };
    eprintln!(
        "TRACE {command} {idem} by {cashier} -> {} {} {}",
        answer.status, answer.code, answer.message
    );
    answer
}

/// Drive a document that must be issued offline (a fixture step).
pub async fn issue(g: &Gateway, cashier: &str, command: &str, idem: &str, payload: &str) {
    let answer = drive(g, cashier, command, idem, payload).await;
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (200, "OFFLINE_LOCAL_ACK"),
        "{command} {idem}: {answer:?}"
    );
}

/// Drive a document that must be accepted online (a fixture step).
pub async fn issue_online(g: &Gateway, cashier: &str, command: &str, idem: &str, payload: &str) {
    let answer = drive(g, cashier, command, idem, payload).await;
    assert_eq!(
        (answer.status, answer.code.as_str()),
        (200, "ACK"),
        "{command} {idem}: {answer:?}"
    );
}

/// The write path as the service's binding runs it, in the caller's own task: dropped with it. A
/// request that names no cashier goes on as it came: the binding's step that names him is not run.
pub struct InThisTask<'g>(pub &'g Gateway);
#[async_trait]
impl WritePathEntry for InThisTask<'_> {
    async fn fiscalize(
        &self,
        row: &prro::db::repositories::ingress_inbox::InboxRow,
    ) -> Result<
        prro::runtime::ingress::seam::FiscalOutcome,
        prro::runtime::ingress::seam::FiscalError,
    > {
        use prro::services::time_budget::TimeBudgetGate;
        let app = &self.0.app;
        let binding = self.0.registry.get(FN).expect("the register's binding");
        let sign_ctx = binding
            .signer_for(row.signed_by_cashier_id.as_deref())
            .expect("the cashier's key");
        let gate = app.acquire_fn_gate(FN).await;
        let toggles = app.config().offline.enforcement_toggles();
        prro::services::write_path::inline::run(
            app.db(),
            app.db_secure(),
            binding.dps.as_ref(),
            sign_ctx,
            &fn_sign(),
            &gate,
            row,
            TimeBudgetGate::new(&SystemClock, toggles).with_register_keys(binding),
        )
        .await
    }
}

/// The ledger an earlier version (up to 0.2.5) left: an offline shift opening that names no cashier
/// refused after the session's BEGIN was issued for it. A cash program's request can no longer
/// leave it (`tests/begin_alone_still_reachable.rs`); a register updated over it still holds it.
pub async fn an_opening_refused_after_the_begin(g: &Gateway, idem: &str) {
    let body = format!(
        r#"{{"schema_version":"1.0","fiscal_number":"{FN}","command_type":"SHIFT_OPEN","idempotency_key":"{idem}","payload":{NO_GOODS}}}"#
    );
    let answer = handle_command(
        &serde_json::from_str(&body).expect("parse wire command"),
        FN,
        DriverId::new("drv-test").unwrap(),
        Protocol::Rest,
        g.app.db(),
        g.app.db_secure(),
        &InThisTask(g),
    )
    .await;
    let IngressBody::Error(refusal) = answer.body else {
        panic!(
            "fixture: the opening is refused, not {}",
            answer.http_status
        );
    };
    assert_eq!(
        (answer.http_status, refusal.error_code.as_str()),
        (422, "SHIFT_OPEN_MISSING_CASHIER"),
        "fixture: the opening is refused"
    );
}

pub async fn go_offline(g: &Gateway, codes: usize) {
    prro::admin::go_offline(g.app.db(), FN, "the link is lost")
        .await
        .expect("GO_OFFLINE");
    let codes: Vec<String> = (0..codes).map(|i| format!("STOP-{i}")).collect();
    prro::admin::seed_dps_offline_codes(g.app.db(), FN, &codes)
        .await
        .expect("seed codes");
}

/// The grounds the verdict of [`deregister`] rests on: "not registered", twice.
pub fn not_registered_twice() -> Vec<Value> {
    vec![
        serde_json::json!({ "at": "2026-12-27T08:00:00Z", "code": -13 }),
        serde_json::json!({ "at": "2026-12-27T09:00:01Z", "code": -13 }),
    ]
}

/// The verdict's step on the register: both gates, then the mover's one transaction.
pub async fn deregister(g: &Gateway) -> prro::services::deregistered::Deregistration {
    let (_reconcile, gate) = g.app.deregistration_gates(FN).await;
    prro::db::tx::with_immediate(g.app.db(), move |tx| {
        Box::pin(async move {
            let readings = not_registered_twice();
            prro::services::deregistered::deregister_tx(tx, &gate, FN, &readings, Some("test"))
                .await
        })
    })
    .await
    .unwrap()
}

pub fn fn_sign() -> CheckSignBlob {
    CheckSignBlob(vec![0xAB, 0xCD])
}

/// The return-online probe: the link is back, the register `GOING_ONLINE`.
pub async fn link_back(g: &Gateway) {
    let probe = return_online_probe::run_tick_for_fn(g.app.db(), &*g.tax, FN, &fn_sign()).await;
    assert!(probe.is_ok(), "{probe:?}");
    assert_eq!(
        node_mode(g.app.db()).await,
        "GOING_ONLINE",
        "fixture: link back"
    );
}

/// One drain tick, as the supervisor's drain runs it.
pub async fn drain_tick(g: &Gateway) -> Result<DrainSummary, String> {
    let ctx = signing_ctx_for(CASHIER_A);
    let sign = fn_sign();
    let view = RuntimeView {
        dps: &*g.tax,
        signing_ctx: &ctx,
        fn_sign: &sign,
    };
    let ran = g.app.drain_offline_backlog_with(FN, &view).await;
    eprintln!("TRACE drain tick: {ran:?}");
    ran.map_err(|e| format!("{e:?}"))
}

/// `(backlog_size_before, advanced_to_ack, finalized)` of one drain tick.
pub async fn tick(g: &Gateway) -> (usize, usize, bool) {
    let s = drain_tick(g).await.expect("a drain tick");
    (s.backlog_size_before(), s.advanced_to_ack(), s.finalized())
}

/// The drain's tick that meets the refused send: the register stops.
pub async fn stop(g: &Gateway) {
    let ran = drain_tick(g).await.expect("the drain tick");
    assert!(!ran.finalized());
    assert_eq!(
        node_mode(g.app.db()).await,
        "STOP_MODE",
        "fixture: the refusal stops the register"
    );
}

/// The reservation awaiting the operator's ruling, as hex (the command line's argument).
pub async fn pending_reservation_hex(pool: &SqlitePool) -> String {
    let rid: Vec<u8> = sqlx::query_scalar(
        "SELECT reservation_id FROM delivery_reservation \
         WHERE fiscal_number = ? AND apply_state = 'PENDING_APPLY'",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .expect("a reservation awaits the ruling");
    rid.iter().map(|b| format!("{b:02x}")).collect()
}

/// A shift opened ONLINE (with an online sale), the link lost, three offline sales; the link
/// back, and the drain's send of the SECOND offline sale is refused `code`: the register stops,
/// the shift in manual reconciliation (edge 15). Returns the shift.
pub async fn stopped_online_shift(g: &Gateway, code: i32) -> ShiftId {
    let pool = g.app.db();
    issue_online(g, CASHIER_A, "SHIFT_OPEN", "online-open", NO_GOODS).await;
    let shift = current(pool).await;
    issue_online(g, CASHIER_A, "SELL", "online-sell", CASH_SALE).await;
    go_offline(g, 10).await;
    for i in 1..=3 {
        issue(
            g,
            CASHIER_A,
            "SELL",
            &format!("offline-sell-{i}"),
            CASH_SALE,
        )
        .await;
    }
    link_back(g).await;
    g.tax.reject_send_with(2, code); // the BEGIN, the first sale, the second ← refused
    stop(g).await;
    shift
}

// ─── the service's entrances ──────────────────────────────────────────────────

/// The service's ONE action runner over this gateway's app and registry.
pub fn runner(g: &Gateway) -> Arc<ActionRunner> {
    Arc::new(ActionRunner::in_service(
        g.app.clone(),
        RegistryHandle::fixed(g.registry.clone()),
    ))
}

/// The running service's control channel (its mark, the key file), as `prro serve` opens it.
pub struct Channel {
    shutdown: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<anyhow::Result<()>>,
    _serving: prro::runtime::singleton::PidLock,
}

pub async fn open_channel(g: &Gateway, runner: Arc<ActionRunner>) -> Channel {
    use prro::runtime::control;
    let serving =
        prro::runtime::singleton::acquire_serving(&g.cfg.database.db_path).expect("the mark");
    let cfg = prro::config::ControlCfg {
        enabled: true,
        listen: "127.0.0.1:0".into(),
    };
    let listener = control::bind_if_enabled(&cfg)
        .await
        .expect("bind")
        .expect("enabled");
    let addr = listener.local_addr().unwrap();
    let published = control::publish_key(&g.cfg.database.db_path, addr).expect("key");
    let key = published.key().to_string();
    let state = control::ControlState::new(runner, &key, g.app.db().clone());
    let (shutdown, rx) = tokio::sync::watch::channel(false);
    let handle = tokio::spawn(control::serve(listener, state, published, rx));
    Channel {
        shutdown,
        handle,
        _serving: serving,
    }
}

impl Channel {
    pub async fn close(self) {
        let _ = self.shutdown.send(true);
        self.handle.await.expect("join").expect("serve");
    }
}

/// The admin page's router with `runner`.
pub fn admin_router(g: &Gateway, runner: Arc<ActionRunner>) -> axum::Router {
    let state = prro::admin_ui::AdminUiState::with_clock(
        g.app.db().clone(),
        g.app.db_secure().clone(),
        None,
        crate::admin_ui_common::BOUND.parse().unwrap(),
        Arc::new(SystemClock),
        10,
    )
    .with_actions(runner);
    prro::admin_ui::router(state)
}

/// A local port that accepts a connection and closes it at once: a TLS handshake against it fails
/// before the request is written (the transport's `LocalHandshakeFailure`).
pub async fn accept_and_close_relay() -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    addr
}

/// Time passes beyond the resend window of every attempt so far: every trace row's start and wire
/// start move back by the window and a second (the window is judged by SQLite's clock).
pub async fn let_the_window_pass(pool: &SqlitePool) {
    let back = format!(
        "-{} seconds",
        prro::services::reconciliation::held_resolution::HELD_RESEND_MIN_GAP_SECS + 1
    );
    sqlx::query(
        "UPDATE transport_trace SET started_at = datetime(started_at, ?), \
                wire_call_started_at = datetime(wire_call_started_at, ?)",
    )
    .bind(&back)
    .bind(&back)
    .execute(pool)
    .await
    .unwrap();
}

/// Every dead END of an offline session (refused, never signed, ruled out) died `secs` seconds ago;
/// nothing else of its row moves (the table's own trigger, away meanwhile, would write `updated_at`
/// over).
pub async fn end_refused_ago(pool: &SqlitePool, secs: i64) {
    let trigger: String =
        sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'fd_updated_at'")
            .fetch_one(pool)
            .await
            .unwrap();
    let aged = format!(
        "UPDATE fiscal_documents SET updated_at = datetime('now', '-{secs} seconds') \
         WHERE doc_type = 'OFFLINE_SESSION_END' \
           AND (state IN ('REJECTED', 'ABORTED') OR chain_superseded_at IS NOT NULL)"
    );
    // One transaction on one connection: another connection of the pool may still know the old
    // schema.
    let mut tx = pool.begin().await.unwrap();
    for sql in ["DROP TRIGGER fd_updated_at", &aged, &trigger] {
        sqlx::query(sql).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
}

/// The stored signed file of the document of request `idem`.
pub async fn stored_signed(pool: &SqlitePool, idem: &str) -> Vec<u8> {
    sqlx::query_scalar(
        "SELECT df.content FROM document_files df \
         JOIN fiscal_documents fd ON fd.document_id = df.document_id \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ? AND df.kind = 'SIGNED_XML'",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The server fiscal number of the document of request `idem`.
pub async fn server_number(pool: &SqlitePool, idem: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT fd.server_fiscal_no FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The real wire attempts (`is_probe = 0`) of the document of request `idem`.
pub async fn wire_attempts(pool: &SqlitePool, idem: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM transport_trace tt \
         JOIN fiscal_documents fd ON fd.document_id = tt.document_id \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ? AND tt.is_probe = 0",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

// ─── probes ──────────────────────────────────────────────────────────────────

pub fn shift_id(bytes: Vec<u8>) -> ShiftId {
    ShiftId::from_bytes(bytes.try_into().expect("16-byte shift id"))
}

pub fn hex(id: ShiftId) -> String {
    id.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

pub async fn node_mode(pool: &SqlitePool) -> String {
    sqlx::query_scalar("SELECT mode FROM node_state WHERE fiscal_number = ?")
        .bind(FN)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The projection: `(shift_state, current_shift_id)`.
pub async fn projection(pool: &SqlitePool) -> (String, Option<ShiftId>) {
    let (state, current): (String, Option<Vec<u8>>) = sqlx::query_as(
        "SELECT shift_state, current_shift_id FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    (state, current.map(shift_id))
}

pub async fn current(pool: &SqlitePool) -> ShiftId {
    projection(pool).await.1.expect("a current shift")
}

pub async fn row_state(pool: &SqlitePool, id: ShiftId) -> String {
    sqlx::query_scalar("SELECT state FROM shifts WHERE shift_id = ?")
        .bind(id.as_bytes().to_vec())
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Every shift row of FN, oldest first: `(id, state)`.
pub async fn shift_rows(pool: &SqlitePool) -> Vec<(String, String)> {
    let rows: Vec<(Vec<u8>, String)> =
        sqlx::query_as("SELECT shift_id, state FROM shifts WHERE fiscal_number = ? ORDER BY rowid")
            .bind(FN)
            .fetch_all(pool)
            .await
            .unwrap();
    rows.into_iter()
        .map(|(id, state)| (hex(shift_id(id)), state))
        .collect()
}

/// The state of the document of request `idem`.
pub async fn doc_state(pool: &SqlitePool, idem: &str) -> String {
    sqlx::query_scalar(
        "SELECT fd.state FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The offline number of the document of request `idem` (`offline_dps_code`).
pub async fn offline_number(pool: &SqlitePool, idem: &str) -> String {
    sqlx::query_scalar(
        "SELECT fd.offline_dps_code FROM fiscal_documents fd \
         JOIN ingress_inbox i ON i.request_id = fd.request_id \
         WHERE i.idempotency_key = ? AND fd.fiscal_number = ?",
    )
    .bind(idem)
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap()
}

pub async fn session_states(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT state FROM offline_sessions WHERE fiscal_number = ? ORDER BY rowid")
        .bind(FN)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// `(entity_id, payload)` of every row of `event`, oldest first.
pub async fn audit_rows(pool: &SqlitePool, event: &str) -> Vec<(String, Value)> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT entity_id, COALESCE(event_payload_json, '{}') FROM audit_log \
         WHERE event_type = ? ORDER BY audit_id",
    )
    .bind(event)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(entity, payload)| (entity, serde_json::from_str(&payload).unwrap()))
        .collect()
}

/// `(event_type, severity)` of every audit row after `after` (an `audit_id`), oldest first.
pub async fn audit_since(pool: &SqlitePool, after: i64) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT event_type, severity FROM audit_log WHERE audit_id > ? ORDER BY audit_id",
    )
    .bind(after)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The newest `audit_id` (0 with no row).
pub async fn audit_mark(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COALESCE(MAX(audit_id), 0) FROM audit_log")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// What a refused ruling may not change: the node, the documents, the reservations, the
/// sessions, the codes, the shift rows and the projection.
pub async fn ledger(pool: &SqlitePool) -> String {
    #[allow(clippy::type_complexity)]
    let node: (
        String,
        String,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        i64,
        Option<Vec<u8>>,
    ) = sqlx::query_as(
        "SELECT mode, shift_state, current_shift_id, last_known_unsigned_xml_sha256, next_lnd, \
                active_delivery_reservation_id FROM node_state WHERE fiscal_number = ?",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    #[allow(clippy::type_complexity)]
    let docs: Vec<(i64, String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT lnd, doc_type, state, server_fiscal_no, chain_superseded_at \
         FROM fiscal_documents WHERE fiscal_number = ? ORDER BY lnd",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    let reservations: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT state, apply_state FROM delivery_reservation WHERE fiscal_number = ? \
         ORDER BY rowid",
    )
    .bind(FN)
    .fetch_all(pool)
    .await
    .unwrap();
    let consumed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM offline_codes WHERE fiscal_number = ? AND consumed_at IS NOT NULL",
    )
    .bind(FN)
    .fetch_one(pool)
    .await
    .unwrap();
    format!(
        "{node:?} {docs:?} {reservations:?} {:?} {consumed} {:?}",
        session_states(pool).await,
        shift_rows(pool).await
    )
}
