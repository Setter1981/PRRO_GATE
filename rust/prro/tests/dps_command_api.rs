//! The tax service's command API client (`transports::dps_cmd`), driven against a local HTTP
//! server on 127.0.0.1 that records every request. Nothing here reaches the real tax service.
//!
//! Pinned: the body is the command's JSON, signed as an ATTACHED CMS by the register's key
//! (`Check` / `ServerState` unsigned); the request names the gateway; the answer's status is
//! read as 200 → the answer, 204 → not found, 404 → not registered, else an HTTP error; the
//! answers parse from the live shapes; the size cap and the timeout; and the demo rule — a
//! register in test mode sends nothing and is told so in Ukrainian.
//!
//! All names and numbers below are invented.

use std::time::Duration;

use prro::crypto::session::SigningSession;
use prro::db::models::enums::FiscalMode;
use prro::transports::dps_cmd::{
    client_for, command_api_access, CmdOutcome, CommandApiAccess, CommandClientSettings,
    DpsCommand, DpsCommandClient, HttpDpsCommandClient, NOT_SUPPORTED_IN_DEMO,
};
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const FIXTURE_CERT_DER: &[u8] = include_bytes!("fixtures/SELF_SIGNED_ENC_6929.cer");
const FN: u64 = 4_000_000_001;

fn session() -> SigningSession {
    SigningSession::new_for_test("OP-1".to_string(), [7u8; 32], FIXTURE_CERT_DER.to_vec())
}

fn settings(dps: &MockServer) -> CommandClientSettings {
    CommandClientSettings {
        url: format!("{}/fs/cmd", dps.uri()),
        connect_timeout: Duration::from_secs(5),
        timeout: Duration::from_secs(5),
        ..CommandClientSettings::default()
    }
}

fn production(dps: &MockServer) -> HttpDpsCommandClient {
    HttpDpsCommandClient::new(settings(dps), CommandApiAccess::Production, session())
}

/// A server answering every POST to `/fs/cmd` with `answer`.
async fn answering(answer: ResponseTemplate) -> MockServer {
    let dps = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/fs/cmd"))
        .respond_with(answer)
        .mount(&dps)
        .await;
    dps
}

async fn requests(dps: &MockServer) -> Vec<Request> {
    dps.received_requests().await.expect("recording is on")
}

/// The JSON a signed body carries (its attached eContent).
fn signed_json(body: &[u8]) -> Value {
    let content = prro_crypto::cms::extract_econtent(body)
        .unwrap_or_else(|e| panic!("the body must be an attached CMS: {e:?}"));
    serde_json::from_slice(&content).expect("the signed content is JSON")
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request.headers.get(name).map(|v| v.to_str().unwrap())
}

// ── the request ──────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn every_signed_command_goes_as_an_attached_signature_over_its_json() {
    let cases = [
        (DpsCommand::Objects, json!({"Command": "Objects"})),
        (DpsCommand::Operators, json!({"Command": "Operators"})),
        (
            DpsCommand::TransactionsRegistrarState {
                num_fiscal: FN,
                offline_session_id: None,
                offline_seed: None,
            },
            json!({"Command": "TransactionsRegistrarState", "NumFiscal": 4_000_000_001_u64}),
        ),
        (
            DpsCommand::TransactionsRegistrarState {
                num_fiscal: FN,
                offline_session_id: Some(77),
                offline_seed: Some(1_234_567_890_123),
            },
            json!({"Command": "TransactionsRegistrarState", "NumFiscal": 4_000_000_001_u64,
                   "OfflineSessionId": 77, "OfflineSeed": 1_234_567_890_123_i64}),
        ),
        (
            DpsCommand::DocumentInfoByLocalNum {
                num_fiscal: FN,
                num_local: 42,
            },
            json!({"Command": "DocumentInfoByLocalNum", "NumFiscal": 4_000_000_001_u64, "NumLocal": 42}),
        ),
        (
            DpsCommand::Documents {
                num_fiscal: FN,
                shift_id: Some("123456".into()),
                open_shift_fiscal_num: None,
            },
            json!({"Command": "Documents", "NumFiscal": 4_000_000_001_u64, "ShiftId": "123456"}),
        ),
        (
            DpsCommand::Shifts {
                num_fiscal: FN,
                from: "2026-12-01T00:00:00.000+02:00".into(),
                to: "2026-12-10T00:00:00.000+02:00".into(),
            },
            json!({"Command": "Shifts", "NumFiscal": 4_000_000_001_u64,
                   "From": "2026-12-01T00:00:00.000+02:00", "To": "2026-12-10T00:00:00.000+02:00"}),
        ),
        (
            DpsCommand::LastShiftTotals { num_fiscal: FN },
            json!({"Command": "LastShiftTotals", "NumFiscal": 4_000_000_001_u64}),
        ),
    ];
    for (command, expected) in cases {
        let dps = answering(ResponseTemplate::new(200).set_body_string("{}")).await;

        let outcome = production(&dps).send(&command).await;

        assert_eq!(outcome, CmdOutcome::Ok(b"{}".to_vec()), "{command:?}");
        let seen = requests(&dps).await;
        assert_eq!(seen.len(), 1, "{command:?}");
        assert!(command.is_signed(), "{command:?}");
        assert_eq!(signed_json(&seen[0].body), expected, "{command:?}");
    }
}

