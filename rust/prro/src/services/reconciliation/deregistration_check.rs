//! May this register be taken off the tax service's books? — a READ-ONLY check
//! (`prro admin check-before-deregistration`, the maintenance page's «Перевірити перед зняттям з
//! обліку»; owner's decision 2026-12-16).
//!
//! Order 317, section III point 2: before the application to cancel a software register's
//! registration is filed, every copy of a document issued offline, every Z report and the offline
//! notices must have reached the tax service. That step happens in the taxpayer's cabinet,
//! outside the gateway, so the gateway cannot block it — and it has no action that removes a
//! register. It can ANSWER the question first: [`check`].
//!
//! [`check`] evaluates every check — it does not stop at the first that fails — and reports each
//! on its own line ([`Line`]), then the verdict ([`Verdict`]): the shape of `adopt-register
//! --dry-run`, whose observation of the register it reuses (`adopt::observe`: the node state, the
//! shared delivery fence, the walk of the documents in chain order, the open offline session and
//! shift) and whose reading of the tax service's latest document (`adopt::read_tip`, compared
//! with our chain seed as the adoption compares it). The local checks, in order:
//!
//! 1. the register is known and the service holds its cashier key (an unknown register is
//!    refused by the caller, as every operator action refuses it);
//! 2. the node is `ONLINE`;
//! 3. the shift is closed here;
//! 4. no delivery is in flight or awaits a ruling (the shared fence predicate, the node's
//!    pointer);
//! 5. no document is in flight;
//! 6. no document issued offline is undelivered;
//! 7. no offline session is open or draining, and the offline notices are delivered: no session
//!    BEGIN / END document rests in a non-final state, and as many ENDs as BEGINs reached the
//!    tax service (every session it was told of was closed there);
//! 8. no issued document is held for manual reconciliation;
//! 9. every Z report here is delivered.
//!
//! A document a person ruled "not accepted" (`fiscal_documents::is_ruled_out`) will never be
//! delivered and waits for nobody: 7, 8 and 9 pass over it.
//!
//! Then the tax service, asked `statusRro` and `lastChk` (each whatever the other answered):
//! no shift open there, the register not offline there, and its latest document OURS — by number
//! (our newest submitted document's server fiscal number) or by content (`sha256` of its signed
//! content is our chain seed) — and a Z report.
//!
//! It writes NOTHING: no ledger row, no audit row (as `adopt-register --dry-run` and `dps-query`,
//! the read-only neighbours), no write transaction. It sends no document: the two questions are
//! the only wire calls, made outside every transaction (invariant #1) under the caller's write
//! lease (invariant #2), with the register's own key at the address the routing gives it (a test
//! register at its test address only). What it cannot know is said last ([`NOT_KNOWN`]).

use sqlx::SqlitePool;

use super::adopt::{self, NodeObs, NotAsked, Refused, TaxService, TipRead};
use crate::db::repositories::fiscal_documents;
use crate::transports::dps::dto::CheckAck;
use crate::transports::dps::error::DpsError;

/// The command line's exit code for "not yet": 65 (EX_DATAERR) — as `recheck-tip` and
/// `check-held` exit when what they find does not let them proceed. "Can" is 0; "the tax
/// service could not be asked" is 75 / 77 ([`NotAsked::exit_code`]).
pub const NOT_YET_EXIT_CODE: i32 = 65;

/// What the check cannot know — the last line of its report.
pub const NOT_KNOWN: &str = "the gateway does not know whether the application to cancel the \
     register's registration was filed, nor any document another program issued on this register";

/// The checks, in the order they are reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckId {
    /// 1 — the register and its cashier key.
    Register,
    /// 2 — the node mode.
    Mode,
    /// 3 — the shift here.
    Shift,
    /// 4 — no delivery in flight or awaiting a ruling.
    Delivery,
    /// 5 — no document in flight.
    InFlight,
    /// 6 — no undelivered offline document.
    OfflineDocuments,
    /// 7 — no offline session open; the offline notices delivered.
    OfflineSessions,
    /// 8 — no issued document held for manual reconciliation.
    ManualReconciliation,
    /// 9 — every Z report delivered.
    ZReports,
    /// 10 — the tax service: no shift open there.
    ShiftOnServer,
    /// 10 — the tax service: the register not offline there.
    OfflineOnServer,
    /// 11 — the tax service's latest document: ours, and a Z report.
    LatestOnServer,
}

impl CheckId {
    /// The line's name on the command line.
    pub fn name(self) -> &'static str {
        match self {
            Self::Register => "register and key",
            Self::Mode => "mode",
            Self::Shift => "shift (here)",
            Self::Delivery => "delivery",
            Self::InFlight => "documents in flight",
            Self::OfflineDocuments => "offline documents",
            Self::OfflineSessions => "offline sessions and notices",
            Self::ManualReconciliation => "manual reconciliation",
            Self::ZReports => "Z reports",
            Self::ShiftOnServer => "shift (tax service)",
            Self::OfflineOnServer => "offline (tax service)",
            Self::LatestOnServer => "latest document (tax service)",
        }
    }
}

