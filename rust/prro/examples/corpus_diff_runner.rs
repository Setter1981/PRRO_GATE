//! Corpus differential, slice 1 — RUNNER.
//!
//! Feeds the commands the reader (`scripts/corpus_diff/reader.py`) reconstructed from a
//! WebCheck production dump through the gateway's REAL path — `handle_command` (ingress
//! classify → wire→signer convert → idempotent inbox) → the live `production_write_path`
//! binding → the staged pipeline — and writes, per command, what the gateway answered and the
//! unsigned XML of the document it made.
//!
//! WHAT IS FAKED: only the tax service (`AcceptAll`: every document is accepted, numbered
//! `CORPUS-<n>`) and the signature (`DetCrypto`, a constant CMS). Everything the gateway decides
//! — guards, conversion, rounding, tax summaries, the cash ledger, the Z aggregation — is
//! production code. A refusal is a RESULT, recorded with its error code; nothing is retried
//! or weakened.
//!
//! The register is configured from the dump (the reader's first line): its tax groups
//! (`TAXES`) and payment forms (`PayForms`). The fiscal number and the cashier are test ones.
//!
//! PRIVACY: the input and output files hold real receipts and live only under
//! `/home/setter/mutation-runs/corpus-diff/`. Stdout gets counts and timings — never an error
//! message (a message can name a good).
//!
//! ```text
//! CORPUS_DIFF_IN=…/commands.jsonl CORPUS_DIFF_OUT=…/ours.jsonl \
//!   cargo run -p prro --features test-support --example corpus_diff_runner
//! ```
//! Without `CORPUS_DIFF_IN` it does nothing and exits 0.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde_json::{json, Value};

use prro::app::App;
use prro::config::AppConfig;
use prro::crypto::errors::CryptoError;
use prro::crypto::provider::{
    CertDer, CryptoProvider, DstuVerifyResult, SignCmsRequest, SignedCmsBytes,
};
use prro::crypto::session::SigningSession;
use prro::db::models::enums::{FiscalMode, NodeMode, Protocol, ShiftState};
use prro::db::models::ids::DriverId;
use prro::db::repositories::{fiscal_number_config as fn_cfg, operators as ops_repo};
use prro::runtime::bindings::{BindingsRegistry, KeyLoadFailure, OperatorKeyLoader};
use prro::runtime::coding::Coding;
use prro::runtime::ingress::dto::CanonicalCommand;
use prro::runtime::ingress::handler::{handle_command, IngressBody};
use prro::runtime::ingress::inline_binding::production_write_path;
use prro::services::write_path::stage_sign::SigningContext;
use prro::transports::dps::channel::DpsChannel;
use prro::transports::dps::dto::{
    CheckAck, CheckEnvelope, CheckSignBlob, OfflineCodesResponse, RroInfo, StatusSnapshot,
};
use prro::transports::dps::error::DpsError;

const FN: &str = "9000000001";
const CASHIER: &str = "corpus-cashier";
const DRIVER: &str = "drv-corpus";
/// The self-signed test certificate the integration tests sign with.
const FIXTURE_CERT_DER: &[u8] = include_bytes!("../tests/fixtures/SELF_SIGNED_ENC_6929.cer");

/// The tax service, accepting everything.
struct AcceptAll {
    sent: AtomicUsize,
}

#[async_trait]
impl DpsChannel for AcceptAll {
    async fn send_chk_observed(
        &self,
        envelope: CheckEnvelope,
    ) -> (
        Result<CheckAck, DpsError>,
        prro::transports::dps::raw_reply::RawSendObservation,
    ) {
        prro::transports::dps::dto::scripted_observation(self.send_chk(envelope).await)
    }

    async fn send_chk(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        let n = self.sent.fetch_add(1, Ordering::SeqCst);
        Ok(CheckAck {
            id: format!("CORPUS-{n}"),
            id_sign: vec![],
            data_sign: vec![],
        })
    }

    async fn last_chk(&self, _f: &CheckSignBlob) -> Result<CheckAck, DpsError> {
        let n = self.sent.load(Ordering::SeqCst);
        Ok(CheckAck {
            id: format!("CORPUS-{}", n.saturating_sub(1)),
            id_sign: vec![],
            data_sign: vec![0xA5; 64],
        })
    }

    async fn ping(&self, _e: CheckEnvelope) -> Result<CheckAck, DpsError> {
        Ok(CheckAck {
            id: "PING".into(),
            id_sign: vec![],
            data_sign: vec![],
        })
    }