#[tokio::test]
async fn check_and_server_state_go_unsigned() {
    let cases = [
        (
            DpsCommand::Check {
                registrar_num_fiscal: FN,
                num_fiscal: "1234567890123".into(),
                original: true,
            },
            json!({"Command": "Check", "RegistrarNumFiscal": 4_000_000_001_u64,
                   "NumFiscal": "1234567890123", "Original": true}),
        ),
        (DpsCommand::ServerState, json!({"Command": "ServerState"})),
    ];
    for (command, expected) in cases {
        let dps = answering(ResponseTemplate::new(200).set_body_string("{}")).await;

        production(&dps).send(&command).await;

        let seen = requests(&dps).await;
        assert!(!command.is_signed());
        let body: Value = serde_json::from_slice(&seen[0].body).expect("plain JSON");
        assert_eq!(body, expected);
    }
}

#[tokio::test]
async fn the_request_names_the_gateway_and_goes_as_octets_uncompressed_by_default() {
    let dps = answering(ResponseTemplate::new(200).set_body_string("{}")).await;

    production(&dps).server_state().await;

    let seen = requests(&dps).await;
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].url.path(), "/fs/cmd");
    assert_eq!(
        header(&seen[0], "user-agent"),
        Some(prro_crypto::cms::HTTP_USER_AGENT)
    );
    assert_eq!(
        header(&seen[0], "content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(header(&seen[0], "content-encoding"), None);
}

/// Read a gzip stream of stored deflate blocks (what the client writes), checking its CRC and
/// length — an independent reader of the format, not the client's own code.
fn gunzip_stored(gz: &[u8]) -> Vec<u8> {
    assert_eq!(
        &gz[..4],
        &[0x1f, 0x8b, 8, 0],
        "gzip header, deflate, no flags"
    );
    let mut at = 10;
    let mut out = Vec::new();
    loop {
        let head = gz[at];
        assert_eq!((head >> 1) & 3, 0, "a stored block");
        let len = u16::from_le_bytes([gz[at + 1], gz[at + 2]]);
        let nlen = u16::from_le_bytes([gz[at + 3], gz[at + 4]]);
        assert_eq!(len, !nlen);
        out.extend_from_slice(&gz[at + 5..at + 5 + usize::from(len)]);
        at += 5 + usize::from(len);
        if head & 1 == 1 {
            break;
        }
    }
    let crc = u32::from_le_bytes(gz[at..at + 4].try_into().unwrap());
    let size = u32::from_le_bytes(gz[at + 4..at + 8].try_into().unwrap());
    assert_eq!(at + 8, gz.len(), "nothing after the trailer");
    assert_eq!(size as usize, out.len());
    // CRC-32 bit by bit, written out here again on purpose.
    let mut c = 0xFFFF_FFFFu32;
    for b in &out {
        c ^= u32::from(*b);
        for _ in 0..8 {
            c = if c & 1 == 1 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    assert_eq!(crc, !c);
    out
}

#[tokio::test]
async fn with_gzip_the_signed_body_goes_compressed_and_says_so() {
    let dps = answering(ResponseTemplate::new(200).set_body_string("{}")).await;
    let client = HttpDpsCommandClient::new(
        CommandClientSettings {
            gzip: true,
            ..settings(&dps)
        },
        CommandApiAccess::Production,
        session(),
    );

    client.last_shift_totals(FN).await;

    let seen = requests(&dps).await;
    assert_eq!(header(&seen[0], "content-encoding"), Some("gzip"));
    assert_eq!(
        signed_json(&gunzip_stored(&seen[0].body)),
        json!({"Command": "LastShiftTotals", "NumFiscal": 4_000_000_001_u64})
    );
}

#[test]
fn a_body_longer_than_one_stored_block_is_split_and_still_reads_back() {
    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let gz = prro::transports::dps_cmd::http::gzip_stored(&data);
    assert_eq!(gunzip_stored(&gz), data);
}

// ── the answers ──────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn objects_reads_the_live_shape() {
    let dps = answering(ResponseTemplate::new(200).set_body_string(
        r#"{"UID":"5f0c-uid","TaxObjects":[
          {"Entity":1,"SingleTax":true,"Name":"Магазин","Address":"М. КИЇВ, ВУЛ. ТЕСТОВА, БУД. 1",
           "Tin":"1234567890","Ipn":"","OrgName":"ТЕСТЕНКО ТЕСТ ТЕСТОВИЧ","TaxObjId":555,
           "TransactionsRegistrars":[{"NumFiscal":4000000002,"NumLocal":2,"Name":"Виїзд","Closed":false},
                                     {"NumFiscal":"4000000003","NumLocal":"3","Name":"стара каса","Closed":true}]}]}"#,
    ))
    .await;

    let answer = match production(&dps).objects().await {
        CmdOutcome::Ok(answer) => answer,
        other => panic!("{other:?}"),
    };

    assert_eq!(answer.uid.as_deref(), Some("5f0c-uid"));
    let objects = answer.tax_objects.unwrap();
    assert_eq!(objects.len(), 1);
    let place = &objects[0];
    assert_eq!(place.tin.as_deref(), Some("1234567890"));
    assert_eq!(place.ipn, None, "an empty string is an absent field");
    assert_eq!(place.org_name.as_deref(), Some("ТЕСТЕНКО ТЕСТ ТЕСТОВИЧ"));
    assert_eq!(place.tax_obj_id, Some(555));
    assert_eq!(place.single_tax, Some(true));
    let registers = place.transactions_registrars.as_ref().unwrap();
    // The register number as a number and as text reads the same way.
    assert_eq!(registers[0].num_fiscal.as_deref(), Some("4000000002"));
    assert_eq!(registers[0].num_local, Some(2));
    assert_eq!(registers[1].num_fiscal.as_deref(), Some("4000000003"));
    assert_eq!(registers[1].num_local, Some(3));
    assert_eq!(registers[1].closed, Some(true));
}

