//! bd `PRRO_GATE-yeue` — a key that signs nothing for ONE document, then works again, in the lane
//! where production's own loops and a bad link stand around the moment.
//!
//! [`Op::KeyFails`]: `signs` more signatures of the register's key come out, the next one does not,
//! whoever asked for it — a request of the cash program, or a round: the session's END, a request
//! for offline codes, a tail signed again. The key is not the process's: a restart finds it as it
//! was. Judged:
//!
//! * S1 — a request whose document nobody signed is answered `500 SIGN_FAILED`; one whose session's
//!   BEGIN nobody signed, `503 OFFLINE_SESSION_BEGIN_PENDING`; the document is `ABORTED`;
//! * S2 — the register's shift is where it was before the request, and the next Z carries the number
//!   this one would have;
//! * P3 — nothing of a refused request is issued; P1 — the chain's seed is the last issued
//!   document's;
//! * P4 — that one request may go unsold with the link down, the next one sells;
//! * P5 — the register is WORKING by itself, its shift as the cashier was told; P6 — no Critical row.
//!
//! A shift the key could not open ends in `ERROR`, as one whose opening the tax service refused, and
//! stops nothing.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use proptest::prelude::*;
use prro::crypto::errors::{CryptoError, SignKind};
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::invariant_scan::Violation;
use prro::services::write_path::stage_sign::SigningContext;

use super::{active_hold, gateway, person, Answer, Case, Down, Kind, Op};
use crate::rounded_request::Bits;

const S1: &str = "S1 (what nobody signed is told so, and aborted)";
const S2: &str = "S2 (a shift document nobody signed leaves the shift where it was)";

const BEGIN: &str = "OFFLINE_SESSION_BEGIN";
const END: &str = "OFFLINE_SESSION_END";
const RECEIPT: &str = "a receipt";

/// The gateway leaves an END its key did not sign `PREPARED` until the next drain signs it, where
/// the ledger's rule is that no document rests so (`StuckNonTerminalDoc`). Masked in P1 alone.
pub const FINDING_END: &str = "SIGNING-1: an END nobody signed rests PREPARED until the next drain";

/// [`Case::nobody_signed_it`]: the document was an offline one.
pub(super) const OFFLINE: bool = true;

// ─── the key ──────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Key {
    /// It fails after so many signatures.
    fails_after: Option<u8>,
    /// What it did not sign, until somebody looks.
    unsigned: Vec<&'static str>,
}

thread_local! {
    /// By cashier. A case lives on one thread, and the key outlives the gateway's process.
    static KEYS: RefCell<HashMap<String, Key>> = RefCell::default();
}

fn with_key<T>(cashier: &str, f: impl FnOnce(&mut Key) -> T) -> T {
    KEYS.with(|keys| f(keys.borrow_mut().entry(cashier.to_string()).or_default()))
}

/// Every key works: a case begins, or its settle.
pub(super) fn every_key_works() {
    KEYS.with(|keys| {
        (keys.borrow_mut().values_mut()).for_each(|key| key.fails_after = None);
    });
}

/// What is being signed, by its own XML.
fn what(xml: &[u8]) -> &'static str {
    let has = |mark: &str| xml.windows(mark.len()).any(|w| w == mark.as_bytes());
    [
        ("<C T=\"108\"", "SHIFT_OPEN"),
        ("<C T=\"109\"", BEGIN),
        ("<C T=\"110\"", END),
        ("<C T=\"112\"", "a request for codes"),
        ("<Z ", "Z_REPORT"),
    ]
    .into_iter()
    .find(|(mark, _)| has(mark))
    .map_or(RECEIPT, |(_, name)| name)
}

struct Signer {
    inner: Arc<dyn CryptoProvider>,
    cashier: String,
}

/// The loaded key of `cashier`, as the case leaves it.
pub fn behind_its_key(cashier: &str, mut ctx: SigningContext) -> SigningContext {
    ctx.provider = Arc::new(Signer {
        inner: ctx.provider,
        cashier: cashier.to_string(),
    });
    ctx
}

