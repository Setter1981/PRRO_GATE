//! `prro doctor --live` — FormTest-parity live diagnostic against DPS.
//!
//! Parity reference: `docs/webcheck_reverse/WebCheckMain/WebCheck/FormTest.cs`
//! (calls `CheckLastCheck.NumberLastCheckTest`) and `CheckLastCheck.cs`.
//!
//! ## Read-only contract
//! This module issues only READ RPCs (`status_rro`, `last_chk`, `info_rro`) and only
//! SELECT queries against the local DB.  No document submission, no DB
//! writes, no state mutation.
//!
//! ## Unit-testable surface (verdict functions)
//! All verdict logic lives in pure functions that accept plain values — they
//! are tested in `tests/doctor_live_verdicts.rs`.  The network-touching
//! `run_live` function is thin glue; it is verified only by a live operator
//! run with a real key + FN.

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::db::repositories::{fiscal_documents, fiscal_number_config as fn_cfg};
use crate::services::offline_sync::auto_replenish::{codes_in_force, Settings as CodeSettings};
use crate::transports::dps::channel::DpsChannel;
use crate::transports::dps::dto::{CheckSignBlob, DpsOperator};
use crate::transports::dps::error::DpsError;

// ── Pure verdict types ──────────────────────────────────────────────────

/// Classification of the operator's signing certificate validity window.
#[derive(Debug)]
pub enum CertWindowVerdict {
    /// Certificate valid; ≥30 days remain.
    Ok {
        not_after: String,
        days_remaining: i64,
    },
    /// Certificate valid but expires in <30 days — operator should rotate.
    Warn {
        not_after: String,
        days_remaining: i64,
    },
    /// Certificate has already expired — DPS will reject any signed payload.
    Expired { not_after: String },
}

/// Classify the signing-cert validity window against `now`.
///
/// `not_after_rfc3339` is the cert's `notAfter` in RFC 3339 format as
/// returned by `prro_crypto::cms::envelope::parse_cert_basic_fields`.
pub fn classify_cert_window(not_after_rfc3339: &str, now: DateTime<Utc>) -> CertWindowVerdict {
    let parsed = DateTime::parse_from_rfc3339(not_after_rfc3339).map(|d| d.with_timezone(&Utc));
    match parsed {
        Err(_) => CertWindowVerdict::Expired {
            not_after: not_after_rfc3339.to_string(),
        },
        Ok(expiry) => {
            let days = (expiry - now).num_days();
            if days < 0 {
                CertWindowVerdict::Expired {
                    not_after: not_after_rfc3339.to_string(),
                }
            } else if days < 30 {
                CertWindowVerdict::Warn {
                    not_after: not_after_rfc3339.to_string(),
                    days_remaining: days,
                }
            } else {
                CertWindowVerdict::Ok {
                    not_after: not_after_rfc3339.to_string(),
                    days_remaining: days,
                }
            }
        }
    }
}

/// Classification of the local ledger tip vs server chain tip.
#[derive(Debug)]
pub enum LedgerSyncVerdict {
    /// Local and server tips agree — ledger is in sync.
    InSync { sfn: String },
    /// Tips differ — possible ledger divergence; operator should investigate.
    Diverged { local: String, server: String },
    /// No submitted doc in the local DB — informational; not an error.
    NoLocalState,
}

/// Compare the local DB's last submitted `server_fiscal_no` against the
/// server-returned tip id from `last_chk`.
pub fn classify_ledger_sync(local_tip: Option<String>, server_id: &str) -> LedgerSyncVerdict {
    match local_tip {
        None => LedgerSyncVerdict::NoLocalState,
        Some(local) if local == server_id => LedgerSyncVerdict::InSync { sfn: local },
        Some(local) => LedgerSyncVerdict::Diverged {
            local,
            server: server_id.to_string(),
        },
    }
}

/// Classification of the local offline code-pool level.
#[derive(Debug)]
pub enum OfflinePoolVerdict {
    /// Available codes ≥ configured minimum.
    Ok { available: i64, min: i64 },
    /// Available codes < configured minimum — operator should seed more.
    Warn { available: i64, min: i64 },
}

/// Classify the offline code-pool level against the configured minimum.
pub fn classify_offline_pool(available: i64, min_codes: i64) -> OfflinePoolVerdict {
    if available >= min_codes {
        OfflinePoolVerdict::Ok {
            available,
            min: min_codes,
        }
    } else {
        OfflinePoolVerdict::Warn {
            available,
            min: min_codes,
        }
    }
}