/// Why the register may not be taken off the books yet — one per failing check, each with a
/// stable [`Blocker::code`] and a sentence that says what to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocker {
    /// 1 — the service has no loaded cashier key for the register: the tax service cannot be
    /// asked on its behalf.
    NoOperatorKey,
    /// 2 — no node state while the ledger has documents (the service's start rebuilds it).
    NoNodeState,
    /// 2 — the node is not `ONLINE`.
    NodeMode { mode: String },
    /// 3 — the shift is not closed here.
    ShiftOpen { observed: String },
    /// 4 — a delivery is in flight or awaits the operator's ruling.
    DeliveryPending,
    /// 5 — the first document in flight.
    DocumentInFlight {
        lnd: i64,
        doc_type: String,
        state: String,
    },
    /// 6 — documents issued offline not delivered: how many, the first one's local number.
    OfflineBacklog { count: i64, lnd: i64 },
    /// 7 — an offline session `OPENING` / `OPEN` / `DRAINING`.
    OfflineSessionOpen { state: String },
    /// 7 — offline notices not delivered: `undelivered` BEGIN / END documents resting in a
    /// non-final state (the first at `first_lnd`); `without_end` sessions whose BEGIN the tax
    /// service took and whose END it did not.
    OfflineNotices {
        undelivered: i64,
        first_lnd: Option<i64>,
        without_end: i64,
    },
    /// 8 — issued documents held for manual reconciliation: how many, the first one.
    ManualReconciliation {
        count: i64,
        lnd: i64,
        doc_type: String,
    },
    /// 9 — Z reports not delivered: how many, the first one.
    ZUndelivered { count: i64, lnd: i64, state: String },
    /// 10 — the tax service reports a shift open.
    ShiftOpenOnServer,
    /// 10 — the tax service reports the register offline.
    OfflineOnServer,
    /// 11 — the register issued documents here, but the tax service holds none of it.
    NoDocumentOnServer { issued: i64 },
    /// 11 — the tax service's latest document is not one this gateway issued (`kind` — as read
    /// from it, bounded; `names_register` — the register it names, when not this one).
    LatestNotOurs {
        dps_last_chk_id: String,
        kind: String,
        names_register: Option<String>,
    },
    /// 11 — the tax service's latest document is ours, but not a Z report.
    LatestNotZ {
        dps_last_chk_id: String,
        kind: String,
    },
}