    async fn status_rro(&self, _f: &CheckSignBlob) -> Result<StatusSnapshot, DpsError> {
        Ok(StatusSnapshot {
            open_shift: false,
            online: true,
            last_signer: "corpus".into(),
        })
    }

    async fn info_rro(&self, _f: &CheckSignBlob) -> Result<RroInfo, DpsError> {
        Err(DpsError::Internal("corpus: info_rro not scripted".into()))
    }

    async fn ask_offline_codes(&self, _e: CheckEnvelope) -> Result<OfflineCodesResponse, DpsError> {
        Err(DpsError::Internal("corpus: no offline codes".into()))
    }
}

/// A constant signature: the run checks what is signed, not the signature.
struct DetCrypto;

#[async_trait]
impl CryptoProvider for DetCrypto {
    async fn sign_cms_detached(
        &self,
        _: SignCmsRequest<'_>,
    ) -> Result<SignedCmsBytes, CryptoError> {
        Ok(SignedCmsBytes(b"CORPUS-CMS".to_vec()))
    }
    async fn verify_dstu(
        &self,
        _: &[u8],
        _: &[u8],
        _: &[u8],
    ) -> Result<DstuVerifyResult, CryptoError> {
        unreachable!("corpus: verify_dstu not used")
    }
    async fn unwrap_envelope(
        &self,
        _: &[u8],
        _: &[u8],
        _: &SigningSession,
    ) -> Result<Vec<u8>, CryptoError> {
        unreachable!("corpus: unwrap_envelope not used")
    }
    async fn fetch_cert_by_ski(
        &self,
        _: &[String],
        _: &[u8; 32],
        _: std::time::Duration,
    ) -> Result<CertDer, CryptoError> {
        unreachable!("corpus: fetch_cert_by_ski not used")
    }
}

struct Loader;

#[async_trait]
impl OperatorKeyLoader for Loader {
    async fn load(
        &self,
        operator_id: &str,
        _key_path: &Path,
        _password: &[u8],
    ) -> Result<SigningContext, KeyLoadFailure> {
        Ok(SigningContext {
            provider: Arc::new(DetCrypto) as Arc<dyn CryptoProvider>,
            session: SigningSession::new_for_test(
                operator_id.to_string(),
                [7u8; 32],
                FIXTURE_CERT_DER.to_vec(),
            ),
            profile: prro_crypto::cms::profile::CmsProfile::Dstu4145WithGost34311Pb,
        })
    }
}

async fn boot(work: &Path) -> App {
    let db_path = work.join("gateway.db");
    let toml_text = format!(
        "app_name = \"prro\"\nversion = \"0.1.0\"\n\n[database]\ndb_path = \"{p}\"\n\
         secure_db_path = \"{p}_secure\"\n\n[admin_ui]\nenabled = false\nlisten = \"127.0.0.1:8444\"\n",
        p = db_path.display().to_string().replace('\\', "/")
    );
    let cfg = AppConfig::from_toml(&toml_text).expect("config");
    App::boot(cfg).await.expect("boot")
}