#[tokio::test]
async fn operators_reads_the_cashiers() {
    let dps = answering(ResponseTemplate::new(200).set_body_string(
        r#"{"UID":"a1b2","Tin":"1234567890","Operators":[
             {"SubjectKeyId":"0a1b2c3d","RegNum":"1234567890","ChiefCashier":true},
             {"SubjectKeyId":"4e5f6a7b","RegNum":"2345678901","ChiefCashier":false}]}"#,
    ))
    .await;

    let answer = match production(&dps).operators().await {
        CmdOutcome::Ok(answer) => answer,
        other => panic!("{other:?}"),
    };

    assert_eq!(answer.tin.as_deref(), Some("1234567890"));
    let operators = answer.operators.unwrap();
    assert_eq!(operators.len(), 2);
    assert_eq!(operators[0].subject_key_id.as_deref(), Some("0a1b2c3d"));
    assert_eq!(operators[0].chief_cashier, Some(true));
    assert_eq!(operators[1].reg_num.as_deref(), Some("2345678901"));
}

#[tokio::test]
async fn registrar_state_reads_what_is_there_and_leaves_the_rest_absent() {
    let dps = answering(ResponseTemplate::new(200).set_body_string(
        r#"{"ShiftState":1,"ShiftId":987654,"ZRepPresent":false,"Name":"каса №1",
            "SubjectKeyId":"0a1b2c3d","FirstLocalNum":1,"NextLocalNum":58,
            "LastFiscalNum":"1234567890123","OfflineSupported":true,"ChiefCashier":false,
            "NextLocalNumForSend":58,"OfflineSessionId":null,"OfflineSeed":8123456789012345678,
            "OfflineSessionsMonthlyDuration":95,"Closed":false,"Testing":false,
            "TaxObject":{"Name":"Магазин"},"SomethingNew":"ignored"}"#,
    ))
    .await;

    let state = match production(&dps).registrar_state(FN, None, None).await {
        CmdOutcome::Ok(state) => state,
        other => panic!("{other:?}"),
    };

    assert_eq!(state.shift_state, Some(1));
    assert_eq!(state.shift_id, Some(987_654));
    assert_eq!(state.z_rep_present, Some(false));
    assert_eq!(state.name.as_deref(), Some("каса №1"));
    assert_eq!(state.subject_key_id.as_deref(), Some("0a1b2c3d"));
    assert_eq!(state.first_local_num, Some(1));
    assert_eq!(state.next_local_num, Some(58));
    assert_eq!(state.last_fiscal_num.as_deref(), Some("1234567890123"));
    assert_eq!(state.offline_supported, Some(true));
    assert_eq!(state.chief_cashier, Some(false));
    assert_eq!(state.next_local_num_for_send, Some(58));
    assert_eq!(state.offline_session_id, None);
    assert_eq!(state.offline_seed, Some(8_123_456_789_012_345_678));
    assert_eq!(state.offline_next_local_num, None, "left out by the answer");
    assert_eq!(
        state.offline_session_duration, None,
        "left out by the answer"
    );
    assert_eq!(state.offline_sessions_monthly_duration, Some(95));
    assert_eq!(state.closed, Some(false));
    assert_eq!(state.testing, Some(false));
    assert_eq!(state.tax_object, Some(json!({"Name": "Магазин"})));
}

