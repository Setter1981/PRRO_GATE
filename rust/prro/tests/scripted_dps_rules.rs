//! Fuzzer-reality slice 2 — the simulated tax server's own rules (`common::scripted_dps::
//! ServerRules`), each pinned on its own: with the rule ON the stub answers with the code and text
//! the live TEST server gave in the experiment the rule cites (`docs/dps_protocol/
//! LIVE_SERVER_BEHAVIOUR.md`); with every rule OFF — the default every existing lane runs with —
//! the same sequence gets exactly the scripted answers, as before the slice.
//!
//! Each scenario switches on ONE rule (`ServerRules { <rule>: true, ..ServerRules::OFF }`), so a
//! red test points at that rule alone. Documents are rows of a minimal in-memory
//! `fiscal_documents` table holding just the columns the peer reads (the `tip_guard.rs` pattern):
//! hashes are 32 copies of one byte, `h(n)`.

mod common;

use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;

use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, DpsCheckType, OfflineCodesResponse, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;

use common::scripted_dps::{
    KeyShiftRegistry, PeerAcceptance, PeerLedger, ScriptedDps, ServerRules,
};

const FN_A: &str = "4000000001";
const FN_B: &str = "4000000002";

/// A one-connection in-memory pool with just the columns the peer reads.
async fn pool() -> SqlitePool {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE fiscal_documents (fiscal_number TEXT, state TEXT, lnd INTEGER, \
         doc_type TEXT, previous_hash BLOB, unsigned_xml_sha256 BLOB, signed_by_cashier_id TEXT)",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool
}

fn h(b: u8) -> Vec<u8> {
    vec![b; 32]
}

fn hex(b: u8) -> String {
    format!("{b:02x}").repeat(32)
}

fn ack() -> CheckAck {
    CheckAck {
        id: "DOC-ID".into(),
        id_sign: vec![],
        data_sign: vec![0xDE; 64],
    }
}

/// A document as the server sees it: its type, the previous hash it presents (`None` = an empty
/// `<MAC>`), its own hash, the cashier the gateway recorded for it, and its envelope's offline code.
#[derive(Clone, Copy)]
struct Doc {
    doc_type: &'static str,
    prev: Option<u8>,
    own: u8,
    signer: Option<&'static str>,
    code: &'static str,
}

fn doc(doc_type: &'static str, prev: Option<u8>, own: u8) -> Doc {
    Doc {
        doc_type,
        prev,
        own,
        signer: None,
        code: "",
    }
}

impl Doc {
    fn by(self, signer: &'static str) -> Self {
        Self {
            signer: Some(signer),
            ..self
        }
    }

    fn code(self, code: &'static str) -> Self {
        Self { code, ..self }
    }
}

/// One register's simulated tax server.
struct Server {
    pool: SqlitePool,
    fn_id: &'static str,
    peer: Arc<PeerLedger>,
}

impl Server {
    async fn new(rules: ServerRules) -> Self {
        Self::on(pool().await, FN_A, rules)
    }

    fn on(pool: SqlitePool, fn_id: &'static str, rules: ServerRules) -> Self {
        let peer = PeerLedger::new(pool.clone(), fn_id.to_string());
        peer.set_server_rules(rules);
        Self { pool, fn_id, peer }
    }