impl Blocker {
    /// The stable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoOperatorKey => "DEREG_NO_OPERATOR_KEY",
            Self::NoNodeState => "DEREG_NO_NODE_STATE",
            Self::NodeMode { .. } => "DEREG_NODE_MODE",
            Self::ShiftOpen { .. } => "DEREG_SHIFT_OPEN",
            Self::DeliveryPending => "DEREG_DELIVERY_PENDING",
            Self::DocumentInFlight { .. } => "DEREG_DOCUMENT_IN_FLIGHT",
            Self::OfflineBacklog { .. } => "DEREG_OFFLINE_BACKLOG",
            Self::OfflineSessionOpen { .. } => "DEREG_OFFLINE_SESSION_OPEN",
            Self::OfflineNotices { .. } => "DEREG_OFFLINE_NOTICES_UNDELIVERED",
            Self::ManualReconciliation { .. } => "DEREG_MANUAL_RECONCILIATION",
            Self::ZUndelivered { .. } => "DEREG_Z_UNDELIVERED",
            Self::ShiftOpenOnServer => "DEREG_SHIFT_OPEN_ON_SERVER",
            Self::OfflineOnServer => "DEREG_OFFLINE_ON_SERVER",
            Self::NoDocumentOnServer { .. } => "DEREG_NO_DOCUMENT_ON_SERVER",
            Self::LatestNotOurs { .. } => "DEREG_LATEST_NOT_OURS",
            Self::LatestNotZ { .. } => "DEREG_LATEST_NOT_Z",
        }
    }

    /// What the operator reads on the command line: what is wrong and what to do.
    pub fn message(&self) -> String {
        match self {
            Self::NoOperatorKey => "the service has no loaded cashier key for this register — the \
                 tax service cannot be asked on its behalf; add or renew the cashier's key \
                 (add-operator / renew-operator-key)"
                .to_string(),
            Self::NoNodeState => "the register's node state is missing while its ledger has \
                 documents — start the service: it rebuilds the node state from the ledger"
                .to_string(),
            Self::NodeMode { mode } => match mode.as_str() {
                "STOP_MODE" => "the register is STOP_MODE (stopped for a person) — settle the \
                     cause and lift the stop first (resolve-operator-pending / reset-stop-mode)"
                    .to_string(),
                "BLOCKED" => "the register is BLOCKED — lift the block first (recheck-tip, or \
                     adopt-register --resume-after-other-program)"
                    .to_string(),
                "OFFLINE" | "GOING_OFFLINE" => format!(
                    "the register is {mode} — go-online and let its offline documents be \
                     delivered first"
                ),
                "GOING_ONLINE" => "the register is GOING_ONLINE — wait until its offline \
                     documents are delivered and it is ONLINE"
                    .to_string(),
                _ => format!("the register is {mode}, not ONLINE — bring it ONLINE first"),
            },
            Self::ShiftOpen { observed } => format!(
                "the register's shift is {observed} here — close the shift with a Z report first"
            ),
            Self::DeliveryPending => "a document of the register is on its way to the tax \
                 service or awaits the operator's ruling — resolve it first (check-held / \
                 resolve-operator-pending)"
                .to_string(),
            Self::DocumentInFlight {
                lnd,
                doc_type,
                state,
            } => format!(
                "document lnd {lnd} ({doc_type}, {state}) is still in progress — let it finish or \
                 resolve it first"
            ),
            Self::OfflineBacklog { count, lnd } => format!(
                "{count} document(s) issued offline have not reached the tax service yet (the \
                 first: lnd {lnd}) — go-online and let them be delivered"
            ),
            Self::OfflineSessionOpen { state } => format!(
                "an offline session of the register is {state} — go-online and let its documents \
                 and its END notice be delivered"
            ),
            Self::OfflineNotices {
                undelivered,
                first_lnd,
                without_end,
            } => {
                let mut parts = Vec::new();
                if *undelivered > 0 {
                    parts.push(format!(
                        "{undelivered} offline notice(s) (an offline session's BEGIN or END) not \
                         delivered (the first: lnd {})",
                        first_lnd.map_or_else(|| "-".to_string(), |l| l.to_string())
                    ));
                }
                if *without_end > 0 {
                    parts.push(format!(
                        "{without_end} offline session(s) whose BEGIN the tax service took have \
                         no END it took, so it may still count the register offline"
                    ));
                }
                format!("{} — let them be delivered first", parts.join("; "))
            }
            Self::ManualReconciliation {
                count,
                lnd,
                doc_type,
            } => format!(
                "{count} issued document(s) are held for manual reconciliation (the first: lnd \
                 {lnd}, {doc_type}) — settle them first"
            ),
            Self::ZUndelivered { count, lnd, state } => format!(
                "{count} Z report(s) here are not delivered (the first: lnd {lnd}, {state}) — let \
                 them be delivered or resolve them first"
            ),
            Self::ShiftOpenOnServer => "the tax service reports a shift open on this register — \
                 close the shift with a Z report"
                .to_string(),
            Self::OfflineOnServer => "the tax service reports the register offline — an offline \
                 session is not finished there (its END notice not delivered)"
                .to_string(),
            Self::NoDocumentOnServer { issued } => format!(
                "this register issued {issued} documents here, but the tax service holds no \
                 document of it — check the tax-service address (test or production) and the \
                 register number"
            ),
            Self::LatestNotOurs {
                dps_last_chk_id,
                kind,
                names_register,
            } => format!(
                "the tax service's latest document ({dps_last_chk_id}, {kind}{}) is not one this \
                 gateway issued — the register worked in another program: settle that program's \
                 documents there, or take the register back with adopt-register",
                names_register
                    .as_deref()
                    .map(|f| format!(", names register {f}"))
                    .unwrap_or_default()
            ),
            Self::LatestNotZ {
                dps_last_chk_id,
                kind,
            } => format!(
                "the tax service's latest document ({dps_last_chk_id}) is ours, but it is not a Z \
                 report ({kind}) — close the shift with a Z report"
            ),
        }
    }
}

/// How one check came out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Passed; what was found.
    Ok(String),
    /// The register may not be taken off the books for this.
    Blocks(Blocker),
    /// The tax service gave no usable answer to the question.
    NotAnswered(NotAsked),
    /// Could not be evaluated; why.
    NotEvaluated(&'static str),
}

/// One line of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub check: CheckId,
    pub outcome: Outcome,
}

/// The verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Every check passed: everything this gateway issued is delivered.
    Can,
    /// Not yet: the checks that block, in order, each once.
    NotYet(Vec<CheckId>),
    /// Nothing here blocks, but the tax service could not be asked (the first question that got
    /// no usable answer).
    NotKnown(NotAsked),
}

/// Every line and the verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub lines: Vec<Line>,
    pub verdict: Verdict,
}

impl Report {
    /// The verdict of `lines`: a check that blocks decides it ("not yet"); else a question not
    /// answered ("not known"); "can" only when every line passed — a line not evaluated is never
    /// a "can".
    pub fn of(lines: Vec<Line>) -> Self {
        let blocking: Vec<CheckId> = lines
            .iter()
            .filter(|l| matches!(l.outcome, Outcome::Blocks(_)))
            .map(|l| l.check)
            .collect();
        let not_answered = lines.iter().find_map(|l| match &l.outcome {
            Outcome::NotAnswered(n) => Some(n.clone()),
            _ => None,
        });
        let verdict = if !blocking.is_empty() {
            Verdict::NotYet(blocking)
        } else if let Some(not_asked) = not_answered {
            Verdict::NotKnown(not_asked)
        } else if lines.iter().all(|l| matches!(l.outcome, Outcome::Ok(_))) {
            Verdict::Can
        } else {
            Verdict::NotYet(
                lines
                    .iter()
                    .filter(|l| !matches!(l.outcome, Outcome::Ok(_)))
                    .map(|l| l.check)
                    .collect(),
            )
        };
        Self { lines, verdict }
    }