#[tokio::test]
async fn document_info_reads_the_documents_fiscal_number_and_class() {
    let dps = answering(ResponseTemplate::new(200).set_body_string(
        r#"{"NumFiscal":"1234567890123","DocClass":0,"CheckDocType":0,"Revoked":false,"Storned":false}"#,
    ))
    .await;

    let info = match production(&dps).document_info_by_local_num(FN, 57).await {
        CmdOutcome::Ok(info) => info,
        other => panic!("{other:?}"),
    };

    assert_eq!(info.num_fiscal.as_deref(), Some("1234567890123"));
    assert_eq!(info.doc_class, Some(0));
    assert_eq!(info.check_doc_type, Some(0));
    assert_eq!(info.revoked, Some(false));
    assert_eq!(info.storned, Some(false));
}

#[tokio::test]
async fn documents_reads_a_shifts_documents() {
    let dps = answering(ResponseTemplate::new(200).set_body_string(
        r#"{"Documents":[
            {"NumFiscal":"1234567890100","NumLocal":"1","DocClass":0,"CheckDocType":100,
             "Revoked":false,"Storned":false,"DocDateTime":"2026-12-09T08:00:01"},
            {"NumFiscal":"1234567890101","NumLocal":2,"DocClass":0,"CheckDocType":0,
             "Revoked":false,"Storned":false,"DocDateTime":"2026-12-09T08:05:00"},
            {"NumFiscal":"1234567890102","NumLocal":3,"DocClass":1,"Revoked":false,"Storned":false}]}"#,
    ))
    .await;

    let docs = match production(&dps)
        .documents(FN, Some("987654".into()), None)
        .await
    {
        CmdOutcome::Ok(docs) => docs.documents.unwrap(),
        other => panic!("{other:?}"),
    };

    assert_eq!(docs.len(), 3);
    assert_eq!(docs[0].num_local, Some(1), "a local number sent as text");
    assert_eq!(docs[0].check_doc_type, Some(100));
    assert_eq!(
        docs[0].doc_date_time.as_deref(),
        Some("2026-12-09T08:00:01")
    );
    assert_eq!(docs[1].num_local, Some(2));
    assert_eq!(docs[2].doc_class, Some(1));
    assert_eq!(docs[2].check_doc_type, None);
}