    fn stub(&self) -> ScriptedDps {
        ScriptedDps::new(Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)))
            .with_peer(Arc::clone(&self.peer))
            .with_document_id("DOC-ID")
    }

    /// Commit `d` as this register's one `SENDING` row — what the gateway holds at wire time.
    async fn put_sending(&self, d: Doc) {
        sqlx::query(
            "UPDATE fiscal_documents SET state = 'ACK' \
             WHERE state = 'SENDING' AND fiscal_number = ?",
        )
        .bind(self.fn_id)
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO fiscal_documents VALUES (?, 'SENDING', 1, ?, ?, ?, ?)")
            .bind(self.fn_id)
            .bind(d.doc_type)
            .bind(d.prev.map(h))
            .bind(h(d.own))
            .bind(d.signer)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    /// Send `d` with the script answering `scripted`; returns the reply the client sees.
    async fn send_scripted(
        &self,
        d: Doc,
        scripted: Result<CheckAck, DpsError>,
    ) -> Result<CheckAck, DpsError> {
        self.put_sending(d).await;
        let s = self.stub();
        s.push_send(scripted);
        s.send_chk(envelope(self.fn_id, d.code)).await
    }

    /// Send `d` with the script accepting it.
    async fn send(&self, d: Doc) -> Result<CheckAck, DpsError> {
        self.send_scripted(d, Ok(ack())).await
    }

    /// A code request with the script granting it.
    async fn ask_codes(&self) -> Result<OfflineCodesResponse, DpsError> {
        let s = self.stub();
        s.push_ask_codes(Ok(OfflineCodesResponse {
            codes: vec!["fresh".into()],
        }));
        s.ask_offline_codes(envelope(self.fn_id, "")).await
    }

    async fn status(&self, scripted: Option<Result<StatusSnapshot, DpsError>>) -> StatusAnswer {
        let s = self.stub();
        if let Some(r) = scripted {
            s.push_status(r);
        }
        match s.status_rro(&CheckSignBlob(vec![])).await {
            Ok(st) => StatusAnswer::Ok(st.open_shift, st.online, st.last_signer),
            Err(DpsError::Transport(_)) => StatusAnswer::Transport,
            Err(DpsError::Internal(_)) => StatusAnswer::OverCall,
            Err(other) => panic!("unexpected status error {other:?}"),
        }
    }
}

fn envelope(fn_id: &str, code: &str) -> CheckEnvelope {
    CheckEnvelope {
        rro_fn: fn_id.to_string(),
        date_time: 0,
        check_sign: b"signed".to_vec(),
        local_number: 1,
        check_type: DpsCheckType::Chk,
        id_offline: code.to_string(),
        id_cancel: String::new(),
    }
}

/// What a reply looks like to the client, comparable in one `assert_eq!`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reply {
    Accepted,
    Refused(i32, String),
    Held,
}

fn reply<T: std::fmt::Debug>(r: Result<T, DpsError>) -> Reply {
    match r {
        Ok(_) => Reply::Accepted,
        Err(DpsError::Server { code, message }) => Reply::Refused(code, message),
        Err(DpsError::Transport(_)) => Reply::Held,
        Err(other) => panic!("unexpected reply {other:?}"),
    }
}

fn refused(code: i32, message: &str) -> Reply {
    Reply::Refused(code, message.to_string())
}

use Reply::Accepted;

#[derive(Debug, Clone, PartialEq, Eq)]
enum StatusAnswer {
    Ok(bool, bool, String),
    Transport,
    OverCall,
}

fn only(rule: fn(&mut ServerRules)) -> ServerRules {
    let mut rules = ServerRules::OFF;
    rule(&mut rules);
    rules
}

// ─── the default ─────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn every_rule_is_off_by_default() {
    assert_eq!(ServerRules::default(), ServerRules::OFF);
    assert_ne!(ServerRules::OFF, ServerRules::REALISTIC);
    let server = Server::on(pool().await, FN_A, ServerRules::default());
    let fresh = PeerLedger::new(server.pool.clone(), FN_B.to_string());
    assert_eq!(fresh.server_rules(), ServerRules::OFF);
}

// ─── rule 1: the shift (E17; E6) ─────────────────────────────────────────────────────────────────

async fn shift_scenario(rules: ServerRules) -> Vec<Reply> {
    let s = Server::new(rules).await;
    vec![
        reply(s.send(doc("SELL", None, 1)).await),
        reply(s.send(doc("Z_REPORT", None, 2)).await),
        reply(s.send(doc("SHIFT_OPEN", None, 3)).await),
        reply(s.send(doc("SHIFT_OPEN", Some(3), 4)).await),
        reply(s.send(doc("SELL", Some(3), 5)).await),
        reply(s.send(doc("Z_REPORT", Some(5), 6)).await),
        reply(s.send(doc("SELL", Some(6), 7)).await),
        reply(
            s.send(doc("OFFLINE_SESSION_BEGIN", Some(6), 8).code("c1"))
                .await,
        ),
        reply(s.send(doc("OFFLINE_SESSION_END", Some(8), 9)).await),
    ]
}