/// The register as the dump has it: tax groups and payment forms replace the defaults.
async fn configure(app: &App, register: &Value) {
    fn_cfg::insert(
        app.db(),
        &fn_cfg::NewFnConfig {
            fiscal_number: FN.into(),
            tax_number: "12345678".into(),
            vat_payer_inn: None,
            fiscal_mode: FiscalMode::Test,
            org_name: None,
            point_name: None,
            org_address: None,
            tsp_enabled: false,
            offline_enabled: true,
            national_check_enabled: false,
            min_offline_codes: 0,
            max_offline_codes: 0,
        },
    )
    .await
    .expect("fn config");
    ops_repo::insert(
        app.db_secure(),
        &ops_repo::NewOperator {
            operator_id: CASHIER.into(),
            fiscal_number: FN.into(),
            name: "Corpus".into(),
            key_path: "/nonexistent/corpus.dat".into(),
            key_pass_enc: Coding::encode(b"corpus").expect("encode"),
        },
    )
    .await
    .expect("operator");
    prro::runtime::bootstrap::bootstrap_fn_defaults(app.db_secure(), FN)
        .await
        .expect("defaults");
    let secure = app.db_secure();
    sqlx::query("DELETE FROM tax_groups WHERE fn = ?")
        .bind(FN)
        .execute(secure)
        .await
        .expect("clear tax groups");
    for g in register["tax_groups"].as_array().expect("tax_groups") {
        let dtpr = g["dtpr"].as_f64().expect("dtpr");
        sqlx::query(
            "INSERT INTO tax_groups (fn, tx_num, letter, dtpr, txpr, txal, txty) \
             VALUES (?, ?, ?, ?, ?, ?, 0)",
        )
        .bind(FN)
        .bind(g["tx_num"].as_i64().expect("tx_num"))
        .bind(g["letter"].as_str().expect("letter"))
        .bind(dtpr)
        .bind(g["txpr"].as_f64().expect("txpr"))
        // The bootstrap convention: an excise group is TXAL 2.
        .bind(if dtpr > 0.0 { 2i64 } else { 0 })
        .execute(secure)
        .await
        .expect("tax group");
    }
    sqlx::query("DELETE FROM payment_methods WHERE fn = ?")
        .bind(FN)
        .execute(secure)
        .await
        .expect("clear payment forms");
    for f in register["payment_forms"].as_array().expect("payment_forms") {
        sqlx::query(
            "INSERT INTO payment_methods (fn, pay_index, name, iscash) VALUES (?, ?, ?, ?)",
        )
        .bind(FN)
        .bind(f["pay_index"].as_i64().expect("pay_index"))
        .bind(f["name"].as_str().expect("name"))
        .bind(f["iscash"].as_bool().expect("iscash"))
        .execute(secure)
        .await
        .expect("payment form");
    }
    sqlx::query(
        "INSERT INTO node_state (fiscal_number, mode, shift_state, current_shift_id, next_lnd, \
         backend_profile_id, transport_profile_id) VALUES (?, ?, ?, NULL, 1, 'b', 't')",
    )
    .bind(FN)
    .bind(NodeMode::Online.as_str())
    .bind(ShiftState::Closed.as_str())
    .execute(app.db())
    .await
    .expect("node state");
}