#[tokio::test]
async fn shifts_reads_closed_and_open_shifts() {
    let dps = answering(ResponseTemplate::new(200).set_body_string(
        r#"{"Shifts":[
            {"ShiftId":"987653","OpenShiftFiscalNum":"1234567890090","Opened":"2026-12-08T08:00:00",
             "OpenName":"Тестенко Т.Т.","OpenSubjectKeyId":"0a1b2c3d","Closed":"2026-12-08T20:00:00",
             "CloseName":"Тестенко Т.Т.","CloseSubjectKeyId":"0a1b2c3d","ZRepFiscalNum":"1234567890099"},
            {"ShiftId":987654,"OpenShiftFiscalNum":"1234567890100","Opened":"2026-12-09T08:00:01",
             "OpenName":"Тестенко Т.Т.","OpenSubjectKeyId":"0a1b2c3d"}]}"#,
    ))
    .await;

    let shifts = match production(&dps)
        .shifts(
            FN,
            "2026-12-08T00:00:00.000+02:00".into(),
            "2026-12-10T00:00:00.000+02:00".into(),
        )
        .await
    {
        CmdOutcome::Ok(shifts) => shifts.shifts.unwrap(),
        other => panic!("{other:?}"),
    };

    assert_eq!(shifts.len(), 2);
    assert_eq!(shifts[0].z_rep_fiscal_num.as_deref(), Some("1234567890099"));
    assert_eq!(shifts[0].closed.as_deref(), Some("2026-12-08T20:00:00"));
    assert_eq!(
        shifts[1].shift_id.as_deref(),
        Some("987654"),
        "a shift id sent as a number"
    );
    assert_eq!(shifts[1].closed, None, "still open");
    assert_eq!(shifts[1].z_rep_fiscal_num, None);
}

#[tokio::test]
async fn last_shift_totals_keeps_the_totals_as_sent() {
    let totals = json!({"Real": {"Sum": 1234.56, "OrdersCount": 17,
                                 "PayForm": [{"PayFormCode": "0", "PayFormName": "ГОТІВКА", "Sum": 1000.0}],
                                 "Tax": [{"Type": 0, "Name": "ПДВ", "Letter": "А", "Prc": 20.0, "Sum": 205.76}]},
                        "Ret": {"Sum": 0.0, "OrdersCount": 0},
                        "ServiceInput": 500.0, "ServiceOutput": 0.0});
    let dps = answering(ResponseTemplate::new(200).set_body_json(json!({
        "ShiftState": 1, "ZRepPresent": false, "Totals": totals, "Testing": false
    })))
    .await;

    let answer = match production(&dps).last_shift_totals(FN).await {
        CmdOutcome::Ok(answer) => answer,
        other => panic!("{other:?}"),
    };

    assert_eq!(answer.shift_state, Some(1));
    assert_eq!(answer.z_rep_present, Some(false));
    assert_eq!(answer.totals, Some(totals));
    assert_eq!(answer.testing, Some(false));
}

#[tokio::test]
async fn server_state_reads_the_clock_with_a_byte_order_mark() {
    let dps = answering(
        ResponseTemplate::new(200)
            .set_body_string("\u{feff}{\"Timestamp\":\"2026-12-10T12:34:56.789+02:00\"}\r\n"),
    )
    .await;

    let state = production(&dps).server_state().await;

    assert_eq!(
        state.map(|s| s.timestamp),
        CmdOutcome::Ok(Some("2026-12-10T12:34:56.789+02:00".into()))
    );
}

