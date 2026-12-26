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
//! **The masks** ([`P12_KNOWN`]) — by name, each reproduced by a directed test. A document in manual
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
    /// The untruthful "not accepted" ruling the gateway stored on the document, if one was.
    pub wrongly_ruled: Option<&'static str>,
    /// Its own question sent it to manual reconciliation over the number of a document wrongly ruled
    /// out: that ruling.
    pub told_of_the_ruled_out: Option<&'static str>,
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
             {:?}; closed by the inbox reaper: {})\nTRACE   an untruthful ruling on it: {:?}, \
             superseded in the chain: {}; refused over the number of a document wrongly ruled out: \
             {:?}; its first answer: {}\nTRACE   the terminal \
             answer (number {} of {}): {}\nTRACE   its last replay: {replay}",
            self.idem,
            self.command,
            self.reg,
            self.document,
            self.state,
            self.finding,
            self.reaped,
            self.wrongly_ruled,
            self.superseded,
            self.told_of_the_ruled_out,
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
    id: "an untruthful ruling / PRRO_GATE-dv7n",
    what: "a person ruled \"not accepted\" over a document the tax service holds, and the \
           gateway stored it: the replay of its key answers \"terminally failed\", whatever became \
           of its inbox row. Each of the three rulings, the online one too, marks the document \
           chain_superseded_at",
    condition: |hit| {
        hit.wrongly_ruled.is_some()
            && hit.superseded
            && over_manual_reconciliation(hit, &REPLAY_422)
    },
}];

/// The replay's refusals of a request whose document has failed.
const REPLAY_422: [(u16, &str); 2] = [(422, "FISCAL_REJECTED"), (422, "INBOX_REJECTED")];

/// The document stands in manual reconciliation, and every terminal answer is a replay's own, one of
/// `answers` — `INBOX_REJECTED` only with the reaper's row for this request.
fn over_manual_reconciliation(hit: &Hit, answers: &[(u16, &str)]) -> bool {
    hit.state == "REQUIRES_MANUAL_RECONCILIATION"
        && hit.at > 0
        && (hit.given.iter().filter(|g| g.terminal)).all(|g| {
            (answers.iter()).any(|(status, code)| g.status == Some(*status) && g.code == *code)
                && (g.code != "INBOX_REJECTED" || hit.reaped)
        })
}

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

    /// The final replay of a request of a misled register, for P12 alone: only if the server took a
    /// document of it, its answer written down and judged by nothing else.
    pub(super) async fn p12_ask_again(&mut self, idx: usize) {
        let Some(document) = self.p12_request(idx).await.1 else {
            return;
        };
        let q = &self.w.reqs[idx];
        let (reg, command, idem, body) = (q.reg, q.command, q.idem.clone(), q.body.clone());
        self.send(reg, command, &idem, &body).await;
        if let (Some(ruling), Some(last)) = (
            self.person.wrongly_ruled_out.get(&document),
            self.given.last(),
        ) {
            count(
                format!(
                    "a document wrongly ruled out, its key asked at the end: {ruling}: {:?} {}",
                    last.status, last.code
                ),
                1,
            );
        }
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
            let named: Vec<Option<String>> = sqlx::query_scalar(
                "SELECT json_extract(event_payload_json, '$.actual_id_from_dps') FROM audit_log \
                 WHERE event_type = 'BOOT_SENT_LAST_CHK_MISMATCH_RM' AND entity_id = ?",
            )
            .bind(&document)
            .fetch_all(self.lane.db())
            .await
            .unwrap();
            let told_of_the_ruled_out = (self.lane.link.peer(fn_id).wire_issues().into_iter())
                .filter(|w| named.iter().flatten().any(|id| *id == w.id))
                .filter_map(|w| w.document_id)
                .find_map(|id| self.person.wrongly_ruled_out.get(&id).copied());
            hits.push(Hit {
                told_of_the_ruled_out,
                reaped,
                reg: q.reg,
                idem: q.idem.clone(),
                command: q.command,
                finding: (self.reads.as_ref()).and_then(|r| r.finding_over(&document)),
                wrongly_ruled: self.person.wrongly_ruled_out.get(&document).copied(),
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
                // By the code of the first terminal answer, and the ruling.
                Some(k) if !self.unmasked => {
                    let ruling = (hit.wrongly_ruled.or(hit.told_of_the_ruled_out))
                        .map_or(String::new(), |r| format!(", {r}"));
                    count(format!("{}: {}{ruling}", k.id, hit.given[hit.at].code), 1)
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