// ── What DPS says about a register's operators (pilot P2, step 0) ────────────
//
// Cashier vs senior cashier is fixed when the register's form 5-ПРРО is filed — it is the
// tax service's fact, and `infoRro` reports it per operator (`serial`, `status`, `senior`,
// `isname`). Before the gateway caches and enforces that (slice P2) somebody has to SEE a
// real answer: nothing in this repository has ever recorded one, so which of our key's
// identifiers `serial` corresponds to is not known. This check prints the list next to the
// local key's own identifiers and says whether, and by which of them, the key is found.

/// The identifiers of the local signing key that a DPS operator entry could carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalKeyIds {
    /// Certificate serial number, hex (`BasicCertFields::serial_hex`).
    pub cert_serial_hex: String,
    /// Subject key identifier, hex — the id the official DPS client shows users
    /// ("ідентифікатор ключа"): the certificate's own SKI extension when it is this key's
    /// (`prro_crypto::cms::envelope::cert_key_identifier`), else the GOST value.
    pub ski_hex: String,
    /// The key's other computed identifiers (GOST 34.311 and Kupyna-256 over the same
    /// public key, minus `ski_hex`), hex — also matched: a DSTU 7564 certificate is listed
    /// by its Kupyna identifier, an older one by the GOST one.
    pub other_ski_hex: Vec<String>,
}

/// Which local identifier matched a DPS operator entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchedBy {
    CertSerial,
    SubjectKeyId,
}

/// Where the local key stands in the operator list DPS returned for the register.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyRoleVerdict {
    /// The key is listed, with the role DPS holds for it.
    Listed {
        senior: bool,
        status: i32,
        matched_by: MatchedBy,
    },
    /// DPS listed operators, none of which carries either identifier of this key.
    NotListed,
    /// DPS returned no operators at all for the register.
    NoOperators,
}

/// Reduce a key identifier to comparable form: hex digits only, uppercase, no leading
/// zeros. DPS, openssl and the official client print the same id with different case,
/// separators and zero-padding.
pub fn normalize_key_id(raw: &str) -> String {
    let hex: String = raw
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    hex.trim_start_matches('0').to_string()
}

/// Find the local key among the operators DPS lists. The certificate serial is tried
/// first, then the subject key identifier; an entry whose `serial` normalises to nothing
/// never matches.
pub fn classify_key_role(operators: &[DpsOperator], key: &LocalKeyIds) -> KeyRoleVerdict {
    if operators.is_empty() {
        return KeyRoleVerdict::NoOperators;
    }
    let candidates = [
        (
            normalize_key_id(&key.cert_serial_hex),
            MatchedBy::CertSerial,
        ),
        (normalize_key_id(&key.ski_hex), MatchedBy::SubjectKeyId),
    ]
    .into_iter()
    .chain(
        key.other_ski_hex
            .iter()
            .map(|ski| (normalize_key_id(ski), MatchedBy::SubjectKeyId)),
    );
    for (wanted, matched_by) in candidates {
        if wanted.is_empty() {
            continue;
        }
        if let Some(op) = operators
            .iter()
            .find(|op| normalize_key_id(&op.serial) == wanted)
        {
            return KeyRoleVerdict::Listed {
                senior: op.senior,
                status: op.status,
                matched_by,
            };
        }
    }
    KeyRoleVerdict::NotListed
}

/// Compute the local key's identifiers from its signing certificate.
pub fn local_key_ids(cert_der: &[u8]) -> anyhow::Result<LocalKeyIds> {
    use prro_crypto::cms::envelope::{
        cert_key_identifier, compute_ski, compute_ski_kupyna, extract_cert_pubkey_bytes,
        parse_cert_basic_fields,
    };
    let basic = parse_cert_basic_fields(cert_der)
        .map_err(|e| anyhow::anyhow!("cert parse failed: {e:?}"))?;
    let pubkey = extract_cert_pubkey_bytes(cert_der)
        .map_err(|e| anyhow::anyhow!("cert public key extraction failed: {e:?}"))?;
    let primary = cert_key_identifier(cert_der)
        .map_err(|e| anyhow::anyhow!("cert key identifier failed: {e:?}"))?;
    let other_ski_hex = [compute_ski(&pubkey), compute_ski_kupyna(&pubkey)]
        .into_iter()
        .filter(|ski| *ski != primary)
        .map(|ski| hex_lower(&ski).to_ascii_uppercase())
        .collect();
    Ok(LocalKeyIds {
        cert_serial_hex: basic.serial_hex,
        ski_hex: hex_lower(&primary).to_ascii_uppercase(),
        other_ski_hex,
    })
}

