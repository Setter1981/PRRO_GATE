//! P12 — no terminal refusal for a document the tax service took.
//!
//! For every request of a case: if the simulated server took a document of it, no answer its key
//! was given — the first or any replay — is a TERMINAL refusal. Accepted is right; "in progress"
//! (202) is right too (P2's end demands that it became accepted). The cashier who is told "refused"
//! rings the sale again: two receipts for one purchase. NO fault window excuses it — P3 and the
//! "read answers" lane's R2 look at the same pair, but each admits what its lane's findings left
//! behind; this property is judged over their heads, at the end of the case.
//!
//! **Taken** — by the server's own list of what it accepted (`PeerLedger::wire_issues`): the
//! documents it took while the gateway was answering this very request, whatever the ledger says of
//! them, and the request's documents by the ledger's link (an offline receipt is taken later, by a
//! drain).
//!
//! **Terminal** — a refusal after which the key is closed: the request's inbox row stands
//! `REJECTED` / `ERROR` right after the answer, or the answer is one of the replay's own final
//! refusals ([`FINAL_CODES`]). A refusal that leaves the key open (503 while the register is
//! stopped: nothing recorded, or the row still in progress) is not one; that a 503 with no document
//! made does leave it open is P14 ([`Given::nothing_made`]).
//!
//! **The masks** ([`P12_KNOWN`]) — by name, each reproduced by a directed test. There is none now:
//! the one there was, a "not accepted" ruling stored over a document the tax service holds, is
//! refused by the gateway (PRRO_GATE-dv7n; P16 of [`super::person`]). A document in manual
//! reconciliation that nobody ruled on has none: its replay answers `202 AWAITS_OPERATOR_RULING`, or
//! the receipt it was issued as offline (PRRO_GATE-3sjt), whatever finding sent it there; a refusal
//! over it is red.

use std::collections::BTreeMap;
use std::sync::Mutex;

use super::super::read_fault::ReadEvent;
use super::{documents_of, Case};

pub const P12: &str = "P12 (no terminal refusal for a document the tax service took)";

/// What `runtime/ingress/replay.rs` answers a recorded request that is over for good.
const FINAL_CODES: [&str; 4] = [
    "INBOX_REJECTED",
    "FISCAL_REJECTED",
    "DOC_ABORTED",
    "INBOX_LEDGER_DRIFT",
];

/// One answer a request's key was given, and what was wrong around it.
#[derive(Debug, Clone)]
pub struct Given {
    pub idem: String,
    /// `None`: the process died.
    pub status: Option<u16>,
    pub code: String,
    pub terminal: bool,
    /// Answered `503`, "try again later", and the request has no document: P14's word on the key.
    pub nothing_made: bool,
    /// The documents the server took while this answer was being made.
    taken: Vec<String>,
    /// The broken answers the gateway was given while making it.
    pub reads: Vec<ReadEvent>,
    /// The link as it was asked, and as it was answered; the read fault still live.
    around: String,
}

impl Given {
    fn text(&self) -> String {
        let status = (self.status).map_or("the process died".to_string(), |s| s.to_string());
        let reads: Vec<String> = (self.reads.iter())
            .map(|e| format!("{} to {}", e.kind.label(), e.caller))
            .collect();
        format!(
            "{status} {}; broken answers in it: {reads:?}; {}",
            self.code, self.around
        )
    }
}

/// One violation: a request the server took a document of, and its answers.
#[derive(Debug, Clone)]
pub struct Hit {
    pub reg: usize,
    pub idem: String,
    pub command: &'static str,
    pub document: String,
    pub state: String,
    /// The "read answers" finding that sent the document to manual reconciliation, if one did.
    pub finding: Option<&'static str>,
    /// The inbox reaper wrote that it closed this request over its failed document.
    pub reaped: bool,
    /// Its `chain_superseded_at` is set.
    pub superseded: bool,
    /// The answers in their order; `at` — the first terminal one.
    pub given: Vec<Given>,
    pub at: usize,
}

impl Hit {
    pub fn text(&self) -> String {
        let terminal = &self.given[self.at];
        let replay =
            (self.given.iter().skip(1).last()).map_or("never replayed".to_string(), Given::text);
        format!(
            "{} {} on r{}: the tax service took its document {} (now {} in the ledger, left so by \
             {:?}; closed by the inbox reaper: {})\nTRACE   superseded in the chain: {}; its first \
             answer: {}\nTRACE   the terminal \
             answer (number {} of {}): {}\nTRACE   its last replay: {replay}",
            self.idem,
            self.command,
            self.reg,
            self.document,
            self.state,
            self.finding,
            self.reaped,
            self.superseded,
            self.given[0].text(),
            self.at + 1,
            self.given.len(),
            terminal.text(),
        )
    }
}

/// One known case: what it is, and when a violation is it.
pub struct Known {
    pub id: &'static str,
    pub what: &'static str,
    pub condition: fn(&Hit) -> bool,
}

/// The known cases (see the module docs): none.
pub const P12_KNOWN: &[Known] = &[];

impl Case {
    /// The documents the server has taken of register `reg`, in its order.
    pub(super) fn taken_by_the_server(&self, reg: usize) -> Vec<String> {
        (self.lane.link.peer(&self.lane.registers[reg].fn_id))
            .wire_issues()
            .into_iter()
            .filter_map(|w| w.document_id)
            .collect()
    }

