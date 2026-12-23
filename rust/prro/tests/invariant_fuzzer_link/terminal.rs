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
//! stopped: nothing recorded, or the row still in progress) is not one.
//!
//! **The masks** ([`P12_KNOWN`]) — by name, each reproduced by a directed test.

use std::collections::BTreeMap;
use std::sync::Mutex;

use super::super::read_fault::{FaultKind, ReadEvent};
use super::{documents_of, Case};

pub const P12: &str = "P12 (no terminal refusal for a document the tax service took)";

/// What `runtime/ingress/replay.rs` answers a recorded request that is over for good.
const FINAL_CODES: [&str; 3] = ["INBOX_REJECTED", "FISCAL_REJECTED", "INBOX_LEDGER_DRIFT"];

/// One answer a request's key was given, and what was wrong around it.
#[derive(Debug, Clone)]
pub struct Given {
    pub idem: String,
    /// `None`: the process died.
    pub status: Option<u16>,
    pub code: String,
    pub terminal: bool,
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
    /// The answers in their order; `at` — the first terminal one.
    pub given: Vec<Given>,
    pub at: usize,
}

impl Hit {
    pub fn text(&self) -> String {
        let terminal = &self.given[self.at];
        let replay = (self.given.iter().skip(1).last())
            .map_or("never replayed".to_string(), Given::text);
        format!(
            "{} {} on r{}: the tax service took its document {} (now {} in the ledger, left so by \
             {:?}); its first answer: {}\nTRACE   the terminal answer (number {} of {}): {}\nTRACE   its last \
             replay: {replay}",
            self.idem,
            self.command,
            self.reg,
            self.document,
            self.state,
            self.finding,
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

/// The known cases (see the module docs).
pub const P12_KNOWN: &[Known] = &[Known {
    id: "PRRO_GATE-dhll",
    what: "the inline confirm of the document just sent is told an OLDER document of the register \
           (Lag): 500 REPLAY_LEDGER_DRIFT, INLINE_CONFIRM_DRIFT, the key closed; the reads lanes' \
           READ-1 is the same arm",
    condition: |hit| {
        let first = &hit.given[0];
        hit.at == 0
            && first.status == Some(500)
            && first.code == "REPLAY_LEDGER_DRIFT"
            && first.reads.iter().any(|e| {
                e.caller.starts_with("inline confirm")
                    && matches!(e.kind, FaultKind::Lag(_))
                    && !e.said_nothing
            })
    },
}];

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
        self.given.push(Given {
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

    /// Every violation of P12 in the case so far.
    pub async fn p12_hits(&self) -> Vec<Hit> {
        let mut hits = Vec::new();
        for q in &self.w.reqs {
            let given: Vec<Given> = (self.given.iter())
                .filter(|g| g.idem == q.idem)
                .cloned()
                .collect();
            let Some(at) = given.iter().position(|g| g.terminal) else {
                continue;
            };
            let fn_id = self.lane.registers[q.reg].fn_id.as_str();
            let server = self.taken_by_the_server(q.reg);
            let docs = documents_of(self.lane.db(), fn_id, &q.idem).await;
            let its = (given.iter().flat_map(|g| g.taken.iter()))
                .chain(docs.iter().map(|(id, _, _)| id))
                .find(|id| server.contains(id));
            let Some(document) = its.cloned() else {
                continue;
            };
            let state: Option<String> = sqlx::query_scalar(
                "SELECT state FROM fiscal_documents WHERE lower(hex(document_id)) = ?",
            )
            .bind(&document)
            .fetch_optional(self.lane.db())
            .await
            .unwrap();
            hits.push(Hit {
                reg: q.reg,
                idem: q.idem.clone(),
                command: q.command,
                finding: (self.reads.as_ref()).and_then(|r| r.finding_over(&document)),
                document,
                state: state.unwrap_or_else(|| "NOT A ROW".into()),
                given,
                at,
            });
        }
        hits
    }

    /// P12 — at the end of the case (see the module docs).
    pub(super) async fn p12_no_terminal_refusal_for_a_taken_document(&mut self) {
        let judged: usize = (0..self.lane.registers.len())
            .map(|reg| self.taken_by_the_server(reg).len())
            .sum();
        count("documents the server took in the judged cases", judged);
        for hit in self.p12_hits().await {
            let known = P12_KNOWN.iter().find(|k| (k.condition)(&hit));
            match known {
                Some(k) if !self.p12_unmasked => count(k.id, 1),
                _ => self.fail(P12, hit.text()),
            }
        }
    }
}

/// The run's numbers (each test function is its own process under nextest).
static RUN: Mutex<BTreeMap<&'static str, usize>> = Mutex::new(BTreeMap::new());

fn count(what: &'static str, n: usize) {
    *RUN.lock().unwrap().entry(what).or_insert(0) += n;
}

/// Print them; every mask, at zero too.
pub fn print_p12() {
    let run = RUN.lock().unwrap();
    for (what, n) in run.iter() {
        eprintln!("TRACE   P12 {n:>5}  {what}");
    }
    for k in P12_KNOWN.iter().filter(|k| !run.contains_key(k.id)) {
        eprintln!("TRACE   P12     0  {}", k.id);
    }
}