#[tokio::test]
async fn rule1_shift_state_on_refuses_out_of_state_documents_as_e17() {
    let got = shift_scenario(only(|r| r.shift_state = true)).await;
    assert_eq!(
        got,
        vec![
            refused(-15, ""),                     // E17a: a sale with no shift
            refused(-15, ""),                     // E17c: a Z with no shift
            Accepted,                             // the open
            refused(-2, "shift is already open"), // E17b: a second open
            Accepted,                             // a sale in the shift
            Accepted,                             // the Z closes it
            refused(-15, ""),                     // a sale after the close
            Accepted,                             // E6: a BEGIN needs no shift
            Accepted,                             // E6: nor does the END
        ]
    );
}

#[tokio::test]
async fn rule1_shift_state_off_answers_as_scripted() {
    assert_eq!(shift_scenario(ServerRules::OFF).await, vec![Accepted; 9]);
}

// ─── rule 2: the offline session (E12 a–c, E18) ─────────────────────────────────────────────────

async fn session_scenario(rules: ServerRules) -> (Vec<Reply>, Vec<bool>) {
    let s = Server::new(rules).await;
    let mut got = vec![reply(s.send(doc("SHIFT_OPEN", None, 1)).await)];
    got.push(reply(
        s.send(doc("OFFLINE_SESSION_BEGIN", Some(1), 2).code("c1"))
            .await,
    ));
    let mut open = vec![s.peer.server_session_open()];
    got.push(reply(s.send(doc("SELL", Some(2), 3)).await));
    got.push(reply(
        s.send(doc("OFFLINE_SESSION_BEGIN", Some(2), 4).code("c2"))
            .await,
    ));
    got.push(reply(s.send(doc("Z_REPORT", Some(2), 5)).await));
    got.push(reply(s.ask_codes().await));
    got.push(reply(s.send(doc("SELL", Some(2), 6).code("c3")).await));
    got.push(reply(s.send(doc("OFFLINE_SESSION_END", Some(6), 7)).await));
    open.push(s.peer.server_session_open());
    got.push(reply(s.send(doc("SELL", Some(7), 8)).await));
    got.push(reply(s.ask_codes().await));
    (got, open)
}

#[tokio::test]
async fn rule2_offline_session_on_refuses_online_documents_inside_the_session_as_e12_e18() {
    let (got, open) = session_scenario(only(|r| r.offline_session = true)).await;
    assert_eq!(
        got,
        vec![
            Accepted,                                  // the open
            Accepted,                                  // BEGIN opens the session
            refused(-16, ""),                          // E12a: an online sale inside it
            refused(-5, "go offline in offline mode"), // E12b: a second BEGIN
            refused(-16, ""),                          // E12c: an online Z inside it
            refused(-16, ""),                          // E18: a code request inside it
            Accepted,                                  // an offline sale inside it
            Accepted,                                  // the END closes it
            Accepted,                                  // online again
            Accepted,                                  // codes again
        ]
    );
    assert_eq!(open, vec![true, false]);
}

#[tokio::test]
async fn rule2_offline_session_off_answers_as_scripted() {
    let (got, _) = session_scenario(ServerRules::OFF).await;
    assert_eq!(got, vec![Accepted; 10]);
}

// ─── rule 3: the chain on every document; an exact copy (E0, E10, E26; E2b, E2) ─────────────────

async fn chain_scenario(rules: ServerRules) -> Vec<Reply> {
    let s = Server::new(rules).await;
    let d = doc("SELL", Some(1), 2);
    vec![
        reply(s.send(doc("SHIFT_OPEN", None, 1)).await),
        reply(s.send(d).await),
        // The identical document again (E0): its previous hash is its predecessor's.
        reply(s.send(d).await),
        // A different document chained from a hash the server never saw (E2b).
        reply(s.send(doc("SELL", Some(0x77), 3)).await),
        // A different document chained from the document BEFORE the tip (E2).
        reply(s.send(doc("SELL", Some(1), 4)).await),
        // Chained right.
        reply(s.send(doc("SELL", Some(2), 5)).await),
    ]
}