/// Live check: ask DPS for the register's operators and say where the local key stands.
/// Returns the report lines; the caller prints them.
///
/// Informational — it never fails the run: this is the first time the gateway reads this
/// answer, and an unexpected shape is a finding to bring back, not a broken register.
pub async fn dps_operators_report(
    channel: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    key: &LocalKeyIds,
) -> Vec<String> {
    let mut lines = vec![format!(
        "[INFO] this key: cert serial={} subject key id={}",
        key.cert_serial_hex, key.ski_hex
    )];
    let info = match channel.info_rro(fn_sign).await {
        Ok(info) => info,
        Err(e) => {
            lines.push(format!("[WARN] operators: info_rro failed — {e}"));
            return lines;
        }
    };
    lines.push(format!(
        "[OK]   operators: DPS lists {} for this register (open_shift={} last_signer={} offline_allowed={})",
        info.operators.len(),
        info.open_shift,
        info.last_signer,
        info.offline_allowed
    ));
    for op in &info.operators {
        lines.push(format!(
            "         - serial={} status={} role={} name={}",
            op.serial,
            op.status,
            if op.senior { "SENIOR" } else { "CASHIER" },
            op.isname
        ));
    }
    lines.push(match classify_key_role(&info.operators, key) {
        KeyRoleVerdict::Listed {
            senior,
            status,
            matched_by,
        } => format!(
            "[OK]   this key: listed by DPS as {} (status={status}), matched by {}",
            if senior { "SENIOR cashier" } else { "cashier" },
            match matched_by {
                MatchedBy::CertSerial => "certificate serial",
                MatchedBy::SubjectKeyId => "subject key id",
            }
        ),
        KeyRoleVerdict::NotListed => "[WARN] this key: none of the listed operators carries this \
                                      key's certificate serial or subject key id — the matching \
                                      rule is not what was assumed; please send this output back"
            .to_string(),
        KeyRoleVerdict::NoOperators => {
            "[WARN] this key: DPS returned no operators for this register".to_string()
        }
    });
    lines
}

// ── Live-section args ───────────────────────────────────────────────────

/// Arguments passed to the live section of `prro doctor`.
pub struct LiveArgs {
    /// Fiscal number to probe (passed via `--fn`; required for `--live`).
    pub fiscal_number: String,
    /// DPS endpoint URL (default `https://cabinet.tax.gov.ua:9443`).
    pub host: String,
}

// ── Live-section runner (network-touching; not unit-tested) ────────────

/// Execute the five live checks (Key → Reachability → ServerState →
/// LedgerSync → OfflinePool) using an already-connected `channel` and
/// an already-built `fn_sign` blob.
///
/// Returns `true` if all checks are OK or WARN (non-blocking), `false` if
/// any check is FAIL (blocking — caller should surface a non-zero exit).
///
/// This function is called by `run_live_from_env` after key loading and
/// channel construction; it is separate so future tests can supply a stub
/// channel without going through env-var key loading. `codes` — the gateway's offline-code
/// numbers, for a register that has none of its own.
pub async fn run_live(
    pool: &SqlitePool,
    codes: &CodeSettings,
    channel: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    fiscal_number: &str,
    cert_not_after: &str,
    cert_subject_dn: &str,
) -> bool {
    let now = Utc::now();
    let mut all_ok = true;

    // ── Check 1: cert validity window ──────────────────────────────────
    let cert_verdict = classify_cert_window(cert_not_after, now);
    match &cert_verdict {
        CertWindowVerdict::Ok {
            not_after,
            days_remaining,
        } => {
            println!(
                "[OK]   key:    cert valid until {not_after} ({days_remaining} days) — {cert_subject_dn}"
            );
        }
        CertWindowVerdict::Warn {
            not_after,
            days_remaining,
        } => {
            println!(
                "[WARN] key:    cert expires soon — {not_after} ({days_remaining} days) — {cert_subject_dn}"
            );
        }
        CertWindowVerdict::Expired { not_after } => {
            println!("[FAIL] key:    cert EXPIRED — {not_after} — {cert_subject_dn}");
            all_ok = false;
        }
    }

    // ── Check 2: reachability — already connected at this point ────────
    println!("[OK]   reach:  DPS channel connected to server");

    // ── Checks 3–5: what the server and the local ledger say ───────────
    let facts = collect_live(pool, codes, channel, fn_sign, fiscal_number).await;
    print_live_facts(&facts, fiscal_number) && all_ok
}

