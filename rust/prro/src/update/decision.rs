//! WHEN an update may be installed — one pure function, [`decide`], used by the background
//! loop, by the operator's `install` (command line and admin page), and again by the install
//! itself after the service has stopped taking requests. An operator cannot install over a
//! document in flight: there is no other way in.
//!
//! * `normal` — only when NO register has a shift that is not closed, and nothing is in
//!   flight;
//! * `urgent` — at the first moment nothing is in flight, open shift or not.
//!
//! "Nothing in flight" = no write path running ([`crate::App::write_path_tasks`]), no
//! document of any register resting in [`DOCUMENT_STATES_IN_FLIGHT`] (PREPARED / SIGNED /
//! ENCRYPTED / SENDING — a document must never cross a version boundary before it is signed:
//! the XML builder may differ between versions; SENDING is the intent marker of a wire send),
//! and no operator action running.

use sqlx::SqlitePool;

use super::Urgency;
use crate::db::models::enums::DocState;

/// The document states that mean "in flight": a document resting in one of them must not
/// cross a version boundary.
pub const DOCUMENT_STATES_IN_FLIGHT: [DocState; 4] = [
    DocState::Prepared,
    DocState::Signed,
    DocState::Encrypted,
    DocState::Sending,
];

/// What is going on in the gateway at one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Write paths running (a request's document on its way).
    pub write_paths_running: usize,
    /// Documents of any register resting in [`DOCUMENT_STATES_IN_FLIGHT`].
    pub documents_in_flight: u64,
    /// Operator actions running inside the service.
    pub operator_actions_running: usize,
    /// Registers with a shift that is not closed: `(fiscal number, shift state)`.
    pub unclosed_shifts: Vec<(String, String)>,
}

/// One kind of work in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Busy {
    WritePaths(usize),
    Documents(u64),
    OperatorActions(usize),
}

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Busy::WritePaths(n) => write!(f, "{n} document(s) being issued"),
            Busy::Documents(n) => write!(f, "{n} document(s) not yet signed or sent"),
            Busy::OperatorActions(n) => write!(f, "{n} operator action(s) running"),
        }
    }
}

impl Snapshot {
    /// What is in flight (empty — quiet).
    pub fn busy(&self) -> Vec<Busy> {
        let mut busy = Vec::new();
        if self.write_paths_running > 0 {
            busy.push(Busy::WritePaths(self.write_paths_running));
        }
        if self.documents_in_flight > 0 {
            busy.push(Busy::Documents(self.documents_in_flight));
        }
        if self.operator_actions_running > 0 {
            busy.push(Busy::OperatorActions(self.operator_actions_running));
        }
        busy
    }
}

/// The answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Install now.
    InstallNow,
    /// A normal release waits until every shift has closed (these registers have one open).
    WaitForShiftsToClose(Vec<String>),
    /// Something is in flight: look again in a moment; if it does not become quiet within
    /// the bounded wait, postpone to the next check. Never forced.
    WaitForQuiet(Vec<Busy>),
}

impl Decision {
    /// The operator-facing reason it is not installed now (`None` for [`Decision::InstallNow`]).
    pub fn reason(&self) -> Option<String> {
        match self {
            Decision::InstallNow => None,
            Decision::WaitForShiftsToClose(fns) => Some(format!(
                "a normal update waits for every shift to close; open on: {}",
                fns.join(", ")
            )),
            Decision::WaitForQuiet(busy) => Some(format!(
                "waiting for work in flight to finish: {}",
                busy.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            )),
        }
    }
}

/// THE decision (module docs).
pub fn decide(urgency: Urgency, s: &Snapshot) -> Decision {
    if urgency == Urgency::Normal && !s.unclosed_shifts.is_empty() {
        return Decision::WaitForShiftsToClose(
            s.unclosed_shifts.iter().map(|(f, _)| f.clone()).collect(),
        );
    }
    let busy = s.busy();
    if !busy.is_empty() {
        return Decision::WaitForQuiet(busy);
    }
    Decision::InstallNow
}