#[tokio::test]
async fn rule3_chain_check_on_names_our_own_document_for_an_exact_copy_and_the_tip_otherwise() {
    let got = chain_scenario(only(|r| r.chain_check = true)).await;
    let bad = |chk: u8| {
        refused(
            -12,
            &format!("ERROR_BAD_HASH_PREV  store {} chk {}", hex(2), hex(chk)),
        )
    };
    assert_eq!(
        got,
        vec![
            Accepted,
            Accepted,
            bad(1),    // E0 / E26 round 7: `store` = the copy's OWN hash
            bad(0x77), // E2b: `store` = the server's real tip
            bad(1),    // E2: the same — the tip, not the stale link
            Accepted,
        ]
    );
}

#[tokio::test]
async fn rule3_chain_check_off_answers_as_scripted() {
    assert_eq!(chain_scenario(ServerRules::OFF).await, vec![Accepted; 6]);
}

// ─── rule 4: statusRro from the server's state (E19, E9b) ───────────────────────────────────────

async fn status_scenario(rules: ServerRules) -> Vec<StatusAnswer> {
    let s = Server::new(rules).await;
    let constant = || {
        Some(Ok(StatusSnapshot {
            open_shift: true,
            online: true,
            last_signer: "SCRIPTED".into(),
        }))
    };
    let mut got = vec![s.status(constant()).await];
    s.send(doc("SHIFT_OPEN", None, 1).by("cashier-a"))
        .await
        .unwrap();
    got.push(s.status(constant()).await);
    s.send(doc("OFFLINE_SESSION_BEGIN", Some(1), 2).code("c1"))
        .await
        .unwrap();
    got.push(s.status(constant()).await);
    got.push(
        s.status(Some(Err(DpsError::Transport("link down".into()))))
            .await,
    );
    s.send(doc("OFFLINE_SESSION_END", Some(2), 3))
        .await
        .unwrap();
    s.send(doc("Z_REPORT", Some(3), 4).by("cashier-b"))
        .await
        .unwrap();
    got.push(s.status(constant()).await);
    got.push(s.status(None).await);
    got
}

#[tokio::test]
async fn rule4_status_from_server_on_reports_shift_session_and_last_signer() {
    let got = status_scenario(only(|r| r.status_from_server = true)).await;
    let st = |shift, online, signer: &str| StatusAnswer::Ok(shift, online, signer.to_string());
    assert_eq!(
        got,
        vec![
            st(false, true, ""),          // a fresh register: no shift, online
            st(true, true, "cashier-a"),  // after the open
            st(true, false, "cashier-a"), // E19: an open session is "not online"
            StatusAnswer::Transport,      // the link still decides whether an answer arrives
            st(false, true, "cashier-b"), // E9b: the Z's signer is the last signer
            st(false, true, "cashier-b"), // answers without a scripted leaf
        ]
    );
}

#[tokio::test]
async fn rule4_status_from_server_off_answers_as_scripted() {
    let got = status_scenario(ServerRules::OFF).await;
    let scripted = StatusAnswer::Ok(true, true, "SCRIPTED".into());
    assert_eq!(
        got,
        vec![
            scripted.clone(),
            scripted.clone(),
            scripted.clone(),
            StatusAnswer::Transport,
            scripted,
            StatusAnswer::OverCall,
        ]
    );
}

// ─── rule 5: genesis (E28) ───────────────────────────────────────────────────────────────────────

async fn genesis_scenario(rules: ServerRules) -> (Vec<Reply>, Vec<bool>) {
    let s = Server::new(rules).await;
    let mut seen = vec![s.peer.has_seen(None)];
    let mut got = vec![reply(s.send(doc("SHIFT_OPEN", None, 1)).await)];
    seen.push(s.peer.has_seen(None));
    got.push(reply(s.send(doc("Z_REPORT", Some(1), 2)).await));
    // The first document of a gateway on an empty database, on a register with history.
    got.push(reply(s.send(doc("SHIFT_OPEN", None, 3)).await));
    (got, seen)
}

