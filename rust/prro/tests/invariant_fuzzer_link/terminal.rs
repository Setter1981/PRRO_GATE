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
//! **The masks** ([`P12_KNOWN`]) — by name, each reproduced by a directed test. READ-12 has none:
//! the one case taken apart came from a late answer, waited out since PRRO_GATE-l78f; a hit is red.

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
pub const P12_KNOWN: &[Known] = &[
    Known {
        id: "PRRO_GATE-dhll",
        what: "the inline confirm of the document just sent is told an OLDER document of the \
               register (Lag): 500 REPLAY_LEDGER_DRIFT, INLINE_CONFIRM_DRIFT, the key closed; the \
               reads lanes' READ-1 is the same arm",
        condition: |hit| {
            refused_by_the_inline_confirm(hit, |e| {
                matches!(e.kind, FaultKind::Lag(_)) && !e.said_nothing
            })
        },
    },
    Known {
        id: "PRRO_GATE-dhll (no document)",
        what: "the same arm, the inline confirm told \"no document of this register\"",
        condition: |hit| refused_by_the_inline_confirm(hit, |e| e.said_nothing),
    },
    Known {
        id: "READ-2 / PRRO_GATE-3sjt",
        what: "answered 202 (or done), then one empty answer to the convergence's tick sent the \
               document to manual reconciliation (READ-2), and the replay answers \"terminally \
               failed\" over it (PRRO_GATE-3sjt: 422 FISCAL_REJECTED; INBOX_REJECTED once the \
               inbox reaper has closed the row). An answer that names an older document of ours \
               is waited out (PRRO_GATE-l78f)",
        condition: |hit| refused_over_manual_reconciliation(hit, "READ-2", &REPLAY_422),
    },
    Known {
        id: "READ-3 / PRRO_GATE-3sjt",
        what: "the same, the empty answer given to a start (READ-3)",
        condition: |hit| refused_over_manual_reconciliation(hit, "READ-3", &REPLAY_422),
    },
    Known {
        id: "READ-3 / PRRO_GATE-3sjt (the process died, no answer)",
        what: "the same over a request whose process died before it answered: the POS asks again, as \
               it must, and that first answer is the refusal",
        condition: |hit| {
            hit.finding == Some("READ-3")
                && hit.given[0].status.is_none()
                && over_manual_reconciliation(hit, &REPLAY_422)
        },
    },
    Known {
        id: "READ-5 / PRRO_GATE-3sjt item 5",
        what: "an offline receipt, answered 200 OFFLINE_LOCAL_ACK and printed; the drain's replay \
               confirm was told \"no document\" once and sent it to manual reconciliation \
               (READ-5). The replay refuses it by how its inbox row stands: 422 FISCAL_REJECTED \
               over a row in progress, where the offline acknowledgement leaves it; 422 \
               INBOX_REJECTED once the reaper has closed the row over the failed document; 500 \
               INBOX_LEDGER_DRIFT over a DONE row — not the acknowledgement's: the reaper wrote \
               it while the document rested OFFLINE_LOCAL_ACK, or the re-issue of an online send \
               that never left (inline.rs, close_reissued)",
        condition: |hit| {
            hit.given[0].status == Some(200)
                && hit.given[0].code == "OFFLINE_LOCAL_ACK"
                && refused_over_manual_reconciliation(
                    hit,
                    "READ-5",
                    &[REPLAY_422[0], REPLAY_422[1], DRIFT_500],
                )
        },
    },
    Known {
        id: "an untruthful ruling / PRRO_GATE-dv7n",
        what: "a person ruled \"not accepted\" over a document the tax service holds, and the \
               gateway stored it: the replay of its key answers \"terminally failed\". The two \
               offline rulings mark the document chain_superseded_at; the online one leaves no \
               mark today — once it gets one, the online half of this condition changes",
        condition: |hit| {
            hit.wrongly_ruled
                .is_some_and(|ruling| hit.superseded == (ruling != "ruling not-accepted"))
                && over_manual_reconciliation(hit, &REPLAY_422)
        },
    },
    Known {
        id: "PRRO_GATE-dv7n / PRRO_GATE-3sjt item 5 (the reaper's DONE row over a receipt that rests \
             OFFLINE_LOCAL_ACK)",
        what: "the same by one of the two offline rulings, the inbox row made DONE by a start \
               before it: the replay answers 500 INBOX_LEDGER_DRIFT",
        condition: |hit| {
            (hit.wrongly_ruled).is_some_and(|ruling| ruling != "ruling not-accepted")
                && hit.superseded
                && hit.given[hit.at].code == DRIFT_500.1
                && over_manual_reconciliation(hit, &[REPLAY_422[0], REPLAY_422[1], DRIFT_500])
        },
    },
    Known {
        id: "PRRO_GATE-dv7n (the document before the one ruled out)",
        what: "a document nobody ruled on, answered 202 (taken, its confirmation lost): its own \
               question is told the number of a document of the register wrongly ruled out after \
               it, which no submitted row of ours carries, so the check is read as a foreign one \
               and the document goes to manual reconciliation (BOOT_SENT_LAST_CHK_MISMATCH_RM)",
        condition: |hit| {
            hit.wrongly_ruled.is_none()
                && hit.told_of_the_ruled_out.is_some()
                && !hit.superseded
                && hit.given[0].status == Some(202)
                && over_manual_reconciliation(hit, &REPLAY_422)
        },
    },
];