    /// The command line's exit code: 0 — can; [`NOT_YET_EXIT_CODE`] — not yet; 75 / 77 — the
    /// tax service could not be asked ([`NotAsked::exit_code`]).
    pub fn exit_code(&self) -> i32 {
        match &self.verdict {
            Verdict::Can => 0,
            Verdict::NotYet(_) => NOT_YET_EXIT_CODE,
            Verdict::NotKnown(not_asked) => not_asked.exit_code(),
        }
    }
}

/// What the operator action returns: the register, the address asked (when the key is loaded),
/// the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub fiscal_number: String,
    pub endpoint: Option<String>,
    pub report: Report,
}

/// The register's Z reports and offline notices, as walked
/// (`fiscal_documents::z_and_offline_notice_docs`).
#[derive(Debug, Default)]
struct Closing {
    /// Z reports the tax service took (`ACK`), and the newest one's local number.
    z_delivered: i64,
    z_last: Option<i64>,
    /// Z reports resting in a non-final state: how many, the first one's lnd and state.
    z_open: Option<(i64, i64, String)>,
    /// Offline notices (BEGIN / END) the tax service took.
    begins: i64,
    ends: i64,
    /// Offline notices resting in a non-final state: how many, the first one's lnd.
    notices_open: Option<(i64, i64)>,
}

impl Closing {
    /// One more document, in chain order. Final: delivered (`ACK`), ruled out by a person, or a
    /// non-issued artifact of a refusal resting where adoption lets it rest
    /// (`adopt::RESTING_NON_ISSUED_STATES`).
    fn add(&mut self, row: fiscal_documents::ClosingDocRow) {
        let (lnd, doc_type, state, offline_fiscal_no, server_fiscal_no, chain_superseded) = row;
        let delivered = state == "ACK";
        let resting = fiscal_documents::is_ruled_out(&state, chain_superseded)
            || (!fiscal_documents::is_issued(
                &state,
                offline_fiscal_no,
                server_fiscal_no.as_deref(),
            ) && adopt::RESTING_NON_ISSUED_STATES.contains(&state.as_str()));
        match (doc_type.as_str(), delivered) {
            ("Z_REPORT", true) => {
                self.z_delivered += 1;
                self.z_last = Some(lnd);
            }
            ("OFFLINE_SESSION_BEGIN", true) => self.begins += 1,
            ("OFFLINE_SESSION_END", true) => self.ends += 1,
            (_, false) if resting => {}
            ("Z_REPORT", false) => {
                self.z_open = Some(match self.z_open.take() {
                    None => (1, lnd, state),
                    Some((count, first, first_state)) => (count + 1, first, first_state),
                });
            }
            (_, false) => {
                self.notices_open = Some(match self.notices_open {
                    None => (1, lnd),
                    Some((count, first)) => (count + 1, first),
                });
            }
            // An unexpected kind delivered: not one of the walked kinds.
            (_, true) => {}
        }
    }

    /// Sessions whose BEGIN the tax service took and whose END it did not (sessions follow one
    /// another, and an END is sent only after its session's BEGIN was delivered).
    fn without_end(&self) -> i64 {
        (self.begins - self.ends).max(0)
    }
}