/// What the server said about the register's last document (`lastChk`).
#[derive(Debug)]
pub enum ServerTip {
    /// The server's last document of the register. `chain_mac` — SHA-256 (lowercase hex) over
    /// the CMS-stripped eContent of its `data_sign`: `Ok(None)` — `data_sign` empty (FN
    /// genesis, the next `<MAC>` is empty); `Err` — the strip failed.
    Doc {
        id: String,
        data_sign_len: usize,
        chain_mac: Result<Option<String>, String>,
    },
    /// `NotFound` — the server has no document of the register.
    NotFound,
    /// The call failed.
    Failed(DpsError),
}

/// The facts the live checks read — READ RPCs and SELECTs only ([`collect_live`]). Shared by
/// `prro doctor --live` ([`run_live`], which prints them as it always did) and the admin
/// page's "Перевірити зв'язок з ДПС" ([`crate::services::dps_probe`]).
#[derive(Debug)]
pub struct LiveFacts {
    /// `statusRro`.
    pub status: Result<crate::transports::dps::dto::StatusSnapshot, DpsError>,
    /// `lastChk`.
    pub tip: ServerTip,
    /// The local ledger's last submitted `server_fiscal_no`; `Err` — the read failed (the
    /// offline pool is then not read).
    pub local_tip: Result<Option<String>, String>,
    /// The offline code pool: `None` — not read (the local tip read failed); `Ok(None)` —
    /// the register is not in `fiscal_number_config`; `Ok(Some((available, min)))`, the minimum
    /// in force ([`codes_in_force`]).
    pub pool: Option<Result<Option<(i64, i64)>, String>>,
}

/// Read the live facts: `statusRro`, then `lastChk`, then the local ledger tip and the
/// offline pool (SELECTs). Nothing is written, nothing is submitted.
///
/// Chain convention for the tip's MAC (WebCheck + live smokes `seed_mac_from_lastchk`): the
/// value the NEXT document must carry in `<MAC>` is SHA-256 over the CMS-STRIPPED eContent of
/// the tip's `data_sign` — NOT over the whole CMS blob.
pub async fn collect_live(
    pool: &SqlitePool,
    codes: &CodeSettings,
    channel: &dyn DpsChannel,
    fn_sign: &CheckSignBlob,
    fiscal_number: &str,
) -> LiveFacts {
    let status = channel.status_rro(fn_sign).await;
    let tip = match channel.last_chk(fn_sign).await {
        Ok(ack) => {
            let chain_mac = if ack.data_sign.is_empty() {
                Ok(None)
            } else {
                prro_crypto::cms::signed_data::extract_econtent(&ack.data_sign)
                    .map(|inner| Some(hex_lower(&Sha256::digest(&inner))))
                    .map_err(|e| e.to_string())
            };
            ServerTip::Doc {
                id: ack.id,
                data_sign_len: ack.data_sign.len(),
                chain_mac,
            }
        }
        Err(DpsError::NotFound) => ServerTip::NotFound,
        Err(e) => ServerTip::Failed(e),
    };
    let local_tip = fiscal_documents::last_submitted_server_fiscal_no(pool, fiscal_number)
        .await
        .map_err(|e| e.to_string());
    let pool_level = if local_tip.is_err() {
        None
    } else {
        Some(offline_pool_level(pool, codes, fiscal_number).await)
    };
    LiveFacts {
        status,
        tip,
        local_tip,
        pool: pool_level,
    }
}

async fn offline_pool_level(
    pool: &SqlitePool,
    codes: &CodeSettings,
    fiscal_number: &str,
) -> Result<Option<(i64, i64)>, String> {
    let Some(cfg) = fn_cfg::get(pool, fiscal_number)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let available = crate::db::repositories::offline_sessions::usable_codes(pool, fiscal_number)
        .await
        .map_err(|e| e.to_string())?;
    let min = codes_in_force(codes, cfg.min_offline_codes, cfg.max_offline_codes).min;
    Ok(Some((available, min)))
}