#[tokio::test]
async fn check_returns_the_document_bytes_as_they_came() {
    let document = b"<?xml version=\"1.0\" encoding=\"windows-1251\"?><CHECK>\xc0</CHECK>".to_vec();
    let dps = answering(ResponseTemplate::new(200).set_body_bytes(document.clone())).await;

    let outcome = production(&dps)
        .check(FN, "1234567890101".into(), false)
        .await;

    assert_eq!(outcome, CmdOutcome::Ok(document));
}

// ── statuses ─────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn no_content_is_not_found() {
    let dps = answering(ResponseTemplate::new(204)).await;

    assert_eq!(
        production(&dps).document_info_by_local_num(FN, 99).await,
        CmdOutcome::NotFound
    );
    assert_eq!(
        production(&dps)
            .check(FN, "1234567890199".into(), true)
            .await,
        CmdOutcome::NotFound
    );
}

#[tokio::test]
async fn a_404_is_not_registered_with_the_tax_services_text() {
    let text = "ПРРО з фіскальним номером 4000000001 не зареєстрований";
    let dps = answering(ResponseTemplate::new(404).set_body_string(text)).await;

    let outcome = production(&dps).registrar_state(FN, None, None).await;

    assert_eq!(outcome, CmdOutcome::NotRegistered(text.into()));
    assert!(outcome.is_answer());
}

#[tokio::test]
async fn any_other_status_is_an_http_error_with_its_text() {
    let dps = answering(ResponseTemplate::new(500).set_body_string("  Внутрішня помилка  ")).await;

    let outcome = production(&dps).last_shift_totals(FN).await;

    assert_eq!(
        outcome,
        CmdOutcome::Http {
            status: 500,
            text: "Внутрішня помилка".into()
        }
    );
    assert!(!outcome.is_answer());
    assert_eq!(
        outcome.to_json(),
        json!({"outcome": "http_error", "status": 500, "text": "Внутрішня помилка"})
    );
}

#[tokio::test]
async fn an_answer_that_is_not_the_commands_shape_is_a_decode_error() {
    let dps =
        answering(ResponseTemplate::new(200).set_body_string("Помилка перевірки підпису")).await;
    match production(&dps).registrar_state(FN, None, None).await {
        CmdOutcome::Decode(text) => assert!(text.contains("Помилка перевірки підпису"), "{text}"),
        other => panic!("{other:?}"),
    }

    // A field of the wrong kind is reported, not read as absent.
    let dps =
        answering(ResponseTemplate::new(200).set_body_string(r#"{"ShiftState":"opened"}"#)).await;
    match production(&dps).registrar_state(FN, None, None).await {
        CmdOutcome::Decode(text) => assert!(text.contains("whole number"), "{text}"),
        other => panic!("{other:?}"),
    }
}

// ── limits ───────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_answer_over_the_cap_is_refused_not_cut() {
    let cap = 1024_u64;
    let dps = answering(ResponseTemplate::new(200).set_body_bytes(vec![b' '; 1025])).await;
    let client = HttpDpsCommandClient::new(
        CommandClientSettings {
            max_answer_bytes: cap,
            ..settings(&dps)
        },
        CommandApiAccess::Production,
        session(),
    );

    match client.check(FN, "1".into(), false).await {
        CmdOutcome::Decode(text) => assert!(text.contains("larger than 1024 bytes"), "{text}"),
        other => panic!("{other:?}"),
    }

    // Exactly at the cap is read whole.
    let dps = answering(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; 1024])).await;
    let client = HttpDpsCommandClient::new(
        CommandClientSettings {
            max_answer_bytes: cap,
            ..settings(&dps)
        },
        CommandApiAccess::Production,
        session(),
    );
    assert_eq!(
        client.check(FN, "1".into(), false).await,
        CmdOutcome::Ok(vec![b'x'; 1024])
    );
}