/// The ledger's half of a [`Snapshot`]: documents in flight and shifts not closed, across
/// every register. Pool reads only.
pub async fn read_ledger(pool: &SqlitePool) -> sqlx::Result<(u64, Vec<(String, String)>)> {
    let states = DOCUMENT_STATES_IN_FLIGHT.map(|s| s.as_str());
    let documents: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents WHERE state IN (?, ?, ?, ?)")
            .bind(states[0])
            .bind(states[1])
            .bind(states[2])
            .bind(states[3])
            .fetch_one(pool)
            .await?;
    // The same rule as `shifts::unclosed_shift_state_for_fn`, for every register at once.
    let shifts: Vec<(String, String)> = sqlx::query_as(
        "SELECT fiscal_number, state FROM shifts WHERE state NOT IN ('CLOSED', 'ERROR') \
         ORDER BY fiscal_number",
    )
    .fetch_all(pool)
    .await?;
    Ok((u64::try_from(documents).unwrap_or(0), shifts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(shift: Option<&str>, writes: bool, docs: bool, actions: bool) -> Snapshot {
        Snapshot {
            write_paths_running: usize::from(writes),
            documents_in_flight: u64::from(docs),
            operator_actions_running: usize::from(actions),
            unclosed_shifts: shift
                .map(|s| vec![("4000000001".to_string(), s.to_string())])
                .unwrap_or_default(),
        }
    }

    /// Every combination of urgency × shift state × each kind of work in flight.
    #[test]
    fn the_whole_decision_table() {
        let shifts = [
            None,
            Some("OPENED"),
            Some("OPENING"),
            Some("CLOSING"),
            Some("OPENED_LOCAL_PENDING_DRAIN"),
            Some("REQUIRES_MANUAL_RECONCILIATION"),
        ];
        let mut cases = 0;
        for urgency in [Urgency::Normal, Urgency::Urgent] {
            for shift in shifts {
                for writes in [false, true] {
                    for docs in [false, true] {
                        for actions in [false, true] {
                            cases += 1;
                            let s = snapshot(shift, writes, docs, actions);
                            let got = decide(urgency, &s);
                            let anything_in_flight = writes || docs || actions;
                            let expected = match (urgency, shift.is_some()) {
                                (Urgency::Normal, true) => {
                                    Decision::WaitForShiftsToClose(vec!["4000000001".to_string()])
                                }
                                _ if anything_in_flight => {
                                    let mut busy = Vec::new();
                                    if writes {
                                        busy.push(Busy::WritePaths(1));
                                    }
                                    if docs {
                                        busy.push(Busy::Documents(1));
                                    }
                                    if actions {
                                        busy.push(Busy::OperatorActions(1));
                                    }
                                    Decision::WaitForQuiet(busy)
                                }
                                _ => Decision::InstallNow,
                            };
                            assert_eq!(
                                got, expected,
                                "{urgency:?} shift={shift:?} writes={writes} docs={docs} \
                                 actions={actions}"
                            );
                            // The one invariant everything else rests on: never over work in
                            // flight, whatever the urgency.
                            if anything_in_flight {
                                assert_ne!(got, Decision::InstallNow);
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 2 * 6 * 8);
    }

    #[test]
    fn urgent_goes_in_over_an_open_shift_only_when_quiet() {
        let open = snapshot(Some("OPENED"), false, false, false);
        assert_eq!(decide(Urgency::Urgent, &open), Decision::InstallNow);
        assert!(matches!(
            decide(Urgency::Normal, &open),
            Decision::WaitForShiftsToClose(_)
        ));
        let open_and_busy = snapshot(Some("OPENED"), false, true, false);
        assert!(matches!(
            decide(Urgency::Urgent, &open_and_busy),
            Decision::WaitForQuiet(_)
        ));
    }

    #[test]
    fn reasons_name_what_blocks() {
        assert_eq!(Decision::InstallNow.reason(), None);
        let r = decide(Urgency::Urgent, &snapshot(None, true, true, true))
            .reason()
            .unwrap();
        assert!(
            r.contains("being issued") && r.contains("not yet signed") && r.contains("operator")
        );
        let r = decide(
            Urgency::Normal,
            &snapshot(Some("OPENED"), false, false, false),
        )
        .reason()
        .unwrap();
        assert!(r.contains("4000000001"));
    }

    #[test]
    fn the_in_flight_states_are_the_pre_sign_states_and_the_send_marker() {
        let names: Vec<&str> = DOCUMENT_STATES_IN_FLIGHT
            .iter()
            .map(|s| s.as_str())
            .collect();
        assert_eq!(names, ["PREPARED", "SIGNED", "ENCRYPTED", "SENDING"]);
    }

    #[tokio::test]
    async fn the_ledger_read_counts_every_register() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open_pool(&dir.path().join("m.db"))
            .await
            .unwrap();
        assert_eq!(read_ledger(&pool).await.unwrap(), (0, vec![]));
        pool.close().await;
    }
}