/// Print checks 3–5 of `prro doctor --live` from `facts` — the lines it has always printed.
/// `false` when any of them is a FAIL.
fn print_live_facts(facts: &LiveFacts, fiscal_number: &str) -> bool {
    let (lines, all_ok) = live_fact_lines(facts, fiscal_number);
    for line in lines {
        println!("{line}");
    }
    all_ok
}

/// The lines `prro doctor --live` prints for checks 3–5 from `facts`, in order, and `false`
/// when any of them is a FAIL (pinned in `tests/doctor_live_facts.rs`).
pub fn live_fact_lines(facts: &LiveFacts, fiscal_number: &str) -> (Vec<String>, bool) {
    let mut lines = Vec::new();
    let mut all_ok = true;

    // ── Check 3: server state ───────────────────────────────────────────
    match &facts.status {
        Ok(s) => {
            lines.push(format!(
                "[OK]   status: open_shift={} online={} last_signer={}",
                s.open_shift, s.online, s.last_signer
            ));
        }
        Err(e) => {
            lines.push(format!("[FAIL] status: status_rro failed — {e}"));
            all_ok = false;
        }
    }

    // last_chk — server chain tip + derived chain-MAC.
    let server_tip_id: Option<String> = match &facts.tip {
        ServerTip::Doc {
            id,
            data_sign_len,
            chain_mac,
        } => {
            match chain_mac {
                Ok(None) => lines.push(format!(
                    "[OK]   last_chk: id={id} data_sign empty — FN genesis (next <MAC> is empty)",
                )),
                Ok(Some(mac)) => lines.push(format!(
                    "[OK]   last_chk: id={id} data_sign_len={data_sign_len} chain_mac_sha256={mac}",
                )),
                Err(e) => {
                    lines.push(format!(
                        "[FAIL] last_chk: id={id} data_sign_len={data_sign_len} CMS eContent strip failed: {e}",
                    ));
                    all_ok = false;
                }
            }
            Some(id.clone())
        }
        ServerTip::NotFound => {
            lines.push(
                "[OK]   last_chk: NotFound — FN has no submitted docs on server (informational)"
                    .to_string(),
            );
            None
        }
        ServerTip::Failed(e) => {
            lines.push(format!("[FAIL] last_chk: {e}"));
            all_ok = false;
            None
        }
    };

    // ── Check 4: ledger sync ────────────────────────────────────────────
    let local_tip = match &facts.local_tip {
        Ok(tip) => tip.clone(),
        Err(e) => {
            lines.push(format!("[FAIL] ledger:  DB query failed — {e}"));
            return (lines, false);
        }
    };

    match server_tip_id {
        None => {
            // Server has no docs → ledger sync is vacuously informational.
            let verdict = classify_ledger_sync(local_tip, "");
            match verdict {
                LedgerSyncVerdict::NoLocalState => {
                    lines.push(
                        "[OK]   ledger:  NO_LOCAL_STATE (no server tip; no local tip)".to_string(),
                    );
                }
                _ => {
                    // local has submitted docs but server has none — unusual but not a FAIL here
                    lines.push(
                        "[WARN] ledger:  local has submitted docs but server returned NotFound"
                            .to_string(),
                    );
                }
            }
        }
        Some(ref sid) => {
            let verdict = classify_ledger_sync(local_tip, sid);
            match &verdict {
                LedgerSyncVerdict::InSync { sfn } => {
                    lines.push(format!("[OK]   ledger:  IN_SYNC — sfn={sfn}"));
                }
                LedgerSyncVerdict::Diverged { local, server } => {
                    lines.push(format!(
                        "[FAIL] ledger:  DIVERGED — local_tip={local} server_tip={server}"
                    ));
                    all_ok = false;
                }
                LedgerSyncVerdict::NoLocalState => {
                    lines.push(
                        "[OK]   ledger:  NO_LOCAL_STATE — server tip exists but local DB has \
                         no submitted docs (new or empty ledger)"
                            .to_string(),
                    );
                }
            }
        }
    }

    // ── Check 5: offline code-pool ──────────────────────────────────────
    match &facts.pool {
        // Not read: only when the local tip read failed, which returned above.
        None => return (lines, false),
        Some(Err(e)) => {
            lines.push(format!("[FAIL] pool:    DB query failed — {e}"));
            return (lines, false);
        }
        Some(Ok(None)) => {
            lines.push(format!(
                "[SKIP] pool:    FN={fiscal_number} not in local fiscal_number_config (NO_CONFIG)"
            ));
        }
        Some(Ok(Some((available, min_codes)))) => {
            let verdict = classify_offline_pool(*available, *min_codes);
            match verdict {
                OfflinePoolVerdict::Ok { available, min } => {
                    lines.push(format!("[OK]   pool:    {available} available (min={min})"));
                }
                OfflinePoolVerdict::Warn { available, min } => {
                    lines.push(format!(
                        "[WARN] pool:    {available} available < min={min} — request more codes \
                         (`prro admin request-offline-codes`)"
                    ));
                }
            }
        }
    }

    (lines, all_ok)
}