/// The replay's answer over an inbox row `DONE` whose document has failed.
const DRIFT_500: (u16, &str) = (500, "INBOX_LEDGER_DRIFT");

/// The replay's refusals of a request whose document has failed.
const REPLAY_422: [(u16, &str); 2] = [(422, "FISCAL_REJECTED"), (422, "INBOX_REJECTED")];

/// PRRO_GATE-dhll: the first answer is the refusal, and in that request the inline confirm was
/// given a broken answer that is `told`.
fn refused_by_the_inline_confirm(hit: &Hit, told: fn(&ReadEvent) -> bool) -> bool {
    let first = &hit.given[0];
    hit.at == 0
        && first.status == Some(500)
        && first.code == "REPLAY_LEDGER_DRIFT"
        && (first.reads.iter()).any(|e| e.caller.starts_with("inline confirm") && told(e))
}

/// PRRO_GATE-3sjt over `finding`: the lane recorded that the finding sent THIS document to manual
/// reconciliation, and the first answer was 202 or done.
fn refused_over_manual_reconciliation(hit: &Hit, finding: &str, answers: &[(u16, &str)]) -> bool {
    hit.finding == Some(finding)
        && matches!(hit.given[0].status, Some(200 | 202))
        && over_manual_reconciliation(hit, answers)
}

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

    /// For a guard test: the finished case judged again as if no untruthful ruling had been stored.
    pub async fn p12_hits_without_the_ruling(&mut self) -> Vec<Hit> {
        let kept = std::mem::take(&mut self.person.wrongly_ruled_out);
        let hits = self.p12_hits().await;
        self.person.wrongly_ruled_out = kept;
        hits
    }

    /// For a guard test: the finished case judged again, the tax service having named a number that
    /// belongs to no document of the register.
    pub async fn p12_hits_with_nobodys_number(&mut self) -> Vec<Hit> {
        let changed = sqlx::query(
            "UPDATE audit_log SET event_payload_json = \
                 json_set(event_payload_json, '$.actual_id_from_dps', 'NOBODYS-1') \
             WHERE event_type = 'BOOT_SENT_LAST_CHK_MISMATCH_RM'",
        )
        .execute(self.lane.db())
        .await
        .unwrap();
        assert_eq!(changed.rows_affected(), 1, "the row of the one document");
        self.p12_hits().await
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