#[tokio::test]
async fn a_slow_answer_or_a_dead_address_is_a_transport_failure() {
    let dps = answering(
        ResponseTemplate::new(200)
            .set_body_string("{}")
            .set_delay(Duration::from_secs(3)),
    )
    .await;
    let client = HttpDpsCommandClient::new(
        CommandClientSettings {
            timeout: Duration::from_millis(300),
            ..settings(&dps)
        },
        CommandApiAccess::Production,
        session(),
    );
    match client.server_state().await {
        CmdOutcome::Transport(_) => {}
        other => panic!("{other:?}"),
    }

    // Nothing listens here.
    let client = HttpDpsCommandClient::new(
        CommandClientSettings {
            url: "http://127.0.0.1:1/fs/cmd".into(),
            ..CommandClientSettings::default()
        },
        CommandApiAccess::Production,
        session(),
    );
    match client.registrar_state(FN, None, None).await {
        CmdOutcome::Transport(_) => {}
        other => panic!("{other:?}"),
    }
}

// ── `doctor --registers` goes through this client ─────────────────────────────────────────────

#[tokio::test]
async fn doctor_registers_signs_objects_and_renders_the_answer() {
    use prro::doctor::live::registers_report;
    let dps = answering(ResponseTemplate::new(200).set_body_string(
        r#"{"TaxObjects":[{"Name":"Магазин","Address":"м. Київ","Tin":"1234567890","OrgName":"ТОВ ТЕСТ",
            "TransactionsRegistrars":[{"NumFiscal":4000000001,"NumLocal":1,"Name":"каса №1","Closed":false}]}]}"#,
    ))
    .await;

    let lines = registers_report(&production(&dps)).await.expect("a report");

    assert_eq!(
        lines,
        [
            "[INFO] taxpayer / places of business:",
            "  1234567890  ТОВ ТЕСТ  м. Київ",
            "[INFO] registers available to this key: 1 (1 open)",
            "  4000000001  каса №1  (local number 1)",
        ]
    );
    let seen = requests(&dps).await;
    assert_eq!(signed_json(&seen[0].body), json!({"Command": "Objects"}));
    assert_eq!(
        header(&seen[0], "user-agent"),
        Some(prro_crypto::cms::HTTP_USER_AGENT)
    );
}

#[tokio::test]
async fn doctor_registers_reports_a_refusal_as_an_error() {
    use prro::doctor::live::registers_report;
    let dps = answering(ResponseTemplate::new(404).set_body_string("ключ не знайдено")).await;

    let err = registers_report(&production(&dps)).await.unwrap_err();

    assert_eq!(
        err.to_string(),
        "DPS did not answer the command: not registered: ключ не знайдено"
    );
}

// ── the demo rule ────────────────────────────────────────────────────────────────────────────

#[test]
fn the_demo_rule_reads_the_registers_mode_and_its_address() {
    use CommandApiAccess::{Demo, Production};
    let demo = prro::runtime::environment_guard::demo_endpoint();
    let cases: [(FiscalMode, Option<&str>, CommandApiAccess); 8] = [
        (FiscalMode::Test, None, Demo),
        (FiscalMode::Test, Some(demo.as_str()), Demo),
        // A test register is never asked about at production, whatever its address says.
        (FiscalMode::Test, Some("https://fs.tax.gov.ua:8643"), Demo),
        // A production register on the demo server or a local simulator: its documents are not
        // production's.
        (FiscalMode::Prod, Some(demo.as_str()), Demo),
        (FiscalMode::Prod, Some("http://127.0.0.1:7777"), Demo),
        (
            FiscalMode::Prod,
            Some("https://fs.tax.gov.ua:8643"),
            Production,
        ),
        (FiscalMode::Prod, None, Production),
        // An unreadable address is no evidence; the mode decides.
        (FiscalMode::Prod, Some("::not an address::"), Production),
    ];
    for (mode, endpoint, expected) in cases {
        assert_eq!(
            command_api_access(mode, endpoint),
            expected,
            "{mode:?} {endpoint:?}"
        );
    }
}