/// Open the key named by `PRRO_LIVE_DPS_JKS_PATH` / `PRRO_LIVE_DPS_JKS_PASS`. A key-only
/// container gets its certificate from the `.cer` beside it, or — once — from the CA.
async fn open_key_from_env(
    pool: &SqlitePool,
    flag: &str,
) -> anyhow::Result<prro_crypto::interop::prro::containers::ExtractedKey> {
    // ── Key loading ────────────────────────────────────────────────────
    let jks_path = std::env::var("PRRO_LIVE_DPS_JKS_PATH")
        .map_err(|_| anyhow::anyhow!("PRRO_LIVE_DPS_JKS_PATH not set (required for {flag})"))?;
    let jks_pass = std::env::var("PRRO_LIVE_DPS_JKS_PASS")
        .map_err(|_| anyhow::anyhow!("PRRO_LIVE_DPS_JKS_PASS not set (required for {flag})"))?;

    let jks_data = std::fs::read(&jks_path)
        .map_err(|e| anyhow::anyhow!("cannot read JKS at {jks_path}: {e}"))?;

    let mut opened =
        crate::crypto::key_file::open(std::path::Path::new(&jks_path), &jks_data, &jks_pass)
            .map_err(|e| anyhow::anyhow!("JKS load / decrypt failed: {e:?}"))?;
    // A key-only container: fetch its certificate from the CA once and keep it beside the key.
    if matches!(
        opened.certificate,
        crate::crypto::key_file::CertificateSource::Missing { .. }
    ) {
        let ca_urls = crate::services::cert_refresher::load_ca_urls(pool)
            .await
            .map_err(|e| anyhow::anyhow!("cannot read the CA address list: {e}"))?;
        println!(
            "[..]   cert:   the key file carries no certificate - asking {} CA address(es)",
            ca_urls.len()
        );
        let saved = crate::crypto::key_file::fetch_certificate_if_missing(
            &crate::crypto::InProcessProvider::new(),
            &ca_urls,
            std::time::Duration::from_secs(10),
            &mut opened,
        )
        .await
        .map_err(|e| anyhow::anyhow!("certificate fetch failed: {e}"))?;
        if let Some(saved) = saved {
            println!(
                "[OK]   cert:   fetched from the CA, saved to {}",
                saved.display()
            );
        }
    }
    Ok(opened.key)
}

