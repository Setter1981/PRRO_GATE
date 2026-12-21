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
//! no delivery reservation of any register still active (the send fence,
//! [`delivery_reservation::ACTIVE_FENCE_STATE_PREDICATE`]: a send whose outcome is not applied
//! yet — its reservation pins the protocol and profile versions it was authorised under), no
//! request whose own document was aborted at a send that never left and that is not answered
//! yet (a re-issue between its abort and its offline receipt, [`REISSUE_PENDING_SQL`]), and no
//! operator action running.

use sqlx::SqlitePool;

use super::Urgency;
use crate::db::models::enums::DocState;
use crate::db::repositories::delivery_reservation;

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
    /// Delivery reservations of any register still active (the send fence).
    pub reservations_pending: u64,
    /// Requests whose own document was aborted at a send that never left, not answered yet: a
    /// re-issue between its abort and its offline receipt.
    pub reissues_pending: u64,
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
    Reservations(u64),
    Reissues(u64),
    OperatorActions(usize),
}

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Busy::WritePaths(n) => write!(f, "{n} document(s) being issued"),
            Busy::Documents(n) => write!(f, "{n} document(s) not yet signed or sent"),
            Busy::Reservations(n) => write!(
                f,
                "{n} send(s) to the tax service whose outcome is not applied yet"
            ),
            Busy::Reissues(n) => write!(
                f,
                "{n} request(s) between a never-left send's abort and its offline re-issue"
            ),
            Busy::OperatorActions(n) => write!(f, "{n} operator action(s) running"),
        }
    }
}

impl Snapshot {
    /// The service's snapshot: its write paths and operator actions, and the ledger.
    pub fn of(write_paths_running: usize, operator_actions_running: usize, ledger: Ledger) -> Self {
        Self {
            write_paths_running,
            documents_in_flight: ledger.documents_in_flight,
            reservations_pending: ledger.reservations_pending,
            reissues_pending: ledger.reissues_pending,
            operator_actions_running,
            unclosed_shifts: ledger.unclosed_shifts,
        }
    }