#[tokio::test]
async fn rule5_genesis_on_takes_an_empty_previous_hash_only_as_the_first_document() {
    let (got, seen) = genesis_scenario(only(|r| r.genesis = true)).await;
    assert_eq!(
        got,
        vec![
            Accepted,
            Accepted,
            // E28: `store` = the server's tip, `chk` empty.
            refused(-12, &format!("ERROR_BAD_HASH_PREV  store {} chk ", hex(2))),
        ]
    );
    assert_eq!(
        seen,
        vec![true, false],
        "has_seen(None): only while the server holds nothing"
    );
}

#[tokio::test]
async fn rule5_genesis_off_answers_as_scripted() {
    let (got, seen) = genesis_scenario(ServerRules::OFF).await;
    assert_eq!(got, vec![Accepted; 3]);
    assert_eq!(seen, vec![true, true]);
}

// ─── rule 6: single-use offline codes (E13) ─────────────────────────────────────────────────────

async fn codes_scenario(rules: ServerRules) -> Vec<Reply> {
    let s = Server::new(rules).await;
    vec![
        reply(s.send(doc("SHIFT_OPEN", None, 1)).await),
        // E13b: the codes in any order.
        reply(
            s.send(doc("OFFLINE_SESSION_BEGIN", Some(1), 2).code("c3"))
                .await,
        ),
        reply(s.send(doc("SELL", Some(2), 3).code("c1")).await),
        // E13a: the same code again, chained right.
        reply(s.send(doc("SELL", Some(3), 4).code("c1")).await),
        reply(s.send(doc("SELL", Some(3), 5).code("c2")).await),
    ]
}

#[tokio::test]
async fn rule6_single_use_codes_on_refuses_a_code_used_before_as_e13() {
    let got = codes_scenario(only(|r| r.single_use_codes = true)).await;
    assert_eq!(
        got,
        vec![Accepted, Accepted, Accepted, refused(-16, ""), Accepted]
    );
}

#[tokio::test]
async fn rule6_single_use_codes_off_answers_as_scripted() {
    assert_eq!(codes_scenario(ServerRules::OFF).await, vec![Accepted; 5]);
}

// ─── rule 7a: one signer per shift, except its close (E9, E9b, E11) ────────────────────────────

async fn signer_scenario(rules: ServerRules) -> Vec<Reply> {
    let s = Server::new(rules).await;
    // The BEGIN carries no cashier: production signs it with the primary key — here cashier B's.
    s.peer.set_primary_signer("cashier-b");
    vec![
        reply(s.send(doc("SHIFT_OPEN", None, 1).by("cashier-a")).await),
        reply(s.send(doc("SELL", Some(1), 2).by("cashier-b")).await),
        reply(s.send(doc("SELL", Some(1), 3).by("cashier-a")).await),
        reply(
            s.send(doc("OFFLINE_SESSION_BEGIN", Some(3), 4).code("c1"))
                .await,
        ),
        reply(s.send(doc("Z_REPORT", Some(3), 5).by("cashier-b")).await),
        reply(s.send(doc("SHIFT_OPEN", Some(5), 6).by("cashier-b")).await),
        reply(s.send(doc("SELL", Some(6), 7).by("cashier-a")).await),
        reply(s.send(doc("SELL", Some(6), 8).by("cashier-b")).await),
    ]
}

#[tokio::test]
async fn rule7a_one_signer_per_shift_on_refuses_a_non_opener_except_the_close() {
    let got = signer_scenario(only(|r| r.one_signer_per_shift = true)).await;
    let one = || refused(-2, "there can be only one signatory within a shift");
    assert_eq!(
        got,
        vec![
            Accepted, // A opens
            one(),    // E9: B's sale in A's shift
            Accepted, // A's own sale
            one(),    // E11b: a BEGIN by the primary B in A's shift
            Accepted, // E9b: B's Z closes A's shift
            Accepted, // B opens
            one(),    // E9: A's sale in B's shift
            Accepted, // B's own sale
        ]
    );
}