/// Entry point called from `doctor::run` when `--live` is set.
///
/// Loads the JKS key from `PRRO_LIVE_DPS_JKS_PATH` / `PRRO_LIVE_DPS_JKS_PASS`,
/// builds the `fn_sign` blob, connects `GrpcDpsChannel`, then delegates to
/// `run_live`.  Exits non-zero (via returned `Err`) if any FAIL verdict fires.
pub async fn run_live_from_env(
    pool: &SqlitePool,
    codes: &CodeSettings,
    args: &LiveArgs,
) -> anyhow::Result<()> {
    use crate::crypto::session::SigningSession;
    use crate::runtime::key_loader::build_fn_sign;
    use prro_crypto::cms::envelope::parse_cert_basic_fields;

    println!(
        "\n== prro doctor --live (FN={} host={}) ==",
        args.fiscal_number, args.host
    );

    let extracted = open_key_from_env(pool, "--live").await?;

    // Parse cert fields from the signing cert BEFORE moving `extracted`.
    let cert_der: Vec<u8> = extracted
        .signing_cert()
        .ok_or_else(|| anyhow::anyhow!("no signing certificate found in JKS container"))?
        .to_vec();
    let cert_fields = parse_cert_basic_fields(&cert_der)
        .map_err(|e| anyhow::anyhow!("cert parse failed: {e:?}"))?;
    let key_ids = local_key_ids(&cert_der)?;

    let session = SigningSession::from_extracted("diag".to_string(), extracted)
        .map_err(|e| anyhow::anyhow!("session assembly failed: {e:?}"))?;

    // Build the fn_sign blob (ATTACHED CAdES-BES over the FN string).
    let fn_sign = build_fn_sign(&session, &args.fiscal_number)
        .map_err(|e| anyhow::anyhow!("fn_sign build failed: {e:?}"))?;
    println!(
        "[OK]   key:    JKS loaded, fn_sign built ({} bytes)",
        fn_sign.0.len()
    );

    // ── Connect DPS ────────────────────────────────────────────────────
    use crate::transports::dps::grpc::GrpcDpsChannel;
    use std::time::Duration;

    let channel = GrpcDpsChannel::connect(&args.host, Duration::from_secs(15))
        .await
        .map_err(|e| anyhow::anyhow!("DPS connect failed: {e:?}"))?;

    // ── Run live checks ────────────────────────────────────────────────
    let all_ok = run_live(
        pool,
        codes,
        &channel,
        &fn_sign,
        &args.fiscal_number,
        &cert_fields.valid_to,
        &cert_fields.subject_dn,
    )
    .await;

    // Informational: what DPS holds about this register's operators and their roles.
    for line in dps_operators_report(&channel, &fn_sign, &key_ids).await {
        println!("{line}");
    }

    if all_ok {
        println!("== ALL LIVE CHECKS PASSED ==");
        Ok(())
    } else {
        anyhow::bail!("-- LIVE CHECKS FAILED (see FAIL lines above) --")
    }
}

// ── Internal helpers ────────────────────────────────────────────────────

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ── Registers available to a key (DPS command "Objects") ──────────────────────────────────

/// Where DPS answers the `Objects` command — the address WebCheck sends it to when a key is
/// added (`AccountantОffice.cs`, `SendFile`). A read-only directory query: it creates nothing.
/// The command API's default address ([`crate::transports::dps_cmd::DEFAULT_COMMAND_URL`]).
pub const DEFAULT_REGISTERS_URL: &str = crate::transports::dps_cmd::DEFAULT_COMMAND_URL;

/// Ask DPS which registers the key in `PRRO_LIVE_DPS_JKS_PATH` may work with, and print them.
///
/// This is what WebCheck does when a key is added: the signed command `{"Command":"Objects"}`
/// is POSTed to DPS, which answers with the taxpayer and the list of registers. It goes through
/// the command API client ([`crate::transports::dps_cmd`]), the one every command-API question
/// of this gateway goes through.
pub async fn run_registers_from_env(pool: &SqlitePool, url: &str) -> anyhow::Result<()> {
    use crate::crypto::session::SigningSession;
    use crate::transports::dps_cmd::{
        CommandApiAccess, CommandClientSettings, HttpDpsCommandClient,
    };

    println!("\n== prro doctor --registers ({url}) ==");
    let extracted = open_key_from_env(pool, "--registers").await?;
    let session = SigningSession::from_extracted("diag".to_string(), extracted)
        .map_err(|e| anyhow::anyhow!("session assembly failed: {e:?}"))?;

    // A question about a KEY, not a register: there is no register mode to read, and the
    // register directory is the production one.
    let client = HttpDpsCommandClient::new(
        CommandClientSettings {
            ..CommandClientSettings::new(url.to_owned())
        },
        CommandApiAccess::Production,
        session,
    );
    for line in registers_report(&client).await? {
        println!("{line}");
    }
    Ok(())
}

/// Put `Objects` through `client` and turn the answer into the report's lines
/// ([`render_registers`]). Anything but an answer (or an empty 204) is an error.
pub async fn registers_report(
    client: &dyn crate::transports::dps_cmd::DpsCommandClient,
) -> anyhow::Result<Vec<String>> {
    use crate::transports::dps_cmd::{CmdOutcome, DpsCommand};

    // The raw answer, not the typed one: `render_registers` reads every shape DPS has used.
    let body = match client.send(&DpsCommand::Objects).await {
        CmdOutcome::Ok(body) => String::from_utf8_lossy(&body).into_owned(),
        // 204: nothing — shown as the empty answer it is.
        CmdOutcome::NotFound => String::new(),
        other => anyhow::bail!(
            "DPS did not answer the command: {}",
            other.describe().unwrap_or_default()
        ),
    };
    Ok(render_registers(&body))
}