/// The newest document of the register: its number, state and unsigned XML (cp1251 bytes,
/// carried as a Latin-1 string so the comparator can decode them exactly).
async fn newest_doc(app: &App) -> Option<(i64, String, Option<String>)> {
    let row: Option<(i64, String, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT fd.lnd, fd.state, df.content FROM fiscal_documents fd \
         LEFT JOIN document_files df ON df.document_id = fd.document_id AND df.kind = 'PAYLOAD_XML' \
         WHERE fd.fiscal_number = ? ORDER BY fd.lnd DESC LIMIT 1",
    )
    .bind(FN)
    .fetch_optional(app.db())
    .await
    .expect("newest doc");
    row.map(|(lnd, state, xml)| {
        (
            lnd,
            state,
            xml.map(|bytes| bytes.iter().map(|b| char::from(*b)).collect()),
        )
    })
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let Ok(input) = std::env::var("CORPUS_DIFF_IN") else {
        println!("CORPUS_DIFF_IN not set — nothing to do");
        return;
    };
    let output = std::env::var("CORPUS_DIFF_OUT").expect("CORPUS_DIFF_OUT");
    let limit: usize = std::env::var("CORPUS_DIFF_LIMIT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(usize::MAX);
    // `CORPUS_DIFF_FROM_SEQ`: drive only commands from this document number on — to resume a
    // long run on a fresh register at a shift boundary (a SHIFT_OPEN). Receipts and Z reports
    // depend only on their own shift; the drawer starts the shift empty.
    let from_seq: u64 = std::env::var("CORPUS_DIFF_FROM_SEQ")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    // The gateway's databases hold the real receipts too: by default they live beside the
    // output (the private corpus directory), never in a shared temp directory — a shared one
    // can be cleaned from under a long run. `CORPUS_DIFF_WORK` names another PRIVATE
    // directory, e.g. on tmpfs: on a slow disk every COMMIT's fsync costs seconds. Fresh each
    // run (the directory is emptied).
    let work = match std::env::var("CORPUS_DIFF_WORK") {
        Ok(dir) => std::path::PathBuf::from(dir),
        Err(_) => Path::new(&output)
            .parent()
            .expect("CORPUS_DIFF_OUT has a directory")
            .join("gateway-work"),
    };
    if work.exists() {
        std::fs::remove_dir_all(&work).expect("clear the previous work dir");
    }
    std::fs::create_dir_all(&work).expect("work dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o700))
            .expect("work dir mode");
    }
    // The gateway's own WARN/ERROR log, to diagnose a refusal by its code — into the private
    // directory (a log line can name a good), never to the terminal.
    let log = std::fs::File::create(work.join("gateway.log")).expect("log file");
    tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(log))
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .init();
    let app = boot(&work).await;

    let mut lines = BufReader::new(std::fs::File::open(&input).expect("open input")).lines();
    let header: Value =
        serde_json::from_str(&lines.next().expect("header").expect("read")).expect("header json");
    configure(&app, &header["register"]).await;
    let dps = Arc::new(AcceptAll {
        sent: AtomicUsize::new(0),
    });
    let registry = BindingsRegistry::build_from_db(app.db_secure(), app.db(), dps, &Loader)
        .await
        .expect("registry");
    let write_path = production_write_path(app.clone(), Arc::new(registry));
    let driver = DriverId::new(DRIVER).expect("driver id");

    let mut out = BufWriter::new(std::fs::File::create(&output).expect("create output"));
    let mut counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut time_by_kind: BTreeMap<String, (usize, f64)> = BTreeMap::new();
    let started = Instant::now();
    let mut driven = 0usize;
    for line in lines {
        let line = line.expect("read line");
        let rec: Value = serde_json::from_str(&line).expect("record json");
        let kind = rec["kind"].as_str().unwrap_or("?").to_string();
        let Some(command) = rec.get("command").filter(|c| !c.is_null()) else {
            continue;
        };
        // Resume on a fresh register: start at a SHIFT_OPEN, skip everything before it.
        if rec["seq"].as_u64().unwrap_or(0) < from_seq {
            continue;
        }
        if driven >= limit {
            break;
        }
        driven += 1;
        if driven.is_multiple_of(5000) {
            println!(
                "progress driven={driven} elapsed={:.1}s",
                started.elapsed().as_secs_f64()
            );
            std::io::stdout().flush().expect("stdout");
        }
        let cmd: CanonicalCommand = match serde_json::from_value(command.clone()) {
            Ok(cmd) => cmd,
            Err(_) => {
                // The DTO refused the shape: the reader's bug, or a wire limit. Counted, not shown.
                *counts
                    .entry((kind.clone(), "DTO_REFUSED".into()))
                    .or_default() += 1;
                writeln!(
                    out,
                    "{}",
                    json!({"seq": rec["seq"], "kind": kind, "dto_refused": true})
                )
                .expect("write");
                continue;
            }
        };
        let before = newest_doc(&app).await.map(|d| d.0);
        let t = Instant::now();
        let resp = handle_command(
            &cmd,
            FN,
            driver.clone(),
            Protocol::Rest,
            app.db(),
            app.db_secure(),
            &*write_path,
        )
        .await;
        let spent = t.elapsed().as_secs_f64();
        let entry = time_by_kind.entry(kind.clone()).or_default();
        entry.0 += 1;
        entry.1 += spent;
        let (ok, error_code, error_message, state) = match &resp.body {
            IngressBody::Success(r) => (true, None, None, Some(r.document_state.clone())),
            IngressBody::Error(e) => (
                false,
                Some(e.error_code.clone()),
                Some(e.error_message.clone()),
                None,
            ),
            IngressBody::XReport(_) => (true, None, None, Some("X".into())),
        };
        let newest = newest_doc(&app).await;
        let new_doc = newest.filter(|d| Some(d.0) != before);
        let verdict = match (&error_code, &new_doc) {
            (Some(code), _) => code.clone(),
            (None, Some((_, s, _))) => format!("OK:{s}"),
            (None, None) => "OK:NO_NEW_DOC".into(),
        };
        *counts.entry((kind.clone(), verdict)).or_default() += 1;
        writeln!(
            out,
            "{}",
            json!({
                "seq": rec["seq"],
                "kind": kind,
                "http": resp.http_status,
                "ok": ok,
                "error_code": error_code,
                "error_message": error_message,
                "state": state,
                "doc_state": new_doc.as_ref().map(|d| d.1.clone()),
                "xml": new_doc.and_then(|d| d.2),
            })
        )
        .expect("write");
    }
    out.flush().expect("flush");
    let elapsed = started.elapsed().as_secs_f64();
    println!(
        "driven={driven} elapsed={elapsed:.1}s rate={:.1} docs/s",
        driven as f64 / elapsed.max(1e-9)
    );
    for ((kind, verdict), n) in &counts {
        println!("{n:8}  {kind:12} {verdict}");
    }
    for (kind, (n, secs)) in &time_by_kind {
        println!(
            "time {kind:12} n={n} mean={:.2}ms",
            secs * 1000.0 / *n as f64
        );
    }
}