    /// Write down the answer just given to `idem` (`taken_before` — how many documents the server
    /// had taken when it was asked).
    pub(super) async fn p12_write_down(
        &mut self,
        reg: usize,
        idem: &str,
        answer: Option<&super::Answer>,
        taken_before: usize,
        asked_with: String,
    ) {
        let fn_id = self.lane.registers[reg].fn_id.clone();
        let row: Option<String> = sqlx::query_scalar(
            "SELECT status FROM ingress_inbox WHERE fiscal_number = ? AND idempotency_key = ?",
        )
        .bind(&fn_id)
        .bind(idem)
        .fetch_optional(self.lane.db())
        .await
        .unwrap();
        let refused = answer.is_some_and(|a| a.status >= 400);
        let code = answer.map(|a| a.code.clone()).unwrap_or_default();
        let closed = matches!(row.as_deref(), Some("REJECTED" | "ERROR"));
        let nothing_made = answer.is_some_and(|a| a.status == 503)
            && documents_of(self.lane.db(), &fn_id, idem).await.is_empty();
        self.given.push(Given {
            nothing_made,
            idem: idem.to_string(),
            status: answer.map(|a| a.status),
            terminal: refused && (closed || FINAL_CODES.contains(&code.as_str())),
            code,
            taken: self.taken_by_the_server(reg).split_off(taken_before),
            reads: (self.reads.as_ref())
                .map(|r| r.last_events().to_vec())
                .unwrap_or_default(),
            around: format!(
                "the link {asked_with} -> {:?}, the read fault {:?}",
                self.lane.link.state(),
                self.lane.link.read_fault(&fn_id)
            ),
        });
    }

    /// The answers request `idx`'s key was given, and its document the server took, if any.
    async fn p12_request(&self, idx: usize) -> (Vec<Given>, Option<String>) {
        let q = &self.w.reqs[idx];
        let given: Vec<Given> = (self.given.iter())
            .filter(|g| g.idem == q.idem)
            .cloned()
            .collect();
        let fn_id = self.lane.registers[q.reg].fn_id.as_str();
        let server = self.taken_by_the_server(q.reg);
        let docs = documents_of(self.lane.db(), fn_id, &q.idem).await;
        let its = (given.iter().flat_map(|g| g.taken.iter()))
            .chain(docs.iter().map(|(id, _, _)| id))
            .find(|id| server.contains(id))
            .cloned();
        (given, its)
    }

    /// Every violation of P12 in the case so far.
    async fn p12_hits(&self) -> Vec<Hit> {
        let mut hits = Vec::new();
        for (idx, q) in self.w.reqs.iter().enumerate() {
            let (given, Some(document)) = self.p12_request(idx).await else {
                continue;
            };
            let Some(at) = given.iter().position(|g| g.terminal) else {
                continue;
            };
            let fn_id = self.lane.registers[q.reg].fn_id.as_str();
            let row: Option<(String, bool)> = sqlx::query_as(
                "SELECT state, chain_superseded_at IS NOT NULL FROM fiscal_documents \
                 WHERE lower(hex(document_id)) = ?",
            )
            .bind(&document)
            .fetch_optional(self.lane.db())
            .await
            .unwrap();
            let (state, superseded) = row.unwrap_or_else(|| ("NOT A ROW".into(), false));
            let reaped: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM audit_log a JOIN ingress_inbox i \
                                  ON a.entity_id = lower(hex(i.request_id)) \
                                WHERE a.event_type = 'INBOX_REAPER_FAILED_DOC_TERMINALISED' \
                                  AND i.fiscal_number = ? AND i.idempotency_key = ?)",
            )
            .bind(fn_id)
            .bind(&q.idem)
            .fetch_one(self.lane.db())
            .await
            .unwrap();
            hits.push(Hit {
                reaped,
                reg: q.reg,
                idem: q.idem.clone(),
                command: q.command,
                finding: (self.reads.as_ref()).and_then(|r| r.finding_over(&document)),
                superseded,
                document,
                state,
                given,
                at,
            });
        }
        hits
    }

    /// For a guard test: the answers request `idem`'s key was given, in their order: `(status, code)`.
    pub fn answers_given(&self, idem: &str) -> Vec<(Option<u16>, &str)> {
        (self.given.iter())
            .filter(|g| g.idem == idem)
            .map(|g| (g.status, g.code.as_str()))
            .collect()
    }

    /// P12 — at the end of the case (see the module docs).
    pub(super) async fn p12_no_terminal_refusal_for_a_taken_document(&mut self) {
        let judged: usize = (0..self.lane.registers.len())
            .map(|reg| self.taken_by_the_server(reg).len())
            .sum();
        count(
            "documents the server took in the judged cases".into(),
            judged,
        );
        self.p12_seen = self.p12_hits().await;
        for hit in &self.p12_seen {
            let known = P12_KNOWN.iter().find(|k| (k.condition)(hit));
            match known {
                // By the code of the first terminal answer.
                Some(k) if !self.unmasked => {
                    count(format!("{}: {}", k.id, hit.given[hit.at].code), 1)
                }
                _ => self.fail(P12, hit.text()),
            }
        }
    }
}

/// The run's numbers (each test function is its own process under nextest).
static RUN: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

fn count(what: String, n: usize) {
    *RUN.lock().unwrap().entry(what).or_insert(0) += n;
}

/// Print them; every mask, at zero too.
pub fn print_p12() {
    let run = RUN.lock().unwrap();
    for (what, n) in run.iter() {
        eprintln!("TRACE   P12 {n:>5}  {what}");
    }
    for k in P12_KNOWN {
        let of_it = format!("{}:", k.id);
        if !run.keys().any(|what| what.starts_with(&of_it)) {
            eprintln!("TRACE   P12     0  {}", k.id);
        }
    }
}