/// Check whether `fiscal_number` may be taken off the tax service's books (module docs).
///
/// `tax` — the register's tax service (its channel, its signed query blob, the address), or
/// `None` when the service has no loaded cashier key for it (check 1 then blocks, and the tax
/// service is not asked). The caller holds the register's write lease and has refused an
/// unknown register. `Err` only for a database failure. Writes nothing.
pub async fn check(
    pool: &SqlitePool,
    fiscal_number: &str,
    tax: Option<TaxService<'_>>,
) -> anyhow::Result<Report> {
    let local = {
        let mut conn = pool.acquire().await?;
        adopt::observe(&mut conn, fiscal_number).await?
    };
    let mut closing = Closing::default();
    for row in fiscal_documents::z_and_offline_notice_docs(pool, fiscal_number).await? {
        closing.add(row);
    }
    let newest = fiscal_documents::newest_submitted_doc(pool, fiscal_number).await?;

    let mut lines = local_lines(&local, &closing, tax.is_some());
    let line = |check, outcome| Line { check, outcome };
    match tax {
        None => {
            for check in [
                CheckId::ShiftOnServer,
                CheckId::OfflineOnServer,
                CheckId::LatestOnServer,
            ] {
                lines.push(line(check, Outcome::NotEvaluated("no loaded cashier key")));
            }
        }
        Some(tax) => {
            // The two questions, each whatever the other answered; nothing else is sent.
            let status = tax
                .dps
                .status_rro(tax.fn_sign)
                .await
                .map_err(|e| NotAsked::new("statusRro", &e));
            let last = match tax.dps.last_chk(tax.fn_sign).await {
                Ok(ack) => Ok(Some(ack)),
                Err(DpsError::NotFound) => Ok(None),
                Err(e) => Err(NotAsked::new("lastChk", &e)),
            };
            match status {
                Ok(s) => {
                    lines.push(line(
                        CheckId::ShiftOnServer,
                        if s.open_shift {
                            Outcome::Blocks(Blocker::ShiftOpenOnServer)
                        } else {
                            Outcome::Ok("closed".to_string())
                        },
                    ));
                    lines.push(line(
                        CheckId::OfflineOnServer,
                        if s.online {
                            Outcome::Ok("online".to_string())
                        } else {
                            Outcome::Blocks(Blocker::OfflineOnServer)
                        },
                    ));
                }
                Err(not_asked) => {
                    lines.push(line(
                        CheckId::ShiftOnServer,
                        Outcome::NotAnswered(not_asked),
                    ));
                    lines.push(line(
                        CheckId::OfflineOnServer,
                        Outcome::NotEvaluated("statusRro not answered"),
                    ));
                }
            }
            let seed = match &local.node {
                NodeObs::Present { seed, .. } => *seed,
                _ => None,
            };
            lines.push(line(
                CheckId::LatestOnServer,
                match last {
                    Err(not_asked) => Outcome::NotAnswered(not_asked),
                    Ok(last) => latest(
                        fiscal_number,
                        seed,
                        local.docs.issued,
                        newest.as_ref(),
                        last.as_ref(),
                    ),
                },
            ));
        }
    }
    Ok(Report::of(lines))
}

/// Checks 1–9, from what was read here.
fn local_lines(local: &adopt::Local, closing: &Closing, key_loaded: bool) -> Vec<Line> {
    let line = |check, outcome| Line { check, outcome };
    let ok = |found: &str| Outcome::Ok(found.to_string());
    let mut out = Vec::new();
    // 1 — the register is known (the caller refused an unknown one) and its key is loaded.
    out.push(line(
        CheckId::Register,
        if key_loaded {
            ok("known; the cashier key is loaded")
        } else {
            Outcome::Blocks(Blocker::NoOperatorKey)
        },
    ));
    // 2 — ONLINE.
    out.push(line(
        CheckId::Mode,
        match &local.node {
            NodeObs::Present { mode, .. } if mode == "ONLINE" => ok("ONLINE"),
            NodeObs::Present { mode, .. } => {
                Outcome::Blocks(Blocker::NodeMode { mode: mode.clone() })
            }
            NodeObs::Fresh => ok("no state yet (the register never worked here)"),
            NodeObs::MissingWithLedger => Outcome::Blocks(Blocker::NoNodeState),
        },
    ));
    // 3 — the shift closed: the projection AND every shift row (a dead `ERROR` shift aside), as
    // adoption reads it.
    out.push(line(
        CheckId::Shift,
        match (&local.node, &local.unclosed_shift) {
            (NodeObs::Present { shift_state, .. }, _) if shift_state != "CLOSED" => {
                Outcome::Blocks(Blocker::ShiftOpen {
                    observed: shift_state.clone(),
                })
            }
            (_, Some(observed)) => Outcome::Blocks(Blocker::ShiftOpen {
                observed: observed.clone(),
            }),
            (NodeObs::MissingWithLedger, None) => Outcome::NotEvaluated("no node state"),
            (NodeObs::Fresh, None) => ok("never opened here"),
            (NodeObs::Present { .. }, None) => Outcome::Ok(match closing.z_last {
                Some(lnd) => format!("closed; the last Z report delivered here: lnd {lnd}"),
                None => "closed".to_string(),
            }),
        },
    ));
    // 4 — no delivery in flight or awaiting a ruling: the shared fence predicate, the pointer.
    let pointer = matches!(local.node, NodeObs::Present { pointer: true, .. });
    out.push(line(
        CheckId::Delivery,
        if local.fenced || pointer {
            Outcome::Blocks(Blocker::DeliveryPending)
        } else {
            ok("none in flight or awaiting a ruling")
        },
    ));
    // 5 — no document in flight.
    out.push(line(
        CheckId::InFlight,
        match &local.docs.in_flight {
            Some(Refused::DocumentInFlight {
                lnd,
                doc_type,
                state,
            }) => Outcome::Blocks(Blocker::DocumentInFlight {
                lnd: *lnd,
                doc_type: doc_type.clone(),
                state: state.clone(),
            }),
            // `DocStats` records nothing else there; read as "in flight", never as a pass.
            Some(other) => Outcome::Blocks(Blocker::DocumentInFlight {
                lnd: 0,
                doc_type: other.code().to_string(),
                state: String::new(),
            }),
            None => Outcome::Ok(format!(
                "none ({} documents here, {} issued)",
                local.documents, local.docs.issued
            )),
        },
    ));
    // 6 — nothing issued offline is undelivered.
    out.push(line(
        CheckId::OfflineDocuments,
        match local.docs.backlog {
            Some((count, lnd)) => Outcome::Blocks(Blocker::OfflineBacklog { count, lnd }),
            None => ok("none undelivered"),
        },
    ));
    // 7 — no offline session open; every offline notice delivered.
    let without_end = closing.without_end();
    out.push(line(
        CheckId::OfflineSessions,
        match (&local.session, closing.notices_open) {
            (Some(state), _) => Outcome::Blocks(Blocker::OfflineSessionOpen {
                state: state.clone(),
            }),
            (None, open) if open.is_some() || without_end > 0 => {
                Outcome::Blocks(Blocker::OfflineNotices {
                    undelivered: open.map_or(0, |(count, _)| count),
                    first_lnd: open.map(|(_, lnd)| lnd),
                    without_end,
                })
            }
            (None, _) => Outcome::Ok(format!(
                "none open; every offline notice delivered ({} BEGIN, {} END)",
                closing.begins, closing.ends
            )),
        },
    ));
    // 8 — no issued document awaits manual reconciliation.
    out.push(line(
        CheckId::ManualReconciliation,
        match &local.docs.manual {
            Some((count, lnd, doc_type)) => Outcome::Blocks(Blocker::ManualReconciliation {
                count: *count,
                lnd: *lnd,
                doc_type: doc_type.clone(),
            }),
            None => ok("none"),
        },
    ));
    // 9 — every Z report delivered.
    out.push(line(
        CheckId::ZReports,
        match &closing.z_open {
            Some((count, lnd, state)) => Outcome::Blocks(Blocker::ZUndelivered {
                count: *count,
                lnd: *lnd,
                state: state.clone(),
            }),
            None => Outcome::Ok(format!("{} here, every one delivered", closing.z_delivered)),
        },
    ));
    out
}