#[tokio::test]
async fn rule7a_one_signer_per_shift_off_answers_as_scripted() {
    assert_eq!(signer_scenario(ServerRules::OFF).await, vec![Accepted; 8]);
}

// ─── rule 7b: one open shift per key across registers (rehearsal 2026-12-13; 262576:39) ────────

async fn key_scenario(rules: ServerRules, shared: bool) -> Vec<Reply> {
    let pool = pool().await;
    let a = Server::on(pool.clone(), FN_A, rules);
    let b = Server::on(pool, FN_B, rules);
    if shared {
        let tax_server = KeyShiftRegistry::new();
        a.peer.share_key_registry(Arc::clone(&tax_server));
        b.peer.share_key_registry(tax_server);
    }
    vec![
        reply(a.send(doc("SHIFT_OPEN", None, 1).by("key-k")).await),
        reply(b.send(doc("SHIFT_OPEN", None, 1).by("key-k")).await),
        reply(b.send(doc("SHIFT_OPEN", None, 1).by("key-l")).await),
        // L closes A's shift (E9b): K is free again.
        reply(a.send(doc("Z_REPORT", Some(1), 2).by("key-l")).await),
        reply(b.send(doc("Z_REPORT", Some(1), 2).by("key-l")).await),
        reply(b.send(doc("SHIFT_OPEN", Some(2), 3).by("key-k")).await),
    ]
}

#[tokio::test]
async fn rule7b_one_shift_per_key_on_refuses_a_key_with_a_shift_on_another_register() {
    let got = key_scenario(only(|r| r.one_shift_per_key = true), true).await;
    assert_eq!(
        got,
        vec![
            Accepted,
            refused(
                -2,
                &format!("this key opens a shift on another device fn {FN_A}")
            ),
            Accepted, // another key
            Accepted,
            Accepted,
            Accepted, // K's shift on A is closed
        ]
    );
}

#[tokio::test]
async fn rule7b_one_shift_per_key_needs_the_shared_registry() {
    // Two tax servers that do not share a registry cannot see each other's shifts.
    let got = key_scenario(only(|r| r.one_shift_per_key = true), false).await;
    assert_eq!(got, vec![Accepted; 6]);
}

#[tokio::test]
async fn rule7b_one_shift_per_key_off_answers_as_scripted() {
    assert_eq!(
        key_scenario(ServerRules::OFF, true).await,
        vec![Accepted; 6]
    );
}

#[tokio::test]
async fn rule7b_a_seeded_world_holds_the_key_from_the_start() {
    let s = Server::new(only(|r| {
        r.one_shift_per_key = true;
        r.shift_state = true;
    }))
    .await;
    // The capstones start with a shift open and no SHIFT_OPEN document: the harness seeds it.
    s.peer.seed_open_shift(Some("key-k"));
    assert_eq!(
        s.peer.key_registry().holder_of("key-k").as_deref(),
        Some(FN_A)
    );
    assert!(s.peer.server_shift_open());
    assert_eq!(reply(s.send(doc("SELL", None, 1)).await), Accepted);
    // Another register of the same tax server, seeded with key M's open shift.
    s.peer.key_registry().hold("key-m", FN_B);
    assert_eq!(
        reply(s.send(doc("Z_REPORT", Some(1), 2).by("key-k")).await),
        Accepted
    );
    assert_eq!(
        reply(s.send(doc("SHIFT_OPEN", Some(2), 3).by("key-m")).await),
        refused(
            -2,
            &format!("this key opens a shift on another device fn {FN_B}")
        )
    );
}

// ─── rule 8: a code request gives the whole unused stock (E42, E45, E47, E13a) ─────────────────

/// The signature value stubbed: the CMS around the request is real (the server reads its content).
struct StubRawSigner;
impl prro_crypto::cms::RawSigner for StubRawSigner {
    fn sign_digest(&self, _: &[u8]) -> Result<Vec<u8>, prro_crypto::cms::SignerError> {
        Ok(vec![0u8; 64])
    }
}