#[tokio::test]
async fn a_test_register_sends_nothing_and_is_told_why_in_ukrainian() {
    let dps = answering(ResponseTemplate::new(200).set_body_string("{}")).await;
    let access = command_api_access(FiscalMode::Test, None);
    let client = HttpDpsCommandClient::new(settings(&dps), access, session());

    let outcomes = [
        client.objects().await.map(|_| ()),
        client.operators().await.map(|_| ()),
        client.registrar_state(FN, None, None).await.map(|_| ()),
        client.document_info_by_local_num(FN, 1).await.map(|_| ()),
        client.documents(FN, None, None).await.map(|_| ()),
        client.check(FN, "1".into(), true).await.map(|_| ()),
        client.shifts(FN, "a".into(), "b".into()).await.map(|_| ()),
        client.last_shift_totals(FN).await.map(|_| ()),
        client.server_state().await.map(|_| ()),
    ];

    assert!(requests(&dps).await.is_empty(), "no request may leave");
    for outcome in outcomes {
        assert_eq!(outcome, CmdOutcome::NotSupportedInDemo);
        assert!(outcome.is_answer(), "an answer, never an error");
        assert_eq!(
            outcome.describe().as_deref(),
            Some("у демо-режимі не підтримується: демо-сервер ДПС не надає командного API")
        );
        assert_eq!(
            outcome.to_json(),
            json!({"outcome": "not_supported_in_demo", "text": NOT_SUPPORTED_IN_DEMO})
        );
    }
}

#[tokio::test]
async fn a_production_register_is_asked() {
    let dps = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/fs/cmd"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&dps)
        .await;
    let access = command_api_access(FiscalMode::Prod, Some("https://fs.tax.gov.ua:8643"));
    let client = HttpDpsCommandClient::new(settings(&dps), access, session());

    assert_eq!(
        client.document_info_by_local_num(FN, 5).await,
        CmdOutcome::NotFound
    );
    assert_eq!(requests(&dps).await.len(), 1);
}

#[tokio::test]
async fn for_a_test_register_the_key_is_not_even_loaded() {
    let dps = answering(ResponseTemplate::new(200).set_body_string("{}")).await;

    let client = client_for(
        settings(&dps),
        command_api_access(FiscalMode::Test, None),
        || async { Err::<SigningSession, &str>("the key must not be loaded for a test register") },
    )
    .await
    .expect("no key is needed");
    assert_eq!(
        client.registrar_state(FN, None, None).await.map(|_| ()),
        CmdOutcome::NotSupportedInDemo
    );

    // A production register's key is loaded, and used.
    let client = client_for(
        settings(&dps),
        command_api_access(FiscalMode::Prod, None),
        || async { Ok::<_, &str>(session()) },
    )
    .await
    .unwrap();
    client.registrar_state(FN, None, None).await;
    assert_eq!(requests(&dps).await.len(), 1);
}

// ── small pins ───────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_empty_number_is_an_absent_field_and_null_too() {
    let dps = answering(
        ResponseTemplate::new(200)
            .set_body_string(r#"{"ShiftId":"","NextLocalNum":"  ","FirstLocalNum":null}"#),
    )
    .await;

    let state = match production(&dps).registrar_state(FN, None, None).await {
        CmdOutcome::Ok(state) => state,
        other => panic!("{other:?}"),
    };

    assert_eq!(state.shift_id, None);
    assert_eq!(state.next_local_num, None);
    assert_eq!(state.first_local_num, None);
}

#[test]
fn the_clients_debug_names_its_address_and_access_not_the_key() {
    let client = HttpDpsCommandClient::new(
        CommandClientSettings {
            url: "http://127.0.0.1:9/fs/cmd".into(),
            ..CommandClientSettings::default()
        },
        CommandApiAccess::Production,
        session(),
    );

    let shown = format!("{client:?}");

    assert!(shown.starts_with("HttpDpsCommandClient {"), "{shown}");
    assert!(shown.contains("http://127.0.0.1:9/fs/cmd"), "{shown}");
    assert!(shown.contains("Production"), "{shown}");
    assert!(!shown.contains("signer"), "{shown}");
}

#[test]
fn doctors_cap_is_the_clients_default() {
    assert_eq!(
        prro::doctor::live::MAX_ANSWER_BYTES,
        CommandClientSettings::default().max_answer_bytes
    );
    assert_eq!(prro::doctor::live::MAX_ANSWER_BYTES, 4 * 1024 * 1024);
}