/// Check 11 — the tax service's latest document: ours (by number, or by content as the adoption
/// compares it) and a Z report. `newest` — our newest submitted document `(lnd, doc_type,
/// server fiscal number)`; `seed` — our chain seed; `issued` — documents issued here; `last` —
/// the tax service's latest document (`None` — it holds none).
fn latest(
    fiscal_number: &str,
    seed: Option<[u8; 32]>,
    issued: i64,
    newest: Option<&(i64, String, String)>,
    last: Option<&CheckAck>,
) -> Outcome {
    let Some(ack) = last else {
        return if issued > 0 {
            Outcome::Blocks(Blocker::NoDocumentOnServer { issued })
        } else {
            Outcome::Ok("none: the tax service holds no document of this register".to_string())
        };
    };
    let dps_last_chk_id = adopt::bounded_word(&ack.id);
    // By number: its id is our newest submitted document's server fiscal number — our ledger
    // says what kind it is.
    if let Some((lnd, doc_type, _)) = newest.filter(|(_, _, sfn)| *sfn == ack.id) {
        return if doc_type == "Z_REPORT" {
            Outcome::Ok(format!(
                "our Z report {dps_last_chk_id} (lnd {lnd}), matched by number"
            ))
        } else {
            Outcome::Blocks(Blocker::LatestNotZ {
                dps_last_chk_id,
                kind: doc_type.clone(),
            })
        };
    }
    // By content: `sha256` of its signed content is our chain seed — its fields say its kind.
    match adopt::read_tip(ack) {
        TipRead::Read(read) if seed == Some(read.seed) => match read.summary.z_no {
            Some(z_no) => Outcome::Ok(format!(
                "our Z report No. {z_no} ({dps_last_chk_id}), matched by content"
            )),
            None => Outcome::Blocks(Blocker::LatestNotZ {
                dps_last_chk_id,
                kind: read.tip.kind,
            }),
        },
        TipRead::Read(read) => Outcome::Blocks(Blocker::LatestNotOurs {
            dps_last_chk_id,
            kind: read.tip.kind,
            names_register: read
                .tip
                .fiscal_number
                .filter(|f| *f != adopt::bounded_number(fiscal_number)),
        }),
        TipRead::Unreadable(_) => Outcome::Blocks(Blocker::LatestNotOurs {
            dps_last_chk_id,
            kind: "unreadable".to_string(),
            names_register: None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::reconciliation::adopt::NotAskedClass;

    fn ok(check: CheckId) -> Line {
        Line {
            check,
            outcome: Outcome::Ok("x".into()),
        }
    }

    fn not_asked(class: NotAskedClass) -> NotAsked {
        NotAsked {
            question: "statusRro",
            class,
            error: "e".into(),
        }
    }

    /// A blocking line decides the verdict over a question not answered; a question not
    /// answered over "can"; a line not evaluated is never a "can".
    #[test]
    fn the_verdict_follows_the_lines() {
        let all_ok = vec![ok(CheckId::Register), ok(CheckId::LatestOnServer)];
        assert_eq!(Report::of(all_ok).verdict, Verdict::Can);
        assert_eq!(Report::of(Vec::new()).exit_code(), 0);

        let blocked = Report::of(vec![
            ok(CheckId::Register),
            Line {
                check: CheckId::Shift,
                outcome: Outcome::Blocks(Blocker::ShiftOpen {
                    observed: "OPENED".into(),
                }),
            },
            Line {
                check: CheckId::ShiftOnServer,
                outcome: Outcome::NotAnswered(not_asked(NotAskedClass::Transport)),
            },
            Line {
                check: CheckId::ZReports,
                outcome: Outcome::Blocks(Blocker::ShiftOpenOnServer),
            },
        ]);
        assert_eq!(
            blocked.verdict,
            Verdict::NotYet(vec![CheckId::Shift, CheckId::ZReports])
        );
        assert_eq!(blocked.exit_code(), NOT_YET_EXIT_CODE);

        let unknown = Report::of(vec![
            ok(CheckId::Register),
            Line {
                check: CheckId::ShiftOnServer,
                outcome: Outcome::NotAnswered(not_asked(NotAskedClass::RefusedByServer)),
            },
            Line {
                check: CheckId::OfflineOnServer,
                outcome: Outcome::NotEvaluated("statusRro not answered"),
            },
        ]);
        assert_eq!(
            unknown.verdict,
            Verdict::NotKnown(not_asked(NotAskedClass::RefusedByServer))
        );
        assert_eq!(unknown.exit_code(), 77);
        assert_eq!(
            Report::of(vec![Line {
                check: CheckId::LatestOnServer,
                outcome: Outcome::NotAnswered(not_asked(NotAskedClass::Transport)),
            }])
            .exit_code(),
            75
        );

        let not_evaluated = Report::of(vec![
            ok(CheckId::Register),
            Line {
                check: CheckId::Shift,
                outcome: Outcome::NotEvaluated("no node state"),
            },
        ]);
        assert_eq!(not_evaluated.verdict, Verdict::NotYet(vec![CheckId::Shift]));
    }

    fn row(
        lnd: i64,
        doc_type: &str,
        state: &str,
        offline: Option<i64>,
        sfn: Option<&str>,
    ) -> fiscal_documents::ClosingDocRow {
        (
            lnd,
            doc_type.to_string(),
            state.to_string(),
            offline,
            sfn.map(str::to_string),
            false,
        )
    }

    /// The walk: a delivered Z counts and is the last one; a Z resting in a non-final state is
    /// counted with the first one named; a refused (non-issued) Z rests; the offline notices are
    /// counted delivered, open, or resting the same way.
    #[test]
    fn the_walk_counts_delivered_open_and_resting_documents() {
        let mut c = Closing::default();
        for r in [
            row(1, "Z_REPORT", "ACK", None, Some("Z-1")),
            row(2, "OFFLINE_SESSION_BEGIN", "ACK", Some(1), None),
            row(3, "OFFLINE_SESSION_END", "ACK", None, Some("E-3")),
            row(4, "Z_REPORT", "REJECTED", None, None),
            row(5, "Z_REPORT", "SENT", None, Some("Z-5")),
            row(
                6,
                "OFFLINE_SESSION_BEGIN",
                "OFFLINE_LOCAL_ACK",
                Some(2),
                None,
            ),
            row(7, "Z_REPORT", "ACK", None, Some("Z-7")),
            row(
                8,
                "Z_REPORT",
                "REQUIRES_MANUAL_RECONCILIATION",
                None,
                Some("Z-8"),
            ),
            row(9, "OFFLINE_SESSION_END", "CANCELLED", None, None),
            row(10, "OFFLINE_SESSION_END", "SENDING", None, None),
        ] {
            c.add(r);
        }
        assert_eq!(c.z_delivered, 2);
        assert_eq!(c.z_last, Some(7));
        assert_eq!(c.z_open, Some((2, 5, "SENT".to_string())));
        assert_eq!((c.begins, c.ends), (1, 1));
        assert_eq!(c.without_end(), 0, "a session closed at the tax service");
        assert_eq!(c.notices_open, Some((2, 6)));
        c.add(row(11, "OFFLINE_SESSION_BEGIN", "ACK", Some(3), None));
        c.add(row(12, "OFFLINE_SESSION_BEGIN", "ACK", Some(4), None));
        assert_eq!(
            c.without_end(),
            2,
            "two BEGINs the tax service took without an END"
        );
        c.add(row(13, "OFFLINE_SESSION_END", "ACK", None, Some("E-13")));
        assert_eq!(c.without_end(), 1);
        // A document a person ruled out is not open; the same one undecided is.
        let manual = |lnd, doc_type, ruled_out| {
            let mut r = row(
                lnd,
                doc_type,
                "REQUIRES_MANUAL_RECONCILIATION",
                Some(9),
                None,
            );
            r.5 = ruled_out;
            r
        };
        c.add(manual(14, "Z_REPORT", true));
        c.add(manual(15, "OFFLINE_SESSION_BEGIN", true));
        assert_eq!(c.z_open, Some((2, 5, "SENT".to_string())));
        assert_eq!(c.notices_open, Some((2, 6)));
        c.add(manual(16, "Z_REPORT", false));
        c.add(manual(17, "OFFLINE_SESSION_BEGIN", false));
        assert_eq!(c.z_open, Some((3, 5, "SENT".to_string())));
        assert_eq!(c.notices_open, Some((3, 6)));
    }

    /// Check 11 without a document there, and by number: none and nothing issued passes; none
    /// with documents issued here blocks; our newest submitted Z by its number passes; our
    /// newest submitted non-Z blocks as "not a Z"; another id with nothing readable is not ours.
    #[test]
    fn the_latest_document_by_number() {
        assert!(matches!(latest("1", None, 0, None, None), Outcome::Ok(_)));
        assert_eq!(
            latest("1", None, 3, None, None),
            Outcome::Blocks(Blocker::NoDocumentOnServer { issued: 3 })
        );
        let ack = |id: &str| CheckAck {
            id: id.into(),
            id_sign: Vec::new(),
            data_sign: Vec::new(),
        };
        let z = (12, "Z_REPORT".to_string(), "SFN-12".to_string());
        assert_eq!(
            latest("1", None, 3, Some(&z), Some(&ack("SFN-12"))),
            Outcome::Ok("our Z report SFN-12 (lnd 12), matched by number".into())
        );
        let sale = (13, "SELL".to_string(), "SFN-13".to_string());
        assert_eq!(
            latest("1", None, 3, Some(&sale), Some(&ack("SFN-13"))),
            Outcome::Blocks(Blocker::LatestNotZ {
                dps_last_chk_id: "SFN-13".into(),
                kind: "SELL".into(),
            })
        );
        assert_eq!(
            latest("1", None, 3, Some(&z), Some(&ack("WC-1"))),
            Outcome::Blocks(Blocker::LatestNotOurs {
                dps_last_chk_id: "WC-1".into(),
                kind: "unreadable".into(),
                names_register: None,
            })
        );
    }

    /// Every blocker has its own code; each message says what to do.
    #[test]
    fn every_blocker_has_its_own_code_and_says_what_to_do() {
        let all = [
            Blocker::NoOperatorKey,
            Blocker::NoNodeState,
            Blocker::NodeMode {
                mode: "STOP_MODE".into(),
            },
            Blocker::ShiftOpen {
                observed: "OPENED".into(),
            },
            Blocker::DeliveryPending,
            Blocker::DocumentInFlight {
                lnd: 1,
                doc_type: "SELL".into(),
                state: "SENT".into(),
            },
            Blocker::OfflineBacklog { count: 1, lnd: 1 },
            Blocker::OfflineSessionOpen {
                state: "OPEN".into(),
            },
            Blocker::OfflineNotices {
                undelivered: 1,
                first_lnd: Some(1),
                without_end: 1,
            },
            Blocker::ManualReconciliation {
                count: 1,
                lnd: 1,
                doc_type: "SELL".into(),
            },
            Blocker::ZUndelivered {
                count: 1,
                lnd: 1,
                state: "SENT".into(),
            },
            Blocker::ShiftOpenOnServer,
            Blocker::OfflineOnServer,
            Blocker::NoDocumentOnServer { issued: 1 },
            Blocker::LatestNotOurs {
                dps_last_chk_id: "WC-1".into(),
                kind: "Z(NO=41)".into(),
                names_register: Some("4000000001".into()),
            },
            Blocker::LatestNotZ {
                dps_last_chk_id: "SFN-1".into(),
                kind: "SELL".into(),
            },
        ];
        let codes: std::collections::HashSet<&str> = all.iter().map(Blocker::code).collect();
        assert_eq!(codes.len(), all.len());
        for b in &all {
            assert!(b.code().starts_with("DEREG_"), "{b:?}");
            assert!(b.message().contains(" — "), "{b:?}: {}", b.message());
        }
        let modes = |mode: &str| {
            Blocker::NodeMode {
                mode: mode.to_string(),
            }
            .message()
        };
        assert!(modes("STOP_MODE").contains("reset-stop-mode"));
        assert!(modes("BLOCKED").contains("recheck-tip"));
        assert!(modes("OFFLINE").contains("go-online"));
        assert!(modes("GOING_OFFLINE").contains("the register is GOING_OFFLINE — go-online"));
        assert!(modes("GOING_ONLINE").contains("wait until its offline documents"));
        assert!(modes("CRYPTO_DEGRADED").contains("CRYPTO_DEGRADED, not ONLINE"));
        assert!(Blocker::LatestNotOurs {
            dps_last_chk_id: "WC-1".into(),
            kind: "Z(NO=41)".into(),
            names_register: None,
        }
        .message()
        .contains("adopt-register"));
        let notices = |undelivered: i64, without_end: i64| {
            Blocker::OfflineNotices {
                undelivered,
                first_lnd: Some(4),
                without_end,
            }
            .message()
        };
        assert!(notices(2, 0).starts_with("2 offline notice(s)"));
        assert!(!notices(2, 0).contains("whose BEGIN"));
        assert!(notices(0, 1).starts_with("1 offline session(s) whose BEGIN"));
    }
}