/// The server's answer to a request of `size` codes, built as the gateway builds it (its `<MAC>`
/// the server's own tip) and signed as an attached CMS.
fn codes_for(s: &Server, size: u32) -> Vec<String> {
    let mac = s.peer.tip_hex().unwrap_or_default();
    let request = prro::transports::dps::t112::build_t112_request(
        s.fn_id,
        "1234567890",
        1,
        size,
        20_261_224_120_000,
        &mac,
    )
    .unwrap();
    let signed = prro_crypto::cms::CmsSigner {
        cert_der: include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer"),
        signer: &StubRawSigner,
        profile: prro_crypto::cms::CmsProfile::Dstu4145WithGost34311Pb,
    }
    .sign_with(
        request.xml.as_bytes(),
        prro_crypto::cms::CmsBuildOptions {
            attached: true,
            signing_time: Some(std::time::SystemTime::now()),
        },
    )
    .expect("an attached CMS over the committed test certificate");
    s.peer
        .process_code_request(signed.cms_der)
        .expect("codes given")
        .codes
}

/// A server of these rules that gave the register `n` codes before.
async fn with_a_stock(rules: ServerRules, n: usize) -> (Server, Vec<String>) {
    let s = Server::new(rules).await;
    let stock: Vec<String> = (1..=n).map(|i| format!("old-{i}")).collect();
    s.peer.gave_codes_before(&stock);
    (s, stock)
}

#[tokio::test]
async fn rule8_a_stock_larger_than_the_size_comes_back_whole() {
    let (s, stock) = with_a_stock(only(|r| r.unused_code_stock = true), 96).await;
    assert_eq!(codes_for(&s, 3), stock);
}

#[tokio::test]
async fn rule8_a_stock_smaller_than_the_size_is_topped_up_to_it() {
    let (s, stock) = with_a_stock(only(|r| r.unused_code_stock = true), 96).await;
    let given = codes_for(&s, 100);
    assert_eq!(given[..96], stock[..]);
    let distinct: std::collections::HashSet<&String> = given.iter().collect();
    assert_eq!((given.len(), distinct.len()), (100, 100), "{given:?}");
}

#[tokio::test]
async fn rule8_the_same_request_again_gives_the_identical_list() {
    let (s, _) = with_a_stock(only(|r| r.unused_code_stock = true), 5).await;
    let first = codes_for(&s, 8);
    assert_eq!(first.len(), 8);
    assert_eq!(codes_for(&s, 8), first);
    // A smaller one gives the whole stock, the codes minted for the first among them.
    assert_eq!(codes_for(&s, 3), first);
    assert_eq!(
        s.peer.issued_codes(),
        first,
        "a code given again is one code"
    );
}

#[tokio::test]
async fn rule8_a_code_of_a_refused_document_stays_in_the_stock() {
    let (s, stock) = with_a_stock(
        only(|r| {
            r.unused_code_stock = true;
            r.chain_check = true;
        }),
        3,
    )
    .await;
    assert_eq!(
        reply(s.send(doc("SHIFT_OPEN", None, 1)).await),
        Accepted,
        "the open"
    );
    let begin = doc("OFFLINE_SESSION_BEGIN", Some(0x77), 2).code("old-1");
    assert_eq!(
        reply(s.send(begin).await),
        refused(
            -12,
            &format!("ERROR_BAD_HASH_PREV  store {} chk {}", hex(1), hex(0x77))
        )
    );
    assert_eq!(codes_for(&s, 3), stock);
}