    /// What is in flight (empty — quiet).
    pub fn busy(&self) -> Vec<Busy> {
        let mut busy = Vec::new();
        if self.write_paths_running > 0 {
            busy.push(Busy::WritePaths(self.write_paths_running));
        }
        if self.documents_in_flight > 0 {
            busy.push(Busy::Documents(self.documents_in_flight));
        }
        if self.reservations_pending > 0 {
            busy.push(Busy::Reservations(self.reservations_pending));
        }
        if self.reissues_pending > 0 {
            busy.push(Busy::Reissues(self.reissues_pending));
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

/// The requests between the abort of a send that never left and their offline re-issue: the
/// request's inbox row is still `PROCESSING` (the write path closes it `DONE` only once the
/// re-issued receipt is in, or refuses it) and its OWN document is `ABORTED`
/// (`inline::reissue_never_left`). After a crash in that window the row stays so until the inbox
/// reaper converges it; until then nothing is installed.
pub const REISSUE_PENDING_SQL: &str = "SELECT COUNT(*) FROM ingress_inbox ii \
     JOIN fiscal_documents fd ON fd.request_id = ii.request_id \
     WHERE ii.status = 'PROCESSING' AND fd.state = 'ABORTED'";

/// The ledger's half of a [`Snapshot`], across every register.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ledger {
    pub documents_in_flight: u64,
    pub reservations_pending: u64,
    pub reissues_pending: u64,
    pub unclosed_shifts: Vec<(String, String)>,
}

/// The ledger's half of a [`Snapshot`]: documents in flight, active delivery reservations,
/// re-issues not finished and shifts not closed, across every register. Pool reads only.
pub async fn read_ledger(pool: &SqlitePool) -> sqlx::Result<Ledger> {
    let count = |n: i64| u64::try_from(n).unwrap_or(0);
    let states = DOCUMENT_STATES_IN_FLIGHT.map(|s| s.as_str());
    let documents: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM fiscal_documents WHERE state IN (?, ?, ?, ?)")
            .bind(states[0])
            .bind(states[1])
            .bind(states[2])
            .bind(states[3])
            .fetch_one(pool)
            .await?;
    // The send fence's own predicate (pinned against migration 035), for every register.
    let reservations: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM delivery_reservation WHERE ({})",
        delivery_reservation::ACTIVE_FENCE_STATE_PREDICATE
    ))
    .fetch_one(pool)
    .await?;
    let reissues: i64 = sqlx::query_scalar(REISSUE_PENDING_SQL)
        .fetch_one(pool)
        .await?;
    // The same rule as `shifts::unclosed_shift_state_for_fn`, for every register at once: ONE
    // entry per register with a shift not closed, its state the current shift's when that is not
    // closed, else the newest not-closed row's (a register may hold a DETACHED shift — closed
    // offline, not yet delivered — beside its current one; design "a new shift during a long
    // outage").
    // ordering-justified: the inner `LIMIT 1` is ordered by `shifts::UNCLOSED_SHIFT_ORDER`,
    // which ends with `s.rowid DESC` (unique); the outer order is by register, one row each.
    let shifts: Vec<(String, String)> = sqlx::query_as(&format!(
        "SELECT r.fiscal_number, r.state FROM shifts r \
         WHERE r.state NOT IN ('CLOSED', 'ERROR') \
           AND r.rowid = (SELECT s.rowid FROM shifts s \
                          WHERE s.fiscal_number = r.fiscal_number \
                            AND s.state NOT IN ('CLOSED', 'ERROR') \
                          ORDER BY {} LIMIT 1) \
         ORDER BY r.fiscal_number",
        crate::db::repositories::shifts::UNCLOSED_SHIFT_ORDER
    ))
    .fetch_all(pool)
    .await?;
    Ok(Ledger {
        documents_in_flight: count(documents),
        reservations_pending: count(reservations),
        reissues_pending: count(reissues),
        unclosed_shifts: shifts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kinds of work in flight, in the order [`Snapshot::busy`] names them: write paths,
    /// documents, reservations, re-issues, operator actions.
    const KINDS: usize = 5;

    fn snapshot(shift: Option<&str>, work: [bool; KINDS]) -> Snapshot {
        let [writes, docs, reservations, reissues, actions] = work;
        Snapshot {
            write_paths_running: usize::from(writes),
            documents_in_flight: u64::from(docs),
            reservations_pending: u64::from(reservations),
            reissues_pending: u64::from(reissues),
            operator_actions_running: usize::from(actions),
            unclosed_shifts: shift
                .map(|s| vec![("4000000001".to_string(), s.to_string())])
                .unwrap_or_default(),
        }
    }

    const QUIET: [bool; KINDS] = [false; KINDS];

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
                for bits in 0u32..(1 << KINDS) {
                    cases += 1;
                    let work: [bool; KINDS] = std::array::from_fn(|i| bits & (1 << i) != 0);
                    let s = snapshot(shift, work);
                    let got = decide(urgency, &s);
                    let anything_in_flight = work.iter().any(|w| *w);
                    let expected = match (urgency, shift.is_some()) {
                        (Urgency::Normal, true) => {
                            Decision::WaitForShiftsToClose(vec!["4000000001".to_string()])
                        }
                        _ if anything_in_flight => {
                            let all = [
                                Busy::WritePaths(1),
                                Busy::Documents(1),
                                Busy::Reservations(1),
                                Busy::Reissues(1),
                                Busy::OperatorActions(1),
                            ];
                            Decision::WaitForQuiet(
                                all.into_iter()
                                    .zip(work)
                                    .filter(|(_, w)| *w)
                                    .map(|(b, _)| b)
                                    .collect(),
                            )
                        }
                        _ => Decision::InstallNow,
                    };
                    assert_eq!(got, expected, "{urgency:?} shift={shift:?} work={work:?}");
                    // The one invariant everything else rests on: never over work in flight,
                    // whatever the urgency.
                    if anything_in_flight {
                        assert_ne!(got, Decision::InstallNow);
                    }
                }
            }
        }
        assert_eq!(cases, 2 * 6 * 32);
    }

    #[test]
    fn urgent_goes_in_over_an_open_shift_only_when_quiet() {
        let open = snapshot(Some("OPENED"), QUIET);
        assert_eq!(decide(Urgency::Urgent, &open), Decision::InstallNow);
        assert!(matches!(
            decide(Urgency::Normal, &open),
            Decision::WaitForShiftsToClose(_)
        ));
        let open_and_busy = snapshot(Some("OPENED"), [false, true, false, false, false]);
        assert!(matches!(
            decide(Urgency::Urgent, &open_and_busy),
            Decision::WaitForQuiet(_)
        ));
    }

    #[test]
    fn reasons_name_what_blocks() {
        assert_eq!(Decision::InstallNow.reason(), None);
        let r = decide(Urgency::Urgent, &snapshot(None, [true; KINDS]))
            .reason()
            .unwrap();
        for words in [
            "1 document(s) being issued",
            "1 document(s) not yet signed or sent",
            "1 send(s) to the tax service whose outcome is not applied yet",
            "1 request(s) between a never-left send's abort and its offline re-issue",
            "1 operator action(s) running",
        ] {
            assert!(r.contains(words), "{words:?} not in {r:?}");
        }
        let r = decide(Urgency::Normal, &snapshot(Some("OPENED"), QUIET))
            .reason()
            .unwrap();
        assert!(r.contains("4000000001"));
    }

    /// A reservation still active, or a re-issue not finished, alone keeps even an urgent
    /// release out — the ledger looked at after the service stopped (no write path, no
    /// document resting before its signature or in `SENDING`).
    #[test]
    fn a_pending_reservation_or_reissue_alone_holds_an_urgent_release() {
        for (work, busy) in [
            ([false, false, true, false, false], Busy::Reservations(1)),
            ([false, false, false, true, false], Busy::Reissues(1)),
        ] {
            assert_eq!(
                decide(Urgency::Urgent, &snapshot(Some("OPENED"), work)),
                Decision::WaitForQuiet(vec![busy])
            );
        }
    }

    /// The service's snapshot carries every part of the ledger over unchanged.
    #[test]
    fn the_snapshot_takes_every_part_of_the_ledger() {
        let ledger = Ledger {
            documents_in_flight: 2,
            reservations_pending: 3,
            reissues_pending: 4,
            unclosed_shifts: vec![("4000000001".into(), "OPENED".into())],
        };
        assert_eq!(
            Snapshot::of(1, 5, ledger.clone()),
            Snapshot {
                write_paths_running: 1,
                documents_in_flight: 2,
                reservations_pending: 3,
                reissues_pending: 4,
                operator_actions_running: 5,
                unclosed_shifts: ledger.unclosed_shifts,
            }
        );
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
        assert_eq!(read_ledger(&pool).await.unwrap(), Ledger::default());
        pool.close().await;
    }

    async fn exec(pool: &SqlitePool, sql: &str, binds: &[&[u8]]) {
        let mut q = sqlx::query(sql);
        for b in binds {
            q = q.bind(*b);
        }
        q.execute(pool).await.unwrap();
    }

    /// A document of `fiscal_number` (its register seeded), `state`, under request `[id; 16]`.
    async fn seed_doc(pool: &SqlitePool, fiscal_number: &str, id: u8, lnd: i64, state: &str) {
        sqlx::query(
            "INSERT OR IGNORE INTO fiscal_number_config(fiscal_number, tax_number, fiscal_mode) \
             VALUES (?, '12345678', 'test')",
        )
        .bind(fiscal_number)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO fiscal_documents(document_id, request_id, fiscal_number, lnd, doc_type, \
                state, backend_profile_id, transport_profile_id, fs_mode, business_ts, \
                payload_json, payload_sha256_canonical) \
             VALUES (?, ?, ?, ?, 'SELL', ?, 'b1', 't1', 'ONLINE', '2026-12-15T10:00:00Z', '{}', ?)",
        )
        .bind(&[id; 16][..])
        .bind(&[id; 16][..])
        .bind(fiscal_number)
        .bind(lnd)
        .bind(state)
        .bind(&[0u8; 32][..])
        .execute(pool)
        .await
        .unwrap();
    }

    /// The inbox row of request `[id; 16]`, in `status`.
    async fn seed_inbox(pool: &SqlitePool, fiscal_number: &str, id: u8, status: &str) {
        sqlx::query(
            "INSERT INTO ingress_inbox(request_id, fiscal_number, protocol, operation_type, \
                idempotency_key, status, payload_json, payload_sha256_canonical) \
             VALUES (?, ?, 'REST', 'SELL', ?, ?, '{}', ?)",
        )
        .bind(&[id; 16][..])
        .bind(fiscal_number)
        .bind(format!("key-{id}"))
        .bind(status)
        .bind(&[0u8; 32][..])
        .execute(pool)
        .await
        .unwrap();
    }

    /// The ledger read sees, across registers: an active delivery reservation — also one
    /// whose document no longer rests in `SENDING` — and a request between the abort of a
    /// send that never left and its offline re-issue (inbox `PROCESSING`, own document
    /// `ABORTED`); never a request already answered, nor an unanswered one whose document is
    /// not aborted.
    #[tokio::test]
    async fn the_ledger_read_sees_pending_reservations_and_reissues() {
        use crate::db::models::ids::DocumentId;
        const A: &str = "4000000001";
        const B: &str = "4000000002";
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open_pool(&dir.path().join("m.db"))
            .await
            .unwrap();

        // A reservation of register A, its document on the wire.
        seed_doc(&pool, A, 0x11, 1, "SENDING").await;
        crate::db::tx::with_immediate(&pool, |tx| {
            Box::pin(async move {
                delivery_reservation::insert(
                    tx,
                    delivery_reservation::NewReservation {
                        reservation_id: [0xA1; 16],
                        document_id: DocumentId::from_bytes([0x11; 16]),
                        fiscal_number: A.to_string(),
                        dps_protocol_id: "FSCO_ZZD".to_string(),
                        protocol_contract_version: 1,
                        capability_profile_version: None,
                        endpoint_config_revision: None,
                        envelope_hash: [0xAB; 32],
                    },
                )
                .await
                .map_err(Into::into)
            })
        })
        .await
        .unwrap();
        let l = read_ledger(&pool).await.unwrap();
        assert_eq!((l.documents_in_flight, l.reservations_pending), (1, 1));
        // The reservation alone (its document read as sent) and at CALL_STARTED: still pending.
        exec(
            &pool,
            "UPDATE fiscal_documents SET state = 'SENT' WHERE document_id = ?",
            &[&[0x11; 16]],
        )
        .await;
        exec(
            &pool,
            "UPDATE delivery_reservation SET state = 'CALL_STARTED', \
             call_started_at = '2026-12-15T10:00:01Z', authorized_generation = 1 \
             WHERE reservation_id = ?",
            &[&[0xA1; 16]],
        )
        .await;
        let l = read_ledger(&pool).await.unwrap();
        assert_eq!(
            (
                l.documents_in_flight,
                l.reservations_pending,
                l.reissues_pending
            ),
            (0, 1, 0)
        );

        // Register B: requests in every pairing of inbox status × document state.
        seed_doc(&pool, B, 0x21, 1, "ABORTED").await;
        seed_inbox(&pool, B, 0x21, "PROCESSING").await; // between abort and re-issue
        seed_doc(&pool, B, 0x22, 2, "ABORTED").await;
        seed_inbox(&pool, B, 0x22, "DONE").await; // re-issued and answered
        seed_doc(&pool, B, 0x23, 3, "ABORTED").await;
        seed_inbox(&pool, B, 0x23, "REJECTED").await; // refused
        seed_doc(&pool, B, 0x24, 4, "OFFLINE_LOCAL_ACK").await;
        seed_inbox(&pool, B, 0x24, "PROCESSING").await; // not an abort
        seed_inbox(&pool, B, 0x25, "PROCESSING").await; // no document yet
        let l = read_ledger(&pool).await.unwrap();
        assert_eq!(
            (
                l.documents_in_flight,
                l.reservations_pending,
                l.reissues_pending
            ),
            (0, 1, 1)
        );
        // The re-issue is answered: nothing pending of it any more.
        exec(
            &pool,
            "UPDATE ingress_inbox SET status = 'DONE' WHERE request_id = ?",
            &[&[0x21; 16]],
        )
        .await;
        assert_eq!(read_ledger(&pool).await.unwrap().reissues_pending, 0);
        pool.close().await;
    }
}