#[async_trait::async_trait]
impl CryptoProvider for Signer {
    async fn sign_cms_detached(
        &self,
        request: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        let fails = with_key(&self.cashier, |key| {
            let now = key.fails_after == Some(0);
            key.fails_after = key.fails_after.and_then(|n| n.checked_sub(1));
            if now {
                key.unsigned.push(what(request.canonical_xml));
            }
            now
        });
        if fails {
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

// ─── the steps ────────────────────────────────────────────────────────────────────

/// At most so many failures among the lane's own steps.
const AT_MOST: usize = 2;

/// Of a hundred such steps, before how many the key fails.
fn chance(op: &Op) -> u64 {
    match op {
        Op::ZReport { .. } | Op::ShiftOpen { .. } => 20,
        Op::Doc { .. } | Op::Ticks(_) => 3,
        _ => 0,
    }
}

/// Put [`Op::KeyFails`] before some steps of a drawn case. A pure function of what was drawn, like
/// `rounding::with_rounding`: it makes no wire call, so the drop marks fall where they fell, and
/// nothing is put after a kill mark, which is for the next step only. Where the key fails at once,
/// the request nobody signed is mostly one more, put before the drawn one: a seed keeps its story.
pub fn with_a_failing_key(ops: Vec<Op>) -> Vec<Op> {
    let case = format!("{ops:?}");
    let mut put = 0;
    let mut out: Vec<Op> = Vec::with_capacity(ops.len() + AT_MOST);
    for (i, op) in ops.into_iter().enumerate() {
        let mut bits = Bits::of("a failing key", &case, i);
        let free = put < AT_MOST && !matches!(out.last(), Some(Op::Kill { .. }));
        if free && bits.below(100) < chance(&op) {
            put += 1;
            let reg = match &op {
                Op::ZReport { reg } | Op::ShiftOpen { reg } | Op::Doc { reg, .. } => *reg,
                _ => 0,
            };
            let signs = u8::from(bits.below(4) == 0);
            out.push(Op::KeyFails { reg, signs });
            let request = !matches!(op, Op::Ticks(_));
            if request && signs == 0 && bits.below(6) != 0 {
                out.push(op.clone());
            }
        }
        out.push(op);
    }
    out
}

/// A moment the lane's own steps meet too rarely.
#[derive(Debug, Clone, Copy)]
enum Moment {
    OnlineZ,
    OnlineOpening,
    /// The session's first document, or not.
    OfflineZ {
        sold: bool,
    },
    OfflineOpening,
    /// The answer of an online sale is lost and the register sells over it.
    ZOverAHeldReceipt {
        took: bool,
    },
    /// The link is gone in the middle of the drain.
    ZOverAnInterruptedDrain {
        n: usize,
        took: bool,
    },
    /// The link comes back: the session's END, then the request for codes (a small pool).
    Return,
}

fn sale(reg: usize) -> Op {
    Op::Doc {
        reg,
        kind: Kind::Sale,
    }
}

fn moment(reg: usize, moment: Moment, signs: u8) -> Vec<Op> {
    let down = Op::LinkDown(Down::Refused);
    let fails = Op::KeyFails { reg, signs };
    let z = Op::ZReport { reg };
    let open = Op::ShiftOpen { reg };
    let mut ops = vec![Op::LinkUp, Op::Ticks(3), open.clone()];
    ops.extend(match moment {
        Moment::OnlineZ => vec![sale(reg), fails, z],
        Moment::OnlineOpening => vec![z, fails, open],
        Moment::OfflineZ { sold: true } => vec![down, sale(reg), fails, z],
        Moment::OfflineZ { sold: false } => vec![down, fails, z],
        Moment::OfflineOpening => vec![down, z, fails, open],
        Moment::ZOverAHeldReceipt { took } => vec![
            Op::DropAt { n: 1, took },
            sale(reg),
            Op::Ticks(3),
            sale(reg),
            fails,
            z,
        ],
        Moment::ZOverAnInterruptedDrain { n, took } => vec![
            down,
            sale(reg),
            sale(reg),
            Op::DropAt { n, took },
            Op::Ticks(2),
            fails,
            z,
        ],
        Moment::Return => vec![down, sale(reg), fails, Op::LinkUp, Op::Ticks(10)],
    });
    ops
}

fn block(regs: usize) -> impl Strategy<Value = Vec<Op>> {
    let met = prop_oneof![
        2 => Just(Moment::OnlineZ),
        2 => Just(Moment::OnlineOpening),
        2 => any::<bool>().prop_map(|sold| Moment::OfflineZ { sold }),
        2 => Just(Moment::OfflineOpening),
        3 => any::<bool>().prop_map(|took| Moment::ZOverAHeldReceipt { took }),
        3 => (2..=6_usize, any::<bool>())
            .prop_map(|(n, took)| Moment::ZOverAnInterruptedDrain { n, took }),
        2 => Just(Moment::Return),
    ];
    (0..regs, met, 0..=1_u8, 0..6_u8).prop_map(|(reg, met, signs, after)| {
        let mut ops = moment(reg, met, signs);
        let z = Op::ZReport { reg };
        let open = Op::ShiftOpen { reg };
        ops.extend(match after {
            0 => vec![],
            1 => vec![z, open],
            2 => vec![Op::Reboot, z],
            3 => vec![Op::LinkUp, Op::Ticks(10), z, open],
            4 => vec![Op::ReplayLast { reg }, sale(reg)],
            _ => vec![open, sale(reg), z],
        });
        ops
    })
}

/// A case of the lane: a few of the link lane's own steps and one or two such moments.
pub fn case(regs: usize) -> impl Strategy<Value = Vec<Op>> {
    let own = proptest::collection::vec(super::own_block(regs), 1..=6)
        .prop_map(|blocks| blocks.into_iter().flatten().collect::<Vec<Op>>());
    let blocks = proptest::collection::vec((any::<prop::sample::Index>(), block(regs)), 1..=2);
    (own, blocks, any::<bool>()).prop_map(|(own, blocks, few)| {
        let mut ops = person::with_the_person(own, (None, blocks));
        if few {
            ops.insert(0, Op::Codes(gateway::Pool::Few));
        }
        ops
    })
}

// ─── what is judged ───────────────────────────────────────────────────────────────

/// The register before a request.
pub(super) struct Before {
    shift: String,
    next_z: i64,
    held: Option<bool>,
}

impl Case {
    pub(super) fn key_fails(&mut self, reg: usize, signs: u8) {
        let cashier = self.lane.registers[reg].cashier.clone();
        with_key(&cashier, |key| key.fails_after = Some(signs));
    }

    /// What the register's key did not sign since the last look.
    fn unsigned(&self, reg: usize) -> Vec<&'static str> {
        with_key(&self.lane.registers[reg].cashier, |key| {
            std::mem::take(&mut key.unsigned)
        })
    }

    async fn shift_and_next_z(&self, reg: usize) -> (String, i64) {
        sqlx::query_as(
            "SELECT shift_state, next_z_report_number FROM node_state WHERE fiscal_number = ?",
        )
        .bind(&self.lane.registers[reg].fn_id)
        .fetch_one(self.lane.db())
        .await
        .unwrap()
    }

    /// What the rounds and the starts did not sign: they come to it again by themselves (P5).
    pub(super) fn unsigned_by_the_gateway_itself(&mut self) {
        for reg in 0..self.lane.registers.len() {
            for what in self.unsigned(reg) {
                self.note(format!("nobody signed {what} of r{reg} (not a request's)"));
                self.person.count(format!("signing: in a round, {what}"));
                if what == END {
                    let fn_id = self.lane.registers[reg].fn_id.clone();
                    // Made by a person's press: the hour does not bind it, whoever sends it (E1).
                    if matches!(self.ops.get(self.step), Some(Op::Person { .. })) {
                        self.refused_ends.remove(&fn_id);
                    }
                    self.an_end_unsigned.insert(fn_id);
                }
            }
        }
    }

    pub(super) async fn before_the_signature(&mut self, reg: usize) -> Before {
        self.unsigned_by_the_gateway_itself();
        self.nobody_signed_it = None;
        let (shift, next_z) = self.shift_and_next_z(reg).await;
        let fn_id = self.lane.registers[reg].fn_id.clone();
        Before {
            shift,
            next_z,
            held: active_hold(self.lane.db(), &fn_id).await.map(|h| h.online),
        }
    }

    /// S1 and S2, after the request's answer (none: the process died).
    pub(super) async fn s1_s2_nobody_signed(
        &mut self,
        reg: usize,
        before: Before,
        answer: Option<&Answer>,
    ) {
        let unsigned = self.unsigned(reg).first().copied();
        if let Some((what, answer)) = unsigned.zip(answer) {
            // The session it was for may be open with a BEGIN in it.
            self.w.regs[reg].in_delivery = true;
            let told = if what == BEGIN {
                (503, "OFFLINE_SESSION_BEGIN_PENDING")
            } else {
                (500, "SIGN_FAILED")
            };
            let fn_id = self.lane.registers[reg].fn_id.clone();
            let newest = gateway::ledger(self.lane.db(), &fn_id).await.pop();
            let newest = newest.expect("the document nobody signed");
            self.nobody_signed_it = Some(newest.offline_code.is_some());
            let of_it = match what {
                RECEIPT => !super::is_shift_doc(&newest.doc_type),
                _ => newest.doc_type == what,
            };
            if (answer.status, answer.code.as_str()) != told || !of_it || newest.state != "ABORTED"
            {
                self.fail(
                    S1,
                    format!("nobody signed {what} of r{reg}: told {answer:?}, {newest:?}"),
                );
            }
            let (shift, next_z) = self.shift_and_next_z(reg).await;
            if (&shift, next_z) != (&before.shift, before.next_z) {
                self.note_the_last_rows().await;
                self.fail(
                    S2,
                    format!(
                        "nobody signed {what} of r{reg}: the shift was {}, the next Z {}; now \
                         {shift}, {next_z}",
                        before.shift, before.next_z
                    ),
                );
            }
            let lane = match (newest.offline_code.is_some(), before.held) {
                (false, _) => "online",
                (true, None) => "offline",
                (true, Some(true)) => "offline over a held online receipt",
                (true, Some(false)) => "offline over an interrupted drain",
            };
            self.person.count(format!("signing: {what} {lane}"));
        }
    }

    /// Was it the session's END that the key did not sign in this step?
    pub(super) fn nobody_signed_an_end(&self, reg: usize) -> bool {
        with_key(&self.lane.registers[reg].cashier, |key| {
            key.unsigned.contains(&END)
        })
    }

    /// [`FINDING_END`], on a register whose END the key did not sign and only while that END rests.
    pub(super) async fn but_for_an_end_nobody_signed(
        &mut self,
        violations: Vec<Violation>,
    ) -> Vec<Violation> {
        let mut resting: Vec<String> = Vec::new();
        for fn_id in self.an_end_unsigned.clone() {
            let docs = gateway::ledger(self.lane.db(), &fn_id).await;
            let its = docs
                .into_iter()
                .filter(|d| d.doc_type == END && d.state == "PREPARED")
                .map(|d| d.document_id);
            let before = resting.len();
            resting.extend(its);
            if resting.len() == before {
                self.an_end_unsigned.remove(&fn_id);
            }
        }
        let known = |v: &Violation| {
            matches!(v, Violation::StuckNonTerminalDoc { document_id_hex, .. }
                     if resting.contains(document_id_hex))
        };
        let found = violations.len();
        let others: Vec<Violation> = violations.into_iter().filter(|v| !known(v)).collect();
        if others.len() != found {
            self.findings.insert(FINDING_END);
        }
        others
    }

    /// The register's shifts in `ERROR` whose opening nobody signed: nothing waits for them.
    pub(super) async fn openings_nobody_signed(&self, fn_id: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM shifts s WHERE s.fiscal_number = ? AND s.state = 'ERROR' \
               AND EXISTS (SELECT 1 FROM fiscal_documents d WHERE d.shift_id = s.shift_id \
                             AND d.doc_type = 'SHIFT_OPEN' AND d.state = 'ABORTED')",
        )
        .bind(fn_id)
        .fetch_one(self.lane.db())
        .await
        .unwrap()
    }
}

/// «Передати ще раз» makes the session's next END, and nobody signed it: the press says it failed,
/// and the END stays `PREPARED` for the next drain, which signs it. Its own rows — the document, its
/// request, the previous request closed, the register's counter — are taken out of `changes` (P7).
pub(super) fn without_the_end_nobody_signed(changes: Vec<String>) -> Vec<String> {
    let new_in = |c: &str, table: &str| c.starts_with(table) && c.contains("]: new [");
    let its_document = |c: &str| {
        new_in(c, "fiscal_documents[")
            && c.contains("\"doc_type='OFFLINE_SESSION_END'\"")
            && c.contains("\"state='PREPARED'\"")
    };
    let its_request = |c: &str| {
        new_in(c, "ingress_inbox[") && c.contains("\"operation_type='OFFLINE_SESSION_END'\"")
    };
    let closed = |c: &str| {
        c.starts_with("ingress_inbox[")
            && (c.ends_with("]: status='PROCESSING' -> status='REJECTED'")
                || c.contains("]: processed_at=NULL -> "))
    };
    let counter = |c: &str| {
        c.starts_with("node_state[")
            && (c.contains("]: next_lnd=") || c.contains("]: updated_at="))
    };
    let made = changes.iter().filter(|c| its_document(c)).count() == 1;
    changes
        .into_iter()
        .filter(|c| !(made && (its_document(c) || its_request(c) || closed(c) || counter(c))))
        .collect()
}

/// Demanded of `harness_link_signing`.
const SIGNING_REACH: &[&str] = &[
    "signing: SHIFT_OPEN online",
    "signing: SHIFT_OPEN offline",
    "signing: Z_REPORT online",
    "signing: Z_REPORT offline",
    "signing: Z_REPORT offline over a held online receipt",
    "signing: Z_REPORT offline over an interrupted drain",
    "signing: a receipt online",
    "signing: a receipt offline",
    "signing: OFFLINE_SESSION_BEGIN offline",
    "signing: in a round, OFFLINE_SESSION_END",
    "signing: in a round, a request for codes",
];

/// The counters above; gives the ones not reached.
pub fn print_signing() -> Vec<&'static str> {
    let guard = super::STATS.lock().unwrap();
    let of = |name: &str| {
        (guard.as_ref())
            .and_then(|s| s.person.get(name).copied())
            .unwrap_or(0)
    };
    for name in SIGNING_REACH {
        eprintln!("TRACE   key   {:>5}  {name}", of(name));
    }
    (SIGNING_REACH.iter())
        .filter(|name| of(name) == 0)
        .copied()
        .collect()
}