#[tokio::test]
async fn rule8_a_code_leaves_the_stock_when_a_document_with_it_is_taken() {
    let (s, stock) = with_a_stock(
        only(|r| {
            r.unused_code_stock = true;
            r.single_use_codes = true;
        }),
        5,
    )
    .await;
    let send_with_a_lost_answer = |d: Doc, truth: PeerAcceptance| {
        let s = &s;
        async move {
            s.put_sending(d).await;
            let stub = s.stub();
            stub.push_send_with_peer(Err(DpsError::Transport("answer lost".into())), truth);
            reply(stub.send_chk(envelope(FN_A, d.code)).await)
        }
    };
    let begin = doc("OFFLINE_SESSION_BEGIN", None, 1).code("old-1");
    assert_eq!(reply(s.send(begin).await), Accepted);
    // Taken, the register does not know; and lost on the way, not taken.
    let taken = doc("SELL", Some(1), 2).code("old-2");
    assert_eq!(
        send_with_a_lost_answer(taken, PeerAcceptance::Took).await,
        Reply::Held
    );
    let lost = doc("SELL", Some(2), 3).code("old-3");
    assert_eq!(
        send_with_a_lost_answer(lost, PeerAcceptance::NotTook).await,
        Reply::Held
    );
    // E13a: the used code again.
    assert_eq!(
        reply(s.send(doc("SELL", Some(2), 4).code("old-1")).await),
        refused(-16, "")
    );
    assert_eq!(codes_for(&s, 1), stock[2..]);
}

#[tokio::test]
async fn rule8_off_gives_as_many_fresh_codes_as_asked_for() {
    let (s, stock) = with_a_stock(ServerRules::OFF, 2).await;
    let (first, second) = (codes_for(&s, 3), codes_for(&s, 3));
    let all: std::collections::HashSet<&String> =
        stock.iter().chain(&first).chain(&second).collect();
    assert_eq!((first.len(), second.len(), all.len()), (3, 3, 8));
}

// ─── the reply discipline: a held leaf stays held, and the server did not take the document ────

#[tokio::test]
async fn a_rule_refusal_on_a_held_leaf_stays_held_and_the_server_takes_nothing() {
    let s = Server::new(only(|r| r.shift_state = true)).await;
    assert_eq!(reply(s.send(doc("SHIFT_OPEN", None, 1)).await), Accepted);
    // The script says the answer was lost and the server TOOK the document; the server would
    // have refused it (a second open), so it cannot have taken it.
    let second = doc("SHIFT_OPEN", Some(1), 2);
    s.put_sending(second).await;
    let stub = s.stub();
    stub.push_send_with_peer(
        Err(DpsError::Transport("answer lost".into())),
        PeerAcceptance::Took,
    );
    assert_eq!(reply(stub.send_chk(envelope(FN_A, "")).await), Reply::Held);
    assert_eq!(
        s.peer.tip(),
        Some(h(1)),
        "the refused document did not become the tip"
    );
    assert_eq!(s.peer.diverged(), None, "both sides still agree");
    assert!(s.peer.server_shift_open());
    // A refusal the server NAMED is replaced by the rule's own.
    let named = Err(DpsError::Server {
        code: -1,
        message: "scripted".into(),
    });
    let got = s.send_scripted(doc("SHIFT_OPEN", Some(1), 3), named).await;
    assert_eq!(reply(got), refused(-2, "shift is already open"));
}

// ─── everything at once ─────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_realistic_server_runs_a_clean_day() {
    let s = Server::new(ServerRules::REALISTIC).await;
    s.peer.set_primary_signer("cashier-a");
    let day = [
        doc("SHIFT_OPEN", None, 1).by("cashier-a"),
        doc("SELL", Some(1), 2).by("cashier-a"),
        doc("OFFLINE_SESSION_BEGIN", Some(2), 3).code("c1"),
        doc("SELL", Some(3), 4).by("cashier-a").code("c2"),
        doc("OFFLINE_SESSION_END", Some(4), 5),
        doc("SELL", Some(5), 6).by("cashier-a"),
        doc("Z_REPORT", Some(6), 7).by("cashier-b"),
    ];
    for d in day {
        assert_eq!(reply(s.send(d).await), Accepted, "{}", d.doc_type);
    }
    assert_eq!(
        s.status(None).await,
        StatusAnswer::Ok(false, true, "cashier-b".into())
    );
    assert!(s.peer.mismatches().is_empty());
}