/// The most of a DPS answer that is read — the command API client's default cap.
pub const MAX_ANSWER_BYTES: u64 = crate::transports::dps_cmd::http::DEFAULT_MAX_ANSWER_BYTES;

/// POST an already signed command to DPS and return the answer as text (at most
/// [`MAX_ANSWER_BYTES`] of it — a longer one is cut, not refused). A status other than 2xx
/// is an error. The command API client's own transport
/// ([`crate::transports::dps_cmd::http::post_bytes`]); `doctor --registers` itself asks
/// through the client.
pub async fn post_signed_command(url: &str, signed: Vec<u8>) -> anyhow::Result<String> {
    use crate::transports::dps_cmd::http::post_bytes;
    use crate::transports::dps_cmd::CommandClientSettings;

    // The default cap is `MAX_ANSWER_BYTES`.
    let settings = CommandClientSettings {
        ..CommandClientSettings::new(url.to_owned())
    };
    let answer = post_bytes(&settings, signed)
        .await
        .map_err(|e| anyhow::anyhow!("DPS did not answer the command: {e}"))?;
    if !(200..300).contains(&answer.status) {
        anyhow::bail!(
            "DPS did not answer the command: status {}: {}",
            answer.status,
            String::from_utf8_lossy(&answer.body).trim()
        );
    }
    Ok(String::from_utf8_lossy(&answer.body).into_owned())
}

/// Turn the DPS answer to `Objects` into report lines.
///
/// The answer is JSON whose exact shape is DPS's to change, so this walks it instead of
/// insisting on one: every object that carries a register number (`NumFiscal`) is a register —
/// wherever it sits — and every object that carries a taxpayer number (`Tin`) is an owner or a
/// place of business. An answer that is not JSON, or has neither, is shown as it came.
pub fn render_registers(body: &str) -> Vec<String> {
    fn text(value: &serde_json::Value, key: &str) -> Option<String> {
        match value.get(key)? {
            serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }
    fn walk(
        value: &serde_json::Value,
        owners: &mut Vec<String>,
        registers: &mut Vec<(String, String)>,
    ) {
        match value {
            serde_json::Value::Array(items) => {
                items.iter().for_each(|v| walk(v, owners, registers))
            }
            serde_json::Value::Object(map) => {
                if let Some(number) = text(value, "NumFiscal") {
                    let closed =
                        value.get("Closed").and_then(serde_json::Value::as_bool) == Some(true);
                    let mut line =
                        format!("  {number}  {}", text(value, "Name").unwrap_or_default());
                    if let Some(local) = text(value, "NumLocal") {
                        line.push_str(&format!("  (local number {local})"));
                    }
                    if closed {
                        line.push_str("  [CLOSED]");
                    }
                    registers.push((number, line.trim_end().to_owned()));
                } else if let Some(tin) = text(value, "Tin") {
                    let name = text(value, "OrgName")
                        .or_else(|| text(value, "Name"))
                        .unwrap_or_default();
                    let address = text(value, "Address").unwrap_or_default();
                    owners.push(format!("  {tin}  {name}  {address}").trim_end().to_owned());
                }
                map.values().for_each(|v| walk(v, owners, registers));
            }
            _ => {}
        }
    }

    let Ok(json) =
        serde_json::from_str::<serde_json::Value>(body.trim().trim_start_matches('\u{feff}'))
    else {
        let shown: String = body.chars().take(2000).collect();
        return vec![format!(
            "[FAIL] registers: the DPS answer is not JSON: {shown}"
        )];
    };
    let (mut owners, mut registers) = (Vec::new(), Vec::new());
    walk(&json, &mut owners, &mut registers);
    if owners.is_empty() && registers.is_empty() {
        return vec![format!(
            "[WARN] registers: DPS answered, but named no register and no taxpayer: {json}"
        )];
    }
    let open = registers
        .iter()
        .filter(|(_, line)| !line.ends_with("[CLOSED]"))
        .count();
    let mut lines = Vec::new();
    if !owners.is_empty() {
        lines.push("[INFO] taxpayer / places of business:".to_owned());
        lines.extend(owners);
    }
    lines.push(format!(
        "[INFO] registers available to this key: {} ({open} open)",
        registers.len()
    ));
    lines.extend(registers.into_iter().map(|(_, line)| line));
    lines
}
